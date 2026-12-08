use super::*;

/// Thread jumps through empty `Goto`-forwarding blocks (`mid(p0..): goto dst(args)`).
/// Eliminates chained trampoline jumps and redundant block-param copies across nested `if`/`match`!
pub(super) fn thread_empty_goto_blocks(func: &mut Function) {
    func.recompute_uses();
    let n = func.blocks.len();
    let mut forward_info: Vec<Option<(BlockId, Vec<ValueId>, Vec<ValueId>)>> = vec![None; n];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        if let Terminator::Goto(t) = blk.term
            && t.block.index() != bi
            && blk.insts.iter().all(|&v| func.inst(v).is_dead())
        {
            // Preserve dedicated `Goto` preheaders of `Simd128`/`SimdWide` loops so `LoopXmmPlan`
            // and `LoopVecPlan` keep vector register pinning across the loop header!
            if func.blocks[t.block.index()].loop_depth > blk.loop_depth
                && func.blocks[t.block.index()].insts.iter().any(|&v| {
                    !func.inst(v).is_dead()
                        && matches!(func.inst(v).op, Opcode::Simd128 | Opcode::SimdWide)
                })
            {
                continue;
            }
            let t_args = func.edge_arg_slice(t.args);
            // Every BlockParam of `mid` must ONLY be used inside `mid`'s `Goto` edge args
            // (never directly read in a dominated successor, which would lose dominance after threading!).
            let params_only_forwarded = blk.params.iter().all(|&p| {
                let in_args = t_args.iter().filter(|&&a| a == p).count();
                (func.inst(p).uses as usize) <= in_args
            });
            if params_only_forwarded {
                forward_info[bi] = Some((t.block, blk.params.clone(), t_args.to_vec()));
            }
        }
    }
    if forward_info.iter().all(Option::is_none) {
        return;
    }

    let rpo = func.compute_rpo();
    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut thread_target = |t: &mut JumpTarget| {
            let mut cur_blk = t.block;
            let mut cur_args = func.edge_arg_slice(t.args).to_vec();
            let mut changed = false;
            for _ in 0..8 {
                let Some((next_blk, ref mid_params, ref mid_args)) = forward_info[cur_blk.index()]
                else {
                    break;
                };
                if next_blk == cur_blk || mid_params.len() != cur_args.len() {
                    break;
                }
                let mut next_args = Vec::with_capacity(mid_args.len());
                for &ma in mid_args {
                    if let Some(pos) = mid_params.iter().position(|&p| p == ma) {
                        next_args.push(cur_args[pos]);
                    } else {
                        next_args.push(ma);
                    }
                }
                cur_blk = next_blk;
                cur_args = next_args;
                changed = true;
            }
            if changed {
                t.block = cur_blk;
                t.args = func.push_edge_args(&cur_args);
            }
        };
        match &mut term {
            Terminator::Goto(t) => thread_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                thread_target(then_target);
                thread_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    thread_target(t);
                }
                thread_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }
}

/// Thread `Goto(join(args...))` directly through an empty `Branch(bp ? T : E)` block!
/// Works for BOTH 1-param AND multi-param join blocks (`Option`/`Result`/`ControlFlow`
/// `(tag, payload)` joins!) as long as every `BlockParam` of `join` is only used inside
/// `join`'s `Branch` condition or target edge arguments (preserving strict SSA dominance!).
pub(super) fn thread_empty_branch_blocks(func: &mut Function, stats: &mut ForwardStats) {
    func.recompute_uses();
    let n = func.blocks.len();
    // `(cond_param_idx, join_params, then_target, else_target)`
    let mut branch_info: Vec<Option<(usize, Vec<ValueId>, JumpTarget, JumpTarget)>> = vec![None; n];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if bi == 0 || blk.params.is_empty() {
            continue;
        }
        if let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = blk.term
            && let Some(cond_pi) = blk.params.iter().position(|&p| p == cond)
            && blk.insts.iter().all(|&v| func.inst(v).is_dead())
            && then_target.block.index() != bi
            && else_target.block.index() != bi
        {
            let t_args = func.edge_arg_slice(then_target.args);
            let e_args = func.edge_arg_slice(else_target.args);
            // Every BlockParam of `bi` must ONLY be used inside `bi`'s own Branch terminator
            // (never read directly in a dominated successor, which would break dominance!).
            let params_only_local = blk.params.iter().all(|&p| {
                let mut local_uses = usize::from(p == cond);
                local_uses += t_args.iter().filter(|&&a| a == p).count();
                local_uses += e_args.iter().filter(|&&a| a == p).count();
                (func.inst(p).uses as usize) <= local_uses
            });
            if params_only_local {
                branch_info[bi] = Some((cond_pi, blk.params.clone(), then_target, else_target));
            }
        }
    }
    if branch_info.iter().all(Option::is_none) {
        return;
    }

    let rpo = func.compute_rpo();
    for &bb in &rpo {
        let Terminator::Goto(t) = func.blocks[bb.index()].term else {
            continue;
        };
        let Some((cond_pi, ref join_params, then_t, else_t)) = branch_info[t.block.index()] else {
            continue;
        };
        let args = func.edge_arg_slice(t.args).to_vec();
        if args.len() != join_params.len() {
            continue;
        }
        let subst_target = |func: &mut Function, target: JumpTarget| -> JumpTarget {
            let old_a = func.edge_arg_slice(target.args);
            if old_a.is_empty() {
                return target;
            }
            let mapped: Vec<ValueId> = old_a
                .iter()
                .map(|&a| {
                    if let Some(pos) = join_params.iter().position(|&p| p == a) {
                        args[pos]
                    } else {
                        a
                    }
                })
                .collect();
            let range = func.push_edge_args(&mapped);
            JumpTarget {
                block: target.block,
                args: range,
            }
        };
        let cond_arg = args[cond_pi];
        if let Some(cv) = const_scalar_of(func, cond_arg) {
            let chosen = if cv != 0 { then_t } else { else_t };
            let new_t = subst_target(func, chosen);
            func.blocks[bb.index()].term = Terminator::Goto(new_t);
            stats.branches_folded += 1;
        } else {
            let new_then = subst_target(func, then_t);
            let new_else = subst_target(func, else_t);
            func.blocks[bb.index()].term = Terminator::Branch {
                cond: cond_arg,
                then_target: new_then,
                else_target: new_else,
            };
            stats.branches_folded += 1;
        }
    }
}

/// Lightweight L-IR CFG cleanup (post-`lower_layout_and_abi`): jump-threads trivial blocks,
/// drops redundant `BlockParam`s, and coalesces linear `Goto` chains without introducing any
/// extra `BlockParam`s or stack-slot spills.
pub fn cleanup_layout_cfg(func: &mut Function) {
    let mut dummy = ForwardStats::default();
    thread_empty_goto_blocks(func);
    thread_empty_branch_blocks(func, &mut dummy);
    simplify_diamond_branches(func, &mut dummy);
    eliminate_redundant_block_params(func);
    merge_linear_blocks(func);
}

pub(super) fn known_discriminant_of(func: &Function, v: ValueId, dst_ty: TyId) -> Option<u64> {
    let mut cur = v;
    for _ in 0..4 {
        let rec = func.inst(cur);
        if rec.op == Opcode::Copy
            || (rec.op == Opcode::Cast
                && matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ))
        {
            cur = ValueId(rec.a);
        } else {
            break;
        }
    }
    let rec = func.inst(cur);
    let known_var = match func.fact(cur) {
        ValueFact::KnownVariant(var) => Some(var),
        _ if rec.op == Opcode::MakeVariant => Some(rec.aux),
        _ => None,
    };
    if let Some(var) = known_var {
        let disc = func
            .types
            .semantic()
            .discriminant(func.ty(cur), var)
            .unwrap_or(u128::from(var));
        return Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(func, dst_ty, disc));
    }
    if rec.op == Opcode::PackWords
        && let Some(tag_c) = const_scalar_of(func, ValueId(rec.a))
        && let Some(el) = func.types.enum_layout(func.ty(cur))
        && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
    {
        return Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(
            func,
            dst_ty,
            u128::from(tag_c),
        ));
    }
    if let Some(c) = const_scalar_of(func, cur) {
        let cur_ty = func.ty(cur);
        if let Some(el) = func.types.enum_layout(cur_ty) {
            return match &el.encoding {
                kfrc_body::TagEncoding::Single { discriminant, .. } => Some(
                    kfrc_cfg_ir::abi::normalize_disc_for_ty(func, dst_ty, *discriminant),
                ),
                kfrc_body::TagEncoding::Direct { .. } => Some(
                    kfrc_cfg_ir::abi::normalize_disc_for_ty(func, dst_ty, u128::from(c)),
                ),
                kfrc_body::TagEncoding::Empty => None,
                kfrc_body::TagEncoding::Niche { .. } => {
                    kfrc_cfg_ir::abi::decode_niche_variant(&func.types, cur_ty, u128::from(c))
                        .map(|(_, d)| {
                            kfrc_cfg_ir::abi::normalize_disc_for_ty(func, dst_ty, u128::from(d))
                        })
                }
            };
        }
        return Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(
            func,
            dst_ty,
            u128::from(c),
        ));
    }
    None
}

