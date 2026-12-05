//! Control scheduling and global code motion of pure Layout-graph nodes.
//!
//! The schedule is the machine-independent boundary between the sea-of-nodes
//! graph and a machine layer: basic blocks with their fixed chains, successor
//! edges, region parameters, and one block per used pure value. Every machine
//! layer consumes the same schedule, so block identity and value placement do
//! not depend on the instruction selector.
use kfrc_body::fx_hash::{HashMap, HashSet};

use crate::{FunctionGraph, NodeId, Opcode};

/// The graph does not describe one well-formed control skeleton.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleError(pub String);

impl std::fmt::Display for ScheduleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ScheduleError {}

pub struct Block {
    pub head: NodeId,
    /// Fixed nodes in execution order; the last one ends the block.
    pub chain: Vec<NodeId>,
    pub successors: Vec<usize>,
}

pub struct Schedule {
    /// Immediate dominator per block ID; the entry block is its own dominator.
    pub idom: Vec<usize>,
    /// Natural-loop headers in block-ID order, before allocation adds edge blocks.
    pub loop_headers: Vec<usize>,
    pub blocks: Vec<Block>,
    /// Blocks in emission order (reverse postorder).
    pub order: Vec<usize>,
    pub block_of_head: HashMap<NodeId, usize>,
    /// Pure nodes placed in each block.
    pub placed: Vec<Vec<NodeId>>,
    pub region_of_jump: HashMap<NodeId, (NodeId, usize)>,
    pub phis_of_region: HashMap<NodeId, Vec<NodeId>>,
    pub projections: HashMap<(NodeId, u32), NodeId>,
}

const UNPLACED: usize = usize::MAX;
const UNDECIDED: u32 = u32::MAX;
const UNUSED: u32 = u32::MAX - 1;

