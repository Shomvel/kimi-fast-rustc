//! Bounded semantic Load LICM in S (RSU-5.1).
//!
//! Hoists loop-invariant `LoadValue` operations to a natural loop's unique
//! preheader jump edge when:
//! 1. the address expression is provably loop-invariant and dominates the
//!    preheader;
//! 2. no memory-writing, lifetime-changing, or opaque operation in the loop
//!    may alias the loaded location (using `Frozen`, `Unique`, immutable
//!    statics, non-write-escaped locals, and `FunctionAttrs::cannot_write`);
//! 3. the load is safe to speculate at the preheader (proven dereferenceable
//!    from a non-local `Frozen`/`Unique`/immutable-static root, OR guaranteed
//!    to execute on entry to the loop header before any branch, call, or trap).

use crate::analysis::cfg::{ControlFlow, is_anchored_value, is_control_flow};
use crate::analysis::dominators::Dominators;
use crate::analysis::loops::NaturalLoop;
use crate::analysis::memory::{
    MemoryLocations, is_frozen_parameter_address, is_immutable_static_address,
};
use crate::analysis::uses::{UseKind, Uses};
use crate::{FunctionGraph, GraphLevel, NodeId, Opcode, ValueType};
use kfrc_body::fx_hash::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LoadLicmStats {
    pub loads_hoisted: usize,
    pub analysis_visits: usize,
    pub budget_bailouts: usize,
    pub dirty_nodes: Vec<NodeId>,
}

const MAX_HOISTED_LOADS: usize = 64;
const ANALYSIS_BUDGET: usize = 32_768;

struct Work {
    remaining: usize,
    visits: usize,
    exhausted: bool,
}

impl Work {
    fn charge(&mut self, count: usize) -> Option<()> {
        let paid = count.min(self.remaining);
        self.remaining -= paid;
        self.visits += paid;
        if paid == count {
            Some(())
        } else {
            self.exhausted = true;
            None
        }
    }
}

struct Preheader {
    entry_jump: NodeId,
    entry_slot: usize,
    header_eff_phi: NodeId,
    prev_ctrl: NodeId,
    prev_eff: NodeId,
}