pub(super) fn rewrite_val_in_block(func: &mut Function, bb: BlockId, old_v: ValueId, new_v: ValueId) {
    let sub = |v: ValueId| if v == old_v { new_v } else { v };
    let insts = func.blocks[bb.index()].insts.clone();
    for v in insts {
        if !func.insts[v.index()].is_dead() {
            func.remap_inst_operands(v, sub);
        }
    }
    func.remap_term_operands(bb, sub);
}

/// SSA-dominance-preserving jump threading for `Option`/`Result`/`ControlFlow` discriminant
/// joins (and multi-param boolean joins whose payload params are read directly in dominated
/// single-predecessor arms!).
/// Collapses Rust `?` / `ok_or` / `map_err` / `Try::branch` / `slice::get` cascades directly
/// into straight-line branches with zero intermediate tag bounces.
pub(super) fn thread_variant_branch_blocks(func: &mut Function, stats: &mut ForwardStats) {
    for _iter in 0..16 {
        func.recompute_uses();
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let n = func.blocks.len();
        let mut in_rpo = vec![false; n];
        for &bb in &dom.rpo {
            in_rpo[bb.index()] = true;
        }

        // Precompute which reachable blocks use each `BlockParam` or live inst of non-entry blocks.
        let mut use_blocks: HashMap<ValueId, Vec<BlockId>> = HashMap::default();
        let mut has_any_param = false;
        let mut tracked_val = vec![false; func.insts.len()];
        for &bb in &dom.rpo {
            if bb != BlockId(0) {
                for &p in &func.blocks[bb.index()].params {
                    tracked_val[p.index()] = true;
                    has_any_param = true;
                }
                for &v in &func.blocks[bb.index()].insts {
                    if !func.inst(v).is_dead() {
                        tracked_val[v.index()] = true;
                    }
                }
            }
        }
        if !has_any_param {
            break;
        }
        for &bb in &dom.rpo {
            for &v in &func.blocks[bb.index()].insts {
                if func.inst(v).is_dead() {
                    continue;
                }
                func.for_each_operand(v, |op| {
                    if op.is_valid() && op.index() < tracked_val.len() && tracked_val[op.index()]
                    {
                        let entry = use_blocks.entry(op).or_default();
                        if !entry.contains(&bb) {
                            entry.push(bb);
                        }
                    }
                });
            }
            let mut rec_term_use = |op: ValueId| {
                if op.is_valid() && op.index() < tracked_val.len() && tracked_val[op.index()] {
                    let entry = use_blocks.entry(op).or_default();
                    if !entry.contains(&bb) {
                        entry.push(bb);
                    }
                }
            };
            match &func.blocks[bb.index()].term {
                Terminator::Goto(t) => {
                    for &a in func.edge_arg_slice(t.args) {
                        rec_term_use(a);
                    }
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    rec_term_use(*cond);
                    for &a in func.edge_arg_slice(then_target.args) {
                        rec_term_use(a);
                    }
                    for &a in func.edge_arg_slice(else_target.args) {
                        rec_term_use(a);
                    }
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    rec_term_use(*discriminant);
                    for &(_, t) in cases {
                        for &a in func.edge_arg_slice(t.args) {
                            rec_term_use(a);
                        }
                    }
                    for &a in func.edge_arg_slice(otherwise.args) {
                        rec_term_use(a);
                    }
                }
                Terminator::Return(Some(rv)) => rec_term_use(*rv),
                _ => {}
            }
        }

        let mut threaded_any = false;
        for &join in &dom.rpo {
            if join == BlockId(0) {
                continue;
            }
            let blk = &func.blocks[join.index()];
            if blk.params.is_empty() {
                continue;
            }
            let live_insts: Vec<ValueId> = blk
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if live_insts.len() > 4 {
                continue;
            }
            // No live instruction defined inside `join` may be used in any other block
            // OR passed as an outgoing edge arg (otherwise threading a predecessor past
            // `join` copies that edge arg into `p_bb` and breaks SSA dominance!).
            let inst_used_externally = live_insts.iter().any(|lv| {
                use_blocks
                    .get(lv)
                    .is_some_and(|ubbs| ubbs.iter().any(|&u| u != join))
            });
            let mut edge_arg_uses_join_inst = false;
            blk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if live_insts.contains(&a) {
                        edge_arg_uses_join_inst = true;
                    }
                }
            });
            if inst_used_externally || edge_arg_uses_join_inst {
                continue;
            }

            // Recognize `join` as:
            // (a) Direct branch/switch on `join.params[bp_pi]` (or widening `Cast(IntToInt, bp)`)
            // (b) `d = Discriminant(join.params[bp_pi])` (with optional `Eq/Ne(d, Const(k))` & widening Cast)
            // (c) `c = BinOp(Eq|Ne, join.params[bp_pi], Const(k))` (with optional widening Cast)
            //     — matches EVERY Rust niche-optimized `Option<&T>` / `Option<&[u8]>` iterator merge!
            enum JoinTest {
                DirectScalar { bp_pi: usize },
                Discriminant { bp_pi: usize, disc_ty: TyId, cmp: Option<(BinaryOp, u64)> },
                ScalarCmp { bp_pi: usize, op: BinaryOp, rhs: u64 },
            }

            let term_val = match &blk.term {
                Terminator::Branch { cond, .. } => *cond,
                Terminator::Switch { discriminant, .. } => *discriminant,
                _ => continue,
            };
            // Ensure every non-Const instruction in `join` is pure and part of the test chain.
            if live_insts.iter().any(|&v| {
                !matches!(
                    func.inst(v).op,
                    Opcode::Const | Opcode::Copy | Opcode::Cast | Opcode::Discriminant | Opcode::BinOp
                )
            }) {
                continue;
            }

            // Unwrap optional widening `Cast(IntToInt)` / `Copy` from `term_val`.
            let mut cur_test = term_val;
            for _ in 0..2 {
                let r = func.inst(cur_test);
                if r.op == Opcode::Copy {
                    cur_test = ValueId(r.a);
                } else if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt {
                    let inner = ValueId(r.a);
                    if let (Some((sb, _)), Some((db, _))) = (
                        func.scalar_int_info(func.ty(inner)),
                        func.scalar_int_info(func.ty(cur_test)),
                    ) && sb <= db
                        && db <= 64
                    {
                        cur_test = inner;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }

            let join_test = if let Some(bp_pi) = blk.params.iter().position(|&p| p == cur_test) {
                JoinTest::DirectScalar { bp_pi }
            } else {
                let trec = func.inst(cur_test);
                if trec.op == Opcode::Discriminant
                    && let Some(bp_pi) = blk.params.iter().position(|&p| p.0 == trec.a)
                {
                    JoinTest::Discriminant {
                        bp_pi,
                        disc_ty: func.ty(cur_test),
                        cmp: None,
                    }
                } else if trec.op == Opcode::BinOp
                    && matches!(decode_binop(trec.aux), BinaryOp::Eq | BinaryOp::Ne)
                {
                    let op = decode_binop(trec.aux);
                    let lhs = ValueId(trec.a);
                    let rhs = ValueId(trec.b);
                    let (var_v, k) = if let Some(kv) = const_scalar_of(func, rhs) {
                        (lhs, kv)
                    } else if let Some(kv) = const_scalar_of(func, lhs) {
                        (rhs, kv)
                    } else {
                        continue;
                    };
                    if let Some(bp_pi) = blk.params.iter().position(|&p| p == var_v) {
                        JoinTest::ScalarCmp { bp_pi, op, rhs: k }
                    } else if func.inst(var_v).op == Opcode::Discriminant
                        && let Some(bp_pi) =
                            blk.params.iter().position(|&p| p.0 == func.inst(var_v).a)
                    {
                        JoinTest::Discriminant {
                            bp_pi,
                            disc_ty: func.ty(var_v),
                            cmp: Some((op, k)),
                        }
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            };

            let bp_pi = match join_test {
                JoinTest::DirectScalar { bp_pi }
                | JoinTest::Discriminant { bp_pi, .. }
                | JoinTest::ScalarCmp { bp_pi, .. } => bp_pi,
            };

            // Collect distinct successor targets (none self-looping).
            let mut targets: Vec<BlockId> = Vec::new();
            let mut self_loop = false;
            blk.term.for_each_target(|t| {
                if t.block == join {
                    self_loop = true;
                } else if !targets.contains(&t.block) {
                    targets.push(t.block);
                }
            });
            if self_loop || targets.is_empty() || targets.len() > 6 {
                continue;
            }

            // Evaluate whether an incoming `arg` resolves `join`'s terminator to a known constant target.
            let is_arg_nonzero = |arg: ValueId| -> bool {
                matches!(
                    func.fact(arg),
                    ValueFact::NonNull | ValueFact::UnsignedRange { min: 1.., .. }
                ) || matches!(func.inst(arg).op, Opcode::SlotAddr | Opcode::SymbolAddr)
            };
            let eval_target = |arg: ValueId| -> Option<JumpTarget> {
                let val = match join_test {
                    JoinTest::DirectScalar { .. } => {
                        if let Some(c) = const_scalar_of(func, arg) {
                            c
                        } else if matches!(func.blocks[join.index()].term, Terminator::Branch { .. })
                            && is_arg_nonzero(arg)
                        {
                            1
                        } else {
                            return None;
                        }
                    }
                    JoinTest::Discriminant { disc_ty, cmp, .. } => {
                        let d = known_discriminant_of(func, arg, disc_ty)?;
                        match cmp {
                            None => d,
                            Some((BinaryOp::Eq, k)) => u64::from(d == k),
                            Some((BinaryOp::Ne, k)) => u64::from(d != k),
                            _ => return None,
                        }
                    }
                    JoinTest::ScalarCmp { op, rhs, .. } => {
                        if let Some(c) = const_scalar_of(func, arg) {
                            match op {
                                BinaryOp::Eq => u64::from(c == rhs),
                                BinaryOp::Ne => u64::from(c != rhs),
                                _ => return None,
                            }
                        } else if rhs == 0 && is_arg_nonzero(arg) {
                            match op {
                                BinaryOp::Eq => 0,
                                BinaryOp::Ne => 1,
                                _ => return None,
                            }
                        } else {
                            return None;
                        }
                    }
                };
                match &func.blocks[join.index()].term {
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => Some(if val != 0 { *then_target } else { *else_target }),
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => Some(
                        cases
                            .iter()
                            .find(|&&(k, _)| k == val)
                            .map_or(*otherwise, |&(_, t)| t),
                    ),
                    _ => None,
                }
            };

            // Check if at least one reachable `Goto` predecessor resolves to a constant target!
            let rpreds: Vec<BlockId> = preds[join.index()]
                .iter()
                .copied()
                .filter(|p| in_rpo[p.index()] && *p != join)
                .collect();
            let mut threadable_preds: Vec<(BlockId, Vec<ValueId>, JumpTarget)> = Vec::new();
            for &p_bb in &rpreds {
                if let Terminator::Goto(t) = func.blocks[p_bb.index()].term
                    && t.block == join
                {
                    let args = func.edge_arg_slice(t.args);
                    if args.len() == blk.params.len()
                        && let Some(chosen) = eval_target(args[bp_pi])
                    {
                        threadable_preds.push((p_bb, args.to_vec(), chosen));
                    }
                }
            }
            if threadable_preds.is_empty() {
                continue;
            }

            // Verify every external use of every `join` param is dominated by a single-predecessor target!
            // Record `(param_idx, target_bb)` pairs that need to be sunk into `target_bb.params`.
            let mut sink_pairs: Vec<(usize, BlockId)> = Vec::new();
            let mut ok_to_thread = true;
            for (pi, &p) in blk.params.iter().enumerate() {
                let Some(ubbs) = use_blocks.get(&p) else {
                    continue;
                };
                for &u_bb in ubbs {
                    if u_bb == join {
                        continue;
                    }
                    let dom_target = targets.iter().copied().find(|&t| dom.dominates(t, u_bb));
                    let Some(t_bb) = dom_target else {
                        ok_to_thread = false;
                        break;
                    };
                    // `t_bb` must have `join` as its ONLY reachable predecessor!
                    let t_rpreds = preds[t_bb.index()]
                        .iter()
                        .filter(|p2| in_rpo[p2.index()])
                        .count();
                    if t_rpreds != 1 {
                        ok_to_thread = false;
                        break;
                    }
                    if !sink_pairs.contains(&(pi, t_bb)) {
                        sink_pairs.push((pi, t_bb));
                    }
                }
                if !ok_to_thread {
                    break;
                }
            }
            if !ok_to_thread {
                continue;
            }

            // Step 1: Sink externally-used `join` params into their dominating single-pred target blocks!
            let join_params = func.blocks[join.index()].params.clone();
            for &(pi, t_bb) in &sink_pairs {
                let p = join_params[pi];
                let p_ty = func.ty(p);
                let new_bp = func.add_block_param(t_bb, p_ty);
                // Append `p` to every edge from `join` targeting `t_bb`.
                let mut jterm = std::mem::replace(
                    &mut func.blocks[join.index()].term,
                    Terminator::Unreachable,
                );
                let mut add_arg = |t: &mut JumpTarget| {
                    if t.block == t_bb {
                        let mut a = func.edge_arg_slice(t.args).to_vec();
                        a.push(p);
                        t.args = func.push_edge_args(&a);
                    }
                };
                match &mut jterm {
                    Terminator::Goto(t) => add_arg(t),
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        add_arg(then_target);
                        add_arg(else_target);
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => {
                        for (_, t) in cases {
                            add_arg(t);
                        }
                        add_arg(otherwise);
                    }
                    _ => {}
                }
                func.blocks[join.index()].term = jterm;

                // Rewrite all uses of `p` in blocks dominated by `t_bb` to `new_bp`!
                for &u_bb in &dom.rpo {
                    if u_bb != join && dom.dominates(t_bb, u_bb) {
                        rewrite_val_in_block(func, u_bb, p, new_bp);
                    }
                }
            }

            // Step 2: Thread every resolvable predecessor directly to its chosen target,
            // re-reading `p_bb`'s edge args AFTER Step 1 (so any backedge carrying a sunk
            // `join` param uses the newly rewritten `new_bp`, never stale `p`!), and
            // substituting `join_params[i] -> pred_args[i]` on the updated target edge args!
            for (p_bb, _stale_args, orig_chosen) in threadable_preds {
                let pred_args = match func.blocks[p_bb.index()].term {
                    Terminator::Goto(t) if t.block == join => {
                        func.edge_arg_slice(t.args).to_vec()
                    }
                    _ => continue,
                };
                if pred_args.len() != join_params.len() {
                    continue;
                }
                // Re-fetch `chosen` from `join`'s updated terminator so newly sunk args are included!
                let updated_chosen = match &func.blocks[join.index()].term {
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        if then_target.block == orig_chosen.block {
                            *then_target
                        } else {
                            *else_target
                        }
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => cases
                        .iter()
                        .find(|&&(_, t)| t.block == orig_chosen.block)
                        .map_or(*otherwise, |&(_, t)| t),
                    _ => continue,
                };
                let old_a = func.edge_arg_slice(updated_chosen.args);
                let mapped: Vec<ValueId> = old_a
                    .iter()
                    .map(|&a| {
                        if let Some(pos) = join_params.iter().position(|&jp| jp == a) {
                            pred_args[pos]
                        } else {
                            a
                        }
                    })
                    .collect();
                let range = func.push_edge_args(&mapped);
                func.blocks[p_bb.index()].term = Terminator::Goto(JumpTarget {
                    block: updated_chosen.block,
                    args: range,
                });
                stats.branches_folded += 1;
            }
            threaded_any = true;
            break;
        }

        if !threaded_any {
            break;
        }
    }
}

/// Narrow enum/variant `BlockParam`s whose ONLY live uses across the entire function are
/// `Opcode::Discriminant(bp)` (e.g. `Result::is_ok()`, `Option::is_some()`, `binary_search().is_ok()`).
/// Replaces the 16-byte `Result`/`Option` block parameter with its scalar discriminant type and
/// projects incoming `MakeVariant(tag, payload)` edges directly to `Const(tag)`, making the dead
/// payload computation (`Err(base + (val < c))`) vanish completely in DCE!
pub(super) fn narrow_discriminant_only_block_params(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let n_insts = func.insts.len();
    if n_insts == 0 {
        return;
    }

    let mut is_bp = vec![false; n_insts];
    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        for &bp in &func.blocks[bb.index()].params {
            is_bp[bp.index()] = true;
        }
    }
    if !is_bp.iter().any(|&x| x) {
        return;
    }

    let mut bad_use = vec![false; n_insts];
    let mut disc_uses: Vec<Vec<ValueId>> = vec![Vec::new(); n_insts];

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::Discriminant {
                let src = ValueId(rec.a);
                if src.is_valid() && src.index() < n_insts && is_bp[src.index()] {
                    disc_uses[src.index()].push(v);
                    continue;
                }
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                    bad_use[op.index()] = true;
                }
            });
        }
        let mut mark_bad = |op: ValueId| {
            if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                bad_use[op.index()] = true;
            }
        };
        match &func.blocks[bb.index()].term {
            Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    mark_bad(a);
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                mark_bad(*cond);
                for &a in func.edge_arg_slice(then_target.args) {
                    mark_bad(a);
                }
                for &a in func.edge_arg_slice(else_target.args) {
                    mark_bad(a);
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                mark_bad(*discriminant);
                for &(_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        mark_bad(a);
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    mark_bad(a);
                }
            }
            Terminator::Return(Some(rv)) => mark_bad(*rv),
            _ => {}
        }
    }

    // `narrow_plan[bi]` = `Option<Vec<Option<TyId>>>` indexed by param idx.
    let mut narrow_plan: Vec<Option<Vec<Option<TyId>>>> = vec![None; func.blocks.len()];
    let mut any_narrow = false;

    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        let params = func.blocks[bb.index()].params.clone();
        if params.is_empty() {
            continue;
        }
        let mut plan = vec![None; params.len()];
        let mut blk_changed = false;
        for (pi, &bp) in params.iter().enumerate() {
            if !bad_use[bp.index()] && !disc_uses[bp.index()].is_empty() {
                let disc_ty = func.ty(disc_uses[bp.index()][0]);
                if disc_uses[bp.index()].iter().all(|&u| func.ty(u) == disc_ty) {
                    func.tys[bp.index()] = disc_ty;
                    func.facts[bp.index()] = ValueFact::Unknown;
                    for &u in &disc_uses[bp.index()] {
                        func.insts[u.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
                        func.facts[u.index()] = ValueFact::Unknown;
                    }
                    plan[pi] = Some(disc_ty);
                    blk_changed = true;
                    any_narrow = true;
                    stats.variants_folded += 1;
                }
            }
        }
        if blk_changed {
            narrow_plan[bb.index()] = Some(plan);
        }
    }

    if !any_narrow {
        return;
    }

    // Rewrite incoming edge args on all reachable predecessors.
    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut rewrite_target = |t: &mut JumpTarget| {
            let Some(ref plan) = narrow_plan[t.block.index()] else {
                return;
            };
            let mut new_args = func.edge_arg_slice(t.args).to_vec();
            for (pi, arg_slot) in new_args.iter_mut().enumerate() {
                let Some(disc_ty) = plan.get(pi).and_then(|x| *x) else {
                    continue;
                };
                let orig = *arg_slot;
                let new_val = if let Some(disc) = known_discriminant_of(func, orig, disc_ty) {
                    let cid = func.add_const(ConstData::Scalar(disc as u128));
                    func.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        disc_ty,
                        ValueFact::Const(disc),
                    )
                } else {
                    func.append_inst(
                        bb,
                        InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, orig.0, 0),
                        disc_ty,
                        ValueFact::Unknown,
                    )
                };
                *arg_slot = new_val;
            }
            t.args = func.push_edge_args(&new_args);
        };
        match &mut term {
            Terminator::Goto(t) => rewrite_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                rewrite_target(then_target);
                rewrite_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    rewrite_target(t);
                }
                rewrite_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }
}