impl Schedule {
    pub fn new(graph: &FunctionGraph) -> Result<Self, ScheduleError> {
        let node_count = graph.len();
        let mut control_users: Vec<Vec<NodeId>> = vec![Vec::new(); node_count];
        let mut region_of_jump = HashMap::default();
        let mut phis_of_region: HashMap<NodeId, Vec<NodeId>> = HashMap::default();
        let mut projections = HashMap::default();
        for node in graph.ids() {
            let control = graph.control(node);
            if !control.is_none() {
                control_users[control.index()].push(node);
            }
            match graph.op(node) {
                Opcode::Region => {
                    for (slot, jump) in graph.inputs(node).iter().enumerate() {
                        region_of_jump.insert(*jump, (node, slot));
                    }
                }
                Opcode::Phi => phis_of_region
                    .entry(graph.input(node, 0))
                    .or_default()
                    .push(node),
                Opcode::Projection => {
                    projections.insert((graph.input(node, 0), graph.payload(node)), node);
                }
                _ => {}
            }
        }
        let entry = *projections
            .get(&(graph.start, 0))
            .ok_or_else(|| ScheduleError("start has no control projection".to_owned()))?;

        // Discover blocks from the entry by following control.
        let mut blocks: Vec<Block> = Vec::new();
        let mut block_of_head: HashMap<NodeId, usize> = HashMap::default();
        let mut worklist = vec![entry];
        block_of_head.insert(entry, 0);
        blocks.push(Block {
            head: entry,
            chain: Vec::new(),
            successors: Vec::new(),
        });
        let mut placement = vec![UNPLACED; node_count];
        while let Some(head) = worklist.pop() {
            let index = block_of_head[&head];
            placement[head.index()] = index;
            let mut control = head;
            let mut chain = Vec::new();
            let mut successors_heads = Vec::new();
            loop {
                let users = &control_users[control.index()];
                anchored_order_into(graph, control, users, &mut chain)?;
                let next = users
                    .iter()
                    .copied()
                    .find(|user| {
                        matches!(
                            graph.op(*user),
                            Opcode::Call
                                | Opcode::CallIndirect
                                | Opcode::ThreadLocalAddress
                                | Opcode::Opaque
                                | Opcode::SlotLive
                                | Opcode::SlotDead
                                | Opcode::Load
                                | Opcode::Store
                                | Opcode::If
                                | Opcode::Switch
                                | Opcode::Jump
                                | Opcode::Return
                                | Opcode::Unreachable
                        )
                    })
                    .ok_or_else(|| {
                        ScheduleError(format!("control {control} has no successor"))
                    })?;
                chain.push(next);
                match graph.op(next) {
                    Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::ThreadLocalAddress
                    | Opcode::Opaque
                    | Opcode::SlotLive
                    | Opcode::SlotDead
                    | Opcode::Load
                    | Opcode::Store => {
                        control = *projections.get(&(next, 0)).ok_or_else(|| {
                            ScheduleError(format!("{next} lacks a control projection"))
                        })?;
                        placement[control.index()] = index;
                    }
                    Opcode::If | Opcode::Switch => {
                        let count = if graph.op(next) == Opcode::Switch {
                            graph.integer_switches[graph.payload(next) as usize].len() + 1
                        } else {
                            2
                        };
                        for branch in 0..count as u32 {
                            let projection =
                                *projections.get(&(next, branch)).ok_or_else(|| {
                                    ScheduleError(format!(
                                        "{next} lacks projection {branch}"
                                    ))
                                })?;
                            successors_heads.push(projection);
                        }
                        break;
                    }
                    Opcode::Jump => {
                        let (region, _) = *region_of_jump.get(&next).ok_or_else(|| {
                            ScheduleError(format!("{next} jumps nowhere"))
                        })?;
                        successors_heads.push(region);
                        break;
                    }
                    _ => break,
                }
            }
            let mut successors = Vec::with_capacity(successors_heads.len());
            for successor in successors_heads {
                let successor_index = match block_of_head.get(&successor) {
                    Some(existing) => *existing,
                    None => {
                        let new_index = blocks.len();
                        blocks.push(Block {
                            head: successor,
                            chain: Vec::new(),
                            successors: Vec::new(),
                        });
                        block_of_head.insert(successor, new_index);
                        worklist.push(successor);
                        new_index
                    }
                };
                successors.push(successor_index);
            }
            for &node in &chain {
                placement[node.index()] = index;
            }
            blocks[index].chain = chain;
            blocks[index].successors = successors;
        }

        let order = reverse_postorder(&blocks);
        let mut rank = vec![0usize; blocks.len()];
        for (r, &block) in order.iter().enumerate() {
            rank[block] = r;
        }
        let mut predecessors = vec![Vec::new(); order.len()];
        for (block_rank, &block) in order.iter().enumerate() {
            for &successor in &blocks[block].successors {
                predecessors[rank[successor]].push(block_rank);
            }
        }
        let idom = dominators(order.len(), &predecessors);
        let depth = dominator_depths(&blocks, &order, &idom);

        // Place value nodes at their earliest block, then move each to the
        // latest block that keeps it out of loops.
        let mut placed = vec![Vec::new(); blocks.len()];
        for node in graph.ids() {
            place(graph, node, &mut placement, &mut placed, &depth)?;
        }
        let (placed, loop_headers) = schedule_late(
            graph,
            blocks.len(),
            &order,
            &rank,
            &predecessors,
            &idom,
            &placement,
            placed,
        );
        // The scheduler's dominator algorithm indexes by RPO rank. Selection
        // asks about block IDs, which are assigned during control discovery.
        let idom = (0..blocks.len())
            .map(|block| order[idom[rank[block]]])
            .collect();
        Ok(Self {
            idom,
            loop_headers,
            blocks,
            order,
            block_of_head,
            placed,
            region_of_jump,
            phis_of_region,
            projections,
        })
    }