pub(crate) fn run(graph: &mut FunctionGraph) -> LoadLicmStats {
    let mut stats = LoadLicmStats::default();
    if graph.level != GraphLevel::Specialized || graph.is_cold {
        return stats;
    }
    graph.resolve_edges();

    let mut loads = Vec::new();
    let mut has_merge_region = false;
    for node in graph.ids() {
        match graph.op(node) {
            Opcode::LoadValue => loads.push(node),
            Opcode::Region if graph.inputs(node).len() >= 2 => has_merge_region = true,
            _ => {}
        }
    }
    if loads.is_empty() || !has_merge_region {
        return stats;
    }

    let mut work = Work {
        remaining: ANALYSIS_BUDGET,
        visits: 0,
        exhausted: false,
    };
    if work.charge(graph.len().saturating_mul(2)).is_none() {
        stats.analysis_visits = work.visits;
        stats.budget_bailouts = 1;
        return stats;
    }

    let cfg = ControlFlow::new(graph);
    let dominators = Dominators::new(&cfg);
    let loops = cfg.loop_info();
    if loops.loops().is_empty() {
        stats.analysis_visits = work.visits;
        return stats;
    }
    let uses = Uses::new(graph);
    let mut locations = MemoryLocations::new(graph);

    // Precompute preheader splice points for eligible natural loops.
    let mut preheaders: HashMap<NodeId, Preheader> = HashMap::default();
    for loop_ in loops.loops() {
        if work.charge(1).is_none() {
            break;
        }
        if let Some(preheader) = find_preheader(graph, loop_, &uses) {
            preheaders.insert(loop_.header, preheader);
        }
    }
    if preheaders.is_empty() {
        stats.analysis_visits = work.visits;
        return stats;
    }

    // Collect candidate plans: (load, target_loop_header, load_projections).
    // For each load, climb to the outermost enclosing loop where hoisting is legal.
    let mut plans: Vec<(NodeId, NodeId, [Option<NodeId>; 3])> = Vec::new();
    for load in loads {
        if plans.len() >= MAX_HOISTED_LOADS || work.charge(1).is_none() {
            stats.budget_bailouts += 1;
            break;
        }
        let load_ctrl = graph.resolve(graph.control(load));
        if load_ctrl.is_none() || !cfg.contains(load_ctrl) {
            continue;
        }
        // Only hoist loads whose tuple uses are standard projections 0..=2.
        let mut projs = [None; 3];
        let mut valid_consumers = true;
        for usage in uses.of(load) {
            if usage.kind() != UseKind::Operand(0)
                || graph.op(usage.user) != Opcode::Projection
                || graph.payload(usage.user) > 2
            {
                valid_consumers = false;
                break;
            }
            let slot = graph.payload(usage.user) as usize;
            if projs[slot].is_some() {
                valid_consumers = false;
                break;
            }
            projs[slot] = Some(usage.user);
        }
        // If value projection is unused, DCE will remove it; skip hoisting.
        if !valid_consumers || projs[2].is_none() {
            continue;
        }

        let Some(innermost) = loops.loop_for(load_ctrl) else {
            continue;
        };
        let addr = graph.resolve(graph.input(load, 1));

        // Walk outward from innermost to outermost enclosing loop to find the
        // highest valid hoisting target.
        let mut chain = Vec::new();
        let mut cur = Some(innermost);
        while let Some(loop_) = cur {
            chain.push(loop_);
            cur = loop_.parent.and_then(|parent_hdr| {
                loops.loops().iter().find(|l| l.header == parent_hdr)
            });
        }

        let mut chosen_header = None;
        for &loop_ in chain.iter().rev() {
            let Some(preheader) = preheaders.get(&loop_.header) else {
                continue;
            };
            let Some(inv) = is_address_loop_invariant(
                graph,
                addr,
                loop_,
                preheader.prev_ctrl,
                &cfg,
                &dominators,
                &mut work,
            ) else {
                break;
            };
            if !inv {
                continue;
            }
            let Some(mem_ok) = memory_invariant_in_loop(
                graph,
                addr,
                loop_,
                &mut locations,
                &mut work,
            ) else {
                break;
            };
            if !mem_ok {
                continue;
            }
            let Some(spec_ok) = safe_to_speculate(
                graph,
                load,
                load_ctrl,
                addr,
                loop_,
                preheader.prev_ctrl,
                &cfg,
                &dominators,
                &mut locations,
                &mut work,
            ) else {
                break;
            };
            if spec_ok {
                chosen_header = Some(loop_.header);
                break;
            }
        }

        if let Some(header) = chosen_header {
            plans.push((load, header, projs));
        }
    }

    // Apply all hoisting plans cleanly.
    for (load, header, projs) in plans {
        let Some(preheader) = preheaders.get_mut(&header) else {
            continue;
        };
        let addr = graph.resolve(graph.input(load, 1));
        let load_ty = graph.value_type(load).clone();
        let ValueType::Tuple(ref tuple_tys) = load_ty else {
            continue;
        };
        if tuple_tys.len() != 3 {
            continue;
        }
        let val_ty = tuple_tys[2].clone();
        let payload = graph.payload(load);

        // Emit hoisted LoadValue at the preheader cursor.
        let hoisted = graph.add_node(
            Opcode::LoadValue,
            preheader.prev_ctrl,
            &[preheader.prev_eff, addr],
            payload,
            load_ty,
        );
        let h_ctrl = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[hoisted],
            0,
            ValueType::Control,
        );
        let h_eff = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[hoisted],
            1,
            ValueType::Effect,
        );
        let h_val = graph.add_node(Opcode::Projection, NodeId::NONE, &[hoisted], 2, val_ty);

        // Advance the preheader splice cursor.
        graph.set_control(preheader.entry_jump, h_ctrl);
        graph.set_input(preheader.header_eff_phi, preheader.entry_slot + 1, h_eff);
        preheader.prev_ctrl = h_ctrl;
        preheader.prev_eff = h_eff;

        // Rewire the original in-loop LoadValue projections and delete the load.
        let orig_ctrl = graph.resolve(graph.control(load));
        let orig_eff = graph.resolve(graph.input(load, 0));
        if let Some(p0) = projs[0] {
            graph.replace(p0, orig_ctrl);
        }
        if let Some(p1) = projs[1] {
            graph.replace(p1, orig_eff);
        }
        if let Some(p2) = projs[2] {
            for usage in uses.of(p2) {
                stats.dirty_nodes.push(usage.user);
            }
            graph.replace(p2, h_val);
        }
        graph.remove_node(load);
        stats.dirty_nodes.push(h_val);
        stats.loads_hoisted += 1;
    }

    if stats.loads_hoisted != 0 {
        graph.resolve_edges();
        stats.dirty_nodes.retain(|node| !graph.is_dead(*node));
        stats.dirty_nodes.sort_unstable();
        stats.dirty_nodes.dedup();
    }
    stats.analysis_visits = work.visits;
    if work.exhausted {
        stats.budget_bailouts += 1;
    }
    stats
}