/// Evaluate a constant integer comparison at exact `bits` width and signedness.
pub(super) fn eval_const_int_cmp(op: BinaryOp, signed: bool, bits: u8, lhs: u64, rhs: u64) -> Option<bool> {
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
    ) {
        return None;
    }
    kfrc_cfg_ir::eval::eval_binop_typed(op, lhs, rhs, bits, signed)
        .ok()
        .map(|v| v != 0)
}

/// Fold constant-arg join comparisons: when a `BlockParam` `bp` receives a scalar constant `c_i`
/// on EVERY reachable incoming edge, and its ONLY use in the entire function is a comparison
/// `BinOp(Eq|Ne|Lt|Le|Gt|Ge, bp, Const(k))` (or `Const(k)` on LHS) inside the same block (e.g.
/// `Ordering` join followed by `ord == Greater` in `binary_search_by`), evaluate the comparison
/// on every incoming edge and pass the resulting `bool` (`0`/`1`) directly!
/// Immediately collapses dead diamonds (`Less` and `Equal` both mapping to `false`)!
pub(super) fn fold_const_block_param_cmps(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let n_insts = func.insts.len();
    if n_insts == 0 {
        return;
    }

    let mut is_bp = vec![false; n_insts];
    let mut bp_block = vec![BlockId(0); n_insts];
    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        for &bp in &func.blocks[bb.index()].params {
            if func.scalar_int_info(func.ty(bp)).is_some() {
                is_bp[bp.index()] = true;
                bp_block[bp.index()] = bb;
            }
        }
    }
    if !is_bp.iter().any(|&x| x) {
        return;
    }

    let mut bad_use = vec![false; n_insts];
    let mut sole_use: Vec<Option<ValueId>> = vec![None; n_insts];

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            if func.inst(v).is_dead() {
                continue;
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                    if sole_use[op.index()].is_none() && bb == bp_block[op.index()] {
                        sole_use[op.index()] = Some(v);
                    } else {
                        bad_use[op.index()] = true;
                    }
                }
            });
        }
        let mut mark_bad = |op: ValueId| {
            if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                bad_use[op.index()] = true;
            }
        };
        match &func.blocks[bb.index()].term {
            Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    mark_bad(a);
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                mark_bad(*cond);
                for &a in func.edge_arg_slice(then_target.args) {
                    mark_bad(a);
                }
                for &a in func.edge_arg_slice(else_target.args) {
                    mark_bad(a);
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                mark_bad(*discriminant);
                for &(_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        mark_bad(a);
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    mark_bad(a);
                }
            }
            Terminator::Return(Some(rv)) => mark_bad(*rv),
            _ => {}
        }
    }

    // Check which candidate `(bb, pi)` params receive a scalar constant on EVERY incoming edge.
    let mut all_const_edges: Vec<Vec<bool>> = func
        .blocks
        .iter()
        .map(|b| vec![true; b.params.len()])
        .collect();
    let mut edge_count = vec![0u32; func.blocks.len()];
    for &bb in &rpo {
        func.blocks[bb.index()].term.for_each_target(|t| {
            edge_count[t.block.index()] += 1;
            let args = func.edge_arg_slice(t.args);
            for (pi, &a) in args.iter().enumerate() {
                if pi < all_const_edges[t.block.index()].len()
                    && const_scalar_of(func, a).is_none()
                {
                    all_const_edges[t.block.index()][pi] = false;
                }
            }
        });
    }

    // Plan: `(cmp_op, signed, bits, bp_is_lhs, const_k, cmp_ty)`
    #[derive(Clone, Copy)]
    struct CmpFoldPlan {
        op: BinaryOp,
        signed: bool,
        bits: u8,
        bp_is_lhs: bool,
        const_k: u64,
        cmp_ty: TyId,
    }
    let mut fold_plan: Vec<Option<Vec<Option<CmpFoldPlan>>>> = vec![None; func.blocks.len()];
    let mut any_fold = false;

    for &bb in &rpo {
        if bb == BlockId(0) || edge_count[bb.index()] == 0 {
            continue;
        }
        let params = func.blocks[bb.index()].params.clone();
        if params.is_empty() {
            continue;
        }
        let mut plan = vec![None; params.len()];
        let mut blk_changed = false;
        for (pi, &bp) in params.iter().enumerate() {
            if !is_bp[bp.index()]
                || bad_use[bp.index()]
                || !all_const_edges[bb.index()][pi]
            {
                continue;
            }
            let Some(cmp_v) = sole_use[bp.index()] else {
                continue;
            };
            let crec = func.inst(cmp_v);
            if crec.op != Opcode::BinOp {
                continue;
            }
            let op = decode_binop(crec.aux);
            if !matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
            ) {
                continue;
            }
            let (bp_is_lhs, const_k) = if ValueId(crec.a) == bp && ValueId(crec.b) != bp {
                let Some(k) = const_scalar_of(func, ValueId(crec.b)) else {
                    continue;
                };
                (true, k)
            } else if ValueId(crec.b) == bp && ValueId(crec.a) != bp {
                let Some(k) = const_scalar_of(func, ValueId(crec.a)) else {
                    continue;
                };
                (false, k)
            } else {
                continue;
            };
            let Some((bits, _)) = func.scalar_int_info(func.ty(bp)) else {
                continue;
            };
            let cmp_ty = func.ty(cmp_v);
            func.tys[bp.index()] = cmp_ty;
            func.facts[bp.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
            func.insts[cmp_v.index()] =
                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
            func.facts[cmp_v.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
            plan[pi] = Some(CmpFoldPlan {
                op,
                signed: crec.is_signed(),
                bits,
                bp_is_lhs,
                const_k,
                cmp_ty,
            });
            blk_changed = true;
            any_fold = true;
            stats.branches_folded += 1;
        }
        if blk_changed {
            fold_plan[bb.index()] = Some(plan);
        }
    }

    if !any_fold {
        return;
    }

    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut rewrite_target = |t: &mut JumpTarget| {
            let Some(ref plan) = fold_plan[t.block.index()] else {
                return;
            };
            let mut new_args = func.edge_arg_slice(t.args).to_vec();
            for (pi, arg_slot) in new_args.iter_mut().enumerate() {
                let Some(fp) = plan.get(pi).and_then(|x| *x) else {
                    continue;
                };
                let c = const_scalar_of(func, *arg_slot).expect("verified const edge arg");
                let (lhs, rhs) = if fp.bp_is_lhs {
                    (c, fp.const_k)
                } else {
                    (fp.const_k, c)
                };
                let res = eval_const_int_cmp(fp.op, fp.signed, fp.bits, lhs, rhs).unwrap() as u64;
                let cid = func.add_const(ConstData::Scalar(res as u128));
                *arg_slot = func.append_inst(
                    bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    fp.cmp_ty,
                    ValueFact::Const(res),
                );
            }
            t.args = func.push_edge_args(&new_args);
        };
        match &mut term {
            Terminator::Goto(t) => rewrite_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                rewrite_target(then_target);
                rewrite_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    rewrite_target(t);
                }
                rewrite_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }
}