    pub fn dominates(&self, ancestor: usize, mut block: usize) -> bool {
        while block != ancestor && self.idom[block] != block {
            block = self.idom[block];
        }
        block == ancestor
    }
}

/// Arena order is not execution order: lowering/inlining can add a division that
/// feeds an older division at the same anchor. Include dependencies through pure
/// expressions, without moving fixed values across their verified control.
fn anchored_order_into(
    graph: &FunctionGraph,
    control: NodeId,
    users: &[NodeId],
    output: &mut Vec<NodeId>,
) -> Result<(), ScheduleError> {
    use crate::analysis::cfg::is_anchored_value;

    if !users.iter().any(|&node| is_anchored_value(graph.op(node))) {
        return Ok(());
    }
    let mut finished = HashSet::default();
    let mut active = HashSet::default();
    let mut work = Vec::new();
    for &root in users
        .iter()
        .filter(|&&node| is_anchored_value(graph.op(node)))
    {
        work.push((root, false));
        while let Some((node, exiting)) = work.pop() {
            if exiting {
                active.remove(&node);
                finished.insert(node);
                if is_anchored_value(graph.op(node)) {
                    output.push(node);
                }
                continue;
            }
            if finished.contains(&node) {
                continue;
            }
            let opcode = graph.op(node);
            if matches!(opcode, Opcode::Phi | Opcode::Projection)
                || (opcode.is_fixed()
                    && (!is_anchored_value(opcode) || graph.control(node) != control))
            {
                continue;
            }
            if !active.insert(node) {
                return Err(ScheduleError(format!(
                    "cyclic anchored-value dependencies at {node}"
                )));
            }
            work.push((node, true));
            for &input in graph.inputs(node).iter().rev() {
                work.push((input, false));
            }
        }
    }
    Ok(())
}

fn place(
    graph: &FunctionGraph,
    node: NodeId,
    placement: &mut [usize],
    placed: &mut [Vec<NodeId>],
    depth: &[usize],
) -> Result<usize, ScheduleError> {
    let existing = placement[node.index()];
    if existing != UNPLACED {
        return Ok(existing);
    }
    let block = match graph.op(node) {
        Opcode::Start | Opcode::Const | Opcode::Undefined => 0,
        Opcode::StackSlot | Opcode::SymbolAddress => {
            placed[0].push(node);
            0
        }
        Opcode::Phi => {
            let region = graph.input(node, 0);
            let region_block = placement[region.index()];
            if region_block == UNPLACED {
                return Err(ScheduleError(format!("phi {node} of an unreachable region")));
            }
            region_block
        }
        Opcode::Projection => {
            let source = graph.input(node, 0);
            match graph.op(source) {
                Opcode::Start => 0,
                _ => {
                    let source_block = placement[source.index()];
                    if source_block == UNPLACED {
                        return Err(ScheduleError(format!(
                            "projection {node} of unscheduled {source}"
                        )));
                    }
                    source_block
                }
            }
        }
        Opcode::Region
        | Opcode::Jump
        | Opcode::If
        | Opcode::Switch
        | Opcode::Call
        | Opcode::CallIndirect
        | Opcode::ThreadLocalAddress
        | Opcode::Opaque
        | Opcode::SlotLive
        | Opcode::SlotDead
        | Opcode::Load
        | Opcode::Store
        | Opcode::Return
        | Opcode::Unreachable => {
            return Err(ScheduleError(format!(
                "control node {node} is unreachable"
            )));
        }
        _ => {
            let mut deepest = 0;
            for &input in graph.inputs(node) {
                let input_block = place(graph, input, placement, placed, depth)?;
                if depth[input_block] > depth[deepest] {
                    deepest = input_block;
                }
            }
            placed[deepest].push(node);
            deepest
        }
    };
    placement[node.index()] = block;
    Ok(block)
}