fn find_preheader(
    graph: &FunctionGraph,
    loop_: &NaturalLoop,
    uses: &Uses,
) -> Option<Preheader> {
    if loop_.contains_irreducible || loop_.entry_edges.len() != 1 {
        return None;
    }
    let entry_jump = graph.resolve(loop_.entry_edges[0].from);
    if graph.op(entry_jump) != Opcode::Jump {
        return None;
    }
    let prev_ctrl = graph.resolve(graph.control(entry_jump));
    if prev_ctrl.is_none() || loop_.contains(prev_ctrl) {
        return None;
    }
    // `entry_jump` must be the sole control user of `prev_ctrl` so inserting a
    // LoadValue between `prev_ctrl` and `entry_jump` keeps control strictly linear.
    let ctrl_users = uses
        .of(prev_ctrl)
        .iter()
        .filter(|u| u.kind() == UseKind::Control)
        .count();
    if ctrl_users != 1 {
        return None;
    }

    // Locate the unique header input slot for `entry_jump`.
    let mut entry_slot = None;
    for (slot, &pred) in graph.inputs(loop_.header).iter().enumerate() {
        if graph.resolve(pred) == entry_jump {
            if entry_slot.is_some() {
                return None;
            }
            entry_slot = Some(slot);
        }
    }
    let entry_slot = entry_slot?;

    // Locate the unique Effect Phi on `loop_.header`.
    let mut header_eff_phi = None;
    for usage in uses.of(loop_.header) {
        if usage.kind() == UseKind::Operand(0)
            && graph.op(usage.user) == Opcode::Phi
            && matches!(graph.value_type(usage.user), ValueType::Effect)
        {
            if header_eff_phi.is_some() {
                return None;
            }
            header_eff_phi = Some(usage.user);
        }
    }
    let header_eff_phi = header_eff_phi?;
    let prev_eff = graph.resolve(graph.input(header_eff_phi, entry_slot + 1));
    if prev_eff.is_none() {
        return None;
    }

    Some(Preheader {
        entry_jump,
        entry_slot,
        header_eff_phi,
        prev_ctrl,
        prev_eff,
    })
}