/// Returns true if `ty` fits cleanly in a single scalar/pointer register (safe for `Select`/`CMov`
/// and scalar Mem2Reg).
pub(super) fn is_single_reg_scalar_or_ptr(func: &Function, ty: TyId) -> bool {
    if func.scalar_int_info(ty).is_some() {
        return true;
    }
    matches!(
        func.types.shape(ty),
        TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. }
    ) && func.types.size_align(ty).is_some_and(|sa| sa.size <= 8)
}

/// Collapse empty/const/tiny-pure diamond branches (`Branch(cond, bb_t -> join(a), bb_e -> join(b))`)
/// directly into `Goto(join, [Select(cond, a, b), ...])` (or `Copy(cond)` for `1`/`0`).
pub(super) fn simplify_diamond_branches(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let preds = func.predecessors();

    enum ArmInst {
        Const(ValueId, ConstData, TyId),
        Pure(ValueId, InstRec, TyId, ValueFact),
    }

    // Helper: if `target` is a direct join or a single-pred trampoline `Goto(join)` containing
    // only `Const`, `Copy`, and at most 2 pure non-trapping single-reg scalar insts (e.g.
    // `max(0, end - ptr)` or `if c { a + 1 } else { a }`), return `(join_block, resolved_args, arm_insts)`.
    fn resolve_arm(
        func: &Function,
        preds: &[Vec<BlockId>],
        target: JumpTarget,
    ) -> Option<(BlockId, Vec<ValueId>, Vec<ArmInst>)> {
        let bb = target.block;
        let block = &func.blocks[bb.index()];
        if block.params.is_empty()
            && preds[bb.index()].len() == 1
            && let Terminator::Goto(inner) = block.term
            && inner.block != bb
        {
            let mut arm_insts: Vec<ArmInst> = Vec::new();
            let mut copy_map: HashMap<ValueId, ValueId> = HashMap::default();
            let mut pure_count = 0usize;
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Const => {
                        let data = func.consts[rec.aux as usize].clone();
                        arm_insts.push(ArmInst::Const(v, data, func.ty(v)));
                    }
                    Opcode::Copy => {
                        let mut src = ValueId(rec.a);
                        while let Some(&next) = copy_map.get(&src) {
                            src = next;
                        }
                        copy_map.insert(v, src);
                    }
                    Opcode::BinOp | Opcode::UnaryOp | Opcode::Cast | Opcode::FieldAddr | Opcode::Select => {
                        if pure_count >= 2 {
                            return None;
                        }
                        let ty = func.ty(v);
                        if !is_single_reg_scalar_or_ptr(func, ty) {
                            return None;
                        }
                        let safe = match rec.op {
                            Opcode::BinOp => {
                                !decode_binop(rec.aux).may_trap()
                                    && is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.a)))
                                    && is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.b)))
                            }
                            Opcode::UnaryOp => {
                                is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.a)))
                            }
                            Opcode::Cast => {
                                matches!(
                                    decode_cast(rec.aux),
                                    CastKind::IntToInt
                                        | CastKind::PtrToPtr
                                        | CastKind::Transmute
                                ) && is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.a)))
                            }
                            Opcode::FieldAddr => true,
                            Opcode::Select => {
                                is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.a)))
                                    && is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.b)))
                            }
                            _ => false,
                        };
                        if !safe {
                            return None;
                        }
                        let mut mrec = rec;
                        let resolve_copy = |x: u32| -> u32 {
                            let vx = ValueId(x);
                            copy_map.get(&vx).copied().unwrap_or(vx).0
                        };
                        match mrec.op {
                            Opcode::UnaryOp | Opcode::Cast | Opcode::FieldAddr => {
                                mrec.a = resolve_copy(mrec.a);
                            }
                            Opcode::BinOp => {
                                mrec.a = resolve_copy(mrec.a);
                                mrec.b = resolve_copy(mrec.b);
                            }
                            Opcode::Select => {
                                mrec.aux = resolve_copy(mrec.aux);
                                mrec.a = resolve_copy(mrec.a);
                                mrec.b = resolve_copy(mrec.b);
                            }
                            _ => {}
                        }
                        pure_count += 1;
                        arm_insts.push(ArmInst::Pure(v, mrec, ty, func.fact(v)));
                    }
                    _ => return None,
                }
            }
            let args: Vec<ValueId> = func
                .edge_arg_slice(inner.args)
                .iter()
                .map(|&a| *copy_map.get(&a).unwrap_or(&a))
                .collect();
            return Some((inner.block, args, arm_insts));
        }
        let args = func.edge_arg_slice(target.args).to_vec();
        Some((bb, args, Vec::new()))
    }

    for &bb in &rpo {
        let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let Some((t_join, t_args, t_insts)) = resolve_arm(func, &preds, then_t) else {
            continue;
        };
        let Some((e_join, e_args, e_insts)) = resolve_arm(func, &preds, else_t) else {
            continue;
        };
        if t_join != e_join || t_args.len() != e_args.len() || t_join == bb {
            continue;
        }
        // Only fold if at most 4 differing params and every differing param is a single-reg scalar/ptr.
        let mut diff_count = 0usize;
        let mut all_ok = true;
        for (i, (&ta, &ea)) in t_args.iter().zip(&e_args).enumerate() {
            if ta != ea {
                diff_count += 1;
                let pty = func.ty(func.blocks[t_join.index()].params[i]);
                if !is_single_reg_scalar_or_ptr(func, pty) {
                    all_ok = false;
                    break;
                }
            }
        }
        if !all_ok || diff_count > 4 {
            continue;
        }
        // Materialize any trampoline constants and <=2 pure scalar insts directly into `bb`.
        let mut remapped: HashMap<ValueId, ValueId> = HashMap::default();
        for item in t_insts.into_iter().chain(e_insts) {
            match item {
                ArmInst::Const(old_v, data, ty) => {
                    let fact = match data {
                        ConstData::Scalar(c)
                            if !func
                                .types
                                .size_align(ty)
                                .is_some_and(|sa| sa.size > 8) =>
                        {
                            ValueFact::Const(c as u64)
                        }
                        _ => ValueFact::Unknown,
                    };
                    let cid = func.add_const(data);
                    let nv = func.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        ty,
                        fact,
                    );
                    remapped.insert(old_v, nv);
                }
                ArmInst::Pure(old_v, mut rec, ty, fact) => {
                    let rm = |x: u32, map: &HashMap<ValueId, ValueId>| -> u32 {
                        let vx = ValueId(x);
                        map.get(&vx).copied().unwrap_or(vx).0
                    };
                    match rec.op {
                        Opcode::UnaryOp | Opcode::Cast | Opcode::FieldAddr => {
                            rec.a = rm(rec.a, &remapped);
                        }
                        Opcode::BinOp => {
                            rec.a = rm(rec.a, &remapped);
                            rec.b = rm(rec.b, &remapped);
                        }
                        Opcode::Select => {
                            rec.aux = rm(rec.aux, &remapped);
                            rec.a = rm(rec.a, &remapped);
                            rec.b = rm(rec.b, &remapped);
                        }
                        _ => {}
                    }
                    let nv = func.append_inst(bb, rec, ty, fact);
                    remapped.insert(old_v, nv);
                }
            }
        }
        let mut merged_args = Vec::with_capacity(t_args.len());
        for (i, (&ta_raw, &ea_raw)) in t_args.iter().zip(&e_args).enumerate() {
            let ta = *remapped.get(&ta_raw).unwrap_or(&ta_raw);
            let ea = *remapped.get(&ea_raw).unwrap_or(&ea_raw);
            if ta == ea {
                merged_args.push(ta);
                continue;
            }
            let pty = func.ty(func.blocks[t_join.index()].params[i]);
            // Special case: `if cond { 1 } else { 0 }` -> `cond` directly when types match!
            if const_scalar_of(func, ta) == Some(1)
                && const_scalar_of(func, ea) == Some(0)
                && func.ty(cond) == pty
            {
                merged_args.push(cond);
                continue;
            }
            let sel = func.append_inst(
                bb,
                InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, ta.0, ea.0),
                pty,
                ValueFact::Unknown,
            );
            merged_args.push(sel);
        }
        let range = func.push_edge_args(&merged_args);
        func.blocks[bb.index()].term = Terminator::Goto(JumpTarget {
            block: t_join,
            args: range,
        });
        stats.branches_folded += 1;
    }
}

