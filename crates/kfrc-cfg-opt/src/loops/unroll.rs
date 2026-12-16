use super::*;
use super::single_block::{Latch, SingleBlock, as_word};

/// Lightweight 2x Self-Loop Unrolling (Pillar 4B):
/// For tiny call-free single-block `do-while` self-loops (`<= 28` live insts), unroll 2x
/// (`bb -> bb2 -> bb`) preserving exact per-iteration exit checks. Halves back-edge branch
/// frequency and exposes cross-iteration forwarding & x86-64 ILP!
pub(super) fn run_tiny_self_loop_unroll(
    func: &mut Function,
    dom: &DomTree,
    skip_headers: &HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 80 {
        return;
    }
    for &bb in &dom.rpo {
        if bb == BlockId(0) || func.blocks[bb.index()].is_cold || skip_headers.contains(&bb) {
            continue;
        }
        let Some(latch) = Latch::read(func, bb) else {
            continue;
        };
        let live_insts: Vec<ValueId> = func.blocks[bb.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        if live_insts.is_empty() || live_insts.len() > 28 {
            continue;
        }
        let all_unrollable = live_insts.iter().all(|&v| {
            !matches!(
                func.inst(v).op,
                Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::InlineAsm
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::SlotAddr
                    | Opcode::CopyBytes
            )
        });
        if !all_unrollable {
            continue;
        }
        let params = &func.blocks[bb.index()].params;
        let back_args = func.edge_arg_slice(latch.back.args);
        if back_args.len() != params.len() {
            continue;
        }
        let defs: HashSet<_> = params.iter().chain(&live_insts).copied().collect();
        if used_outside_block(func, bb, &defs) {
            continue;
        }
        let mut map: HashMap<_, _> = params.iter().copied().zip(back_args.iter().copied()).collect();

        // Clone `bb` into `bb2` with ZERO block parameters on `bb2` (`bb` is `bb2`'s sole
        // predecessor, so mapping `params[i] -> back_args[i]` directly eliminates ALL
        // cross-iteration `ParallelCopy` overhead between iter 1 and iter 2!).
        let bb2 = func.new_block();
        func.blocks[bb2.index()].loop_depth = func.blocks[bb.index()].loop_depth;
        clone_insts(func, bb2, &live_insts, &mut map);
        func.blocks[bb2.index()].term =
            func.clone_terminator(bb, |v| map.get(&v).copied().unwrap_or(v));
        func.blocks[bb.index()].term.retarget(bb, JumpTarget::empty(bb2));
        stats.loops_unrolled += 1;
    }
}


/// Helper: peel `Copy` / `Cast(PtrToPtr | Transmute)` to find the underlying SSA value.
pub(super) fn peel_ptr_copy(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..4 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            break;
        }
        let r = func.inst(v);
        if r.op == Opcode::Copy
            || (r.op == Opcode::Cast
                && matches!(
                    kfrc_cfg_ir::ir::decode_cast(r.aux),
                    kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                ))
        {
            v = ValueId(r.a);
        } else {
            break;
        }
    }
    v
}

/// Helper: match a constant-step induction update `iv_next = iv_param + step` via `Add`,
/// `AddUnchecked`, `FieldAddr`, or `IndexAddr(iv_param, Const(k))` (peeling copies/transmutes).
pub(super) fn match_iv_step(func: &Function, iv_next: ValueId, iv_param: ValueId) -> Option<u64> {
    let base_next = peel_ptr_copy(func, iv_next);
    let irec = func.inst(base_next);
    match irec.op {
        Opcode::BinOp
            if matches!(
                decode_binop(irec.aux),
                BinaryOp::Add | BinaryOp::AddUnchecked
            ) =>
        {
            if peel_ptr_copy(func, ValueId(irec.a)) == iv_param {
                const_u64(func, ValueId(irec.b))
            } else if peel_ptr_copy(func, ValueId(irec.b)) == iv_param {
                const_u64(func, ValueId(irec.a))
            } else {
                None
            }
        }
        Opcode::FieldAddr if peel_ptr_copy(func, ValueId(irec.a)) == iv_param => {
            Some(u64::from(irec.aux))
        }
        Opcode::IndexAddr if peel_ptr_copy(func, ValueId(irec.a)) == iv_param => {
            let cnt = const_u64(func, ValueId(irec.b))?;
            cnt.checked_mul(u64::from(irec.aux))
        }
        _ => None,
    }
}

/// Helper: match a signed constant-step induction update `iv_next = iv_param +/- step`
/// via `Add`/`AddUnchecked`/`Sub`/`SubUnchecked`/`FieldAddr`/`IndexAddr`.
pub(super) fn match_iv_step_signed(func: &Function, iv_next: ValueId, iv_param: ValueId) -> Option<i64> {
    if let Some(pos) = match_iv_step(func, iv_next, iv_param) {
        return i64::try_from(pos).ok().filter(|&s| s > 0);
    }
    let base_next = peel_ptr_copy(func, iv_next);
    let irec = func.inst(base_next);
    if irec.op == Opcode::BinOp
        && matches!(
            decode_binop(irec.aux),
            BinaryOp::Sub | BinaryOp::SubUnchecked
        )
        && peel_ptr_copy(func, ValueId(irec.a)) == iv_param
        && let Some(step) = const_u64(func, ValueId(irec.b))
        && step > 0
    {
        return i64::try_from(step).ok().and_then(|s| s.checked_neg());
    }
    None
}

/// Bound a pointer end of the form `base + count * step`. All header
/// comparisons are retained when this is only an upper bound.
fn pointer_trip_bound(f: &Function, base: ValueId, end: ValueId, step: u64) -> Option<u64> {
    let end = f.inst(end);
    let count = match end.op {
        Opcode::IndexAddr if base == peel_ptr_copy(f, ValueId(end.a)) && u64::from(end.aux) == step =>
            ValueId(end.b),
        Opcode::BinOp if matches!(decode_binop(end.aux), BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset)
            && base == peel_ptr_copy(f, ValueId(end.a)) && step == 1 => ValueId(end.b),
        _ => return None,
    };
    if !matches!(f.scalar_int_info(f.ty(count)), Some((1..=64, false))) { return None; }
    if let ValueFact::UnsignedRange { max, .. } = f.fact(count) { return Some(max); }
    let r = f.inst(count);
    if r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::BitAnd {
        return const_u64(f, ValueId(r.b)).or_else(|| const_u64(f, ValueId(r.a)));
    }
    None
}