fn is_address_loop_invariant(
    graph: &FunctionGraph,
    node: NodeId,
    loop_: &NaturalLoop,
    preheader_ctrl: NodeId,
    cfg: &ControlFlow,
    dominators: &Dominators,
    work: &mut Work,
) -> Option<bool> {
    let mut seen = HashSet::default();
    let mut stack = vec![(graph.resolve(node), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        work.charge(1)?;
        if cur.is_none() || depth > 24 {
            return Some(false);
        }
        if !seen.insert(cur) {
            continue;
        }
        match graph.op(cur) {
            Opcode::Const
            | Opcode::ConstRepr
            | Opcode::Undefined
            | Opcode::LocalSlot
            | Opcode::StackSlot
            | Opcode::SymbolAddress
            | Opcode::Start => continue,
            Opcode::Phi => {
                let region = graph.resolve(graph.input(cur, 0));
                if loop_.contains(region)
                    || !cfg.contains(region)
                    || !dominators.dominates(cfg, region, preheader_ctrl)
                {
                    return Some(false);
                }
                continue;
            }
            Opcode::Projection => {
                let parent = graph.resolve(graph.input(cur, 0));
                if parent == graph.start {
                    continue;
                }
                let anchor = if is_control_flow(graph, parent) {
                    parent
                } else {
                    graph.resolve(graph.control(parent))
                };
                if anchor.is_none()
                    || loop_.contains(anchor)
                    || !cfg.contains(anchor)
                    || !dominators.dominates(cfg, anchor, preheader_ctrl)
                {
                    return Some(false);
                }
                continue;
            }
            op if is_anchored_value(op) || is_control_flow(graph, cur) => {
                let anchor = if is_control_flow(graph, cur) {
                    cur
                } else {
                    graph.resolve(graph.control(cur))
                };
                if anchor.is_none()
                    || loop_.contains(anchor)
                    || !cfg.contains(anchor)
                    || !dominators.dominates(cfg, anchor, preheader_ctrl)
                {
                    return Some(false);
                }
                continue;
            }
            _ => {
                // Pure floating node: must have no control dependency and all inputs invariant.
                let ctrl = graph.resolve(graph.control(cur));
                if !ctrl.is_none() {
                    if loop_.contains(ctrl)
                        || !cfg.contains(ctrl)
                        || !dominators.dominates(cfg, ctrl, preheader_ctrl)
                    {
                        return Some(false);
                    }
                }
                for &input in graph.inputs(cur) {
                    stack.push((graph.resolve(input), depth + 1));
                }
            }
        }
    }
    Some(true)
}

fn memory_invariant_in_loop(
    graph: &FunctionGraph,
    addr: NodeId,
    loop_: &NaturalLoop,
    locations: &mut MemoryLocations,
    work: &mut Work,
) -> Option<bool> {
    let frozen = is_frozen_parameter_address(graph, addr);
    let immutable_static = !frozen && is_immutable_static_address(graph, addr);
    let non_write_local = !frozen
        && !immutable_static
        && locations.is_non_write_escaped_local_addr(graph, addr);

    for &member in &loop_.members {
        work.charge(1)?;
        match graph.op(member) {
            Opcode::Region
            | Opcode::Jump
            | Opcode::If
            | Opcode::Switch
            | Opcode::VariantSwitch
            | Opcode::Projection
            | Opcode::Return
            | Opcode::Unreachable
            | Opcode::LoadValue
            | Opcode::Load
            | Opcode::RequireDefined
            | Opcode::Assume
            | Opcode::VariantWitness => {}
            Opcode::StoreValue | Opcode::Store | Opcode::SetVariant => {
                if frozen || immutable_static {
                    continue;
                }
                let store_addr = graph.resolve(graph.input(member, 1));
                if !locations.disjoint(graph, addr, store_addr) {
                    return Some(false);
                }
            }
            Opcode::CopyNonOverlapping => {
                if frozen || immutable_static {
                    continue;
                }
                let dst = graph.resolve(graph.input(member, 1));
                if !locations.separate_allocations(graph, addr, dst) {
                    return Some(false);
                }
            }
            Opcode::SlotLive | Opcode::SlotDead => {
                if frozen || immutable_static {
                    continue;
                }
                let slot_addr = graph.resolve(graph.input(member, 1));
                if !locations.separate_allocations(graph, addr, slot_addr) {
                    return Some(false);
                }
            }
            Opcode::Call => {
                if frozen || immutable_static || non_write_local {
                    continue;
                }
                let payload = graph.payload(member);
                let cannot_write = graph
                    .callee_attrs(payload)
                    .is_some_and(|attrs| attrs.memory.cannot_write());
                if !cannot_write {
                    return Some(false);
                }
            }
            // Conservative for CallIndirect, Opaque, volatile/atomic, etc.
            _ => return Some(false),
        }
    }
    Some(true)
}

#[allow(clippy::too_many_arguments)]
fn safe_to_speculate(
    graph: &FunctionGraph,
    load: NodeId,
    load_ctrl: NodeId,
    addr: NodeId,
    loop_: &NaturalLoop,
    preheader_ctrl: NodeId,
    cfg: &ControlFlow,
    dominators: &Dominators,
    locations: &mut MemoryLocations,
    work: &mut Work,
) -> Option<bool> {
    work.charge(1)?;
    // Case A: Proven dereferenceable from a non-local Frozen/Unique/immutable-static
    // allocation (guaranteed non-faulting even if the loop executes 0 times;
    // excludes LocalSlot here to avoid speculating an uninitialized stack slot).
    if locations
        .location(graph, addr)
        .is_some_and(|loc| graph.op(loc.root) != Opcode::LocalSlot)
        && locations.dereferenceable_read(graph, addr, preheader_ctrl)
    {
        return Some(true);
    }

    // Case B: Guaranteed to execute on entry to `loop_.header` before any
    // exit, branch, call, or trapping/UB boundary.
    let dominates_all = loop_
        .exit_edges
        .iter()
        .all(|exit| dominators.dominates(cfg, load_ctrl, exit.from))
        && loop_
            .latches
            .iter()
            .all(|&latch| dominators.dominates(cfg, load_ctrl, latch));
    if !dominates_all {
        return Some(false);
    }
    // Walk control backwards from `load` to `loop_.header`; allow only pure
    // linear control steps (LoadValue, SlotLive, Region) without branches/calls/UB.
    let mut cur = load_ctrl;
    for _ in 0..32 {
        work.charge(1)?;
        if cur == loop_.header {
            return Some(true);
        }
        if !loop_.contains(cur) {
            return Some(false);
        }
        match graph.op(cur) {
            Opcode::Projection => {
                let parent = graph.resolve(graph.input(cur, 0));
                if parent == load {
                    return Some(false);
                }
                match graph.op(parent) {
                    Opcode::LoadValue | Opcode::Load => {
                        cur = graph.resolve(graph.control(parent));
                    }
                    _ => return Some(false),
                }
            }
            _ => return Some(false),
        }
    }
    Some(false)
}