/// Remove unused `BlockParam`s and fold `BlockParam`s whose incoming edges all pass the same value.
pub(super) fn eliminate_redundant_block_params(func: &mut Function) {
    for _ in 0..3 {
        func.recompute_uses();
        let rpo = func.compute_rpo();
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in &rpo {
            in_rpo[bb.index()] = true;
        }
        // Collect incoming arguments per block from reachable predecessors.
        let mut incoming: Vec<Vec<Vec<ValueId>>> = vec![Vec::new(); func.blocks.len()];
        for &bb in &rpo {
            func.blocks[bb.index()].term.for_each_target(|t| {
                if t.block.index() < func.blocks.len() {
                    incoming[t.block.index()].push(func.edge_arg_slice(t.args).to_vec());
                }
            });
        }

        let mut keep_masks: Vec<Option<Vec<bool>>> = vec![None; func.blocks.len()];
        let mut changed = false;

        for &bb in &rpo {
            let params = func.blocks[bb.index()].params.clone();
            if params.is_empty() {
                continue;
            }
            let mut keep = vec![true; params.len()];
            let mut any_drop = false;
            let mut prepend_copies: Vec<ValueId> = Vec::new();
            for (pi, &bp) in params.iter().enumerate() {
                // 1. Unused BlockParam -> drop!
                if func.inst(bp).uses == 0 {
                    keep[pi] = false;
                    any_drop = true;
                    func.insts[bp.index()].mark_dead();
                    continue;
                }
                // 2. All incoming edges pass the exact same value `v` (ignoring self-loops `bp`).
                let edges = &incoming[bb.index()];
                if !edges.is_empty() {
                    let mut unique: Option<ValueId> = None;
                    let mut same = true;
                    for edge in edges {
                        let Some(&arg) = edge.get(pi) else {
                            same = false;
                            break;
                        };
                        if arg == bp {
                            continue;
                        }
                        match unique {
                            None => unique = Some(arg),
                            Some(prev) if prev == arg => {}
                            Some(_) => {
                                same = false;
                                break;
                            }
                        }
                    }
                    // Never emit `Copy(sibling_bp)` in the same sweep as dropping `sibling_bp`
                    // (the next sweep resolves chained sibling params in strict def-before-use order!).
                    if same && let Some(v) = unique && !params.contains(&v) {
                        keep[pi] = false;
                        any_drop = true;
                        let alias = func.inst(v).alias;
                        func.insts[bp.index()] =
                            InstRec::new(Opcode::Copy, alias, 0, v.0, 0);
                        func.facts[bp.index()] = func.fact(v);
                        prepend_copies.push(bp);
                    }
                }
            }
            if !prepend_copies.is_empty() {
                let old_insts = std::mem::take(&mut func.blocks[bb.index()].insts);
                prepend_copies.extend(old_insts);
                func.blocks[bb.index()].insts = prepend_copies;
            }
            if any_drop {
                changed = true;
                let new_params: Vec<ValueId> = func.blocks[bb.index()]
                    .params
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &p)| keep[i].then_some(p))
                    .collect();
                func.blocks[bb.index()].params = new_params;
                keep_masks[bb.index()] = Some(keep);
            }
        }

        if !changed {
            break;
        }
        // Rewrite edge arguments on all reachable blocks to match the narrowed `params`.
        for &bb in &rpo {
            let mut term = std::mem::replace(
                &mut func.blocks[bb.index()].term,
                Terminator::Unreachable,
            );
            let mut rewrite_target = |t: &mut JumpTarget| {
                if let Some(ref mask) = keep_masks[t.block.index()] {
                    let old_args = func.edge_arg_slice(t.args);
                    let filtered: Vec<ValueId> = old_args
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &a)| mask.get(i).copied().unwrap_or(false).then_some(a))
                        .collect();
                    t.args = func.push_edge_args(&filtered);
                }
            };
            match &mut term {
                Terminator::Goto(t) => rewrite_target(t),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } => {
                    rewrite_target(then_target);
                    rewrite_target(else_target);
                }
                Terminator::Switch {
                    cases, otherwise, ..
                } => {
                    for (_, t) in cases {
                        rewrite_target(t);
                    }
                    rewrite_target(otherwise);
                }
                Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
            }
            func.blocks[bb.index()].term = term;
        }
    }
}


