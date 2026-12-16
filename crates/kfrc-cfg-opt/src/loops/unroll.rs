use super::*;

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
    let candidates: Vec<BlockId> = dom.rpo.clone();
    for bb in candidates {
        if bb == BlockId(0) || func.blocks[bb.index()].is_cold || skip_headers.contains(&bb) {
            continue;
        }
        let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let (back_t, exit_t, back_is_then) = if then_t.block == bb && else_t.block != bb {
            (then_t, else_t, true)
        } else if else_t.block == bb && then_t.block != bb {
            (else_t, then_t, false)
        } else {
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
        let params = func.blocks[bb.index()].params.clone();
        let back_args = func.edge_arg_slice(back_t.args).to_vec();
        if back_args.len() != params.len() {
            continue;
        }

        // Verify no value defined in `bb` (param or inst) is referenced directly in any other block.
        let mut bb_defs: HashSet<ValueId> = HashSet::default();
        for &p in &params {
            bb_defs.insert(p);
        }
        for &iv in &live_insts {
            bb_defs.insert(iv);
        }
        let mut escapes_dom = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            let ob = BlockId(bi as u32);
            if ob == bb {
                continue;
            }
            for &iv in &blk.insts {
                if func.inst(iv).is_dead() {
                    continue;
                }
                func.for_each_operand(iv, |op| {
                    if bb_defs.contains(&op) {
                        escapes_dom = true;
                    }
                });
            }
            check_term_operands(func, ob, |op| {
                if bb_defs.contains(&op) {
                    escapes_dom = true;
                }
            });
            if escapes_dom {
                break;
            }
        }
        if escapes_dom {
            continue;
        }

        // Clone `bb` into `bb2` with ZERO block parameters on `bb2` (`bb` is `bb2`'s sole
        // predecessor, so mapping `params[i] -> back_args[i]` directly eliminates ALL
        // cross-iteration `ParallelCopy` overhead between iter 1 and iter 2!).
        let bb2 = func.new_block();
        func.blocks[bb2.index()].loop_depth = func.blocks[bb.index()].loop_depth;
        func.blocks[bb2.index()].is_cold = false;
        let mut map2: HashMap<ValueId, ValueId> = HashMap::default();
        for (&p, &ba) in params.iter().zip(&back_args) {
            map2.insert(p, ba);
        }
        for &iv in &live_insts {
            let cloned = clone_inst_into_block(func, bb2, iv, &map2);
            map2.insert(iv, cloned);
        }
        let cond2 = *map2.get(&cond).unwrap_or(&cond);
        let back_args2: Vec<ValueId> = back_args
            .iter()
            .map(|&a| *map2.get(&a).unwrap_or(&a))
            .collect();
        let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
        let exit_args2 = if exit_args_orig.is_empty() {
            RangeU32::EMPTY
        } else {
            let mapped: Vec<ValueId> = exit_args_orig
                .iter()
                .map(|&a| *map2.get(&a).unwrap_or(&a))
                .collect();
            func.push_edge_args(&mapped)
        };
        let bb2_back = JumpTarget {
            block: bb,
            args: func.push_edge_args(&back_args2),
        };
        let bb2_exit = JumpTarget {
            block: exit_t.block,
            args: exit_args2,
        };
        func.blocks[bb2.index()].term = if back_is_then {
            Terminator::Branch {
                cond: cond2,
                then_target: bb2_back,
                else_target: bb2_exit,
            }
        } else {
            Terminator::Branch {
                cond: cond2,
                then_target: bb2_exit,
                else_target: bb2_back,
            }
        };
        let bb_to_bb2 = JumpTarget {
            block: bb2,
            args: RangeU32::EMPTY,
        };
        func.blocks[bb.index()].term = if back_is_then {
            Terminator::Branch {
                cond,
                then_target: bb_to_bb2,
                else_target: exit_t,
            }
        } else {
            Terminator::Branch {
                cond,
                then_target: exit_t,
                else_target: bb_to_bb2,
            }
        };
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

use super::cloner::ColdTrapSpine;

pub(super) fn collect_cold_trap_spine(
    func: &Function,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    first_bb: BlockId,
    header: BlockId,
    max_spine_blocks: usize,
) -> Option<ColdTrapSpine> {
    super::cloner::LoopSpineCloner::collect_spine(func, dom, preds, first_bb, header, max_spine_blocks, None)
}

pub(super) fn clone_spine_iteration(
    func: &mut Function,
    cs: &ColdTrapSpine,
    entry_bb: BlockId,
    skip_latch_inst: Option<ValueId>,
    map: HashMap<ValueId, ValueId>,
) -> (BlockId, HashMap<ValueId, ValueId>) {
    super::cloner::LoopSpineCloner::clone_iteration(func, cs, entry_bb, skip_latch_inst, map)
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
                        let rpreds: Vec<BlockId> = preds[bi]
                            .iter()
                            .copied()
                            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                            .collect();
                        if rpreds.len() == 1 {
                            let pbb = rpreds[0];
                            let mut edge_arg = None;
                            let mut ambiguous = false;
                            func.blocks[pbb.index()].term.for_each_target(|t| {
                                if t.block == BlockId(bi as u32)
                                    && let Some(&a) = func.edge_arg_slice(t.args).get(pi)
                                {
                                    ambiguous |= edge_arg.is_some_and(|prev| prev != a);
                                    edge_arg = Some(a);
                                }
                            });
                            if let Some(a) = edge_arg.filter(|_| !ambiguous) {
                                v = a;
                                continue;
                            }
                        }
                    }
                }
                break;
            }
            peel_ptr_copy(func, v)
        };

        for header in dom.rpo.clone() {
            if header == BlockId(0) || func.blocks[header.index()].is_cold {
                continue;
            }
            let h_pos = dom.rpo_pos[header.index()];
            let mut outside_preds = Vec::new();
            let mut back_preds = Vec::new();
            for &p in &preds[header.index()] {
                if dom.rpo_pos[p.index()] == u32::MAX {
                    continue;
                }
                if dom.rpo_pos[p.index()] >= h_pos {
                    back_preds.push(p);
                } else {
                    outside_preds.push(p);
                }
            }
            if back_preds.len() != 1 || outside_preds.len() != 1 {
                continue;
            }
            let preheader = outside_preds[0];
            let pre_init_args = match func.blocks[preheader.index()].term {
                Terminator::Goto(t) if t.block == header => func.edge_arg_slice(t.args).to_vec(),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if then_target.block == header && else_target.block != header => {
                    func.edge_arg_slice(then_target.args).to_vec()
                }
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if else_target.block == header && then_target.block != header => {
                    func.edge_arg_slice(else_target.args).to_vec()
                }
                _ => continue,
            };
            let params = func.blocks[header.index()].params.clone();
            if pre_init_args.len() != params.len() || params.is_empty() {
                continue;
            }

            // Detect either:
            // (A) Bottom-tested `do-while` spine starting at `header` -> ... -> `latch(Branch -> header | exit)`
            // (B) Top-tested `while` spine: `header(Branch -> body0 | exit)` -> ... -> `latch(Goto -> header)`
            let mut top_tested = false;
            let mut latch_exit = None;
            let tests_param = |b: BlockId| {
                let Terminator::Branch { cond, .. } = func.blocks[b.index()].term else { return false };
                let r = func.inst(cond);
                r.op == Opcode::BinOp && [ValueId(r.a), ValueId(r.b)].iter()
                    .any(|v| params.contains(&peel_ptr_copy(func, *v)))
            };
            let (cond, back_t, exit_t, back_is_then, cs, header_live) =
                if let Some(cs) = super::cloner::LoopSpineCloner::collect_spine(func, &dom, &preds, header, header, 8, Some(back_preds[0]))
                    && let Some(&latch) = cs.spine.last()
                    && !(latch != header && tests_param(header))
                    && let Terminator::Branch {
                        cond,
                        then_target,
                        else_target,
                    } = func.blocks[latch.index()].term
                    && (then_target.block == header || else_target.block == header)
                    && then_target.block != else_target.block
                {
                    let (bt, et, bit) = if then_target.block == header {
                        (then_target, else_target, true)
                    } else {
                        (else_target, then_target, false)
                    };
                    (cond, bt, et, bit, cs, Vec::new())
                } else if let Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } = func.blocks[header.index()].term
                    && then_target.block != else_target.block
                {
                    let h_live: Vec<ValueId> = func.blocks[header.index()]
                        .insts
                        .iter()
                        .copied()
                        .filter(|&v| !func.inst(v).is_dead())
                        .collect();
                    if h_live.len() > 6
                        || !h_live.iter().all(|&v| {
                            let r = func.inst(v);
                            (r.op.is_pure_for_gvn() || r.op == Opcode::Copy) && !r.is_pinned()
                        })
                    {
                        continue;
                    }
                    let try_arm = |body_t: JumpTarget, exit_t: JumpTarget, bit: bool| {
                        if !body_t.args.is_empty() || !func.blocks[body_t.block.index()].params.is_empty() {
                            return None;
                        }
                        let rpreds: Vec<BlockId> = preds[body_t.block.index()]
                            .iter()
                            .copied()
                            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                            .collect();
                        if rpreds.len() != 1 || rpreds[0] != header {
                            return None;
                        }
                        let cs = super::cloner::LoopSpineCloner::collect_spine(func, &dom, &preds, body_t.block, header, 8, Some(back_preds[0]))?;
                        let &latch = cs.spine.last()?;
                        let (bt, side) = match func.blocks[latch.index()].term {
                            Terminator::Goto(bt) => (bt, None),
                            Terminator::Branch { cond, then_target, else_target } if then_target.block == header && else_target.block != header =>
                                (then_target, Some((cond, else_target, true))),
                            Terminator::Branch { cond, then_target, else_target } if else_target.block == header && then_target.block != header =>
                                (else_target, Some((cond, then_target, false))),
                            _ => return None,
                        };
                        if bt.block != header { return None; }
                        Some(((cond, bt, exit_t, bit, cs, h_live.clone()), side))
                    };
                    if let Some((res, side)) = try_arm(then_target, else_target, true)
                        .or_else(|| try_arm(else_target, then_target, false))
                    {
                        top_tested = true;
                        latch_exit = side;
                        res
                    } else {
                        continue;
                    }
                } else {
                    continue;
                };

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
            let back_args = func.edge_arg_slice(back_t.args).to_vec();
            if back_args.len() != params.len() {
                continue;
            }

            let mut loop_blocks: HashSet<BlockId> = HashSet::default();
            loop_blocks.insert(header);
            for &sb in &cs.spine {
                loop_blocks.insert(sb);
            }
            for cb in cs.cloned_exits() {
                loop_blocks.insert(cb);
            }
            let mut loop_defs: HashSet<ValueId> = HashSet::default();
            for &p in &params {
                loop_defs.insert(p);
            }
            for &hv in &header_live {
                loop_defs.insert(hv);
            }
            for list in &cs.spine_insts {
                for &iv in list {
                    loop_defs.insert(iv);
                }
            }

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

            if cs.shared_exits() || guarded || latch_exit.is_some() {
                // An implicit SSA live-out cannot be replaced by the last clone:
                // an early edge might leave a different iteration. Count local uses,
                // including edge arguments, and reject any unaccounted external use.
                if !uses_current {
                    func.recompute_uses();
                    uses_current = true;
                }
                let mut local = HashMap::<ValueId, usize>::default();
                for &bb in &loop_blocks {
                    let mut visit = |a| { *local.entry(a).or_default() += 1; };
                    for &v in &func.blocks[bb.index()].insts {
                        if !func.inst(v).is_dead() { func.for_each_operand(v, &mut visit); }
                    }
                    check_term_operands(func, bb, visit);
                }
                if loop_defs.iter().any(|v| {
                    let uses = func.inst(*v).uses;
                    uses == u8::MAX || usize::from(uses) != local.get(v).copied().unwrap_or(0)
                }) { continue; }
            }

            // Full unroll starting directly in `header`!
            let orig_n_blocks = func.blocks.len();
            let old_header_insts = std::mem::take(&mut func.blocks[header.index()].insts);
            let mut cur_in: Vec<ValueId> = params.clone();
            let mut cur_entry_bb = header;
            let mut last_map: HashMap<ValueId, ValueId> = HashMap::default();
            let skip_latch_cond: Option<ValueId> = None;

            for iter in 0..trip_count {
                let mut map: HashMap<ValueId, ValueId> = HashMap::default();
                for (&p, &val) in params.iter().zip(&cur_in) {
                    map.insert(p, val);
                }
                if top_tested {
                    for &hv in &header_live {
                        let cloned = clone_inst_into_block(func, cur_entry_bb, hv, &map);
                        map.insert(hv, cloned);
                    }
                }
                if guarded {
                    let body = func.new_block();
                    func.blocks[body.index()].loop_depth = func.blocks[header.index()].loop_depth.saturating_sub(1);
                    let args: Vec<_> = func.edge_arg_slice(exit_t.args).iter()
                        .map(|a| *map.get(a).unwrap_or(a)).collect();
                    let leave = JumpTarget { block: exit_t.block, args: func.push_edge_args(&args) };
                    let enter = JumpTarget { block: body, args: RangeU32::EMPTY };
                    let (then_target, else_target) = if back_is_then { (enter, leave) } else { (leave, enter) };
                    func.blocks[cur_entry_bb.index()].term = Terminator::Branch {
                        cond: *map.get(&cond).unwrap_or(&cond), then_target, else_target,
                    };
                    cur_entry_bb = body;
                }
                let (latch_bb, iter_map) =
                    clone_spine_iteration(func, &cs, cur_entry_bb, skip_latch_cond, map);
                let latch_bb = if let Some((side_cond, side, next_is_then)) = latch_exit {
                    let next = func.new_block();
                    func.blocks[next.index()].loop_depth = func.blocks[header.index()].loop_depth.saturating_sub(1);
                    let args: Vec<_> = func.edge_arg_slice(side.args).iter()
                        .map(|v| *iter_map.get(v).unwrap_or(v)).collect();
                    let side = JumpTarget { block: side.block, args: func.push_edge_args(&args) };
                    let next_t = JumpTarget { block: next, args: RangeU32::EMPTY };
                    let (then_target, else_target) = if next_is_then { (next_t, side) } else { (side, next_t) };
                    func.blocks[latch_bb.index()].term = Terminator::Branch {
                        cond: *iter_map.get(&side_cond).unwrap_or(&side_cond),
                        then_target, else_target,
                    };
                    next
                } else { latch_bb };
                cur_in = back_args
                    .iter()
                    .map(|&a| *iter_map.get(&a).unwrap_or(&a))
                    .collect();
                last_map = iter_map;
                if iter + 1 < trip_count {
                    if cs.spine.len() == 1 {
                        // Single-block spine: keep appending directly into `header`!
                        cur_entry_bb = latch_bb;
                    } else {
                        let next_iter_bb = func.new_block();
                        func.blocks[next_iter_bb.index()].loop_depth =
                            func.blocks[header.index()].loop_depth.saturating_sub(1);
                        func.blocks[next_iter_bb.index()].is_cold = false;
                        func.blocks[latch_bb.index()].term = Terminator::Goto(JumpTarget {
                            block: next_iter_bb,
                            args: RangeU32::EMPTY,
                        });
                        cur_entry_bb = next_iter_bb;
                    }
                } else {
                    cur_entry_bb = latch_bb;
                }
            }

            // Build exit remap BEFORE marking `old_header_insts` dead:
            let mut exit_remap = last_map;
            if top_tested {
                for (&p, &final_v) in params.iter().zip(&cur_in) {
                    exit_remap.insert(p, final_v);
                }
                for &hv in &header_live {
                    let cloned = clone_inst_into_block(func, cur_entry_bb, hv, &exit_remap);
                    exit_remap.insert(hv, cloned);
                }
            }

            // Mark original header & old spine instructions dead (old spine blocks become unreachable).
            for ov in old_header_insts {
                func.insts_mut()[ov.index()].mark_dead();
            }
            for &sb in &cs.spine {
                if sb != header {
                    for &ov in &func.blocks[sb.index()].insts {
                        func.inst_table.get_mut(ov).mark_dead();
                    }
                    func.blocks[sb.index()].insts.clear();
                    func.blocks[sb.index()].term = Terminator::Unreachable;
                }
            }
            for cb in cs.cloned_exits() {
                for &ov in &func.blocks[cb.index()].insts {
                    func.inst_table.get_mut(ov).mark_dead();
                }
                func.blocks[cb.index()].insts.clear();
                func.blocks[cb.index()].term = Terminator::Unreachable;
            }
            let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
            let new_exit_args = if exit_args_orig.is_empty() {
                RangeU32::EMPTY
            } else {
                let mapped: Vec<ValueId> = exit_args_orig
                    .iter()
                    .map(|&a| *exit_remap.get(&a).unwrap_or(&a))
                    .collect();
                func.push_edge_args(&mapped)
            };
            func.blocks[cur_entry_bb.index()].term = Terminator::Goto(JumpTarget {
                block: exit_t.block,
                args: new_exit_args,
            });
            for bi in 0..orig_n_blocks {
                let ob = BlockId(bi as u32);
                if !loop_blocks.contains(&ob) && ob != cur_entry_bb {
                    remap_block_operands(func, ob, &exit_remap);
                }
            }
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

        for header in dom.rpo.clone() {
            if header == BlockId(0) || func.blocks[header.index()].is_cold {
                continue;
            }
            let h_pos = dom.rpo_pos[header.index()];
            let mut outside_preds = Vec::new();
            let mut back_preds = Vec::new();
            for &p in &preds[header.index()] {
                if dom.rpo_pos[p.index()] == u32::MAX {
                    continue;
                }
                if dom.rpo_pos[p.index()] >= h_pos {
                    back_preds.push(p);
                } else {
                    outside_preds.push(p);
                }
            }
            if back_preds.len() != 1 || outside_preds.len() != 1 {
                continue;
            }
            let preheader = outside_preds[0];
            let pre_init_args = match func.blocks[preheader.index()].term {
                Terminator::Goto(t) if t.block == header => func.edge_arg_slice(t.args).to_vec(),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if then_target.block == header && else_target.block != header => {
                    func.edge_arg_slice(then_target.args).to_vec()
                }
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if else_target.block == header && then_target.block != header => {
                    func.edge_arg_slice(else_target.args).to_vec()
                }
                _ => continue,
            };
            let params = func.blocks[header.index()].params.clone();
            if pre_init_args.len() != params.len() || params.len() < 2 {
                continue;
            }
            // Match top-tested `header(cond) -> body_0 -> ... -> latch(Goto(header))`.
            let Terminator::Branch {
                cond,
                then_target,
                else_target,
            } = func.blocks[header.index()].term
            else {
                continue;
            };
            if then_target.block == else_target.block {
                continue;
            }
            let h_live: Vec<ValueId> = func.blocks[header.index()]
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if h_live.len() > 6
                || !h_live.iter().all(|&v| {
                    let r = func.inst(v);
                    (r.op.is_pure_for_gvn() || r.op == Opcode::Copy) && !r.is_pinned()
                })
            {
                continue;
            }
            let try_arm = |body_t: JumpTarget, exit_t: JumpTarget, bit: bool| {
                if !body_t.args.is_empty() || !func.blocks[body_t.block.index()].params.is_empty() {
                    return None;
                }
                let rpreds: Vec<BlockId> = preds[body_t.block.index()]
                    .iter()
                    .copied()
                    .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                    .collect();
                if rpreds.len() != 1 || rpreds[0] != header {
                    return None;
                }
                let cs = collect_cold_trap_spine(func, &dom, &preds, body_t.block, header, 8)?;
                let &latch = cs.spine.last()?;
                let Terminator::Goto(bt) = func.blocks[latch.index()].term else {
                    return None;
                };
                if bt.block != header {
                    return None;
                }
                Some((bt, exit_t, bit, cs))
            };
            let Some((back_t, mut exit_t, back_is_then, cs)) =
                try_arm(then_target, else_target, true)
                    .or_else(|| try_arm(else_target, then_target, false))
            else {
                continue;
            };
            if !cs.has_bounds_guard || cs.total_spine_insts == 0 || cs.total_spine_insts > 48 {
                continue;
            }
            let back_args = func.edge_arg_slice(back_t.args).to_vec();
            if back_args.len() != params.len() {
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
            let mut loop_blocks: HashSet<BlockId> = HashSet::default();
            loop_blocks.insert(header);
            for &sb in &cs.spine {
                loop_blocks.insert(sb);
            }
            for cb in cs.cloned_exits() {
                loop_blocks.insert(cb);
            }
            let h_param_set: HashSet<ValueId> = params.iter().copied().collect();
            let mut body_and_h_insts: HashSet<ValueId> = HashSet::default();
            for &hv in &h_live {
                body_and_h_insts.insert(hv);
            }
            for list in &cs.spine_insts {
                for &iv in list {
                    body_and_h_insts.insert(iv);
                }
            }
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
                let mut check_op = |op: ValueId| {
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
                for &iv in &blk.insts {
                    if !func.inst(iv).is_dead() {
                        func.for_each_operand(iv, &mut check_op);
                    }
                }
                check_term_operands(func, ob, &mut check_op);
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
                let mut new_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
                for &hp in &lcssa_hps {
                    let ep = func.add_block_param(exit_t.block, func.ty(hp));
                    func.facts_mut()[ep.index()] = func.fact(hp);
                    lcssa_map.insert(hp, ep);
                    new_exit_args.push(hp);
                }
                exit_t.args = func.push_edge_args(&new_exit_args);
                for bi in 0..func.blocks.len() {
                    let ob = BlockId(bi as u32);
                    if !loop_blocks.contains(&ob) {
                        remap_block_operands(func, ob, &lcssa_map);
                    }
                }
            }

            // Unroll `max_iters` peeled copies:
            //   hdr_0 (== header): br cond_0 ? body_0 : exit(args_0)
            //   body_0 -> ... -> latch_0 -> hdr_1
            //   ...
            //   hdr_{k-1}: br cond_{k-1} ? body_{k-1} : exit(args_{k-1})
            //   body_{k-1} -> ... -> latch_{k-1} -> Goto(exit(args_k))
            let orig_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
            let old_header_insts = std::mem::take(&mut func.blocks[header.index()].insts);
            let outer_depth = func.blocks[header.index()].loop_depth.saturating_sub(1);
            let mut cur_in: Vec<ValueId> = params.clone();
            let mut cur_hdr_bb = header;

            for iter in 0..max_iters {
                let mut hdr_map: HashMap<ValueId, ValueId> = HashMap::default();
                for (&p, &val) in params.iter().zip(&cur_in) {
                    hdr_map.insert(p, val);
                }
                for &hv in &h_live {
                    let cloned = clone_inst_into_block(func, cur_hdr_bb, hv, &hdr_map);
                    hdr_map.insert(hv, cloned);
                }
                let iter_cond = *hdr_map.get(&cond).unwrap_or(&cond);
                let body_entry = func.new_block();
                func.blocks[body_entry.index()].loop_depth = outer_depth;
                func.blocks[body_entry.index()].is_cold = false;
                let iter_exit_args = if orig_exit_args.is_empty() {
                    RangeU32::EMPTY
                } else {
                    let mapped: Vec<ValueId> = orig_exit_args
                        .iter()
                        .map(|&a| *hdr_map.get(&a).unwrap_or(&a))
                        .collect();
                    func.push_edge_args(&mapped)
                };
                let body_t = JumpTarget {
                    block: body_entry,
                    args: RangeU32::EMPTY,
                };
                let iter_exit_t = JumpTarget {
                    block: exit_t.block,
                    args: iter_exit_args,
                };
                func.blocks[cur_hdr_bb.index()].term = if back_is_then {
                    Terminator::Branch {
                        cond: iter_cond,
                        then_target: body_t,
                        else_target: iter_exit_t,
                    }
                } else {
                    Terminator::Branch {
                        cond: iter_cond,
                        then_target: iter_exit_t,
                        else_target: body_t,
                    }
                };

                let (latch_bb, body_map) =
                    clone_spine_iteration(func, &cs, body_entry, None, hdr_map);
                cur_in = back_args
                    .iter()
                    .map(|&a| *body_map.get(&a).unwrap_or(&a))
                    .collect();

                if iter + 1 < max_iters {
                    let next_hdr = func.new_block();
                    func.blocks[next_hdr.index()].loop_depth = outer_depth;
                    func.blocks[next_hdr.index()].is_cold = false;
                    func.blocks[latch_bb.index()].term = Terminator::Goto(JumpTarget {
                        block: next_hdr,
                        args: RangeU32::EMPTY,
                    });
                    cur_hdr_bb = next_hdr;
                } else {
                    // Final iteration: `cur_max` proved loop condition CANNOT hold again -> exit unconditionally!
                    let mut final_map: HashMap<ValueId, ValueId> = HashMap::default();
                    for (&p, &val) in params.iter().zip(&cur_in) {
                        final_map.insert(p, val);
                    }
                    let final_exit_args = if orig_exit_args.is_empty() {
                        RangeU32::EMPTY
                    } else {
                        let mapped: Vec<ValueId> = orig_exit_args
                            .iter()
                            .map(|&a| *final_map.get(&a).unwrap_or(&a))
                            .collect();
                        func.push_edge_args(&mapped)
                    };
                    func.blocks[latch_bb.index()].term = Terminator::Goto(JumpTarget {
                        block: exit_t.block,
                        args: final_exit_args,
                    });
                }
            }

            // Clean up original loop blocks (all now unreachable).
            for ov in old_header_insts {
                func.insts_mut()[ov.index()].mark_dead();
            }
            for &sb in &cs.spine {
                for &ov in &func.blocks[sb.index()].insts {
                    func.inst_table.get_mut(ov).mark_dead();
                }
                func.blocks[sb.index()].insts.clear();
                func.blocks[sb.index()].term = Terminator::Unreachable;
            }
            for cb in cs.cloned_exits() {
                for &ov in &func.blocks[cb.index()].insts {
                    func.inst_table.get_mut(ov).mark_dead();
                }
                func.blocks[cb.index()].insts.clear();
                func.blocks[cb.index()].term = Terminator::Unreachable;
            }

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
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = func.types.intern(
        TypeShape::Bool,
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );

    // Recompute DomTree/predecessors after each unrolled loop so newly inserted `fast_bb`
    // blocks never cause stale `dom.rpo_pos` indexing on a subsequent loop in the same function!
    for _pass in 0..4 {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let mut unrolled_any = false;
        let candidates: Vec<BlockId> = dom.rpo.clone();
        for bb in candidates {
            if bb == BlockId(0)
                || runrolled_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
            {
                continue;
            }
        let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let (back_t, exit_t, back_is_then) = if then_t.block == bb && else_t.block != bb {
            (then_t, else_t, true)
        } else if else_t.block == bb && then_t.block != bb {
            (else_t, then_t, false)
        } else {
            continue;
        };

        // Require unique outside preheader with `Goto(bb)` so guard insertion is zero-phi clean.
        let outside_preds: Vec<BlockId> = preds[bb.index()]
            .iter()
            .copied()
            .filter(|&p| p != bb && dom.rpo_pos[p.index()] != u32::MAX)
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        let pre_init_args = match func.blocks[preheader.index()].term {
            Terminator::Goto(t) if t.block == bb => func.edge_arg_slice(t.args).to_vec(),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } if then_target.block == bb && else_target.block != bb => {
                func.edge_arg_slice(then_target.args).to_vec()
            }
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } if else_target.block == bb && then_target.block != bb => {
                func.edge_arg_slice(else_target.args).to_vec()
            }
            _ => continue,
        };

        let live_insts: Vec<ValueId> = func.blocks[bb.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        let is_zero_cost_noop = |v: ValueId| -> bool {
            let r = func.inst(v);
            r.op == Opcode::Copy
                || (r.op == Opcode::Cast
                    && matches!(
                        kfrc_cfg_ir::ir::decode_cast(r.aux),
                        kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                    ))
        };
        let has_simd = live_insts.iter().any(|&v| {
            matches!(
                func.inst(v).op,
                Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3
            )
        });
        let non_noop_len = live_insts
            .iter()
            .filter(|&&v| !is_zero_cost_noop(v))
            .count();
        let unroll_factor: u64 = if has_simd { 2 } else { 4 };
        if live_insts.is_empty()
            || (has_simd && (non_noop_len > 18 || live_insts.len() > 48))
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
                    | Opcode::BoundsCheck
            )
        });
        if !all_unrollable {
            continue;
        }

        let params = func.blocks[bb.index()].params.clone();
        let back_args = func.edge_arg_slice(back_t.args).to_vec();
        if back_args.len() != params.len() || pre_init_args.len() != params.len() {
            continue;
        }

        // Collect all defs inside `bb` and find any live-out `bb_defs` used in blocks outside `bb`.
        // If `exit_t.block` has `bb` as its sole predecessor and dominates all external uses
        // (standard LCSSA condition for single-exit loops!), we lift those live-outs into
        // `BlockParam`s on `exit_t.block` so both `fast_bb` and scalar tail `bb` merge cleanly!
        let mut bb_defs: HashSet<ValueId> = HashSet::default();
        for &p in &params {
            bb_defs.insert(p);
        }
        for &iv in &live_insts {
            bb_defs.insert(iv);
        }
        let mut live_out_order: Vec<ValueId> = Vec::new();
        let mut live_out_seen: HashSet<ValueId> = HashSet::default();
        let mut escapes_non_exit = false;
        let exit_sole_pred_is_bb = preds[exit_t.block.index()]
            .iter()
            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
            .all(|&p| p == bb);
        for (bi, blk) in func.blocks.iter().enumerate() {
            let ob = BlockId(bi as u32);
            if ob == bb || bi >= dom.rpo_pos.len() || dom.rpo_pos[bi] == u32::MAX {
                continue;
            }
            let ob_dom_by_exit = exit_sole_pred_is_bb && dom.dominates(exit_t.block, ob);
            let mut record_use = |op: ValueId| {
                if bb_defs.contains(&op) {
                    if !ob_dom_by_exit {
                        escapes_non_exit = true;
                    } else if live_out_seen.insert(op) {
                        live_out_order.push(op);
                    }
                }
            };
            for &iv in &blk.insts {
                if func.inst(iv).is_dead() {
                    continue;
                }
                func.for_each_operand(iv, &mut record_use);
            }
            check_term_operands(func, ob, &mut record_use);
            if escapes_non_exit {
                break;
            }
        }
        if escapes_non_exit {
            continue;
        }

        // Pattern-match counted/pointer induction:
        // - `back_is_then`: `(iv_next < limit)` unsigned 64-bit, or `(iv_next != limit)` with `step == 1`
        // - `!back_is_then`: `(iv_next == limit)` with `step == 1` (e.g. `slice::Iter::next`)
        let crec = func.inst(cond);
        if crec.op != Opcode::BinOp || crec.is_signed() {
            continue;
        }
        let cmp_op = decode_binop(crec.aux);
        let valid_cmp = (back_is_then && matches!(cmp_op, BinaryOp::Lt | BinaryOp::Ne))
            || (!back_is_then && cmp_op == BinaryOp::Eq);
        if !valid_cmp {
            continue;
        }
        let is_8b_addr_or_u64 = |ty: kfrc_body::TyId| -> bool {
            func.scalar_int_info(ty) == Some((64, false))
                || (func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                    && !matches!(func.types.shape(ty), TypeShape::Float { .. }))
        };
        let lhs_v = ValueId(crec.a);
        let rhs_v = ValueId(crec.b);
        let try_pair = |cand_next: ValueId, cand_lim: ValueId| -> Option<(usize, ValueId, u64)> {
            if bb_defs.contains(&cand_lim) {
                return None;
            }
            if !is_8b_addr_or_u64(func.ty(cand_next)) || !is_8b_addr_or_u64(func.ty(cand_lim)) {
                return None;
            }
            let p_next = peel_ptr_copy(func, cand_next);
            let iv_idx = back_args
                .iter()
                .position(|&a| peel_ptr_copy(func, a) == p_next)?;
            let step = match_iv_step(func, cand_next, params[iv_idx])?;
            if step == 0 || step > 64 || (matches!(cmp_op, BinaryOp::Ne | BinaryOp::Eq) && step != 1) {
                return None;
            }
            Some((iv_idx, cand_lim, step))
        };
        let matched = try_pair(lhs_v, rhs_v).or_else(|| {
            if matches!(cmp_op, BinaryOp::Eq | BinaryOp::Ne) {
                try_pair(rhs_v, lhs_v)
            } else {
                None
            }
        });
        let Some((iv_idx, limit, step)) = matched else {
            continue;
        };
        let step_k = step * unroll_factor;

        // If any live-out `bb_defs` were used outside `bb` (under LCSSA dominance of `exit_t.block`),
        // lift them into `BlockParam`s on `exit_t.block` now!
        let mut exit_t = exit_t;
        if !live_out_order.is_empty() {
            let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
            let mut new_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
            for &lv in &live_out_order {
                let ep = func.add_block_param(exit_t.block, func.ty(lv));
                lcssa_map.insert(lv, ep);
                new_exit_args.push(lv);
            }
            exit_t.args = func.push_edge_args(&new_exit_args);
            func.blocks[bb.index()].term = if back_is_then {
                Terminator::Branch {
                    cond,
                    then_target: back_t,
                    else_target: exit_t,
                }
            } else {
                Terminator::Branch {
                    cond,
                    then_target: exit_t,
                    else_target: back_t,
                }
            };
            for bi in 0..func.blocks.len() {
                let ob = BlockId(bi as u32);
                if ob != bb {
                    remap_block_operands(func, ob, &lcssa_map);
                }
            }
        }

        // Helper: transmute 8-byte pointer/u64 to `u64` inside `dst_bb`.
        let as_u64 = |func: &mut Function, dst_bb: BlockId, v: ValueId| -> ValueId {
            if func.scalar_int_info(func.ty(v)) == Some((64, false)) {
                v
            } else {
                func.append_inst(
                    dst_bb,
                    InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                        v.0,
                        0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                )
            }
        };

        // Patch `preheader` (or a fresh `guard_bb` when `preheader` is a rotated `Branch` guard)
        // FIRST so `limit_fast = (u64)limit - step_k` dominates `fast_bb` with zero per-iter `sub`!
        let guard_bb = match func.blocks[preheader.index()].term {
            Terminator::Goto(_) => preheader,
            Terminator::Branch {
                cond: pcond,
                then_target,
                else_target,
            } => {
                let g = func.new_block();
                func.blocks[g.index()].loop_depth = func.blocks[preheader.index()].loop_depth;
                func.blocks[g.index()].is_cold = false;
                let g_target = JumpTarget {
                    block: g,
                    args: RangeU32::EMPTY,
                };
                func.blocks[preheader.index()].term = if then_target.block == bb {
                    Terminator::Branch {
                        cond: pcond,
                        then_target: g_target,
                        else_target,
                    }
                } else {
                    Terminator::Branch {
                        cond: pcond,
                        then_target,
                        else_target: g_target,
                    }
                };
                g
            }
            _ => unreachable!(),
        };
        let iv0 = pre_init_args[iv_idx];
        let iv0_u64 = as_u64(func, guard_bb, iv0);
        let lim_u64_pre = as_u64(func, guard_bb, limit);
        let ck_id = func.add_const(ConstData::Scalar(u128::from(step_k)));
        let ck_pre = func.append_inst(
            guard_bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, ck_id.0, 0, 0),
            u64_ty,
            ValueFact::Const(step_k),
        );
        let lt0 = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Lt),
                iv0_u64.0,
                lim_u64_pre.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let rem0 = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Sub),
                lim_u64_pre.0,
                iv0_u64.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let ge_k = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Ge),
                rem0.0,
                ck_pre.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let enter_fast = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::BitAnd),
                lt0.0,
                ge_k.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );

        // Dedicated `fast_pre_bb` (`Goto(fast_bb)`) when `has_simd128` so `LoopXmmPlan` pins XMMs,
        // AND hosts `limit_fast = lim_u64_pre - step_k` (proven non-underflowing on the fast path!).
        let fast_pre_bb = func.new_block();
        func.blocks[fast_pre_bb.index()].loop_depth = func.blocks[guard_bb.index()].loop_depth;
        func.blocks[fast_pre_bb.index()].is_cold = false;
        let limit_fast = func.append_inst(
            fast_pre_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Sub),
                lim_u64_pre.0,
                ck_pre.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );

        // Build `fast_bb` (`unroll_factor`x branchless unrolled loop) and `check_tail_bb`!
        let fast_bb = func.new_block();
        func.blocks[fast_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
        func.blocks[fast_bb.index()].is_cold = false;
        let mut fast_params = Vec::with_capacity(params.len());
        for &p in &params {
            fast_params.push(func.add_block_param(fast_bb, func.ty(p)));
        }

        // The new latch replaces the branch, not uses of its condition as data.
        // Include live-outs just lifted to the exit edge, and do not rely on
        // use counts left over from before loop rotation or earlier unrolls.
        let mut carries_cond =
            back_args.contains(&cond) || func.edge_arg_slice(exit_t.args).contains(&cond);
        for &v in &live_insts {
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
            for &iv in &live_insts {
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
                        let s01 = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, x0.0, x1.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        let s23 = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, x2.0, x3.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        let s0123 = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, s01.0, s23.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        let a4_new = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, acc_bp.0, s0123.0),
                            acc_ty,
                            ValueFact::Unknown,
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
        let iv4_u64_fast = as_u64(func, fast_bb, iv4);
        let again4 = func.append_inst(
            fast_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Le),
                iv4_u64_fast.0,
                limit_fast.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );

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
        let iv4_u64_tail = as_u64(func, check_tail_bb, iv4_tail_param);
        let lim_u64_tail = as_u64(func, check_tail_bb, limit);
        let need_tail = func.append_inst(
            check_tail_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Lt),
                iv4_u64_tail.0,
                lim_u64_tail.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let tail_args = func.push_edge_args(&check_tail_params);
        let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
        let exit_args3 = if exit_args_orig.is_empty() {
            RangeU32::EMPTY
        } else {
            let mapped: Vec<ValueId> = exit_args_orig
                .iter()
                .map(|&a| {
                    let from_fast = *last_map.get(&a).unwrap_or(&a);
                    *tail_val_map.get(&from_fast).unwrap_or(&from_fast)
                })
                .collect();
            func.push_edge_args(&mapped)
        };
        func.blocks[check_tail_bb.index()].term = Terminator::Branch {
            cond: need_tail,
            then_target: JumpTarget {
                block: bb,
                args: tail_args,
            },
            else_target: JumpTarget {
                block: exit_t.block,
                args: exit_args3,
            },
        };

        let fast_back_args = func.push_edge_args(&cur_in);
        let fast_exit_args = func.push_edge_args(&cur_in);
        func.blocks[fast_bb.index()].term = Terminator::Branch {
            cond: again4,
            then_target: JumpTarget {
                block: fast_bb,
                args: fast_back_args,
            },
            else_target: JumpTarget {
                block: check_tail_bb,
                args: fast_exit_args,
            },
        };

        let pre_fast_args = func.push_edge_args(&pre_init_args);
        let pre_tail_args = func.push_edge_args(&pre_init_args);
        func.blocks[fast_pre_bb.index()].term = Terminator::Goto(JumpTarget {
            block: fast_bb,
            args: pre_fast_args,
        });
        func.blocks[guard_bb.index()].term = Terminator::Branch {
            cond: enter_fast,
            then_target: JumpTarget {
                block: fast_pre_bb,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb,
                args: pre_tail_args,
            },
        };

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