/// Evaluate an unsigned comparison `lhs <op> rhs` (optionally flipped when `!back_is_then`).
pub(super) fn eval_unsigned_loop_cond(
    lhs: u64,
    rhs: u64,
    cmp_op: BinaryOp,
    back_is_then: bool,
) -> bool {
    let raw = match cmp_op {
        BinaryOp::Lt => lhs < rhs,
        BinaryOp::Le => lhs <= rhs,
        BinaryOp::Gt => lhs > rhs,
        BinaryOp::Ge => lhs >= rhs,
        BinaryOp::Eq => lhs == rhs,
        BinaryOp::Ne => lhs != rhs,
        _ => return false,
    };
    if back_is_then { raw } else { !raw }
}

/// Simulate up to `max_trips` iterations of an unsigned constant-step loop to compute
/// the exact static trip count without any off-by-one ambiguity across `< / <= / > / >= / == / !=`.
pub(super) fn simulate_const_trip_count(
    init: u64,
    step: i64,
    limit: u64,
    cmp_op: BinaryOp,
    back_is_then: bool,
    iv_on_lhs: bool,
    top_tested: bool,
    max_trips: u64,
) -> Option<u64> {
    if step == 0 {
        return None;
    }
    let step_val = |cur: u64| -> Option<u64> {
        if step > 0 {
            cur.checked_add(step as u64)
        } else {
            cur.checked_sub(step.unsigned_abs())
        }
    };
    let cond_cont = |val: u64| -> bool {
        let (l, r) = if iv_on_lhs { (val, limit) } else { (limit, val) };
        eval_unsigned_loop_cond(l, r, cmp_op, back_is_then)
    };
    let mut cur = init;
    if top_tested {
        let mut trips = 0u64;
        while cond_cont(cur) {
            cur = step_val(cur)?;
            trips += 1;
            if trips > max_trips {
                return None;
            }
        }
        if trips >= 2 { Some(trips) } else { None }
    } else {
        for trips in 1..=max_trips {
            cur = step_val(cur)?;
            if !cond_cont(cur) {
                return if trips >= 2 { Some(trips) } else { None };
            }
        }
        None
    }
}

use super::cloner::{ColdTrapSpine, LoopSpineCloner, mapped_target};

/// Either the main loop test or an extra side exit at the latch.
#[derive(Clone, Copy)]
struct LoopTest {
    cond: ValueId,
    exit: JumpTarget,
    continue_on_true: bool,
}