/// Merge single-predecessor `Goto` chains (`bbA -> bbB`) in O(B) time.
pub fn merge_linear_blocks(func: &mut Function) {
    let mut merged_any = true;
    while merged_any {
        merged_any = false;
        let preds = func.predecessors();
        let rpo = func.compute_rpo();
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in &rpo {
            in_rpo[bb.index()] = true;
        }
        let mut pred_count = vec![0usize; func.blocks.len()];
        for &bb in &rpo {
            for &p in &preds[bb.index()] {
                if in_rpo[p.index()] {
                    pred_count[bb.index()] += 1;
                }
            }
        }
        for &bb in &rpo {
            let target = match func.blocks[bb.index()].term {
                Terminator::Goto(t)
                    if t.block != bb
                        && t.block != BlockId(0)
                        && pred_count[t.block.index()] == 1 =>
                {
                    t
                }
                _ => continue,
            };
            let dst = target.block;
            let args: Vec<ValueId> = func.edge_arg_slice(target.args).to_vec();
            let dst_params = std::mem::take(&mut func.blocks[dst.index()].params);
            let dst_insts = std::mem::take(&mut func.blocks[dst.index()].insts);
            let dst_term = std::mem::replace(
                &mut func.blocks[dst.index()].term,
                Terminator::Unreachable,
            );

            for (bp, arg) in dst_params.into_iter().zip(args) {
                let alias = func.inst(arg).alias;
                func.insts[bp.index()] = InstRec::new(Opcode::Copy, alias, 0, arg.0, 0);
                func.facts[bp.index()] = func.fact(arg);
                func.blocks[bb.index()].insts.push(bp);
            }
            func.blocks[bb.index()].insts.extend(dst_insts);
            func.blocks[bb.index()].term = dst_term;
            merged_any = true;
            break;
        }
    }
}