fn reverse_postorder(blocks: &[Block]) -> Vec<usize> {
    let mut visited = vec![false; blocks.len()];
    let mut postorder = Vec::with_capacity(blocks.len());
    let mut stack = vec![(0usize, 0usize)];
    visited[0] = true;
    while let Some((block, next)) = stack.pop() {
        if next < blocks[block].successors.len() {
            stack.push((block, next + 1));
            let successor = blocks[block].successors[next];
            if !visited[successor] {
                visited[successor] = true;
                stack.push((successor, 0));
            }
        } else {
            postorder.push(block);
        }
    }
    postorder.reverse();
    postorder
}

fn dominators(count: usize, predecessors: &[Vec<usize>]) -> Vec<usize> {
    let mut idom = vec![usize::MAX; count];
    idom[0] = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for block_rank in 1..count {
            let mut candidate = usize::MAX;
            for &predecessor in &predecessors[block_rank] {
                if idom[predecessor] == usize::MAX {
                    continue;
                }
                candidate = if candidate == usize::MAX {
                    predecessor
                } else {
                    let (mut a, mut b) = (predecessor, candidate);
                    while a != b {
                        while a > b {
                            a = idom[a];
                        }
                        while b > a {
                            b = idom[b];
                        }
                    }
                    a
                };
            }
            if candidate != idom[block_rank] {
                idom[block_rank] = candidate;
                changed = true;
            }
        }
    }
    idom
}

/// Dominator-tree depth per block id.
fn dominator_depths(blocks: &[Block], order: &[usize], idom: &[usize]) -> Vec<usize> {
    let mut depth_by_rank = vec![0usize; order.len()];
    for rank in 1..order.len() {
        depth_by_rank[rank] = depth_by_rank[idom[rank]] + 1;
    }
    let mut depth = vec![0usize; blocks.len()];
    for (rank, &block) in order.iter().enumerate() {
        depth[block] = depth_by_rank[rank];
    }
    depth
}

/// Click's global code motion (PLDI 1995), late half. Every pure value moves
/// from its earliest block to the block on the dominator path between that
/// block and the LCA of its uses with the smallest loop depth, preferring the
/// latest. Short live ranges keep values in registers; loop-invariant values
/// stay hoisted. A value without uses is not placed and so never computed.
#[allow(clippy::too_many_arguments)]
fn schedule_late(
    graph: &FunctionGraph,
    block_count: usize,
    order: &[usize],
    rank: &[usize],
    predecessors: &[Vec<usize>],
    idom: &[usize],
    placement: &[usize],
    early: Vec<Vec<NodeId>>,
) -> (Vec<Vec<NodeId>>, Vec<usize>) {
    let node_count = graph.len();
    let mut early_rank = vec![UNPLACED; node_count];
    for (block, nodes) in early.iter().enumerate() {
        let block_rank = rank[block];
        for &node in nodes {
            early_rank[node.index()] = block_rank;
        }
    }
    let mut users: Vec<Vec<(NodeId, usize)>> = vec![Vec::new(); node_count];
    let mut pinned = vec![false; node_count];
    for node in graph.ids() {
        let is_projection = graph.op(node) == Opcode::Projection;
        for (slot, &input) in graph.inputs(node).iter().enumerate() {
            let input = graph.resolve(input);
            users[input.index()].push((node, slot));
            // Tuple results keep their projections in the defining block.
            if is_projection {
                pinned[input.index()] = true;
            }
        }
        let control = graph.control(node);
        if !control.is_none() {
            pinned[graph.resolve(control).index()] = true;
        }
    }
    let (loop_depth, loop_headers) = loop_depths(order, predecessors, idom);
    let late = Late {
        graph,
        rank,
        idom,
        placement,
        early_rank: &early_rank,
        users: &users,
        pinned: &pinned,
        loop_depth,
    };
    let mut decided = vec![UNDECIDED; node_count];
    let mut placed = vec![Vec::new(); block_count];
    for node in early.iter().flatten() {
        if let Some(block_rank) = late.block(*node, &mut decided) {
            placed[order[block_rank]].push(*node);
        }
    }
    (placed, loop_headers)
}

