//! kfrc: remove redundant allocator copies across basic-block boundaries.
//!
//! Facts describe equality of current allocation contents, not equality of
//! virtual-register names (whose definitions may execute again in a loop).
//! The forward must analysis intersects those equalities at joins. A backward
//! liveness analysis then discards copies with no machine consumer. Neither
//! analysis changes instructions, operand allocations, or spill-slot offsets.

use alloc::collections::BinaryHeap;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Reverse;
use regalloc2::{
    Allocation, Block, Edit, Function, MachineEnv, OperandKind, Output, ProgPoint, RegClass,
};

use crate::FxHashMap;

/// Maximum `blocks * locations` state footprint permitted before bailing out
/// conservatively and preserving the unmodified allocator output.
const DEFAULT_MAX_STATE_CELLS: usize = 4_000_000;
/// Maximum dataflow work units (locations + block actions processed across
/// visits) permitted before bailing out conservatively.
const DEFAULT_MAX_WORK_UNITS: usize = 16_000_000;
/// Maximum total block visits across all forward/backward fixpoint passes.
const DEFAULT_MAX_BLOCK_VISITS: usize = 65_536;
/// Maximum outer optimization rounds in `run`.
const DEFAULT_MAX_ROUNDS: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Budget {
    max_state_cells: usize,
    remaining_work: usize,
    remaining_visits: usize,
    remaining_rounds: usize,
}

impl Budget {
    const fn default_budget() -> Self {
        Self {
            max_state_cells: DEFAULT_MAX_STATE_CELLS,
            remaining_work: DEFAULT_MAX_WORK_UNITS,
            remaining_visits: DEFAULT_MAX_BLOCK_VISITS,
            remaining_rounds: DEFAULT_MAX_ROUNDS,
        }
    }

    const fn disabled() -> Self {
        Self {
            max_state_cells: 0,
            remaining_work: 0,
            remaining_visits: 0,
            remaining_rounds: 0,
        }
    }

    fn from_env() -> Self {
        #[cfg(feature = "std")]
        {
            static BUDGET: std::sync::OnceLock<Budget> = std::sync::OnceLock::new();
            *BUDGET.get_or_init(|| {
                if std::env::var("KFRC_COPY_CLEANUP").as_deref() == Ok("0") {
                    return Self::disabled();
                }
                let mut budget = Self::default_budget();
                if let Ok(raw) = std::env::var("KFRC_COPY_CLEANUP_BUDGET") {
                    if let Ok(work) = raw.parse::<usize>() {
                        if work == 0 {
                            return Self::disabled();
                        }
                        budget.remaining_work = work;
                    }
                }
                budget
            })
        }
        #[cfg(not(feature = "std"))]
        {
            Self::default_budget()
        }
    }

    fn is_disabled(self) -> bool {
        self.max_state_cells == 0
            || self.remaining_work == 0
            || self.remaining_visits == 0
            || self.remaining_rounds == 0
    }

    fn consume_round(&mut self) -> bool {
        if self.remaining_rounds == 0 {
            return false;
        }
        self.remaining_rounds -= 1;
        true
    }

    fn consume_visit(&mut self, work: usize) -> bool {
        let cost = work.max(1);
        if self.remaining_visits == 0 || self.remaining_work < cost {
            self.remaining_visits = 0;
            self.remaining_work = 0;
            return false;
        }
        self.remaining_visits -= 1;
        self.remaining_work -= cost;
        true
    }

    fn consume_work(&mut self, work: usize) -> bool {
        let cost = work.max(1);
        if self.remaining_work < cost {
            self.remaining_work = 0;
            return false;
        }
        self.remaining_work -= cost;
        true
    }
}

struct Rpo {
    order: Vec<usize>,
    rank: Vec<usize>,
}

impl Rpo {
    fn new(func: &impl Function) -> Self {
        let num_blocks = func.num_blocks();
        if num_blocks == 0 {
            return Self {
                order: Vec::new(),
                rank: Vec::new(),
            };
        }
        let mut visited = vec![false; num_blocks];
        let mut postorder = Vec::with_capacity(num_blocks);
        let entry = func.entry_block().index();
        let mut stack = Vec::with_capacity(num_blocks.min(64));
        visited[entry] = true;
        stack.push((entry, 0usize));
        while let Some((block, next_edge)) = stack.last_mut() {
            let succs = func.block_succs(Block::new(*block));
            if *next_edge < succs.len() {
                let succ = succs[*next_edge].index();
                *next_edge += 1;
                if !visited[succ] {
                    visited[succ] = true;
                    stack.push((succ, 0));
                }
            } else {
                let finished = *block;
                stack.pop();
                postorder.push(finished);
            }
        }
        postorder.reverse();
        let mut rank = vec![usize::MAX; num_blocks];
        for (index, &block) in postorder.iter().enumerate() {
            rank[block] = index;
        }
        Self {
            order: postorder,
            rank,
        }
    }
}

#[inline]
fn bit_get(bits: &[u64], index: usize) -> bool {
    (bits[index >> 6] & (1u64 << (index & 63))) != 0
}

#[inline]
fn bit_set(bits: &mut [u64], index: usize) {
    bits[index >> 6] |= 1u64 << (index & 63);
}

#[inline]
fn bit_clear(bits: &mut [u64], index: usize) {
    bits[index >> 6] &= !(1u64 << (index & 63));
}

#[derive(Clone, Copy)]
struct Location {
    allocation: Allocation,
    start: usize,
    end: usize,
}

impl Location {
    fn overlaps(self, other: Self) -> bool {
        if self.allocation.is_reg() || other.allocation.is_reg() {
            self.allocation == other.allocation
        } else {
            self.start < other.end && other.start < self.end
        }
    }

    fn covers(self, other: Self) -> bool {
        self.overlaps(other) && self.start <= other.start && other.end <= self.end
    }
}

#[derive(Clone)]
enum Action {
    Instruction {
        reads: Vec<usize>,
        writes: Vec<usize>,
    },
    Copy {
        edit: usize,
        from: usize,
        to: usize,
    },
}

#[derive(Clone)]
struct Copies {
    locations: Vec<Location>,
    indices: FxHashMap<(Allocation, RegClass), usize>,
    blocks: Vec<Vec<Action>>,
    overlaps: Vec<Vec<usize>>,
    covers: Vec<Vec<usize>>,
}

struct CopyPlacement {
    predecessor: usize,
    position: ProgPoint,
    needed: Vec<(usize, usize)>,
}

#[derive(Default)]
struct CopyCoalescing {
    retargets: Vec<(usize, usize)>,
    insertions: Vec<usize>,
}

impl Copies {
    fn location(&mut self, func: &impl Function, allocation: Allocation, class: RegClass) -> usize {
        *self.indices.entry((allocation, class)).or_insert_with(|| {
            let index = self.locations.len();
            let size = if allocation.is_reg() {
                1
            } else {
                func.spillslot_size(class)
            };
            let start = if allocation.is_stack() && func.multi_spillslot_named_by_last_slot() {
                allocation.index() + 1 - size
            } else {
                allocation.index()
            };
            self.locations.push(Location {
                allocation,
                start,
                end: start + size,
            });
            index
        })
    }

    fn copy(&mut self, func: &impl Function, edit: usize, data: &Edit) -> Action {
        let Edit::Move { from, to } = *data;
        let class = from
            .as_reg()
            .or_else(|| to.as_reg())
            .expect("allocator stack-to-stack copy")
            .class();
        Action::Copy {
            edit,
            from: self.location(func, from, class),
            to: self.location(func, to, class),
        }
    }