/// Prune `Branch` / `Switch` arms that target pure `Terminator::Unreachable` blocks
/// (such as `Assume(0)` UB-check blocks truncated during forward pass!).
pub(super) fn prune_unreachable_targets(func: &mut Function, stats: &mut ForwardStats) {
    let n = func.blocks.len();
    if n < 2 {
        return;
    }
    let mut is_pure_unreach = vec![false; n];
    let mut any_unreach = false;
    for (bi, blk) in func.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        if matches!(blk.term, Terminator::Unreachable)
            && blk.insts.iter().all(|&v| {
                let rec = func.inst(v);
                rec.is_dead() || !rec.is_pinned()
            })
        {
            is_pure_unreach[bi] = true;
            any_unreach = true;
        }
    }
    if !any_unreach {
        return;
    }
    for bi in 0..n {
        let mut term = std::mem::replace(&mut func.blocks[bi].term, Terminator::Unreachable);
        match &mut term {
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                let t_u = is_pure_unreach[then_target.block.index()];
                let e_u = is_pure_unreach[else_target.block.index()];
                if t_u && !e_u {
                    term = Terminator::Goto(*else_target);
                    stats.branches_folded += 1;
                } else if e_u && !t_u {
                    term = Terminator::Goto(*then_target);
                    stats.branches_folded += 1;
                } else if t_u && e_u {
                    term = Terminator::Unreachable;
                    stats.branches_folded += 1;
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let before = cases.len();
                cases.retain(|&(_, t)| !is_pure_unreach[t.block.index()]);
                let oth_u = is_pure_unreach[otherwise.block.index()];
                if cases.len() < before || oth_u {
                    stats.branches_folded += 1;
                    if oth_u {
                        if let Some((_, last_t)) = cases.pop() {
                            *otherwise = last_t;
                        } else {
                            func.blocks[bi].term = Terminator::Unreachable;
                            continue;
                        }
                    }
                    if cases.is_empty() {
                        term = Terminator::Goto(*otherwise);
                    } else if cases.len() == 1 && cases[0].0 == 0 {
                        term = Terminator::Branch {
                            cond: *discriminant,
                            then_target: *otherwise,
                            else_target: cases[0].1,
                        };
                    }
                }
            }
            _ => {}
        }
        func.blocks[bi].term = term;
    }
}

/// Downgrade `Opcode::CheckedBinOp` (`AddWithOverflow`/`SubWithOverflow`/`MulWithOverflow`)
/// to plain wrapping `Opcode::BinOp` (`Add`/`Sub`/`Mul`) whenever every live user extracts
/// ONLY the value at field/word `0` (i.e. the overflow flag at field/word `1` is dead).
/// Eliminates dead `setb`/`seto` + `movzbl` in release-mode iterator increments (e.g.
/// `Enumerate::next` in `httparse::parse_headers_iter_uninit`) and enables `lea`/IV opts.
pub(super) fn downgrade_dead_overflow_binops(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let n_insts = func.insts.len();
    let mut is_cand = vec![false; n_insts];
    let mut any_cand = false;
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if !rec.is_dead()
                && rec.op == Opcode::CheckedBinOp
                && matches!(
                    decode_binop(rec.aux),
                    BinaryOp::AddWithOverflow
                        | BinaryOp::SubWithOverflow
                        | BinaryOp::MulWithOverflow
                )
            {
                is_cand[v.index()] = true;
                any_cand = true;
            }
        }
    }
    if !any_cand {
        return;
    }

    let mut field0_users: HashMap<usize, Vec<ValueId>> = HashMap::default();
    for &bb in &rpo {
        let blk = &func.blocks[bb.index()];
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let is_field0 = matches!(rec.op, Opcode::Field | Opcode::ExtractWord) && rec.aux == 0;
            if is_field0 {
                let src = rec.a as usize;
                if src < n_insts && is_cand[src] {
                    let src_lhs = ValueId(func.inst(ValueId(rec.a)).a);
                    if func.scalar_int_info(func.ty(v)).is_some()
                        && func.scalar_int_info(func.ty(v)) == func.scalar_int_info(func.ty(src_lhs))
                    {
                        field0_users.entry(src).or_default().push(v);
                    } else {
                        is_cand[src] = false;
                    }
                }
                continue;
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts {
                    is_cand[op.index()] = false;
                }
            });
        }
        // Any CheckedBinOp used directly in a terminator (Return / edge args / etc.) is disqualified.
        match &blk.term {
            Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    if a.is_valid() && a.index() < n_insts {
                        is_cand[a.index()] = false;
                    }
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                if cond.is_valid() && cond.index() < n_insts {
                    is_cand[cond.index()] = false;
                }
                for t in [then_target, else_target] {
                    for &a in func.edge_arg_slice(t.args) {
                        if a.is_valid() && a.index() < n_insts {
                            is_cand[a.index()] = false;
                        }
                    }
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                if discriminant.is_valid() && discriminant.index() < n_insts {
                    is_cand[discriminant.index()] = false;
                }
                for (_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        if a.is_valid() && a.index() < n_insts {
                            is_cand[a.index()] = false;
                        }
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    if a.is_valid() && a.index() < n_insts {
                        is_cand[a.index()] = false;
                    }
                }
            }
            Terminator::Return(Some(rv)) => {
                if rv.is_valid() && rv.index() < n_insts {
                    is_cand[rv.index()] = false;
                }
            }
            Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
    }

    for (vi, users) in field0_users {
        if !is_cand[vi] || users.is_empty() {
            continue;
        }
        let rec = func.inst(ValueId(vi as u32));
        let plain_op = match decode_binop(rec.aux) {
            BinaryOp::AddWithOverflow => BinaryOp::Add,
            BinaryOp::SubWithOverflow => BinaryOp::Sub,
            BinaryOp::MulWithOverflow => BinaryOp::Mul,
            _ => continue,
        };
        let scalar_ty = func.ty(users[0]);
        let mut new_rec = InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(plain_op),
            rec.a,
            rec.b,
        );
        if rec.is_signed() {
            new_rec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
        }
        func.insts[vi] = new_rec;
        func.tys[vi] = scalar_ty;
        func.facts[vi] = ValueFact::Unknown;
        for u in users {
            func.insts[u.index()] = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, vi as u32, 0);
            stats.constants_folded += 1;
        }
    }
}

