//! Shared `LoopSpineCloner` and unroll budgets for the 2 unified unroll entrypoints
//! (`FullUnroll` = const-trip + bounded-div; `RuntimeUnroll` = 4x + tiny 2x).
//!
//! Note: multi-block `.rodata` peeling (`loops::peel`) intentionally stays separate
//! because it clones arbitrary multi-block natural loops with interleaved lattice/forward
//! sweeps and whole-function rollback, incompatible with linear `ColdTrapSpine`.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_cfg_ir::ir::{BlockId, DomTree, Function, JumpTarget, Opcode, RangeU32, Terminator, ValueId};

use super::clone_inst_into_block;

/// Traps belong to the original spine; a shared exit retains its original CFG and edge arguments.
pub(super) enum Exit {
    CloneTrap(BlockId, Vec<ValueId>),
    Shared(JumpTarget),
}

pub(super) struct ColdTrapSpine {
    /// Ordered hot blocks from first body block to latch.
    pub(super) spine: Vec<BlockId>,
    /// For each intermediate block: condition, side exit, and polarity of the continuing edge.
    pub(super) side_exits: Vec<(ValueId, Exit, bool)>,
    /// Live instructions for each spine block.
    pub(super) spine_insts: Vec<Vec<ValueId>>,
    /// Total live instruction count across `spine`.
    pub(super) total_spine_insts: usize,
    /// True if any spine block has a cold-trap branch or explicit `BoundsCheck`.
    pub(super) has_bounds_guard: bool,
}

/// Unrolling budget controlling trip count and instruction growth for `FullUnroll`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullUnrollBudget {
    pub max_trips_simple: u64,
    pub max_trips_spine: u64,
    pub max_unrolled_insts: usize,
    pub max_unrolled_insts_bounds: usize,
    pub max_total_insts: usize,
}

impl FullUnrollBudget {
    /// Standard `HotLoop` full-unroll budget.
    pub const HOT_LOOP: Self = Self {
        max_trips_simple: 16,
        max_trips_spine: 8,
        max_unrolled_insts: 160,
        max_unrolled_insts_bounds: 260,
        max_total_insts: usize::MAX,
    };

    /// Tight `pre_opt_fast` budget (`middle-end-reducers.md` §3):
    /// `max_trip = 8, max_unrolled_insts = 48, max_total_insts = 64` so small constant-trip
    /// helpers clear `summary.has_loops` without breaching the 80-inst Thin-Import threshold.
    pub const PRE_OPT_FAST: Self = Self {
        max_trips_simple: 8,
        max_trips_spine: 8,
        max_unrolled_insts: 48,
        max_unrolled_insts_bounds: 48,
        max_total_insts: 64,
    };
}

/// Shared linear cold-trap spine matcher & iteration cloner used by both `FullUnroll`
/// and `RuntimeUnroll`.
pub(super) struct LoopSpineCloner;

impl ColdTrapSpine {
    pub(super) fn cloned_exits(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.side_exits.iter().filter_map(|(_, e, _)| match e {
            Exit::CloneTrap(b, _) => Some(*b),
            Exit::Shared(_) => None,
        })
    }
    pub(super) fn shared_exits(&self) -> bool {
        self.side_exits.iter().any(|(_, e, _)| matches!(e, Exit::Shared(_)))
    }
}

impl LoopSpineCloner {
    pub(super) fn is_diverging_cold_trap_block(
        func: &Function,
        preds: &[Vec<BlockId>],
        bb: BlockId,
        parent: BlockId,
    ) -> bool {
        let blk = &func.blocks[bb.index()];
        if !blk.is_cold
            || !blk.params.is_empty()
            || preds[bb.index()].len() != 1
            || preds[bb.index()][0] != parent
        {
            return false;
        }
        if !matches!(blk.term, Terminator::Trap { .. } | Terminator::Unreachable) {
            return false;
        }
        let live_cnt = blk
            .insts
            .iter()
            .filter(|&&v| !func.inst(v).is_dead())
            .count();
        live_cnt <= 8
    }