    fn new_with_budget(
        func: &impl Function,
        env: &MachineEnv,
        output: &Output,
        max_state_cells: usize,
    ) -> Option<Self> {
        let mut this = Self {
            locations: Vec::new(),
            indices: FxHashMap::default(),
            blocks: Vec::new(),
            overlaps: Vec::new(),
            covers: Vec::new(),
        };
        // Index all locations before collecting clobbers: an implicit clobber
        // matters only when that register participates in the allocation.
        for (_, edit) in &output.edits {
            this.copy(func, 0, edit);
        }
        for block in 0..func.num_blocks() {
            for inst in func.block_insns(Block::new(block)).iter() {
                for (operand, &allocation) in func
                    .inst_operands(inst)
                    .iter()
                    .zip(output.inst_allocs(inst))
                {
                    if allocation.is_some() {
                        this.location(func, allocation, operand.vreg().class());
                    }
                }
            }
        }
        if this.locations.len() > u32::MAX as usize
            || func.num_blocks().saturating_mul(this.locations.len()) > max_state_cells
        {
            return None;
        }
        this.blocks.reserve(func.num_blocks());
        for block in 0..func.num_blocks() {
            let range = func.block_insns(Block::new(block));
            let mut edit = output
                .edits
                .partition_point(|(pos, _)| *pos < ProgPoint::before(range.first()));
            let mut actions = Vec::new();
            for inst in range.iter() {
                while edit < output.edits.len() && output.edits[edit].0 <= ProgPoint::before(inst) {
                    actions.push(this.copy(func, edit, &output.edits[edit].1));
                    edit += 1;
                }
                let mut reads = Vec::new();
                let mut writes = Vec::new();
                for (operand, &allocation) in func
                    .inst_operands(inst)
                    .iter()
                    .zip(output.inst_allocs(inst))
                {
                    if allocation.is_none() {
                        continue;
                    }
                    let location = this.indices[&(allocation, operand.vreg().class())];
                    match operand.kind() {
                        OperandKind::Use => reads.push(location),
                        OperandKind::Def => writes.push(location),
                    }
                }
                for reg in func
                    .inst_clobbers(inst)
                    .into_iter()
                    .chain(env.scratch_by_class.into_iter().flatten())
                {
                    if let Some(&location) = this.indices.get(&(Allocation::reg(reg), reg.class()))
                    {
                        writes.push(location);
                    }
                }
                actions.push(Action::Instruction { reads, writes });
                while edit < output.edits.len() && output.edits[edit].0 <= ProgPoint::after(inst) {
                    actions.push(this.copy(func, edit, &output.edits[edit].1));
                    edit += 1;
                }
            }
            this.blocks.push(actions);
        }
        let mut stack_buckets: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
        for (i, &location) in this.locations.iter().enumerate() {
            if location.allocation.is_stack() {
                for slot in location.start..location.end {
                    stack_buckets.entry(slot).or_default().push(i);
                }
            }
        }
        this.overlaps.reserve(this.locations.len());
        this.covers.reserve(this.locations.len());
        let mut candidates = Vec::new();
        for (i, &location) in this.locations.iter().enumerate() {
            if location.allocation.is_reg() {
                this.overlaps.push(vec![i]);
                this.covers.push(vec![i]);
            } else {
                candidates.clear();
                for slot in location.start..location.end {
                    if let Some(bucket) = stack_buckets.get(&slot) {
                        candidates.extend_from_slice(bucket);
                    }
                }
                candidates.sort_unstable();
                candidates.dedup();
                let mut ov = Vec::with_capacity(candidates.len());
                let mut cv = Vec::with_capacity(candidates.len());
                for &other_idx in &candidates {
                    let other = this.locations[other_idx];
                    if location.overlaps(other) {
                        ov.push(other_idx);
                    }
                    if location.covers(other) {
                        cv.push(other_idx);
                    }
                }
                this.overlaps.push(ov);
                this.covers.push(cv);
            }
        }
        Some(this)
    }

    #[cfg(test)]
    fn new(func: &impl Function, env: &MachineEnv, output: &Output) -> Self {
        Self::new_with_budget(func, env, output, usize::MAX).expect("test function within budget")
    }

    fn forward(&self, state: &mut Equalities, action: &Action, retained: &[bool]) {
        match *action {
            Action::Instruction { ref writes, .. } => {
                for &write in writes {
                    for &location in &self.overlaps[write] {
                        state.forget(location);
                    }
                }
            }
            Action::Copy { edit, from, to } if retained[edit] => {
                if !state.equal(from, to) {
                    for &location in &self.overlaps[to] {
                        state.forget(location);
                    }
                    state.copy(from, to);
                }
            }
            _ => {}
        }
    }

    fn backward(&self, live: &mut [u64], action: &Action, retained: &[bool]) -> bool {
        match *action {
            Action::Instruction {
                ref reads,
                ref writes,
            } => {
                for &write in writes {
                    for &location in &self.covers[write] {
                        bit_clear(live, location);
                    }
                }
                for &read in reads {
                    bit_set(live, read);
                }
            }
            Action::Copy { edit, from, to } if retained[edit] => {
                if !self.overlaps[to]
                    .iter()
                    .any(|&location| bit_get(live, location))
                {
                    return false;
                }
                for &location in &self.covers[to] {
                    bit_clear(live, location);
                }
                bit_set(live, from);
            }
            _ => {}
        }
        true
    }

    fn equalities(
        &self,
        func: &impl Function,
        rpo: &Rpo,
        retained: &[bool],
        budget: &mut Budget,
    ) -> Option<Vec<Option<Equalities>>> {
        let count = self.locations.len();
        let mut outputs: Vec<Option<Equalities>> = vec![None; self.blocks.len()];
        let mut heap: BinaryHeap<Reverse<usize>> = (0..rpo.order.len()).map(Reverse).collect();
        let mut queued = vec![false; self.blocks.len()];
        for &block in &rpo.order {
            queued[block] = true;
        }
        let mut scratch_counts = Vec::new();
        let mut scratch_classes = FxHashMap::default();
        while let Some(Reverse(rank)) = heap.pop() {
            let block = rpo.order[rank];
            queued[block] = false;
            if !budget.consume_visit(count + self.blocks[block].len()) {
                return None;
            }
            let Some(mut state) = self.incoming(
                func,
                block,
                &outputs,
                count,
                &mut scratch_counts,
                &mut scratch_classes,
            ) else {
                continue;
            };
            for action in &self.blocks[block] {
                self.forward(&mut state, action, retained);
            }
            if outputs[block].as_ref() != Some(&state) {
                outputs[block] = Some(state);
                for successor in func.block_succs(Block::new(block)) {
                    let succ = successor.index();
                    let succ_rank = rpo.rank[succ];
                    if succ_rank != usize::MAX && !queued[succ] {
                        queued[succ] = true;
                        heap.push(Reverse(succ_rank));
                    }
                }
            }
        }
        Some(outputs)
    }

    fn redundant_with_budget(
        &self,
        func: &impl Function,
        rpo: &Rpo,
        retained: &mut [bool],
        budget: &mut Budget,
    ) -> Option<(bool, Vec<Option<Equalities>>)> {
        let outputs = self.equalities(func, rpo, retained, budget)?;
        let count = self.locations.len();
        let mut scratch_counts = Vec::new();
        let mut scratch_classes = FxHashMap::default();
        let mut changed = false;
        for &block in &rpo.order {
            if !budget.consume_work(self.blocks[block].len()) {
                return None;
            }
            let Some(mut state) = self.incoming(
                func,
                block,
                &outputs,
                count,
                &mut scratch_counts,
                &mut scratch_classes,
            ) else {
                continue;
            };
            for action in &self.blocks[block] {
                if let Action::Copy { edit, from, to } = *action {
                    if retained[edit] && state.equal(from, to) {
                        retained[edit] = false;
                        changed = true;
                    }
                }
                self.forward(&mut state, action, retained);
            }
        }
        Some((changed, outputs))
    }

    #[cfg(test)]
    fn redundant(&self, func: &impl Function, retained: &mut [bool]) -> bool {
        let rpo = Rpo::new(func);
        let mut budget = Budget::default_budget();
        self.redundant_with_budget(func, &rpo, retained, &mut budget)
            .expect("test within budget")
            .0
    }

    /// A join's prefix can be redundant on some edges and necessary on
    /// others. Move only allocator copies, across an operand-free branch,
    /// and only when their total static count does not increase. An always
    /// needed copy must not block an independent, partially redundant copy.
    /// Each original edit can move once; new edge edits never move again.
    fn place_prefix_with_outputs(
        &mut self,
        func: &impl Function,
        outputs: &[Option<Equalities>],
        retained: &mut Vec<bool>,
        edits: &mut Vec<(ProgPoint, Edit)>,
        relocated: &mut Vec<bool>,
        budget: &mut Budget,
    ) -> Option<bool> {
        for block in 0..self.blocks.len() {
            if Block::new(block) == func.entry_block() || outputs[block].is_none() {
                continue;
            }
            let predecessors = func.block_preds(Block::new(block));
            if predecessors.len() < 2 {
                continue;
            }
            let prefix: Vec<_> = self.blocks[block]
                .iter()
                .take_while(|action| matches!(action, Action::Copy { .. }))
                .filter_map(|action| match *action {
                    Action::Copy { edit, from, to } if retained[edit] => Some((edit, from, to)),
                    _ => None,
                })
                .collect();
            if prefix.is_empty() {
                continue;
            }
            if !budget.consume_work(prefix.len().saturating_mul(predecessors.len())) {
                return None;
            }
            let whole = prefix.iter().all(|&(edit, _, _)| !relocated[edit]);
            let selection = whole
                .then(|| self.placement(func, block, outputs, &prefix, retained))
                .flatten()
                .map(|plans| (prefix.clone(), plans))
                .or_else(|| {
                    prefix.iter().enumerate().find_map(|(index, &copy)| {
                        let (edit, from, to) = copy;
                        if relocated[edit]
                            || prefix[..index]
                                .iter()
                                .any(|&(_, previous_from, previous_to)| {
                                    self.locations[previous_to].overlaps(self.locations[from])
                                        || self.locations[previous_to].overlaps(self.locations[to])
                                        || self.locations[previous_from]
                                            .overlaps(self.locations[to])
                                })
                        {
                            return None;
                        }
                        self.placement(func, block, outputs, &[copy], retained)
                            .map(|plans| (vec![copy], plans))
                    })
                });
            let Some((selected, plans)) = selection else {
                continue;
            };
            for &(edit, _, _) in &selected {
                retained[edit] = false;
                relocated[edit] = true;
            }
            for plan in plans {
                let at = self.blocks[plan.predecessor].len() - 1;
                let mut actions = Vec::new();
                for (from, to) in plan.needed {
                    let edit = edits.len();
                    edits.push((
                        plan.position,
                        Edit::Move {
                            from: self.locations[from].allocation,
                            to: self.locations[to].allocation,
                        },
                    ));
                    retained.push(true);
                    relocated.push(true);
                    actions.push(Action::Copy { edit, from, to });
                }
                self.blocks[plan.predecessor].splice(at..at, actions);
            }
            return Some(true);
        }
        Some(false)
    }