impl LoopTest {
    fn emit(self, func: &mut Function, bb: BlockId, depth: u16, map: &HashMap<ValueId, ValueId>) -> BlockId {
        let next = func.new_block();
        func.blocks[next.index()].loop_depth = depth;
        let leave = mapped_target(func, self.exit, map);
        let cond = map.get(&self.cond).copied().unwrap_or(self.cond);
        func.blocks[bb.index()].term =
            Terminator::branch_on(cond, self.continue_on_true, JumpTarget::empty(next), leave);
        next
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnrollKind {
    Counted,
    BoundedDivision,
}

/// A linear loop whose hot path ends at a unique latch. Only counted
/// loops may test at the bottom or branch to additional shared exits.
struct SpineLoop {
    kind: UnrollKind,
    header: BlockId,
    params: Vec<ValueId>,
    initial: Vec<ValueId>,
    carried: Vec<ValueId>,
    body: ColdTrapSpine,
    header_insts: Vec<ValueId>,
    top_tested: bool,
    test: LoopTest,
    latch_exit: Option<LoopTest>,
}


impl SpineLoop {
    fn read(
        func: &Function,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        header: BlockId,
        kind: UnrollKind,
    ) -> Option<Self> {
        let block = &func.blocks[header.index()];
        if header == BlockId(0) || block.is_cold || block.params.is_empty() {
            return None;
        }
        let (pre, back) = loop_predecessors(dom, preds, header)?;
        let &[latch] = back.as_slice() else { return None };
        if !matches!(func.blocks[pre.index()].term, Terminator::Goto(_) | Terminator::Branch { .. }) {
            return None;
        }
        let initial = func.unique_edge_args(pre, header)?;
        let params = &block.params;
        let counted = kind == UnrollKind::Counted;
        if initial.len() != params.len() || (!counted && params.len() < 2) {
            return None;
        }
        let spine = |start| {
            LoopSpineCloner::collect_spine(func, dom, preds, start, header, 8, counted.then_some(latch))
        };
        let finish = |body, back: JumpTarget, test, header_insts: Option<Vec<_>>, latch_exit| {
            let carried = func.edge_arg_slice(back.args);
            (carried.len() == params.len()).then(|| Self {
                kind,
                header,
                params: params.clone(),
                initial: initial.to_vec(),
                carried: carried.to_vec(),
                body,
                top_tested: header_insts.is_some(),
                header_insts: header_insts.unwrap_or_default(),
                test,
                latch_exit,
            })
        };

        // A header comparing a parameter and a separate conditional latch
        // describe two tests. Don't mistake the header test for a side exit.
        let tests_param = || {
            let Terminator::Branch { cond, .. } = block.term else { return false };
            let r = func.inst(cond);
            r.op == Opcode::BinOp && [ValueId(r.a), ValueId(r.b)].into_iter()
                .any(|v| params.contains(&peel_ptr_copy(func, v)))
        };
        if counted
            && let Some(body) = spine(header)
            && let Some(&last) = body.spine.last()
            && (last == header || !tests_param())
            && let Some(t) = Latch::to_header(func, last, header)
        {
            let test = LoopTest { cond: t.cond, exit: t.exit, continue_on_true: t.back_on_true };
            return finish(body, t.back, test, None, None);
        }

        let Terminator::Branch { cond, then_target, else_target } = block.term else { return None };
        if then_target.block == else_target.block {
            return None;
        }
        let live: Vec<_> = block.insts.iter().copied().filter(|&v| !func.inst(v).is_dead()).collect();
        if live.len() > 6 || !live.iter().all(|&v| {
            let r = func.inst(v);
            (r.op.is_pure_for_gvn() || r.op == Opcode::Copy) && !r.is_pinned()
        }) {
            return None;
        }
        let arm = |enter: JumpTarget, exit, continue_on_true| {
            let i = enter.block.index();
            if !enter.args.is_empty() || !func.blocks[i].params.is_empty()
                || dom.unique_reachable_pred(&preds[i]) != Some(header)
            {
                return None;
            }
            let body = spine(enter.block)?;
            let &last = body.spine.last()?;
            let (back, side) = match func.blocks[last.index()].term {
                Terminator::Goto(t) if t.block == header => (t, None),
                Terminator::Branch { .. } if counted => {
                    let t = Latch::to_header(func, last, header)?;
                    (t.back, Some(LoopTest { cond: t.cond, exit: t.exit, continue_on_true: t.back_on_true }))
                }
                _ => return None,
            };
            Some((body, back, LoopTest { cond, exit, continue_on_true }, side))
        };
        let (body, back, test, side) = arm(then_target, else_target, true)
            .or_else(|| arm(else_target, then_target, false))?;
        finish(body, back, test, Some(live), side)
    }

    fn blocks(&self) -> HashSet<BlockId> {
        std::iter::once(self.header)
            .chain(self.body.spine.iter().copied())
            .chain(self.body.cloned_exits())
            .collect()
    }

    fn insts(&self) -> impl Iterator<Item = ValueId> + '_ {
        self.header_insts.iter().chain(self.body.spine_insts.iter().flatten()).copied()
    }


    /// Counted loops may substitute the final iteration directly in callers.
    /// For a bounded division we have already lifted live-outs to exit parameters;
    /// its last copy must exit without evaluating the header again.
    fn expand(
        &self,
        func: &mut Function,
        trips: u64,
        guarded: bool,
        blocks: &HashSet<BlockId>,
    ) {
        let counted = self.kind == UnrollKind::Counted;
        let original_blocks = func.blocks.len();
        let old_header = std::mem::take(&mut func.blocks[self.header.index()].insts);
        let depth = func.blocks[self.header.index()].loop_depth.saturating_sub(1);
        let mut incoming = self.params.clone();
        let mut next = self.header;
        let mut last = HashMap::default();

        for iter in 0..trips {
            let mut map = self.params.iter().copied().zip(incoming.iter().copied()).collect();
            clone_insts(func, next, &self.header_insts, &mut map);
            if guarded {
                next = self.test.emit(func, next, depth, &map);
            }
            (next, last) = LoopSpineCloner::clone_iteration(func, &self.body, next, map);
            if let Some(side) = self.latch_exit {
                next = side.emit(func, next, depth, &last);
            }
            for (arg, &v) in incoming.iter_mut().zip(&self.carried) {
                *arg = last.get(&v).copied().unwrap_or(v);
            }
            // Only a single-block counted spine can append the next copy
            // straight to this latch.
            if iter + 1 < trips && (!counted || self.body.spine.len() != 1) {
                let header = func.new_block();
                func.blocks[header.index()].loop_depth = depth;
                func.blocks[next.index()].term = Terminator::Goto(JumpTarget::empty(header));
                next = header;
            }
        }


        if self.top_tested {
            if !counted {
                last.clear();
            }
            last.extend(self.params.iter().copied().zip(incoming));
            if counted {
                clone_insts(func, next, &self.header_insts, &mut last);
            }
        }
        for v in old_header {
            func.inst_mut(v).mark_dead();
        }
        for bb in self.body.spine.iter().copied().chain(self.body.cloned_exits()) {
            if bb != self.header {
                let block = &mut func.blocks[bb.index()];
                for v in block.insts.drain(..) {
                    func.inst_table.get_mut(v).mark_dead();
                }
                block.term = Terminator::Unreachable;
            }
        }
        let exit = mapped_target(func, self.test.exit, &last);
        func.blocks[next.index()].term = Terminator::Goto(exit);
        if counted {
            for i in 0..original_blocks {
                let bb = BlockId(i as u32);
                if !blocks.contains(&bb) && bb != next {
                    remap_block_operands(func, bb, &last);
                }
            }
        }
    }
}


/// Unified Entrypoint 1 (`FullUnroll`): constant-trip + optional bounded-division full unrolling,
/// parameterized by [`FullUnrollBudget`] (`HOT_LOOP` vs tight `PRE_OPT_FAST`).
pub fn run_full_unroll(
    func: &mut Function,
    budget: super::cloner::FullUnrollBudget,
    include_bounded_div: bool,
    stats: &mut LoopOptStats,
) {
    run_const_trip_full_unroll_with_budget(func, budget, stats);
    if include_bounded_div {
        run_bounded_div_loop_unroll(func, stats);
    }
}

/// Unified Entrypoint 2 (`RuntimeUnroll`): 4x runtime main-loop unrolling (`run_4x`) plus
/// fallback 2x tiny self-loop unrolling (`run_tiny`), preserving independent `"runroll"`/`"unroll"`
/// disable gates while sharing [`LoopSpineCloner`].
pub fn run_runtime_unroll(
    func: &mut Function,
    dom: &DomTree,
    run_4x: bool,
    run_tiny: bool,
    runrolled_headers: &mut HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    let mut local_dom_dirty = false;
    if run_4x {
        let prev_r = stats.loops_runrolled;
        run_runtime_unroll_4x(func, runrolled_headers, stats);
        if stats.loops_runrolled > prev_r {
            func.analyze_cfg_and_escapes();
            local_dom_dirty = true;
        }
    }
    if run_tiny {
        if local_dom_dirty {
            let fresh_dom = DomTree::build(func);
            run_tiny_self_loop_unroll(func, &fresh_dom, runrolled_headers, stats);
        } else {
            run_tiny_self_loop_unroll(func, dom, runrolled_headers, stats);
        }
    }
}

/// Constant-Trip Full Loop Unrolling (Phase D + Wave F1):
/// Fully unrolls small single-block OR linear cold-trap spine loops (both incrementing and
/// decrementing, both top-tested and bottom-tested) whose exact trip count is statically known
/// within `budget`.
pub(super) fn run_const_trip_full_unroll_with_budget(
    func: &mut Function,
    budget_cfg: super::cloner::FullUnrollBudget,
    stats: &mut LoopOptStats,
) {
    for _pass in 0..4 {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let mut unrolled_any = false;
        // Lazily build the reverse parameter index once when a bound needs it.
        let owners = std::cell::OnceCell::<HashMap<ValueId, (usize, usize)>>::new();
        let mut uses_current = false;

        let resolve_single_pred_val = |func: &Function, mut v: ValueId| -> ValueId {
            for _ in 0..6 {
                v = peel_ptr_copy(func, v);
                if !v.is_valid() || v.index() >= func.num_insts() {
                    break;
                }
                if func.inst(v).op == Opcode::BlockParam {
                    let owners = owners.get_or_init(|| func.blocks.iter().enumerate().flat_map(|(bi, b)| {
                        b.params.iter().enumerate().map(move |(pi, &v)| (v, (bi, pi)))
                    }).collect());
                    if let Some(&(bi, pi)) = owners.get(&v) {
                        if let Some(src) = dom.unique_reachable_pred(&preds[bi])
                            && let Some(&arg) = func.unique_edge_args(src, BlockId(bi as u32))
                                .and_then(|args| args.get(pi))
                        {
                            v = arg;
                            continue;
                        }
                    }
                }
                break;
            }
            peel_ptr_copy(func, v)
        };

        for &header in &dom.rpo {
            let Some(site) = SpineLoop::read(func, &dom, &preds, header, UnrollKind::Counted) else {
                continue;
            };
            let SpineLoop { params, initial: pre_init_args, carried: back_args, body: cs, .. } = &site;
            let LoopTest { cond, continue_on_true: back_is_then, .. } = site.test;
            let top_tested = site.top_tested;

            let real_spine_insts: usize = cs
                .spine_insts
                .iter()
                .flatten()
                .filter(|&&v| {
                    let r = func.inst(v);
                    !matches!(r.op, Opcode::Copy | Opcode::Assume | Opcode::Escape)
                        && !(r.op == Opcode::Cast
                            && matches!(
                                kfrc_cfg_ir::ir::decode_cast(r.aux),
                                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                            ))
                })
                .count();
            let indexes_slot = budget_cfg == super::cloner::FullUnrollBudget::HOT_LOOP
                && cs.spine_insts.iter().flatten().any(|&v| {
                    let r = func.inst(v);
                    r.op == Opcode::IndexAddr
                        && func.inst(peel_ptr_copy(func, ValueId(r.a))).op == Opcode::SlotAddr
                        && params.contains(&ValueId(r.b))
                });
            let max_insts_per_iter = if !indexes_slot && cs.spine.len() == 1 { 24 } else { 64 };
            if cs.total_spine_insts == 0 || real_spine_insts > max_insts_per_iter {
                continue;
            }
            let loop_defs: HashSet<_> = params.iter().copied().chain(site.insts()).collect();

            // Match loop-back condition (unsigned `<, <=, >, >=, ==, !=` in either operand order!).
            // L13: Exclude IEEE-754 float comparisons (which also have `is_signed() == false`).
            let crec = func.inst(cond);
            if crec.op != Opcode::BinOp
                || crec.is_signed()
                || matches!(func.types.shape(func.ty(ValueId(crec.a))), TypeShape::Float { .. })
            {
                continue;
            }
            let cmp_op = decode_binop(crec.aux);
            if !matches!(
                cmp_op,
                BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::Eq
                    | BinaryOp::Ne
            ) {
                continue;
            }
            let lhs_v = ValueId(crec.a);
            let rhs_v = ValueId(crec.b);
            let try_pair =
                |cand_iv: ValueId, cand_lim: ValueId, iv_on_lhs: bool| -> Option<(usize, ValueId, i64, bool)> {
                    if loop_defs.contains(&cand_lim) {
                        return None;
                    }
                    let p_iv = peel_ptr_copy(func, cand_iv);
                    let iv_idx = if top_tested {
                        params.iter().position(|&p| p == p_iv)?
                    } else {
                        back_args
                            .iter()
                            .position(|&a| peel_ptr_copy(func, a) == p_iv)?
                    };
                    let step = match_iv_step_signed(func, back_args[iv_idx], params[iv_idx])?;
                    if step == 0 || step.unsigned_abs() > 64 {
                        return None;
                    }
                    Some((iv_idx, cand_lim, step, iv_on_lhs))
                };
            let matched = try_pair(lhs_v, rhs_v, true)
                .or_else(|| try_pair(rhs_v, lhs_v, false));
            let Some((iv_idx, limit, step, iv_on_lhs)) = matched else {
                continue;
            };

            // Determine exact constant trip count `N`!
            let init_root = resolve_single_pred_val(func, pre_init_args[iv_idx]);
            let lim_root = resolve_single_pred_val(func, limit);
            let max_trips: u64 = if cs.has_bounds_guard || cs.spine.len() > 1 {
                budget_cfg.max_trips_spine
            } else {
                budget_cfg.max_trips_simple
            };
            let mut guarded = false;
            let trip_count = if let (Some(c0), Some(c1)) =
                (const_u64(func, init_root), const_u64(func, lim_root))
            {
                simulate_const_trip_count(
                    c0,
                    step,
                    c1,
                    cmp_op,
                    back_is_then,
                    iv_on_lhs,
                    top_tested,
                    max_trips,
                )
            } else if step > 0 {
                // Pointer-range `chunks_exact(N)`: `lim_root == init_root + delta`!
                let valid_ptr_cmp = match (cmp_op, back_is_then) {
                    (BinaryOp::Ne, true) | (BinaryOp::Eq, false) => true,
                    // For ordered compares, require the end to be a proven in-bounds
                    // address of the same local allocation (integer add may wrap).
                    _ if func.inst(init_root).op == Opcode::SlotAddr
                        && match_iv_step(func, lim_root, init_root).is_some_and(|n|
                            n <= u64::from(func.slots[func.inst(init_root).aux as usize].size)) =>
                        matches!((cmp_op, back_is_then, iv_on_lhs),
                            (BinaryOp::Lt, true, true) | (BinaryOp::Gt, true, false) |
                            (BinaryOp::Ge, false, true) | (BinaryOp::Le, false, false)),
                    _ => false,
                };
                if valid_ptr_cmp
                    && let Some(delta) = match_iv_step(func, lim_root, init_root)
                    && delta > 0
                    && delta % (step as u64) == 0
                {
                    let t = delta / (step as u64);
                    if (2..=max_trips).contains(&t) {
                        Some(t)
                    } else {
                        None
                    }
                } else if top_tested && step <= 16
                    && matches!((cmp_op, back_is_then, iv_on_lhs),
                        (BinaryOp::Ne, true, _) | (BinaryOp::Eq, false, _) |
                        (BinaryOp::Lt, true, true) | (BinaryOp::Gt, true, false) |
                        (BinaryOp::Ge, false, true) | (BinaryOp::Le, false, false))
                {
                    // Ordered pointer comparisons may exit earlier on wrap; the
                    // equality after at most count increments still bounds the loop.
                    let bound = pointer_trip_bound(func, init_root, lim_root, step as u64)
                        .or_else(|| match_iv_step(func, lim_root, init_root)
                            .filter(|n| n % step as u64 == 0).map(|n| n / step as u64));
                    guarded = true;
                    bound.filter(|n| (2..=max_trips.min(8)).contains(n))
                } else {
                    None
                }
            } else {
                None
            };
            let Some(trip_count) = trip_count else {
                continue;
            };
            let budget = if indexes_slot { 540 } else if cs.has_bounds_guard {
                budget_cfg.max_unrolled_insts_bounds
            } else {
                budget_cfg.max_unrolled_insts
            };
            let added = real_spine_insts.saturating_mul(trip_count as usize);
            if added > budget
                || (budget_cfg.max_total_insts < usize::MAX
                    && func.live_inst_count().saturating_add(added) > budget_cfg.max_total_insts)
            {
                continue;
            }

            let loop_blocks = site.blocks();
            if cs.shared_exits() || guarded || site.latch_exit.is_some() {
                // An implicit SSA live-out cannot be replaced by the last clone:
                // an early edge might leave a different iteration. Count local uses,
                // including edge arguments, and reject any unaccounted external use.
                if !uses_current {
                    func.recompute_uses();
                    uses_current = true;
                }
                let mut local = HashMap::<ValueId, usize>::default();
                for &bb in &loop_blocks {
                    func.for_each_block_operand(&func.blocks[bb.index()], |a| {
                        *local.entry(a).or_default() += 1;
                    });
                }
                if loop_defs.iter().any(|v| {
                    let uses = func.inst(*v).uses;
                    uses == u8::MAX || usize::from(uses) != local.get(v).copied().unwrap_or(0)
                }) { continue; }
            }

            site.expand(func, trip_count, guarded, &loop_blocks);
            stats.loops_unrolled += 1;
            unrolled_any = true;
            break;
        }
        if !unrolled_any {
            break;
        }
    }
}

/// Wave F3: Logarithmic Bounded-Trip Loop Unrolling/Peeling for unsigned `Div(r, Const(D))`
/// or `Shr(r, Const(S))` loops (e.g. `itoa::u64::fmt` `while remain > 999 { offset -= 4; remain /= 10000; }`).
///
/// Only triggers when:
/// 1. Simulating `cur_max = cur_max / D` (starting from the unsigned type's max or `ValueFact::UnsignedRange`)
///    proves a tight upper bound `2 <= max_iters <= 5`;
/// 2. The loop contains bounds-check cold traps (`cs.has_bounds_guard`) AND has a constant-initialized
///    auxiliary `BlockParam` (like `offset = 20`) whose peeling folds all bounds checks to constants!
///
/// Emits `max_iters` peeled copies preserving early-exit checks (`br cond_t ? body_t : exit`),
/// and replaces the final iteration's back-edge with an unconditional `Goto(exit)`, eliminating
/// the loop, all bounds checks, and unlocking 16-bit/32-bit `run_store_merge`!
pub(super) fn run_bounded_div_loop_unroll(
    func: &mut Function,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 140 {
        return;
    }
    for _pass in 0..4 {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let mut unrolled_any = false;

        for &header in &dom.rpo {
            let Some(mut site) = SpineLoop::read(func, &dom, &preds, header, UnrollKind::BoundedDivision)
            else {
                continue;
            };
            let SpineLoop { params, initial: pre_init_args, carried: back_args, body: cs, .. } = &site;
            let LoopTest { cond, exit: mut exit_t, continue_on_true: back_is_then } = site.test;
            if !cs.has_bounds_guard || cs.total_spine_insts == 0 || cs.total_spine_insts > 48 {
                continue;
            }

            // Match unsigned `cond` comparing `params[div_idx]` against a constant `limit`,
            // where `back_args[div_idx] = Div(params[div_idx], Const(D))` or `Shr(..., Const(S))`!
            let crec = func.inst(cond);
            if crec.op != Opcode::BinOp || crec.is_signed() {
                continue;
            }
            let cmp_op = decode_binop(crec.aux);
            if !matches!(
                cmp_op,
                BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Ne | BinaryOp::Eq
            ) {
                continue;
            }
            let find_div_iv = |cand_iv: ValueId, cand_lim: ValueId, iv_on_lhs: bool| {
                let p_iv = peel_ptr_copy(func, cand_iv);
                let div_idx = params.iter().position(|&p| p == p_iv)?;
                let lim_c = const_u64(func, cand_lim)?;
                let (bits, signed) = func.scalar_int_info(func.ty(params[div_idx]))?;
                if signed || bits == 0 || bits > 64 {
                    return None;
                }
                let next_rec = func.inst(peel_ptr_copy(func, back_args[div_idx]));
                if next_rec.op != Opcode::BinOp || next_rec.is_signed() {
                    return None;
                }
                if peel_ptr_copy(func, ValueId(next_rec.a)) != params[div_idx] {
                    return None;
                }
                let step_c = const_u64(func, ValueId(next_rec.b))?;
                let is_shr = match decode_binop(next_rec.aux) {
                    BinaryOp::Div if step_c >= 2 => false,
                    BinaryOp::Shr if step_c >= 1 && step_c < u64::from(bits) => true,
                    _ => return None,
                };
                let max_init = match func.fact(pre_init_args[div_idx]) {
                    ValueFact::Const(c) => c,
                    ValueFact::UnsignedRange { max, .. } => max,
                    _ => {
                        if bits == 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        }
                    }
                };
                // Simulate worst-case maximum iterations!
                let mut cur_max = max_init;
                let mut max_iters = 0u64;
                loop {
                    let (l, r) = if iv_on_lhs { (cur_max, lim_c) } else { (lim_c, cur_max) };
                    if !eval_unsigned_loop_cond(l, r, cmp_op, back_is_then) {
                        break;
                    }
                    cur_max = if is_shr { cur_max >> step_c } else { cur_max / step_c };
                    max_iters += 1;
                    if max_iters > 5 {
                        return None;
                    }
                }
                // Verify monotonicity: `eval(0, lim)` must be false so smaller values can't loop longer!
                let (l0, r0) = if iv_on_lhs { (0, lim_c) } else { (lim_c, 0) };
                if eval_unsigned_loop_cond(l0, r0, cmp_op, back_is_then) {
                    return None;
                }
                if (2..=5).contains(&max_iters) {
                    Some((div_idx, max_iters))
                } else {
                    None
                }
            };
            let Some((div_idx, max_iters)) =
                find_div_iv(ValueId(crec.a), ValueId(crec.b), true)
                    .or_else(|| find_div_iv(ValueId(crec.b), ValueId(crec.a), false))
            else {
                continue;
            };
            if cs.total_spine_insts * (max_iters as usize) > 240 {
                continue;
            }
            // Require at least one other `BlockParam` (e.g. `offset = 20`) to have a constant
            // initial value so peeling actually folds bounds checks to constants!
            let has_const_aux = params.iter().enumerate().any(|(pi, _)| {
                pi != div_idx && const_u64(func, pre_init_args[pi]).is_some()
            });
            if !has_const_aux {
                continue;
            }

            // Collect loop blocks and verify SSA / LCSSA safety for `exit_t.block`!
            let loop_blocks = site.blocks();
            let h_param_set: HashSet<_> = params.iter().copied().collect();
            let body_and_h_insts: HashSet<_> = site.insts().collect();
            let exit_sole_pred_is_header = preds[exit_t.block.index()]
                .iter()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .all(|&p| p == header);
            let mut ssa_safe = true;
            let mut lcssa_hps: Vec<ValueId> = Vec::new();
            for (bi, blk) in func.blocks.iter().enumerate() {
                let ob = BlockId(bi as u32);
                if loop_blocks.contains(&ob) {
                    continue;
                }
                let dom_by_exit = exit_sole_pred_is_header
                    && bi < dom.rpo_pos.len()
                    && dom.rpo_pos[bi] != u32::MAX
                    && dom.dominates(exit_t.block, ob);
                let check_op = |op: ValueId| {
                    if body_and_h_insts.contains(&op) {
                        ssa_safe = false;
                    } else if h_param_set.contains(&op) {
                        if dom_by_exit {
                            if !lcssa_hps.contains(&op) {
                                lcssa_hps.push(op);
                            }
                        } else {
                            ssa_safe = false;
                        }
                    }
                };
                func.for_each_block_operand(blk, check_op);
                if !ssa_safe {
                    break;
                }
            }
            if !ssa_safe {
                continue;
            }
            // Lift any externally-used `header.params` into `exit_t.block` BlockParams (LCSSA)!
            if !lcssa_hps.is_empty() {
                let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
                for &hp in &lcssa_hps {
                    let ep = func.add_block_param(exit_t.block, func.ty(hp));
                    func.facts_mut()[ep.index()] = func.fact(hp);
                    lcssa_map.insert(hp, ep);
                }
                exit_t.args = func.extend_edge_args(exit_t.args, &lcssa_hps);
                for bi in 0..func.blocks.len() {
                    let ob = BlockId(bi as u32);
                    if !loop_blocks.contains(&ob) {
                        remap_block_operands(func, ob, &lcssa_map);
                    }
                }
            }

            site.test.exit = exit_t;
            site.expand(func, max_iters, true, &loop_blocks);
            stats.loops_unrolled += 1;
            unrolled_any = true;
            break;
        }
        if !unrolled_any {
            break;
        }
    }
}