/// Unsigned range-check branch folding:
/// Collapses chained unsigned bounds branches:
///   `bb_a: if x >= lo { goto bb_b } else { goto fail }`
///   `bb_b: if x <= hi { goto pass } else { goto fail }`
/// (and reversed `<= hi` then `>= lo`, plus `Lt`/`Gt`/swapped-operand variants) into a single:
///   `bb_a: if x.wrapping_sub(lo) <= (hi - lo) { goto pass } else { goto fail }`
/// Halves branch density in ASCII/byte-class `match` loops (`semver::parse::identifier`,
/// `httparse`, `regex`) and eliminates diamond joins so load-CSE keeps the byte in a register.
pub(super) fn fold_unsigned_range_branches(func: &mut Function, stats: &mut ForwardStats) {
    fn strip_copies(func: &Function, mut v: ValueId) -> ValueId {
        for _ in 0..4 {
            if !v.is_valid() || v.index() >= func.insts.len() {
                break;
            }
            let r = func.inst(v);
            if r.op == Opcode::Copy {
                v = ValueId(r.a);
            } else {
                break;
            }
        }
        v
    }

    #[derive(Clone, Copy)]
    enum BoundKind {
        /// True arm means `x >= bound`.
        Lower(u64),
        /// True arm means `x <= bound`.
        Upper(u64),
    }

    fn extract_unsigned_bound(
        func: &Function,
        cond: ValueId,
        then_t: JumpTarget,
        else_t: JumpTarget,
    ) -> Option<(ValueId, u8, BoundKind, JumpTarget, JumpTarget)> {
        let cond = strip_copies(func, cond);
        let rec = func.inst(cond);
        if rec.is_dead() || rec.op != Opcode::BinOp || rec.is_signed() {
            return None;
        }
        let op = decode_binop(rec.aux);
        if !matches!(op, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge) {
            return None;
        }
        let lhs = ValueId(rec.a);
        let rhs = ValueId(rec.b);
        let (x, c, norm_op) = if let Some(c) = const_scalar_of(func, rhs) {
            (strip_copies(func, lhs), c, op)
        } else if let Some(c) = const_scalar_of(func, lhs) {
            let swapped = match op {
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::Le => BinaryOp::Ge,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::Ge => BinaryOp::Le,
                _ => return None,
            };
            (strip_copies(func, rhs), c, swapped)
        } else {
            return None;
        };
        let (bits, signed) = func.scalar_int_info(func.ty(x))?;
        if signed || !matches!(bits, 8 | 16 | 32 | 64) {
            return None;
        }
        let max_val: u64 = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        if c > max_val {
            return None;
        }
        match norm_op {
            BinaryOp::Ge => Some((x, bits, BoundKind::Lower(c), then_t, else_t)),
            BinaryOp::Gt => {
                let lo = c.checked_add(1).filter(|&v| v <= max_val)?;
                Some((x, bits, BoundKind::Lower(lo), then_t, else_t))
            }
            BinaryOp::Lt => Some((x, bits, BoundKind::Lower(c), else_t, then_t)),
            BinaryOp::Le => Some((x, bits, BoundKind::Upper(c), then_t, else_t)),
            _ => None,
        }
    }

    for _iter in 0..8 {
        func.recompute_uses();
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in &dom.rpo {
            in_rpo[bb.index()] = true;
        }
        let mut folded_any = false;

        for &bb_a in &dom.rpo {
            let Terminator::Branch {
                cond: c1,
                then_target: t1,
                else_target: e1,
            } = func.blocks[bb_a.index()].term
            else {
                continue;
            };
            let Some((x1, bits1, b1, next_t, fail_t)) =
                extract_unsigned_bound(func, c1, t1, e1)
            else {
                continue;
            };
            let next_bb = next_t.block;
            if next_bb == bb_a
                || next_bb == BlockId(0)
                || !next_t.args.is_empty()
                || !func.blocks[next_bb.index()].params.is_empty()
            {
                continue;
            }
            let rpreds: usize = preds[next_bb.index()]
                .iter()
                .filter(|p| in_rpo[p.index()])
                .count();
            if rpreds != 1 {
                continue;
            }
            let Terminator::Branch {
                cond: c2,
                then_target: t2,
                else_target: e2,
            } = func.blocks[next_bb.index()].term
            else {
                continue;
            };
            // Ensure `next_bb` has no side effects and none of its values are used outside `next_bb`
            // in O(1) using saturating `uses` counts compared to uses strictly inside `next_bb`!
            let next_insts = &func.blocks[next_bb.index()].insts;
            let all_pure_local = next_insts.len() <= 6
                && next_insts.iter().all(|&v| {
                    let r = func.inst(v);
                    r.is_dead()
                        || matches!(r.op, Opcode::Const | Opcode::Copy | Opcode::BinOp)
                            && !r.is_pinned()
                            && r.uses < u8::MAX
                });
            if !all_pure_local {
                continue;
            }
            let mut local_uses = [0u16; 6];
            let mut live_defs: Vec<(usize, ValueId)> = Vec::new();
            for &v in next_insts {
                if !func.inst(v).is_dead() {
                    live_defs.push((live_defs.len(), v));
                }
            }
            let mut count_use = |op: ValueId| {
                for &(idx, dv) in &live_defs {
                    if op == dv {
                        local_uses[idx] = local_uses[idx].saturating_add(1);
                    }
                }
            };
            for &v in next_insts {
                if !func.inst(v).is_dead() {
                    func.for_each_operand(v, &mut count_use);
                }
            }
            count_use(c2);
            for t in [t2, e2] {
                for &a in func.edge_arg_slice(t.args) {
                    count_use(a);
                }
            }
            let escapes = live_defs
                .iter()
                .any(|&(idx, dv)| u16::from(func.inst(dv).uses) > local_uses[idx]);
            if escapes {
                continue;
            }

            // Try matching `c2` as either `Lower`/`Upper` with matching `fail_t`.
            let Some((x2, bits2, b2, pass_t, fail_t2)) =
                extract_unsigned_bound(func, c2, t2, e2)
            else {
                continue;
            };
            // Check both normal orientation (`next_bb` succeeds -> `pass_t`, fails -> `fail_t`)
            // and inverted orientation (e.g. `c2` was `x > hi` -> `fail_t` else `pass_t`!).
            let matched = if x1 == x2
                && bits1 == bits2
                && fail_t2.block == fail_t.block
                && func.edge_arg_slice(fail_t2.args) == func.edge_arg_slice(fail_t.args)
            {
                Some((b2, pass_t))
            } else if x1 == x2
                && bits1 == bits2
                && pass_t.block == fail_t.block
                && func.edge_arg_slice(pass_t.args) == func.edge_arg_slice(fail_t.args)
            {
                // Inverted: `b2` holds on the `fail` edge, so its complement holds on `pass`!
                let max_val: u64 = if bits1 == 64 { u64::MAX } else { (1u64 << bits1) - 1 };
                match b2 {
                    BoundKind::Lower(lo2) if lo2 > 0 => Some((BoundKind::Upper(lo2 - 1), fail_t2)),
                    BoundKind::Upper(hi2) if hi2 < max_val => {
                        Some((BoundKind::Lower(hi2 + 1), fail_t2))
                    }
                    _ => None,
                }
            } else {
                None
            };
            let Some((b2_norm, final_pass_t)) = matched else {
                continue;
            };
            let (lo, hi) = match (b1, b2_norm) {
                (BoundKind::Lower(lo), BoundKind::Upper(hi))
                | (BoundKind::Upper(hi), BoundKind::Lower(lo)) => (lo, hi),
                _ => continue,
            };
            let max_val: u64 = if bits1 == 64 { u64::MAX } else { (1u64 << bits1) - 1 };
            if lo > hi || (lo == 0 && hi == max_val) {
                continue;
            }
            let x_ty = func.ty(x1);
            let bool_ty = func.types.intern(
                TypeShape::Bool,
                Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
            );
            let diff = if lo == 0 {
                x1
            } else {
                let cid = func.consts.len() as u32;
                func.consts.push(ConstData::Scalar(lo as u128));
                let c_lo = func.append_inst(
                    bb_a,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid, 0, 0),
                    x_ty,
                    ValueFact::Const(lo),
                );
                func.append_inst(
                    bb_a,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Sub),
                        x1.0,
                        c_lo.0,
                    ),
                    x_ty,
                    ValueFact::Unknown,
                )
            };
            let span = hi - lo;
            let cid = func.consts.len() as u32;
            func.consts.push(ConstData::Scalar(span as u128));
            let c_span = func.append_inst(
                bb_a,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid, 0, 0),
                x_ty,
                ValueFact::Const(span),
            );
            let new_cond = func.append_inst(
                bb_a,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Le),
                    diff.0,
                    c_span.0,
                ),
                bool_ty,
                ValueFact::Unknown,
            );
            func.blocks[bb_a.index()].term = Terminator::Branch {
                cond: new_cond,
                then_target: final_pass_t,
                else_target: fail_t,
            };
            stats.branches_folded += 1;
            folded_any = true;
            break;
        }
        if !folded_any {
            break;
        }
    }
}