    #[cfg(test)]
    fn place_prefix(
        &mut self,
        func: &impl Function,
        retained: &mut Vec<bool>,
        edits: &mut Vec<(ProgPoint, Edit)>,
        relocated: &mut Vec<bool>,
    ) -> bool {
        let rpo = Rpo::new(func);
        let mut budget = Budget::default_budget();
        let outputs = self
            .equalities(func, &rpo, retained, &mut budget)
            .expect("test within budget");
        self.place_prefix_with_outputs(func, &outputs, retained, edits, relocated, &mut budget)
            .expect("test within budget")
    }

    fn placement(
        &self,
        func: &impl Function,
        block: usize,
        outputs: &[Option<Equalities>],
        prefix: &[(usize, usize, usize)],
        retained: &[bool],
    ) -> Option<Vec<CopyPlacement>> {
        let mut plans = Vec::new();
        let mut count = 0;
        let mut redundant_edge = false;
        for predecessor in func.block_preds(Block::new(block)) {
            if func.block_succs(*predecessor) != [Block::new(block)] {
                return None;
            }
            let Some(pred_state) = &outputs[predecessor.index()] else {
                return None;
            };
            // These are physical reads/writes, including clobbers and scratch
            // registers. The crossed branch cannot observe or change a copy.
            let Some(Action::Instruction { reads, writes }) =
                self.blocks[predecessor.index()].last()
            else {
                return None;
            };
            if !reads.is_empty()
                || prefix.iter().any(|&(_, from, to)| {
                    writes.iter().any(|&write| {
                        self.locations[write].overlaps(self.locations[from])
                            || self.locations[write].overlaps(self.locations[to])
                    })
                })
            {
                return None;
            }
            let terminator = func.block_insns(*predecessor).last();
            if !func.is_branch(terminator) {
                return None;
            }
            let mut state = pred_state.clone();
            let mut needed = Vec::new();
            for &(edit, from, to) in prefix {
                if !state.equal(from, to) {
                    needed.push((from, to));
                }
                self.forward(&mut state, &Action::Copy { edit, from, to }, retained);
            }
            count += needed.len();
            redundant_edge |= needed.is_empty();
            plans.push(CopyPlacement {
                predecessor: predecessor.index(),
                position: ProgPoint::before(terminator),
                needed,
            });
        }
        (redundant_edge && count <= prefix.len()).then_some(plans)
    }

    fn incoming(
        &self,
        func: &impl Function,
        block: usize,
        outputs: &[Option<Equalities>],
        count: usize,
        scratch_counts: &mut Vec<u32>,
        scratch_classes: &mut FxHashMap<(u32, u32), u32>,
    ) -> Option<Equalities> {
        let preds = func.block_preds(Block::new(block));
        if Block::new(block) == func.entry_block() || preds.is_empty() {
            return Some(Equalities::empty(count));
        }
        let mut state: Option<Equalities> = None;
        for pred in preds {
            let Some(pred_out) = &outputs[pred.index()] else {
                continue;
            };
            match &mut state {
                None => state = Some(pred_out.clone()),
                Some(current) => current.intersect(pred_out, scratch_counts, scratch_classes),
            }
        }
        state
    }

    /// Feed a join copy directly from predecessor reloads. The old source
    /// register must be dead afterwards. Real definitions or observations keep
    /// an edge copy; at most one may replace the removed join copy.
    fn coalesce_with_inputs(
        &mut self,
        func: &impl Function,
        inputs: &[Vec<u64>],
        retained: &mut Vec<bool>,
        edits: &mut Vec<(ProgPoint, Edit)>,
        relocated: &mut Vec<bool>,
        budget: &mut Budget,
    ) -> Option<bool> {
        if !self.blocks.iter().any(|actions| {
            actions
                .iter()
                .take_while(|action| matches!(action, Action::Copy { .. }))
                .any(|action| match *action {
                    Action::Copy { edit, from, to } => {
                        retained[edit]
                            && !relocated[edit]
                            && self.locations[from].allocation.is_reg()
                            && self.locations[to].allocation.is_reg()
                    }
                    _ => false,
                })
        }) {
            return Some(false);
        }
        let words = self.locations.len().div_ceil(64);
        let mut live = vec![0u64; words];
        let mut visit_epoch = vec![0u32; self.blocks.len()];
        let mut epoch = 0u32;
        for block in 0..self.blocks.len() {
            let prefix = self.blocks[block]
                .iter()
                .take_while(|action| matches!(action, Action::Copy { .. }))
                .count();
            if prefix == 0 {
                continue;
            }
            if !budget.consume_work(self.blocks[block].len()) {
                return None;
            }
            self.outgoing_into(func, block, inputs, &mut live);
            for index in (0..self.blocks[block].len()).rev() {
                if let Action::Copy { edit, from, to } = self.blocks[block][index] {
                    if index < prefix
                        && retained[edit]
                        && !relocated[edit]
                        && self.locations[from].allocation.is_reg()
                        && self.locations[to].allocation.is_reg()
                        && !self.overlaps[from]
                            .iter()
                            .any(|&location| bit_get(&live, location))
                    {
                        epoch = epoch.wrapping_add(1);
                        if epoch == 0 {
                            visit_epoch.fill(0);
                            epoch = 1;
                        }
                        let mut plan = CopyCoalescing::default();
                        let ok = self.coalesce_paths(
                            func,
                            retained,
                            (block, index),
                            from,
                            to,
                            &mut plan,
                            &mut visit_epoch,
                            epoch,
                            budget,
                        )?;
                        if ok && !plan.retargets.is_empty() && plan.insertions.len() <= 1 {
                            retained[edit] = false;
                            relocated[edit] = true;
                            for (producer_block, producer_index) in plan.retargets {
                                let Action::Copy {
                                    edit: producer,
                                    from: origin,
                                    ..
                                } = self.blocks[producer_block][producer_index]
                                else {
                                    unreachable!()
                                };
                                self.blocks[producer_block][producer_index] = Action::Copy {
                                    edit: producer,
                                    from: origin,
                                    to,
                                };
                                // Keep its original program point and order
                                // among other edits at that same point.
                                edits[producer].1 = Edit::Move {
                                    from: self.locations[origin].allocation,
                                    to: self.locations[to].allocation,
                                };
                                relocated[producer] = true;
                            }
                            for predecessor in plan.insertions {
                                let position = ProgPoint::before(
                                    func.block_insns(Block::new(predecessor)).last(),
                                );
                                let edit = edits.len();
                                edits.push((
                                    position,
                                    Edit::Move {
                                        from: self.locations[from].allocation,
                                        to: self.locations[to].allocation,
                                    },
                                ));
                                retained.push(true);
                                relocated.push(true);
                                let at = self.blocks[predecessor].len() - 1;
                                self.blocks[predecessor]
                                    .insert(at, Action::Copy { edit, from, to });
                            }
                            return Some(true);
                        }
                    }
                }
                self.backward(&mut live, &self.blocks[block][index], retained);
            }
        }
        Some(false)
    }

    #[cfg(test)]
    fn coalesce(
        &mut self,
        func: &impl Function,
        retained: &mut Vec<bool>,
        edits: &mut Vec<(ProgPoint, Edit)>,
        relocated: &mut Vec<bool>,
    ) -> bool {
        let rpo = Rpo::new(func);
        let mut budget = Budget::default_budget();
        let inputs = self
            .live_inputs(func, &rpo, retained, &mut budget)
            .expect("test within budget");
        self.coalesce_with_inputs(func, &inputs, retained, edits, relocated, &mut budget)
            .expect("test within budget")
    }