struct Late<'a> {
    graph: &'a FunctionGraph,
    rank: &'a [usize],
    idom: &'a [usize],
    placement: &'a [usize],
    early_rank: &'a [usize],
    users: &'a [Vec<(NodeId, usize)>],
    pinned: &'a [bool],
    /// Loop nesting depth per block rank.
    loop_depth: Vec<usize>,
}

impl Late<'_> {
    /// The block rank a pure node is computed in, or `None` when nothing uses it.
    fn block(&self, node: NodeId, decided: &mut [u32]) -> Option<usize> {
        let cached = decided[node.index()];
        if cached != UNDECIDED {
            return (cached != UNUSED).then_some(cached as usize);
        }
        let early = self.early_rank[node.index()];
        let result = if self.pinned[node.index()] {
            Some(early)
        } else {
            let mut lca = None;
            for &(user, slot) in &self.users[node.index()] {
                if let Some(used_in) = self.use_rank(user, slot, decided) {
                    lca = Some(lca.map_or(used_in, |other| self.common_dominator(other, used_in)));
                }
            }
            lca.map(|lca| self.shallowest(early, lca))
        };
        decided[node.index()] = result.map_or(UNUSED, |r| r as u32);
        result
    }

    /// Where `user` reads its input `slot`: a Phi reads at the end of the
    /// matching predecessor. Unreachable and unused users read nowhere.
    fn use_rank(&self, user: NodeId, slot: usize, decided: &mut [u32]) -> Option<usize> {
        if self.early_rank[user.index()] != UNPLACED {
            return self.block(user, decided);
        }
        let anchor = if self.graph.op(user) == Opcode::Phi {
            let region = self.graph.input(user, 0);
            self.graph.input(region, slot.checked_sub(1)?)
        } else {
            user
        };
        let block = self.placement[anchor.index()];
        (block != UNPLACED).then(|| self.rank[block])
    }

    fn common_dominator(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            while a > b {
                a = self.idom[a];
            }
            while b > a {
                b = self.idom[b];
            }
        }
        a
    }

    /// The shallowest-loop block on the dominator path from `late` up to `early`.
    fn shallowest(&self, early: usize, late: usize) -> usize {
        let mut best = late;
        let mut cursor = late;
        while cursor != early {
            if cursor == 0 {
                // `early` does not dominate the uses; keep the earliest block.
                return early;
            }
            cursor = self.idom[cursor];
            if self.loop_depth[cursor] < self.loop_depth[best] {
                best = cursor;
            }
        }
        best
    }
}

/// Natural-loop nesting depth per block rank. A back edge targets a block
/// that dominates its source; edges into one header form one loop.
fn loop_depths(
    order: &[usize],
    predecessors: &[Vec<usize>],
    idom: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let dominates = |header: usize, mut block: usize| loop {
        if block == header {
            return true;
        }
        if block == 0 {
            return false;
        }
        block = idom[block];
    };
    let count = order.len();
    let mut depth = vec![0usize; count];
    let mut headers = Vec::new();
    let mut visited_stamp = vec![0u32; count];
    let mut work = Vec::new();
    let mut stamp = 0u32;
    for (header, sources) in predecessors.iter().enumerate() {
        let mut has_backedge = false;
        for &source in sources {
            if !dominates(header, source) {
                continue;
            }
            if !has_backedge {
                has_backedge = true;
                stamp += 1;
                headers.push(order[header]);
                visited_stamp[header] = stamp;
                depth[header] += 1;
            }
            work.push(source);
            while let Some(block) = work.pop() {
                if visited_stamp[block] != stamp {
                    visited_stamp[block] = stamp;
                    depth[block] += 1;
                    work.extend(predecessors[block].iter().copied());
                }
            }
        }
    }
    headers.sort_unstable();
    (depth, headers)
}