    /// Walk a linear cold-trap spine starting at `first_bb` until reaching the latch block whose
    /// terminator jumps back to `header`. Returns `None` if the loop has non-trivial internal CFG.
    pub(super) fn collect_spine(
        func: &Function,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        first_bb: BlockId,
        header: BlockId,
        max_spine_blocks: usize,
        early_exit_latch: Option<BlockId>,
    ) -> Option<ColdTrapSpine> {
        let mut spine = Vec::new();
        let mut side_exits = Vec::new();
        let mut spine_insts = Vec::new();
        let mut seen: HashSet<BlockId> = HashSet::default();
        let mut total_spine_insts = 0usize;
        let mut has_bounds_guard = false;
        let mut cur = first_bb;

        loop {
            if spine.len() >= max_spine_blocks
                || !seen.insert(cur)
                || func.blocks[cur.index()].is_cold
                || !dom.dominates(header, cur)
            {
                return None;
            }
            if cur != first_bb {
                let rpreds: Vec<BlockId> = preds[cur.index()]
                    .iter()
                    .copied()
                    .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                    .collect();
                if rpreds.len() != 1 || !func.blocks[cur.index()].params.is_empty() {
                    return None;
                }
            }
            let live: Vec<ValueId> = func.blocks[cur.index()]
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            for &v in &live {
                let op = func.inst(v).op;
                if op == Opcode::BoundsCheck {
                    has_bounds_guard = true;
                }
                if matches!(
                    op,
                    Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::InlineAsm
                        | Opcode::HeapAlloc
                        | Opcode::HeapFree
                        | Opcode::CopyBytes
                ) {
                    return None;
                }
            }
            total_spine_insts += live.len();
            spine.push(cur);
            spine_insts.push(live);

            match func.blocks[cur.index()].term {
                Terminator::Goto(t) if t.block == header => break,
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    if then_target.block == header || else_target.block == header {
                        break;
                    }
                    if then_target.args.is_empty()
                        && else_target.args.is_empty()
                        && Self::is_diverging_cold_trap_block(func, preds, else_target.block, cur)
                    {
                        let clive: Vec<ValueId> = func.blocks[else_target.block.index()]
                            .insts
                            .iter()
                            .copied()
                            .filter(|&v| !func.inst(v).is_dead())
                            .collect();
                        side_exits.push((cond, Exit::CloneTrap(else_target.block, clive), true));
                        has_bounds_guard = true;
                        cur = then_target.block;
                    } else if then_target.args.is_empty()
                        && else_target.args.is_empty()
                        && Self::is_diverging_cold_trap_block(func, preds, then_target.block, cur)
                    {
                        let clive: Vec<ValueId> = func.blocks[then_target.block.index()]
                            .insts
                            .iter()
                            .copied()
                            .filter(|&v| !func.inst(v).is_dead())
                            .collect();
                        side_exits.push((cond, Exit::CloneTrap(then_target.block, clive), false));
                        has_bounds_guard = true;
                        cur = else_target.block;
                    } else if let Some(latch) = early_exit_latch {
                        let (next, side, next_is_then) = match (
                            dom.dominates(then_target.block, latch),
                            dom.dominates(else_target.block, latch),
                        ) {
                            (true, false) => (then_target, else_target, true),
                            (false, true) => (else_target, then_target, false),
                            _ => return None,
                        };
                        if !next.args.is_empty() || seen.contains(&side.block) {
                            return None;
                        }
                        side_exits.push((cond, Exit::Shared(side), next_is_then));
                        cur = next.block;
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }

        Some(ColdTrapSpine {
            spine,
            side_exits,
            spine_insts,
            total_spine_insts,
            has_bounds_guard,
        })
    }

    /// Clone one iteration of a `ColdTrapSpine` starting in `entry_bb`, chaining through fresh
    /// blocks + cloned diverging cold-trap side-exits, returning the final latch `BlockId` and
    /// value map after this iteration.
    pub(super) fn clone_iteration(
        func: &mut Function,
        cs: &ColdTrapSpine,
        entry_bb: BlockId,
        skip_latch_inst: Option<ValueId>,
        mut map: HashMap<ValueId, ValueId>,
    ) -> (BlockId, HashMap<ValueId, ValueId>) {
        let mut cur_bb = entry_bb;
        let last_idx = cs.spine.len() - 1;
        for si in 0..cs.spine.len() {
            let orig_bb = cs.spine[si];
            let depth = func.blocks[orig_bb.index()].loop_depth.saturating_sub(1);
            for &iv in &cs.spine_insts[si] {
                if si == last_idx && skip_latch_inst == Some(iv) {
                    continue;
                }
                let cloned = clone_inst_into_block(func, cur_bb, iv, &map);
                map.insert(iv, cloned);
            }
            if si < last_idx {
                let (side_cond, side, next_is_then) = &cs.side_exits[si];
                let next_bb = func.new_block();
                func.blocks[next_bb.index()].loop_depth = depth;
                func.blocks[next_bb.index()].is_cold = false;
                let side_target = match side {
                    Exit::CloneTrap(orig, insts) => {
                        let bb = func.new_block();
                        func.blocks[bb.index()].is_cold = true;
                        let mut local_map = map.clone();
                        for &v in insts {
                            let nv = clone_inst_into_block(func, bb, v, &local_map);
                            local_map.insert(v, nv);
                        }
                        func.blocks[bb.index()].term = func.blocks[orig.index()].term.clone();
                        JumpTarget { block: bb, args: RangeU32::EMPTY }
                    }
                    Exit::Shared(target) => {
                        let args = func.edge_arg_slice(target.args).iter()
                            .map(|a| *map.get(a).unwrap_or(a)).collect::<Vec<_>>();
                        JumpTarget { block: target.block, args: func.push_edge_args(&args) }
                    }
                };
                let mapped_cond = *map.get(side_cond).unwrap_or(side_cond);
                let next_t = JumpTarget {
                    block: next_bb,
                    args: RangeU32::EMPTY,
                };
                func.blocks[cur_bb.index()].term = if *next_is_then {
                    Terminator::Branch {
                        cond: mapped_cond,
                        then_target: next_t,
                        else_target: side_target,
                    }
                } else {
                    Terminator::Branch {
                        cond: mapped_cond,
                        then_target: side_target,
                        else_target: next_t,
                    }
                };
                cur_bb = next_bb;
            }
        }
        (cur_bb, map)
    }
}