    #[allow(clippy::too_many_arguments)]
    fn coalesce_paths(
        &self,
        func: &impl Function,
        retained: &[bool],
        start: (usize, usize),
        from: usize,
        to: usize,
        plan: &mut CopyCoalescing,
        visit_epoch: &mut [u32],
        epoch: u32,
        budget: &mut Budget,
    ) -> Option<bool> {
        let mut pending = vec![start];
        let touches = |location: usize| {
            self.locations[location].overlaps(self.locations[from])
                || self.locations[location].overlaps(self.locations[to])
        };
        'path: while let Some((block, before)) = pending.pop() {
            if visit_epoch[block] == epoch {
                return Some(false);
            }
            visit_epoch[block] = epoch;
            if !budget.consume_work(before) {
                return None;
            }
            for index in (0..before).rev() {
                let barrier = match &self.blocks[block][index] {
                    Action::Copy { edit, .. } if !retained[*edit] => false,
                    Action::Copy { to: target, .. } if *target == from => {
                        plan.retargets.push((block, index));
                        continue 'path;
                    }
                    Action::Copy { from, to, .. } => touches(*from) || touches(*to),
                    Action::Instruction { reads, writes } => reads
                        .iter()
                        .chain(writes)
                        .any(|&location| touches(location)),
                };
                if barrier {
                    if block == start.0 || !plan.insertions.is_empty() {
                        return Some(false);
                    }
                    plan.insertions.push(block);
                    continue 'path;
                }
            }
            let predecessors = func.block_preds(Block::new(block));
            if Block::new(block) == func.entry_block() || predecessors.is_empty() {
                return Some(false);
            }
            for predecessor in predecessors {
                if func.block_succs(*predecessor) != [Block::new(block)] {
                    return Some(false);
                }
                let actions = &self.blocks[predecessor.index()];
                let Some(Action::Instruction { reads, writes }) = actions.last() else {
                    return Some(false);
                };
                if !reads.is_empty()
                    || writes.iter().any(|&location| touches(location))
                    || !func.is_branch(func.block_insns(*predecessor).last())
                {
                    return Some(false);
                }
                pending.push((predecessor.index(), actions.len()));
            }
        }
        Some(true)
    }

    fn live_inputs(
        &self,
        func: &impl Function,
        rpo: &Rpo,
        retained: &[bool],
        budget: &mut Budget,
    ) -> Option<Vec<Vec<u64>>> {
        let words = self.locations.len().div_ceil(64);
        let mut inputs = vec![vec![0u64; words]; self.blocks.len()];
        let mut heap: BinaryHeap<usize> = (0..rpo.order.len()).collect();
        let mut queued = vec![false; self.blocks.len()];
        for &block in &rpo.order {
            queued[block] = true;
        }
        let mut live = vec![0u64; words];
        while let Some(rank) = heap.pop() {
            let block = rpo.order[rank];
            queued[block] = false;
            if !budget.consume_visit(words + self.blocks[block].len()) {
                return None;
            }
            self.outgoing_into(func, block, &inputs, &mut live);
            for action in self.blocks[block].iter().rev() {
                self.backward(&mut live, action, retained);
            }
            if live != inputs[block] {
                inputs[block].copy_from_slice(&live);
                for predecessor in func.block_preds(Block::new(block)) {
                    let pred = predecessor.index();
                    let pred_rank = rpo.rank[pred];
                    if pred_rank != usize::MAX && !queued[pred] {
                        queued[pred] = true;
                        heap.push(pred_rank);
                    }
                }
            }
        }
        Some(inputs)
    }

    fn dead_with_budget(
        &self,
        func: &impl Function,
        rpo: &Rpo,
        retained: &mut [bool],
        budget: &mut Budget,
    ) -> Option<(bool, Vec<Vec<u64>>)> {
        let inputs = self.live_inputs(func, rpo, retained, budget)?;
        let words = self.locations.len().div_ceil(64);
        let mut live = vec![0u64; words];
        let mut changed = false;
        for &block in &rpo.order {
            if !budget.consume_work(self.blocks[block].len()) {
                return None;
            }
            self.outgoing_into(func, block, &inputs, &mut live);
            for action in self.blocks[block].iter().rev() {
                if !self.backward(&mut live, action, retained) {
                    if let Action::Copy { edit, .. } = *action {
                        retained[edit] = false;
                        changed = true;
                    }
                }
            }
        }
        Some((changed, inputs))
    }

    #[cfg(test)]
    fn dead(&self, func: &impl Function, retained: &mut [bool]) -> bool {
        let rpo = Rpo::new(func);
        let mut budget = Budget::default_budget();
        self.dead_with_budget(func, &rpo, retained, &mut budget)
            .expect("test within budget")
            .0
    }

    fn outgoing_into(
        &self,
        func: &impl Function,
        block: usize,
        inputs: &[Vec<u64>],
        live: &mut [u64],
    ) {
        live.fill(0);
        for successor in func.block_succs(Block::new(block)) {
            for (dst, &src) in live.iter_mut().zip(&inputs[successor.index()]) {
                *dst |= src;
            }
        }
    }
}

/// A canonical partition of equal contents. Singleton classes carry no fact.
///
/// Invariants:
/// - Every equivalence class's leader is its minimum member index.
/// - `counts[leader]` is the class size; `counts[x] == 0` for non-leaders.
/// - `merges == leaders.len() - num_classes` (0 iff every class is singleton).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Equalities {
    leaders: Vec<u32>,
    counts: Vec<u32>,
    merges: u32,
}

impl Equalities {
    fn empty(count: usize) -> Self {
        Self {
            leaders: (0..count as u32).collect(),
            counts: vec![1; count],
            merges: 0,
        }
    }

    #[inline]
    fn equal(&self, a: usize, b: usize) -> bool {
        self.leaders[a] == self.leaders[b]
    }