/// 4× Guarded Runtime Loop Unrolling (inspired by `forge-opt/src/runroll.rs`).
///
/// Matches counted/pointer-range single-block `do-while` self-loops (`iv_next = iv + step`,
/// `iv_next < limit` unsigned or `iv_next != limit` for `step == 1`) and emits a branchless
/// 4× fast loop guarded by `iv < limit && (limit - iv) >= 4 * step`, feeding the original
/// scalar tail loop for the remaining `0..3` iterations. Eliminates 3/4 of loop branches and
/// exposes `[base + iv + k*step]` addressing-mode displacement folding & 4-wide ILP!
pub(super) fn run_runtime_unroll_4x(
    func: &mut Function,
    runrolled_headers: &mut HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 100 {
        return;
    }
    let u64_ty = func.types.intern_int(kfrc_body::IntegerWidth::W64, false);
    let bool_ty = func.types.intern_bool();

    // Recompute DomTree/predecessors after each unrolled loop so newly inserted `fast_bb`
    // blocks never cause stale `dom.rpo_pos` indexing on a subsequent loop in the same function!
    for _pass in 0..4 {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let mut unrolled_any = false;
        for &bb in &dom.rpo {
            if bb == BlockId(0)
                || runrolled_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
            {
                continue;
            }
            let Some(shape) = SingleBlock::read(func, &dom, &preds, bb) else {
                continue;
            };
            let live_insts = &shape.body;
            let is_zero_cost_noop = |v: ValueId| -> bool {
                let r = func.inst(v);
                r.op == Opcode::Copy
                    || (r.op == Opcode::Cast
                        && matches!(
                            kfrc_cfg_ir::ir::decode_cast(r.aux),
                            kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                        ))
            };
            let has_simd = shape.has_simd(func);
            let non_noop_len = live_insts
                .iter()
                .filter(|&&v| !is_zero_cost_noop(v))
                .count();
            let unroll_factor: u64 = if has_simd { 2 } else { 4 };
            if (has_simd && (non_noop_len > 18 || live_insts.len() > 48))
                || (!has_simd && live_insts.len() > 22)
            {
                continue;
            }
            // Only unroll loops that access memory, had memory accesses promoted to scalars,
            // or have non-trivial bodies (`>= 8` insts) — tiny pure-arithmetic loops like `sum(0..n)`
            // are dependency-chain bound and would only bloat `.text` with a 3-block guard+tail!
            let has_mem_op = live_insts
                .iter()
                .any(|&v| matches!(func.inst(v).op, Opcode::Load | Opcode::Store));
            if !has_mem_op && !has_simd && stats.scalars_promoted == 0 && live_insts.len() < 8 {
                continue;
            }
            let defs = shape.defs();
            let Some((iv_idx, limit, step)) = shape.induction(func, &defs, 64) else {
                continue;
            };
            let Some(live_outs) = shape.latch.live_outs(func, &dom, &preds, &defs) else {
                continue;
            };
            let params = &shape.params;
            let back_args = &shape.carried;
            let cond = shape.latch.cond;
            let exit_t = shape.latch.lift(func, &live_outs);
            let guard = shape.guard(func, iv_idx, limit, step * unroll_factor, u64_ty, bool_ty);

            // Dedicated `fast_pre_bb` (`Goto(fast_bb)`) when `has_simd128` so `LoopXmmPlan` pins XMMs,
            // AND hosts `limit_fast = lim_u64_pre - step_k` (proven non-underflowing on the fast path!).
            let fast_pre_bb = func.new_block();
            func.blocks[fast_pre_bb.index()].loop_depth = func.blocks[guard.block.index()].loop_depth;
            func.blocks[fast_pre_bb.index()].is_cold = false;
            let limit_fast = func.emit_binop(fast_pre_bb, BinaryOp::Sub, guard.limit, guard.step, u64_ty);

            // Build `fast_bb` (`unroll_factor`x branchless unrolled loop) and `check_tail_bb`!
            let fast_bb = func.new_block();
            func.blocks[fast_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
            func.blocks[fast_bb.index()].is_cold = false;
            let mut fast_params = Vec::with_capacity(params.len());
            for &p in params {
                fast_params.push(func.add_block_param(fast_bb, func.ty(p)));
            }

            // The new latch replaces the branch, not uses of its condition as data.
            // Include live-outs just lifted to the exit edge, and do not rely on
            // use counts left over from before loop rotation or earlier unrolls.
            let mut carries_cond =
                back_args.contains(&cond) || func.edge_arg_slice(exit_t.args).contains(&cond);
            for &v in live_insts {
                func.for_each_operand(v, |arg| carries_cond |= arg == cond);
            }
            let mut cur_in: Vec<ValueId> = fast_params.clone();
            let mut iter_cur_in: Vec<Vec<ValueId>> = Vec::with_capacity(unroll_factor as usize + 1);
            iter_cur_in.push(cur_in.clone());
            let mut last_map: HashMap<ValueId, ValueId> = HashMap::default();
            for _iter in 0..unroll_factor {
                let mut map: HashMap<ValueId, ValueId> = HashMap::default();
                for (&p, &val) in params.iter().zip(&cur_in) {
                    map.insert(p, val);
                }
                for &iv in live_insts {
                    if iv == cond && !carries_cond {
                        continue;
                    }
                    let cloned = clone_inst_into_block(func, fast_bb, iv, &map);
                    map.insert(iv, cloned);
                }
                cur_in = back_args
                    .iter()
                    .map(|&a| *map.get(&a).unwrap_or(&a))
                    .collect();
                iter_cur_in.push(cur_in.clone());
                last_map = map;
            }

            // Wave F3: Reassociate 4-way wrapping `Add` reduction chains (`(((acc + x0) + x1) + x2) + x3`
            // -> `acc + ((x0 + x1) + (x2 + x3))`) to cut the loop-carried latency chain from 4 cycles to 1!
            if unroll_factor == 4 {
                for (pi, &acc_bp) in fast_params.iter().enumerate() {
                    if pi == iv_idx {
                        continue;
                    }
                    let a1 = iter_cur_in[1][pi];
                    let a2 = iter_cur_in[2][pi];
                    let a3 = iter_cur_in[3][pi];
                    let a4 = iter_cur_in[4][pi];
                    let extract_add_rhs = |f: &Function, v: ValueId, prev: ValueId| -> Option<ValueId> {
                        let r = f.inst(v);
                        if r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Add {
                            if ValueId(r.a) == prev {
                                Some(ValueId(r.b))
                            } else if ValueId(r.b) == prev {
                                Some(ValueId(r.a))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    if let (Some(x0), Some(x1), Some(x2), Some(x3)) = (
                        extract_add_rhs(func, a1, acc_bp),
                        extract_add_rhs(func, a2, a1),
                        extract_add_rhs(func, a3, a2),
                        extract_add_rhs(func, a4, a3),
                    ) && ![x0, x1, x2, x3].contains(&a1)
                        && ![x0, x1, x2, x3].contains(&a2)
                        && ![x0, x1, x2, x3].contains(&a3)
                        && func.scalar_int_info(func.ty(acc_bp)).is_some()
                    {
                        // Only this accumulator and the final sum on the exit edge
                        // are rewritten below. An edge can also observe a prefix
                        // (e.g. the value *before* the last iteration's addition).
                        let chain = [a1, a2, a3, a4];
                        if cur_in.iter().enumerate().any(|(i, v)| i != pi && chain.contains(v))
                            || func.edge_arg_slice(exit_t.args).iter().any(|arg| {
                                last_map.get(arg).is_some_and(|v| chain[..3].contains(v))
                            })
                        {
                            continue;
                        }
                        let mut chain_only = true;
                        for &fv in &func.blocks[fast_bb.index()].insts {
                            if fv == a2 || fv == a3 || fv == a4 || func.inst(fv).is_dead() {
                                continue;
                            }
                            func.for_each_operand(fv, |op| {
                                if chain.contains(&op) {
                                    chain_only = false;
                                }
                            });
                        }
                        if chain_only {
                            let acc_ty = func.ty(acc_bp);
                            let add_aux = kfrc_cfg_ir::ir::encode_binop(BinaryOp::Add);
                            let s01 = func.emit(
                                fast_bb,
                                InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, x0.0, x1.0),
                                acc_ty,
                            );
                            let s23 = func.emit(
                                fast_bb,
                                InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, x2.0, x3.0),
                                acc_ty,
                            );
                            let s0123 = func.emit(
                                fast_bb,
                                InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, s01.0, s23.0),
                                acc_ty,
                            );
                            let a4_new = func.emit(
                                fast_bb,
                                InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, acc_bp.0, s0123.0),
                                acc_ty,
                            );
                            func.insts_mut()[a1.index()].mark_dead();
                            func.insts_mut()[a2.index()].mark_dead();
                            func.insts_mut()[a3.index()].mark_dead();
                            func.insts_mut()[a4.index()].mark_dead();
                            cur_in[pi] = a4_new;
                            for v_mut in last_map.values_mut() {
                                if *v_mut == a4 {
                                    *v_mut = a4_new;
                                }
                            }
                        }
                    }
                }
            }

            // At end of `fast_bb`: check `(u64)iv_k <= limit_fast` (single `cmp + jbe`, zero `sub`!).
            let iv4 = cur_in[iv_idx];
            let iv4_u64_fast = as_word(func, fast_bb, iv4, u64_ty);
            let again4 = func.emit_binop(fast_bb, BinaryOp::Le, iv4_u64_fast, limit_fast, bool_ty);

            // `check_tail_bb` (sole pred = `fast_bb`): pass `cur_in` via `BlockParam`s on `check_tail_bb`
            // so `fast_bb`'s exit edge carries all 16B SIMD accumulators as explicit exit-edge args,
            // enabling `LoopXmmPlan` to sink cross-domain `movq`/`movhlps` unpacks completely out of `fast_bb`!
            let check_tail_bb = func.new_block();
            func.blocks[check_tail_bb.index()].loop_depth =
                func.blocks[bb.index()].loop_depth.saturating_sub(1);
            func.blocks[check_tail_bb.index()].is_cold = false;
            let mut check_tail_params = Vec::with_capacity(cur_in.len());
            let mut tail_val_map: HashMap<ValueId, ValueId> = HashMap::default();
            for &cv in &cur_in {
                let tp = func.add_block_param(check_tail_bb, func.ty(cv));
                check_tail_params.push(tp);
                tail_val_map.insert(cv, tp);
            }
            let iv4_tail_param = check_tail_params[iv_idx];
            let iv4_u64_tail = as_word(func, check_tail_bb, iv4_tail_param, u64_ty);
            let lim_u64_tail = as_word(func, check_tail_bb, limit, u64_ty);
            let need_tail =
                func.emit_binop(check_tail_bb, BinaryOp::Lt, iv4_u64_tail, lim_u64_tail, bool_ty);
            let tail_args = func.push_edge_args(&check_tail_params);
            let exit_args3 = func.clone_edge_args(exit_t.args, |v| {
                let from_fast = *last_map.get(&v).unwrap_or(&v);
                *tail_val_map.get(&from_fast).unwrap_or(&from_fast)
            });
            func.blocks[check_tail_bb.index()].term = Terminator::branch(
                need_tail,
                JumpTarget::new(bb, tail_args),
                JumpTarget::new(exit_t.block, exit_args3),
            );

            let fast_back_args = func.push_edge_args(&cur_in);
            let fast_exit_args = func.push_edge_args(&cur_in);
            func.blocks[fast_bb.index()].term = Terminator::branch(
                again4,
                JumpTarget::new(fast_bb, fast_back_args),
                JumpTarget::new(check_tail_bb, fast_exit_args),
            );

            let pre_fast_args = func.push_edge_args(&shape.initial);
            func.blocks[fast_pre_bb.index()].term =
                Terminator::Goto(JumpTarget::new(fast_bb, pre_fast_args));
            shape.connect(func, guard, fast_pre_bb);

            runrolled_headers.insert(bb);
            runrolled_headers.insert(fast_bb);
            stats.loops_runrolled += 1;
            unrolled_any = true;
            break;
        }
        if !unrolled_any {
            break;
        }
    }
}