    fn forget(&mut self, location: usize) {
        let leader = self.leaders[location] as usize;
        let count = self.counts[leader];
        if count == 1 {
            return;
        }
        self.merges -= 1;
        let new_count = count - 1;
        if leader == location {
            // Leader is always the minimum index in its class, so all
            // remaining members sit strictly above `location`.
            let mut next = None;
            let mut remaining = new_count;
            for index in (location + 1)..self.leaders.len() {
                if self.leaders[index] as usize == leader {
                    let chosen = *next.get_or_insert(index as u32);
                    self.leaders[index] = chosen;
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
            let next = next.unwrap() as usize;
            self.counts[next] = new_count;
        } else {
            self.counts[leader] = new_count;
        }
        self.leaders[location] = location as u32;
        self.counts[location] = 1;
    }

    fn copy(&mut self, from: usize, to: usize) {
        if self.equal(from, to) {
            return;
        }
        self.forget(to);
        let leader = self.leaders[from] as usize;
        let old_count = self.counts[leader];
        let new_count = old_count + 1;
        self.merges += 1;
        if to > leader {
            self.leaders[to] = leader as u32;
            self.counts[to] = 0;
            self.counts[leader] = new_count;
        } else {
            let next = to as u32;
            if old_count == 1 {
                self.leaders[leader] = next;
            } else {
                let mut remaining = old_count;
                for index in leader..self.leaders.len() {
                    if self.leaders[index] as usize == leader {
                        self.leaders[index] = next;
                        remaining -= 1;
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
            self.leaders[to] = next;
            self.counts[leader] = 0;
            self.counts[to] = new_count;
        }
    }

    fn intersect(
        &mut self,
        other: &Self,
        scratch_counts: &mut Vec<u32>,
        scratch_classes: &mut FxHashMap<(u32, u32), u32>,
    ) {
        if self.merges == 0 || self.leaders == other.leaders {
            return;
        }
        if other.merges == 0 {
            for index in 0..self.leaders.len() {
                self.leaders[index] = index as u32;
                self.counts[index] = 1;
            }
            self.merges = 0;
            return;
        }
        scratch_counts.resize(self.counts.len(), 0);
        core::mem::swap(&mut self.counts, scratch_counts);
        self.counts.fill(0);
        scratch_classes.clear();
        let mut merges = 0u32;
        for index in 0..self.leaders.len() {
            let a = self.leaders[index] as usize;
            let b = other.leaders[index] as usize;
            if scratch_counts[a] == 1 || other.counts[b] == 1 {
                self.leaders[index] = index as u32;
                self.counts[index] = 1;
            } else {
                let next = *scratch_classes
                    .entry((a as u32, b as u32))
                    .or_insert(index as u32);
                self.leaders[index] = next;
                let next_idx = next as usize;
                self.counts[next_idx] += 1;
                if self.counts[next_idx] > 1 {
                    merges += 1;
                }
            }
        }
        self.merges = merges;
    }
}

/// Allocator spill slots are private and are accessed only by these edits or
/// allocated instruction operands. Debug value ranges name additional users;
/// preserve their unmodified allocation output. Fixed stack-register aliases
/// likewise need a target-specific alias contract before this analysis.
/// Register-only edits obey the same physical-content and liveness rules;
/// requiring a spill slot would skip inverse copies around pure register loops.
pub(super) fn run(func: &impl Function, env: &MachineEnv, output: &mut Output) {
    let budget = Budget::from_env();
    run_with_budget(func, env, output, budget);
}

fn run_with_budget(
    func: &impl Function,
    env: &MachineEnv,
    output: &mut Output,
    mut budget: Budget,
) -> bool {
    if output.edits.is_empty()
        || !output.debug_locations.is_empty()
        || !env.fixed_stack_slots.is_empty()
        || budget.is_disabled()
    {
        return false;
    }
    let Some(mut copies) = Copies::new_with_budget(func, env, output, budget.max_state_cells)
    else {
        return false;
    };
    let rpo = Rpo::new(func);
    let mut edits = output.edits.clone();
    let mut retained = vec![true; edits.len()];
    let mut relocated = vec![false; edits.len()];
    loop {
        if !budget.consume_round() {
            return false;
        }
        let Some((redundant, outputs)) =
            copies.redundant_with_budget(func, &rpo, &mut retained, &mut budget)
        else {
            return false;
        };
        let Some((dead, inputs)) = copies.dead_with_budget(func, &rpo, &mut retained, &mut budget)
        else {
            return false;
        };
        if !redundant && !dead {
            let Some(placed) = copies.place_prefix_with_outputs(
                func,
                &outputs,
                &mut retained,
                &mut edits,
                &mut relocated,
                &mut budget,
            ) else {
                return false;
            };
            if !placed {
                let Some(coalesced) = copies.coalesce_with_inputs(
                    func,
                    &inputs,
                    &mut retained,
                    &mut edits,
                    &mut relocated,
                    &mut budget,
                ) else {
                    return false;
                };
                if !coalesced {
                    break;
                }
            }
        }
    }
    output.edits = edits
        .into_iter()
        .zip(retained)
        .filter_map(|(edit, retained)| retained.then_some(edit))
        .collect();
    // Stable order retains all original moves, then the relocated prefix at
    // the same pre-branch point, in their original sequential order.
    output.edits.sort_by_key(|&(position, _)| position);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use regalloc2::{Inst, InstRange, Operand, PReg, PRegSet, SpillSlot, VReg};

    struct Cfg {
        successors: Vec<Vec<Block>>,
        predecessors: Vec<Vec<Block>>,
        operands: Vec<Vec<Operand>>,
    }

    impl Cfg {
        fn new(edges: &[&[usize]]) -> Self {
            let successors: Vec<Vec<Block>> = edges
                .iter()
                .map(|edges| edges.iter().map(|&b| Block::new(b)).collect())
                .collect();
            let mut predecessors = vec![Vec::new(); edges.len()];
            for (block, succs) in successors.iter().enumerate() {
                for succ in succs {
                    predecessors[succ.index()].push(Block::new(block));
                }
            }
            Self {
                successors,
                predecessors,
                operands: vec![Vec::new(); edges.len()],
            }
        }
    }

    impl Function for Cfg {
        fn num_insts(&self) -> usize {
            self.operands.len()
        }
        fn num_blocks(&self) -> usize {
            self.successors.len()
        }
        fn entry_block(&self) -> Block {
            Block::new(0)
        }
        fn block_insns(&self, block: Block) -> InstRange {
            InstRange::new(Inst::new(block.index()), Inst::new(block.index() + 1))
        }
        fn block_succs(&self, b: Block) -> &[Block] {
            &self.successors[b.index()]
        }
        fn block_preds(&self, b: Block) -> &[Block] {
            &self.predecessors[b.index()]
        }
        fn block_params(&self, _: Block) -> &[VReg] {
            &[]
        }
        fn is_ret(&self, _: Inst) -> bool {
            false
        }
        fn is_branch(&self, _: Inst) -> bool {
            true
        }
        fn branch_blockparams(&self, _: Block, _: Inst, _: usize) -> &[VReg] {
            &[]
        }
        fn inst_operands(&self, inst: Inst) -> &[Operand] {
            &self.operands[inst.index()]
        }
        fn inst_clobbers(&self, _: Inst) -> PRegSet {
            PRegSet::empty()
        }
        fn num_vregs(&self) -> usize {
            0
        }
        fn spillslot_size(&self, class: RegClass) -> usize {
            if class == RegClass::Int { 1 } else { 2 }
        }
    }

    fn register(index: usize, class: RegClass) -> Location {
        let allocation = Allocation::reg(PReg::new(index, class));
        Location {
            allocation,
            start: allocation.index(),
            end: allocation.index() + 1,
        }
    }

    fn stack(index: usize, class: RegClass) -> Location {
        Location {
            allocation: Allocation::stack(SpillSlot::new(index)),
            start: index,
            end: index + if class == RegClass::Int { 1 } else { 2 },
        }
    }

    fn copies(locations: Vec<Location>, blocks: Vec<Vec<Action>>) -> Copies {
        let overlaps = locations
            .iter()
            .map(|&a| {
                locations
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &b)| a.overlaps(b).then_some(i))
                    .collect()
            })
            .collect();
        let covers = locations
            .iter()
            .map(|&a| {
                locations
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &b)| a.covers(b).then_some(i))
                    .collect()
            })
            .collect();
        Copies {
            locations,
            indices: FxHashMap::default(),
            blocks,
            overlaps,
            covers,
        }
    }

    fn movement(edit: usize, from: usize, to: usize) -> Action {
        Action::Copy { edit, from, to }
    }
    fn instruction(reads: &[usize], writes: &[usize]) -> Action {
        Action::Instruction {
            reads: reads.to_vec(),
            writes: writes.to_vec(),
        }
    }

    fn optimize(copies: &Copies, cfg: &Cfg, count: usize) -> Vec<bool> {
        let mut retained = vec![true; count];
        loop {
            let forward = copies.redundant(cfg, &mut retained);
            let backward = copies.dead(cfg, &mut retained);
            if !forward && !backward {
                return retained;
            }
        }
    }

    // Compare every original instruction's observed operands over concrete
    // control paths, including repeated loop visits and fresh dynamic writes.
    fn observations(copies: &Copies, path: &[usize], retained: &[bool], seed: u64) -> Vec<u64> {
        let mut values: Vec<_> = copies
            .locations
            .iter()
            .map(|location| seed.wrapping_mul(17) + u64::from(location.allocation.bits()))
            .collect();
        let mut result = Vec::new();
        let mut step = 0;
        for &block in path {
            for action in &copies.blocks[block] {
                match action {
                    Action::Copy { edit, from, to } if retained[*edit] => {
                        values[*to] = values[*from]
                    }
                    Action::Instruction { reads, writes } => {
                        result.extend(reads.iter().map(|&i| values[i]));
                        for &write in writes {
                            values[write] = seed.wrapping_add(
                                step * 31 + u64::from(copies.locations[write].allocation.bits()),
                            );
                        }
                        step += 1;
                    }
                    _ => {}
                }
            }
        }
        result
    }

    fn register_only_env() -> MachineEnv {
        MachineEnv {
            preferred_regs_by_class: [PRegSet::empty(); 3],
            non_preferred_regs_by_class: [PRegSet::empty(); 3],
            scratch_by_class: [None; 3],
            fixed_stack_slots: Vec::new(),
        }
    }

    #[test]
    fn public_cleanup_removes_inverse_register_edits_without_spill_slots() {
        let mut cfg = Cfg::new(&[&[1], &[2], &[]]);
        let r0 = Allocation::reg(PReg::new(0, RegClass::Int));
        let r1 = Allocation::reg(PReg::new(1, RegClass::Int));
        cfg.operands[2].push(Operand::reg_use(VReg::new(0, RegClass::Int)));
        let mut output = Output {
            num_spillslots: 0,
            edits: vec![
                (
                    ProgPoint::before(Inst::new(0)),
                    Edit::Move { from: r0, to: r1 },
                ),
                (
                    ProgPoint::before(Inst::new(1)),
                    Edit::Move { from: r1, to: r0 },
                ),
            ],
            allocs: vec![r0],
            inst_alloc_offsets: vec![0, 0, 0],
            ..Output::default()
        };
        let env = register_only_env();
        let before = Copies::new(&cfg, &env, &output);
        run(&cfg, &env, &mut output);
        assert!(output.edits.is_empty());
        assert_eq!(output.num_spillslots, 0);
        assert_eq!(output.allocs, vec![r0]);
        let after = Copies::new(&cfg, &env, &output);
        for seed in 0..128 {
            assert_eq!(
                observations(&before, &[0, 1, 2], &[true; 2], seed),
                observations(&after, &[0, 1, 2], &[], seed)
            );
        }
    }

    #[test]
    fn register_only_cleanup_keeps_real_writes_and_observed_copies_on_both_paths() {
        let mut cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        let r0 = Allocation::reg(PReg::new(0, RegClass::Int));
        let r1 = Allocation::reg(PReg::new(1, RegClass::Int));
        cfg.operands[2].push(Operand::reg_def(VReg::new(0, RegClass::Int)));
        cfg.operands[3].push(Operand::reg_use(VReg::new(1, RegClass::Int)));
        let mut output = Output {
            num_spillslots: 0,
            edits: vec![
                (
                    ProgPoint::before(Inst::new(0)),
                    Edit::Move { from: r0, to: r1 },
                ),
                (
                    ProgPoint::before(Inst::new(3)),
                    Edit::Move { from: r1, to: r0 },
                ),
            ],
            allocs: vec![r1, r0],
            inst_alloc_offsets: vec![0, 0, 0, 1],
            ..Output::default()
        };
        let env = register_only_env();
        let before = Copies::new(&cfg, &env, &output);
        run(&cfg, &env, &mut output);
        let after = Copies::new(&cfg, &env, &output);
        for path in [[0, 1, 3], [0, 2, 3]] {
            for seed in 0..128 {
                assert_eq!(
                    observations(&before, &path, &[true; 2], seed),
                    observations(&after, &path, &vec![true; output.edits.len()], seed)
                );
            }
        }
        assert_eq!(output.num_spillslots, 0);
        assert_eq!(output.allocs, vec![r1, r0]);
    }

    #[test]
    fn removes_inverse_spills_across_a_diamond_and_dead_reloads() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        let copies = copies(
            vec![register(0, RegClass::Int), stack(0, RegClass::Int)],
            vec![
                vec![],
                vec![movement(0, 1, 0)],
                vec![movement(1, 1, 0)],
                vec![movement(2, 0, 1), instruction(&[1], &[])],
            ],
        );
        let retained = optimize(&copies, &cfg, 3);
        assert_eq!(retained, vec![false; 3]);
        for path in [[0, 1, 3], [0, 2, 3]] {
            for seed in 0..128 {
                assert_eq!(
                    observations(&copies, &path, &[true; 3], seed),
                    observations(&copies, &path, &retained, seed)
                );
            }
        }
    }

    #[test]
    fn a_write_on_one_predecessor_invalidates_the_join_fact() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        let copies = copies(
            vec![register(0, RegClass::Int), stack(0, RegClass::Int)],
            vec![
                vec![],
                vec![movement(0, 1, 0)],
                vec![movement(1, 1, 0), instruction(&[], &[0])],
                vec![movement(2, 0, 1), instruction(&[1], &[])],
            ],
        );
        let retained = optimize(&copies, &cfg, 3);
        assert!(retained[2]);
        for path in [[0, 1, 3], [0, 2, 3]] {
            for seed in 0..128 {
                assert_eq!(
                    observations(&copies, &path, &[true; 3], seed),
                    observations(&copies, &path, &retained, seed)
                );
            }
        }
    }

    #[test]
    fn loops_do_not_treat_repeated_definitions_as_a_constant_value() {
        let cfg = Cfg::new(&[&[1], &[2, 3], &[1], &[]]);
        let copies = copies(
            vec![
                register(0, RegClass::Int),
                register(1, RegClass::Int),
                stack(0, RegClass::Int),
            ],
            vec![
                vec![movement(0, 0, 2)],
                vec![instruction(&[2], &[])],
                vec![
                    movement(1, 2, 1),
                    movement(2, 1, 2),
                    instruction(&[], &[0]),
                    movement(3, 0, 2),
                ],
                vec![instruction(&[2], &[])],
            ],
        );
        let retained = optimize(&copies, &cfg, 4);
        assert!(retained[0] && retained[3]);
        assert!(!retained[1] && !retained[2]);
        for iterations in 0..32 {
            let mut path = vec![0, 1];
            for _ in 0..iterations {
                path.extend([2, 1]);
            }
            path.push(3);
            for seed in 0..32 {
                assert_eq!(
                    observations(&copies, &path, &[true; 4], seed),
                    observations(&copies, &path, &retained, seed)
                );
            }
        }
    }

    #[test]
    fn partial_spill_overlap_invalidates_equality_but_not_all_liveness() {
        let cfg = Cfg::new(&[&[]]);
        let copies = copies(
            vec![
                register(0, RegClass::Float),
                register(0, RegClass::Int),
                stack(0, RegClass::Float),
                stack(1, RegClass::Int),
            ],
            vec![vec![
                movement(0, 0, 2),
                movement(1, 1, 3),
                movement(2, 2, 0),
                instruction(&[0], &[]),
            ]],
        );
        assert_eq!(optimize(&copies, &cfg, 3), vec![true; 3]);
    }

    #[test]
    fn generated_copy_programs_preserve_observations_across_loop_paths() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[1, 2, 4], &[]]);
        let mut random = 0x8975_63ab_ef01_2345u64;
        for case in 0..192 {
            let mut next = || {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                (random >> 32) as usize
            };
            let locations = vec![
                register(0, RegClass::Int),
                register(1, RegClass::Int),
                register(2, RegClass::Int),
                stack(0, RegClass::Int),
                stack(1, RegClass::Int),
                stack(2, RegClass::Int),
            ];
            let mut edits = 0;
            let mut blocks = Vec::new();
            for block in 0..cfg.num_blocks() {
                let mut actions = Vec::new();
                for _ in 0..8 {
                    let from = next() % locations.len();
                    let to = next() % locations.len();
                    if next() % 3 != 0 {
                        actions.push(movement(edits, from, to));
                        edits += 1;
                    } else {
                        actions.push(instruction(&[from], &[to]));
                    }
                }
                actions.push(instruction(&[(case + block) % locations.len()], &[]));
                blocks.push(actions);
            }
            let copies = copies(locations, blocks);
            let retained = optimize(&copies, &cfg, edits);
            let original = vec![true; edits];
            for pattern in 0..16 {
                let mut path = vec![0];
                for iteration in 0..4 {
                    path.extend([1 + ((pattern >> iteration) & 1), 3]);
                    let mut complete = path.clone();
                    complete.push(4);
                    for seed in [0, 1, 37, 123456789] {
                        assert_eq!(
                            observations(&copies, &complete, &original, seed),
                            observations(&copies, &complete, &retained, seed),
                            "program {case}, path {complete:?}",
                        );
                    }
                }
            }
        }
    }

    fn optimize_placement(copies: &mut Copies, cfg: &Cfg, count: usize) -> Vec<bool> {
        let mut retained = vec![true; count];
        let mut edits = vec![
            (
                ProgPoint::before(Inst::new(0)),
                Edit::Move {
                    from: copies.locations[0].allocation,
                    to: copies.locations[1].allocation
                }
            );
            count
        ];
        let mut relocated = vec![false; count];
        loop {
            let forward = copies.redundant(cfg, &mut retained);
            let backward = copies.dead(cfg, &mut retained);
            if !forward
                && !backward
                && !copies.place_prefix(cfg, &mut retained, &mut edits, &mut relocated)
                && !copies.coalesce(cfg, &mut retained, &mut edits, &mut relocated)
            {
                return retained;
            }
        }
    }

    #[test]
    fn places_partially_redundant_join_copies_on_the_necessary_edge() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        let mut copies = copies(
            vec![register(0, RegClass::Int), stack(0, RegClass::Int)],
            vec![
                vec![instruction(&[], &[])],
                vec![movement(0, 1, 0), instruction(&[], &[])],
                vec![instruction(&[], &[0]), instruction(&[], &[])],
                vec![movement(1, 0, 1), instruction(&[1], &[])],
            ],
        );
        let before = copies.clone();
        let retained = optimize_placement(&mut copies, &cfg, 2);
        assert_eq!(retained, [false, false, true]);
        for path in [[0, 1, 3], [0, 2, 3]] {
            for seed in 0..128 {
                assert_eq!(
                    observations(&before, &path, &[true; 2], seed),
                    observations(&copies, &path, &retained, seed)
                );
            }
        }
    }

    #[test]
    fn an_always_needed_copy_does_not_block_independent_partial_redundancy() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        let mut copies = copies(
            vec![
                register(0, RegClass::Int),
                stack(0, RegClass::Int),
                register(1, RegClass::Int),
            ],
            vec![
                vec![instruction(&[], &[])],
                vec![movement(0, 1, 0), instruction(&[], &[])],
                vec![instruction(&[], &[0]), instruction(&[], &[])],
                vec![
                    movement(1, 0, 1),
                    movement(2, 0, 2),
                    instruction(&[1, 2], &[]),
                ],
            ],
        );
        let before = copies.clone();
        let retained = optimize_placement(&mut copies, &cfg, 3);
        assert!(!retained[1], "the store belongs only on the modifying edge");
        assert!(retained.iter().filter(|&&keep| keep).count() <= 3);
        for path in [[0, 1, 3], [0, 2, 3]] {
            for seed in 0..128 {
                assert_eq!(
                    observations(&before, &path, &[true; 3], seed),
                    observations(&copies, &path, &retained, seed)
                );
            }
        }
    }

    #[test]
    fn independent_partial_copies_at_one_join_can_move_separately() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        let mut copies = copies(
            vec![
                register(0, RegClass::Int),
                stack(0, RegClass::Int),
                register(1, RegClass::Int),
                stack(1, RegClass::Int),
                register(2, RegClass::Int),
            ],
            vec![
                vec![instruction(&[], &[])],
                vec![movement(0, 1, 0), movement(1, 3, 2), instruction(&[], &[])],
                vec![instruction(&[], &[0, 2]), instruction(&[], &[])],
                vec![
                    movement(2, 0, 1),
                    movement(3, 2, 3),
                    movement(4, 0, 4),
                    instruction(&[1, 3, 4], &[]),
                ],
            ],
        );
        let before = copies.clone();
        let retained = optimize_placement(&mut copies, &cfg, 5);
        assert!(!retained[2] && !retained[3]);
        assert!(retained.iter().filter(|&&keep| keep).count() <= 5);
        for path in [[0, 1, 3], [0, 2, 3]] {
            for seed in 0..128 {
                assert_eq!(
                    observations(&before, &path, &[true; 5], seed),
                    observations(&copies, &path, &retained, seed)
                );
            }
        }
    }

    #[test]
    fn partial_placement_preserves_prefix_read_write_dependencies() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[]]);
        // RAW, WAR and WAW. Each second edge destroys a pre-prefix equality;
        // moving the dependent copy using that equality would corrupt a read.
        for (prefix, setup, changed, observed) in [
            (vec![(0, 1), (1, 3)], (3, 1), 1, vec![1, 3]),
            (vec![(1, 0), (2, 1)], (1, 2), 2, vec![0, 1]),
            (vec![(0, 1), (1, 3), (2, 1)], (1, 2), 2, vec![1, 3]),
        ] {
            let mut join: Vec<_> = prefix
                .iter()
                .enumerate()
                .map(|(i, &(from, to))| movement(i + 1, from, to))
                .collect();
            join.push(instruction(&observed, &[]));
            let count = prefix.len() + 1;
            let mut copies = copies(
                (0..4).map(|i| register(i, RegClass::Int)).collect(),
                vec![
                    vec![instruction(&[], &[])],
                    vec![
                        movement(0, setup.0, setup.1),
                        instruction(&[setup.1], &[]),
                        instruction(&[], &[]),
                    ],
                    vec![instruction(&[], &[changed]), instruction(&[], &[])],
                    join,
                ],
            );
            let before = copies.clone();
            let mut subset = copies.clone();
            let mut kept = vec![true; count];
            let mut edits = vec![
                (
                    ProgPoint::before(Inst::new(0)),
                    Edit::Move {
                        from: subset.locations[0].allocation,
                        to: subset.locations[1].allocation,
                    },
                );
                count
            ];
            let mut relocated = vec![false; count];
            assert!(
                !subset.place_prefix(&cfg, &mut kept, &mut edits, &mut relocated),
                "dependent prefix {prefix:?} cannot cross earlier copies"
            );
            let retained = optimize_placement(&mut copies, &cfg, count);
            assert!(retained.iter().filter(|&&keep| keep).count() <= count);
            for path in [[0, 1, 3], [0, 2, 3]] {
                for seed in 0..128 {
                    assert_eq!(
                        observations(&before, &path, &vec![true; count], seed),
                        observations(&copies, &path, &retained, seed),
                        "prefix {prefix:?}, path {path:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn coalesces_reload_paths_while_real_definitions_keep_an_edge_copy() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[1, 2, 4], &[]]);
        let mut copies = copies(
            vec![
                register(0, RegClass::Int),
                stack(0, RegClass::Int),
                register(1, RegClass::Int),
            ],
            vec![
                vec![instruction(&[], &[])],
                vec![movement(0, 1, 0), instruction(&[], &[])],
                vec![instruction(&[], &[0]), instruction(&[], &[])],
                vec![movement(1, 0, 2), instruction(&[2], &[])],
                vec![instruction(&[2], &[])],
            ],
        );
        let before = copies.clone();
        let retained = optimize_placement(&mut copies, &cfg, 2);
        assert!(
            !retained[1],
            "reloads must feed the final register directly"
        );
        assert!(matches!(copies.blocks[1][0], Action::Copy { to: 2, .. }));
        assert!(retained.iter().filter(|&&keep| keep).count() <= 2);
        for pattern in 0..16 {
            let mut path = vec![0];
            for iteration in 0..4 {
                path.extend([1 + ((pattern >> iteration) & 1), 3]);
                let mut complete = path.clone();
                complete.push(4);
                for seed in [0, 1, 37, 123456789] {
                    assert_eq!(
                        observations(&before, &complete, &[true; 2], seed),
                        observations(&copies, &complete, &retained, seed)
                    );
                }
            }
        }
    }

    #[test]
    fn coalescing_preserves_live_sources_observations_and_other_successors() {
        for (body_reads, branch_reads, exit_reads, escape) in [
            (vec![], vec![], vec![0, 2], false),
            (vec![0], vec![], vec![2], false),
            (vec![2], vec![], vec![2], false),
            (vec![], vec![2], vec![2], false),
            (vec![], vec![], vec![2], true),
        ] {
            let successors: &[usize] = if escape { &[3, 5] } else { &[3] };
            let cfg = Cfg::new(&[&[1, 2], successors, &[3], &[4], &[], &[]]);
            let mut copies = copies(
                vec![
                    register(0, RegClass::Int),
                    stack(0, RegClass::Int),
                    register(1, RegClass::Int),
                ],
                vec![
                    vec![instruction(&[], &[])],
                    vec![
                        movement(0, 1, 0),
                        instruction(&body_reads, &[]),
                        instruction(&branch_reads, &[]),
                    ],
                    vec![instruction(&[], &[0]), instruction(&[], &[])],
                    vec![movement(1, 0, 2), instruction(&[], &[])],
                    vec![instruction(&exit_reads, &[])],
                    vec![instruction(&[0, 2], &[])],
                ],
            );
            let before = copies.clone();
            let retained = optimize_placement(&mut copies, &cfg, 2);
            assert!(retained[1]);
            let mut paths = vec![vec![0, 1, 3, 4], vec![0, 2, 3, 4]];
            if escape {
                paths.push(vec![0, 1, 5]);
            }
            for path in paths {
                for seed in 0..128 {
                    assert_eq!(
                        observations(&before, &path, &[true; 2], seed),
                        observations(&copies, &path, &retained, seed)
                    );
                }
            }
        }
    }

    #[test]
    fn never_places_copies_across_a_branch_operand_or_grows_static_copies() {
        for reads in [&[][..], &[0][..]] {
            let cfg = Cfg::new(&[&[1, 2, 3], &[4], &[4], &[4], &[]]);
            let mut copies = copies(
                vec![register(0, RegClass::Int), stack(0, RegClass::Int)],
                vec![
                    vec![instruction(&[], &[])],
                    vec![movement(0, 1, 0), instruction(reads, &[])],
                    vec![instruction(&[], &[0]), instruction(&[], &[])],
                    vec![instruction(&[], &[0]), instruction(&[], &[])],
                    vec![movement(1, 0, 1), instruction(&[1], &[])],
                ],
            );
            let retained = optimize_placement(&mut copies, &cfg, 2);
            assert_eq!(retained.len(), 2);
            assert!(retained[1]);
        }
    }

    #[test]
    fn generated_edge_placement_preserves_every_observed_operand() {
        let cfg = Cfg::new(&[&[1, 2], &[3], &[3], &[1, 2, 4], &[]]);
        let mut random = 0x5a7b_c8d9_0123_4567u64;
        for case in 0..192 {
            let mut next = || {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                (random >> 32) as usize
            };
            let locations = vec![
                register(0, RegClass::Int),
                register(1, RegClass::Int),
                register(2, RegClass::Int),
                stack(0, RegClass::Int),
                stack(1, RegClass::Int),
                stack(2, RegClass::Int),
            ];
            let mut edits = 0;
            let mut blocks = Vec::new();
            for block in 0..cfg.num_blocks() {
                let mut actions = Vec::new();
                // Every block begins with a copy prefix; joins and loops can
                // expose partial redundancy after earlier copies disappear.
                for _ in 0..3 {
                    let from = next() % 6;
                    let to = next() % 6;
                    actions.push(movement(edits, from, to));
                    edits += 1;
                }
                for _ in 0..5 {
                    let from = next() % 6;
                    let to = next() % 6;
                    if next() % 3 == 0 {
                        actions.push(instruction(&[from], &[to]));
                    } else {
                        actions.push(movement(edits, from, to));
                        edits += 1;
                    }
                }
                actions.push(instruction(&[(case + block) % 6], &[]));
                actions.push(instruction(&[], &[]));
                blocks.push(actions);
            }
            let mut copies = copies(locations, blocks);
            let before = copies.clone();
            let retained = optimize_placement(&mut copies, &cfg, edits);
            assert!(retained.iter().filter(|&&keep| keep).count() <= edits);
            for pattern in 0..16 {
                let mut path = vec![0];
                for iteration in 0..4 {
                    path.extend([1 + ((pattern >> iteration) & 1), 3]);
                    let mut complete = path.clone();
                    complete.push(4);
                    for seed in [0, 1, 37, 123456789] {
                        assert_eq!(
                            observations(&before, &complete, &vec![true; edits], seed),
                            observations(&copies, &complete, &retained, seed),
                            "program {case}, path {complete:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn equality_partitions_remain_canonical_after_kills_and_intersections() {
        let mut a = Equalities::empty(8);
        a.copy(0, 7);
        a.copy(1, 6);
        a.copy(7, 6);
        a.forget(0);
        assert!(a.equal(6, 7));
        assert!(!a.equal(0, 7));
        let mut b = Equalities::empty(8);
        b.copy(6, 7);
        b.copy(1, 0);
        let mut scratch_counts = Vec::new();
        let mut scratch_classes = FxHashMap::default();
        a.intersect(&b, &mut scratch_counts, &mut scratch_classes);
        assert_eq!(a, b_for_pair(8, 6, 7));
        assert_eq!(a.merges, 1);

        // Verify reverse direction (to < leader) for both singleton and multi-member classes.
        let mut c = Equalities::empty(8);
        c.copy(5, 3);
        assert_eq!(c.leaders[3], 3);
        assert_eq!(c.leaders[5], 3);
        assert_eq!(c.counts[3], 2);
        c.copy(5, 1);
        assert_eq!(c.leaders[1], 1);
        assert_eq!(c.leaders[3], 1);
        assert_eq!(c.leaders[5], 1);
        assert_eq!(c.counts[1], 3);
        assert_eq!(c.merges, 2);
        c.forget(1);
        assert_eq!(c.leaders[1], 1);
        assert_eq!(c.counts[1], 1);
        assert_eq!(c.leaders[3], 3);
        assert_eq!(c.leaders[5], 3);
        assert_eq!(c.counts[3], 2);
        assert_eq!(c.merges, 1);

        fn b_for_pair(count: usize, from: usize, to: usize) -> Equalities {
            let mut state = Equalities::empty(count);
            state.copy(from, to);
            state
        }
    }

    #[test]
    fn budget_bailout_preserves_original_unmodified_output() {
        // Diamond chain with 128 stages (385 blocks) and 64 spill slots:
        // exercises both tight state-cell cap, tight work/visit cap, and full run.
        const STAGES: usize = 128;
        const SLOTS: usize = 64;
        let num_blocks = STAGES * 3 + 1;
        let mut edges_storage: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        for s in 0..STAGES {
            let head = s * 3;
            let left = head + 1;
            let right = head + 2;
            let join = head + 3;
            edges_storage[head] = vec![left, right];
            edges_storage[left] = vec![join];
            edges_storage[right] = vec![join];
        }
        let edge_slices: Vec<&[usize]> = edges_storage.iter().map(|v| v.as_slice()).collect();
        let mut cfg = Cfg::new(&edge_slices);
        let r0 = Allocation::reg(PReg::new(0, RegClass::Int));
        let r1 = Allocation::reg(PReg::new(1, RegClass::Int));
        let mut edits = Vec::new();
        let mut allocs = Vec::new();
        let mut inst_alloc_offsets = Vec::with_capacity(num_blocks);
        for block in 0..num_blocks {
            inst_alloc_offsets.push(allocs.len() as u32);
            let slot = Allocation::stack(SpillSlot::new(block % SLOTS));
            edits.push((
                ProgPoint::before(Inst::new(block)),
                Edit::Move { from: r0, to: slot },
            ));
            edits.push((
                ProgPoint::before(Inst::new(block)),
                Edit::Move { from: slot, to: r0 },
            ));
            edits.push((
                ProgPoint::before(Inst::new(block)),
                Edit::Move { from: r0, to: r1 },
            ));
            cfg.operands[block].push(Operand::reg_use(VReg::new(0, RegClass::Int)));
            allocs.push(r0);
        }
        let original = Output {
            num_spillslots: SLOTS,
            edits,
            allocs,
            inst_alloc_offsets,
            ..Output::default()
        };
        let env = register_only_env();

        let edit_tuples = |out: &Output| -> Vec<(ProgPoint, Allocation, Allocation)> {
            out.edits
                .iter()
                .map(|&(pos, Edit::Move { from, to })| (pos, from, to))
                .collect()
        };
        let original_tuples = edit_tuples(&original);

        // 1. State-cell cap exceeded -> immediate bailout, exact original output preserved.
        let mut capped_cells = original.clone();
        let completed = run_with_budget(
            &cfg,
            &env,
            &mut capped_cells,
            Budget {
                max_state_cells: 1_000,
                ..Budget::default_budget()
            },
        );
        assert!(!completed);
        assert_eq!(edit_tuples(&capped_cells), original_tuples);

        // 2. Work/visit cap exceeded mid-fixpoint -> bailout, exact original output preserved.
        let mut capped_work = original.clone();
        let completed = run_with_budget(
            &cfg,
            &env,
            &mut capped_work,
            Budget {
                remaining_work: 500,
                ..Budget::default_budget()
            },
        );
        assert!(!completed);
        assert_eq!(edit_tuples(&capped_work), original_tuples);

        // 3. Round cap exceeded -> bailout, exact original output preserved.
        let mut capped_rounds = original.clone();
        let completed = run_with_budget(
            &cfg,
            &env,
            &mut capped_rounds,
            Budget {
                remaining_rounds: 0,
                ..Budget::default_budget()
            },
        );
        assert!(!completed);
        assert_eq!(edit_tuples(&capped_rounds), original_tuples);

        // 4. Default budget completes cleanly and removes redundant/dead copies.
        let mut optimized = original.clone();
        let completed = run_with_budget(&cfg, &env, &mut optimized, Budget::default_budget());
        assert!(completed);
        assert!(optimized.edits.len() < original.edits.len());
        assert_eq!(optimized.allocs, original.allocs);
        assert_eq!(optimized.num_spillslots, original.num_spillslots);

        // 5. Giant CFG exceeding DEFAULT_MAX_STATE_CELLS bails out fast and intact.
        let giant_blocks = 4_096;
        let giant_slots = 1_024;
        let giant_edges: Vec<Vec<usize>> = (0..giant_blocks)
            .map(|b| if b + 1 < giant_blocks { vec![b + 1] } else { vec![] })
            .collect();
        let giant_slices: Vec<&[usize]> = giant_edges.iter().map(|v| v.as_slice()).collect();
        let giant_cfg = Cfg::new(&giant_slices);
        let giant_edits: Vec<_> = (0..giant_slots)
            .map(|s| {
                (
                    ProgPoint::before(Inst::new(s)),
                    Edit::Move {
                        from: r0,
                        to: Allocation::stack(SpillSlot::new(s)),
                    },
                )
            })
            .collect();
        let mut giant_output = Output {
            num_spillslots: giant_slots,
            edits: giant_edits,
            inst_alloc_offsets: vec![0; giant_blocks],
            ..Output::default()
        };
        let giant_before = edit_tuples(&giant_output);
        assert!(!run_with_budget(
            &giant_cfg,
            &env,
            &mut giant_output,
            Budget::default_budget()
        ));
        assert_eq!(edit_tuples(&giant_output), giant_before);
    }
}
