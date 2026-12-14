use super::*;
use kfrc_body::fx_hash::HashSet;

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
    run_switchify(func, &mut dummy);
    simplify_diamond_branches(func, &mut dummy);
    eliminate_redundant_block_params(func);
    merge_linear_blocks(func);
}

/// Wave 20 (`cfg_switchify`): Merge cascaded equality/inequality branches testing the same
/// unsigned integer scalar `x` against distinct constants into a single `Terminator::Switch`.
///
/// Transforms:
/// ```text
///   B0: Branch(Eq(x, k0) ? T0 : B1)
///   B1: Branch(Eq(x, k1) ? T1 : B2)
///   B2: Branch(Eq(x, k2) ? T2 : Default)
/// ```
/// (or an existing `Switch` whose `otherwise` block continues testing `x == k_next`)
/// into `Switch(x, [(k0, T0), (k1, T1), (k2, T2)], Default)`, enabling downstream
/// dense-range and bitmask switch reductions.
pub(super) fn run_switchify(func: &mut Function, stats: &mut ForwardStats) {
    if PassEnv::get().is_disabled("cfg_switchify") || func.blocks.len() < 3 {
        return;
    }
    func.recompute_uses();
    let preds = func.predecessors();
    let rpo = func.compute_rpo();
    let mut in_rpo = vec![false; func.blocks.len()];
    for &b in &rpo {
        in_rpo[b.index()] = true;
    }

    // Match `Branch(Eq/Ne(x, Const(k)))` returning `(x, key, match_target, fallthrough_target, cond_inst)`.
    let match_eq_branch = |f: &Function, bb: BlockId| -> Option<(ValueId, u64, JumpTarget, JumpTarget, ValueId)> {
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = f.blocks[bb.index()].term
        else {
            return None;
        };
        let crec = f.inst(cond);
        if crec.is_dead() || crec.op != Opcode::BinOp {
            return None;
        }
        let bop = decode_binop(crec.aux);
        if !matches!(bop, BinaryOp::Eq | BinaryOp::Ne) {
            return None;
        }
        let a = ValueId(crec.a);
        let b = ValueId(crec.b);
        let (x, raw_k) = if let Some(k) = const_scalar_of(f, b) {
            (a, k)
        } else if let Some(k) = const_scalar_of(f, a) {
            (b, k)
        } else {
            return None;
        };
        let (bits, signed) = f.scalar_int_info(f.ty(x))?;
        if signed || !matches!(bits, 8 | 16 | 32 | 64) {
            return None;
        }
        let key = if bits < 64 {
            raw_k & ((1u64 << bits) - 1)
        } else {
            raw_k
        };
        let (match_t, fall_t) = if bop == BinaryOp::Eq {
            (then_target, else_target)
        } else {
            (else_target, then_target)
        };
        Some((x, key, match_t, fall_t, cond))
    };

    // Verify intermediate block `mid` has unique reachable pred `prev`, no params, no side effects,
    // and defines no live value escaping outside `mid` (so bypassing `mid` preserves strict SSA).
    let is_pure_chain_block = |f: &Function, mid: BlockId, prev: BlockId, cond_v: ValueId| -> bool {
        if mid == BlockId(0) || !f.blocks[mid.index()].params.is_empty() {
            return false;
        }
        let mut rpred_count = 0usize;
        let mut pred_is_prev = false;
        for &p in &preds[mid.index()] {
            if in_rpo[p.index()] {
                rpred_count += 1;
                if p == prev {
                    pred_is_prev = true;
                }
            }
        }
        if rpred_count != 1 || !pred_is_prev {
            return false;
        }
        let crec = f.inst(cond_v);
        if crec.uses != 1 {
            return false;
        }
        let mut mid_defs: HashSet<ValueId> = HashSet::default();
        for &v in &f.blocks[mid.index()].insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            mid_defs.insert(v);
            if v == cond_v {
                continue;
            }
            if r.op == Opcode::Const && r.uses <= 1 {
                // Must only be used by `cond_v` (or unused).
                if r.uses == 1 && v != ValueId(crec.a) && v != ValueId(crec.b) {
                    return false;
                }
                continue;
            }
            return false;
        }
        // Ensure `mid`'s terminator targets don't pass any value defined inside `mid`.
        let mut escapes = false;
        f.blocks[mid.index()].term.for_each_target(|t| {
            for &arg in f.edge_arg_slice(t.args) {
                if mid_defs.contains(&arg) {
                    escapes = true;
                }
            }
        });
        !escapes
    };

    let mut consumed: HashSet<BlockId> = HashSet::default();
    for &head in &rpo {
        if consumed.contains(&head) {
            continue;
        }
        let (x, orig_cases_len, mut cases, mut seen_keys, mut cur_fall, head_cond_opt) =
            match &func.blocks[head.index()].term {
                Terminator::Switch {
                    discriminant,
                    cases: existing_cases,
                    otherwise,
                } => {
                    let Some((bits, signed)) = func.scalar_int_info(func.ty(*discriminant)) else {
                        continue;
                    };
                    if signed || !matches!(bits, 8 | 16 | 32 | 64) {
                        continue;
                    }
                    let mut seen = HashSet::default();
                    for &(k, _) in existing_cases {
                        seen.insert(k);
                    }
                    (
                        *discriminant,
                        existing_cases.len(),
                        existing_cases.clone(),
                        seen,
                        *otherwise,
                        None,
                    )
                }
                Terminator::Branch { .. } => {
                    let Some((x, k0, match_t0, fall_t0, cond0)) = match_eq_branch(func, head)
                    else {
                        continue;
                    };
                    let mut seen = HashSet::default();
                    seen.insert(k0);
                    (x, 0usize, vec![(k0, match_t0)], seen, fall_t0, Some(cond0))
                }
                _ => continue,
            };

        let mut prev_bb = head;
        let mut chain_blocks: Vec<BlockId> = Vec::new();
        while chain_blocks.len() < 64 {
            if !cur_fall.args.is_empty() {
                break;
            }
            let mid = cur_fall.block;
            if mid == head || consumed.contains(&mid) || chain_blocks.contains(&mid) {
                break;
            }
            let Some((mx, mk, m_match, m_fall, m_cond)) = match_eq_branch(func, mid) else {
                break;
            };
            if mx != x || !is_pure_chain_block(func, mid, prev_bb, m_cond) {
                break;
            }
            if seen_keys.insert(mk) {
                cases.push((mk, m_match));
            }
            chain_blocks.push(mid);
            prev_bb = mid;
            cur_fall = m_fall;
        }

        let should_commit = if orig_cases_len == 0 {
            cases.len() >= 3
        } else {
            !chain_blocks.is_empty() && cases.len() > orig_cases_len
        };
        if !should_commit {
            continue;
        }

        func.blocks[head.index()].term = Terminator::Switch {
            discriminant: x,
            cases,
            otherwise: cur_fall,
        };
        if let Some(c0) = head_cond_opt
            && func.inst(c0).uses <= 1
        {
            func.inst_mut(c0).mark_dead();
        }
        for &cb in &chain_blocks {
            consumed.insert(cb);
        }
        stats.branches_folded += chain_blocks.len() as u32;
    }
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
            if func.ty(cur) != func.ty(ValueId(rec.a)) {
                break;
            }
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
    if !PassEnv::get().is_disabled("phi_three_way_cmp")
        && (reduce::unwrap_three_way_cmp(func, cur).is_some()
            || reduce::unwrap_select_three_way_cmp(func, cur).is_some())
        && let Some(el) = func.types.enum_layout(func.ty(cur))
        && matches!(el.encoding, kfrc_body::TagEncoding::Niche { .. })
        && kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(cur)) == 1
        && let (Some((_, d_lt)), Some((_, d_eq)), Some((_, d_gt))) = (
            kfrc_cfg_ir::abi::decode_niche_variant(&func.types, func.ty(cur), 0xff),
            kfrc_cfg_ir::abi::decode_niche_variant(&func.types, func.ty(cur), 0x00),
            kfrc_cfg_ir::abi::decode_niche_variant(&func.types, func.ty(cur), 0x01),
        )
        && d_lt == d_eq
        && d_eq == d_gt
    {
        return Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(
            func,
            dst_ty,
            u128::from(d_eq),
        ));
    }
    None
}

pub(super) fn rewrite_val_in_block(func: &mut Function, bb: BlockId, old_v: ValueId, new_v: ValueId) {
    let sub = |v: ValueId| if v == old_v { new_v } else { v };
    let insts = func.blocks[bb.index()].insts.clone();
    for v in insts {
        if !func.insts()[v.index()].is_dead() {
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
        let mut tracked_val = vec![false; func.num_insts()];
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
        // The new output CFG may not have had its loop metadata rebuilt yet.
        let allow_snapshot = !PassEnv::get().is_disabled("join_snapshot")
            && dom.rpo.iter().all(|&bb| preds[bb.index()].iter().all(|p| {
                !in_rpo[p.index()] || dom.rpo_pos[p.index()] < dom.rpo_pos[bb.index()]
            }));
        for &join in &dom.rpo {
            if join == BlockId(0) {
                continue;
            }
            if let Terminator::Branch { then_target, else_target, .. } = func.blocks[join.index()].term
                && then_target.block == else_target.block
                && !then_target.args.is_empty()
                && let Some(count) = tag_path::bypass(func, join, &dom, &preds, &use_blocks)
            {
                stats.branches_folded += count as u32;
                threaded_any = true;
                break;
            }
            if tag_path::sink_pack(func, join, &use_blocks).is_some() {
                threaded_any = true;
                break;
            }
            if func.blocks[join.index()].params.is_empty() {
                continue;
            }
            if tag_path::split_retest(func, join, &preds).is_some() {
                stats.branches_folded += 1;
                threaded_any = true;
                break;
            }
            let blk = &func.blocks[join.index()];
            let mut live_insts: Vec<ValueId> = blk
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            let snapshot = if allow_snapshot {
                join_snapshot::Snapshot::plan(func, join, &live_insts, &preds, &use_blocks)
            } else {
                None
            };
            if let Some(plan) = &snapshot {
                live_insts.retain(|&v| plan.retains(v));
            }
            if live_insts.len() > 4 {
                continue;
            }
            // Bypassing the join must preserve dominance for values used beyond it.
            // Scalar literals and fieldless variants can move to its immediate dominator once
            // we know an edge will thread. Other escaping instructions block threading.
            let fieldless = |rec: InstRec| rec.op == Opcode::MakeVariant && rec.b == 0;
            let mut hoist_literals = Vec::new();
            let mut sink_addresses = Vec::new();
            let blocked = live_insts.iter().any(|&v| {
                let external = use_blocks.get(&v).is_some_and(|uses| uses.iter().any(|&b| b != join));
                let mut on_edge = false;
                blk.term.for_each_target(|t| on_edge |= func.edge_arg_slice(t.args).contains(&v));
                if !external && !on_edge {
                    return false;
                }
                let rec = func.inst(v);
                // A panic location used only by one successor need not
                // keep an Option/Result join or execute on the hot path.
                if !on_edge && rec.op == Opcode::Const && !rec.is_pinned()
                    && matches!(func.consts[rec.aux as usize], ConstData::SymbolAddress { .. })
                    && let Some(&[target]) = use_blocks.get(&v).map(Vec::as_slice)
                    && target != join && target != BlockId(0)
                    && preds[target.index()] == [join]
                    && func.blocks[target.index()].required_features == blk.required_features
                {
                    sink_addresses.push((v, target));
                    return false;
                }
                if fieldless(rec)
                    || rec.op == Opcode::Const && matches!(func.consts[rec.aux as usize], ConstData::Scalar(_))
                {
                    hoist_literals.push(v);
                    false
                } else {
                    true
                }
            });
            if blocked {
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
            // Pinned instructions cannot move, even if they have no operands.
            if live_insts.iter().any(|&v| {
                let rec = func.inst(v);
                rec.is_pinned() || !fieldless(rec) && !matches!(
                    rec.op,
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
                    && !matches!(func.types.shape(func.ty(ValueId(trec.a))), TypeShape::Float { .. })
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

            if let Some(plan) = snapshot {
                plan.commit(func, join, dom.idom[join.index()]);
            }
            for (addr, target) in sink_addresses {
                func.blocks[join.index()].insts.retain(|&v| v != addr);
                func.blocks[target.index()].insts.insert(0, addr);
            }
            if !hoist_literals.is_empty() {
                func.blocks[join.index()].insts.retain(|v| !hoist_literals.contains(v));
                func.blocks[dom.idom[join.index()].index()].insts.extend(hoist_literals);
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
                // Use the chosen *edge*: two arms can share a block but pass
                // different arguments. Step 1 appended sunk params after these.
                let old_a = func.edge_arg_slice(orig_chosen.args);
                let mut mapped: Vec<ValueId> = old_a
                    .iter()
                    .map(|&a| join_params.iter().position(|&jp| jp == a).map_or(a, |pi| pred_args[pi]))
                    .collect();
                mapped.extend(sink_pairs.iter().filter_map(|&(pi, target)| {
                    (target == orig_chosen.block).then_some(pred_args[pi])
                }));
                let range = func.push_edge_args(&mapped);
                func.blocks[p_bb.index()].term = Terminator::Goto(JumpTarget {
                    block: orig_chosen.block,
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

/// A short-circuit expression can repeat the branch comparison on a shared arm:
/// `if c { join(false) } else { shared: join(c) }`. Use the fact from this
/// edge only; other predecessors of the shared arm may still need the comparison.
fn equivalent_comparison_arm(
    f: &Function,
    cond: ValueId,
    on_true: bool,
    arm: JumpTarget,
    direct: JumpTarget,
) -> bool {
    let block = &f.blocks[arm.block.index()];
    let Terminator::Goto(join) = block.term else {
        return false;
    };
    if join.block != direct.block || !block.params.is_empty() || arm.block == direct.block {
        return false;
    }
    let mut live = block
        .insts
        .iter()
        .copied()
        .filter(|&v| !f.inst(v).is_dead());
    let Some(test) = live.next() else {
        return false;
    };
    if live.next().is_some() {
        return false;
    }
    let (a, b) = (f.inst(cond), f.inst(test));
    if a.op != Opcode::BinOp
        || b.op != Opcode::BinOp
        || b.is_pinned()
        || a.is_signed() != b.is_signed()
    {
        return false;
    }
    let (a_op, b_op) = (decode_binop(a.aux), decode_binop(b.aux));
    if invert_cmp_op(b_op).is_none()
        || !matches!(
            f.types.shape(f.ty(ValueId(a.a))),
            TypeShape::Int { .. } | TypeShape::Char | TypeShape::Bool
        )
        || f.ty(ValueId(a.a)) != f.ty(ValueId(a.b))
    {
        return false;
    }
    let Some(inverted) = invert_cmp_op(a_op) else {
        return false;
    };
    let fact = if on_true { a_op } else { inverted };
    let fact = if a.a == b.a && a.b == b.b {
        fact
    } else if a.a == b.b && a.b == b.a {
        swap_cmp_op(fact)
    } else {
        return false;
    };
    let Some(result) = cmp_implies(fact, b_op) else {
        return false;
    };
    let args = f.edge_arg_slice(join.args);
    let other = f.edge_arg_slice(direct.args);
    args.len() == other.len()
        && args.iter().zip(other).all(|(&v, &w)| {
            if v == test {
                const_scalar_of(f, w) == Some(u64::from(result))
            } else {
                v == w
            }
        })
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

    let allow_spec_load = !kfrc_cfg_ir::PassEnv::get().is_disabled("deref_speculative_load");

    // Helper: if `target` is a direct join or a single-pred trampoline `Goto(join)` containing
    // only `Const`, `Copy`, at most 4 pure non-trapping single-reg scalar insts, and (optionally)
    // at most 1 provably non-faulting, race-free scalar `Load` (`deref_args` / unescaped local
    // slot), return `(join_block, resolved_args, arm_insts)`.
    fn resolve_arm(
        func: &Function,
        preds: &[Vec<BlockId>],
        target: JumpTarget,
        allow_spec_load: bool,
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
            let mut live_slots: Vec<kfrc_cfg_ir::ir::SlotId> = Vec::new();
            let mut pure_count = 0usize;
            let mut load_count = 0usize;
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
                    Opcode::StorageLive => {
                        live_slots.push(kfrc_cfg_ir::ir::SlotId(rec.aux));
                    }
                    Opcode::Assume | Opcode::StorageDead | Opcode::Escape => {}
                    Opcode::Load => {
                        if !allow_spec_load || load_count >= 1 || pure_count >= 4 {
                            return None;
                        }
                        let ty = func.ty(v);
                        if !is_single_reg_scalar_or_ptr(func, ty) {
                            return None;
                        }
                        let size = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(func, ty));
                        if !matches!(size, 1 | 2 | 4 | 8) {
                            return None;
                        }
                        if !crate::semantic::SemanticQuery::new(func, &[], None)
                            .is_speculatable_load(
                                bb,
                                v,
                                crate::semantic::SpecLoadMode::BranchSelect {
                                    live_slots_in_arm: &live_slots,
                                },
                            )
                        {
                            return None;
                        }
                        let mut mrec = rec;
                        let vx = ValueId(mrec.a);
                        mrec.a = copy_map.get(&vx).copied().unwrap_or(vx).0;
                        load_count += 1;
                        pure_count += 1;
                        arm_insts.push(ArmInst::Pure(v, mrec, ty, func.fact(v)));
                    }
                    Opcode::BinOp
                    | Opcode::UnaryOp
                    | Opcode::Cast
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Select => {
                        if pure_count >= 4 {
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
                            Opcode::IndexAddr => {
                                is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.a)))
                                    && is_single_reg_scalar_or_ptr(func, func.ty(ValueId(rec.b)))
                            }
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
                            Opcode::BinOp | Opcode::IndexAddr => {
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
        if func.blocks[bb.index()].loop_depth != 0 {
            let direct = if equivalent_comparison_arm(func, cond, true, then_t, else_t) {
                Some(else_t)
            } else if equivalent_comparison_arm(func, cond, false, else_t, then_t) {
                Some(then_t)
            } else {
                None
            };
            if let Some(target) = direct {
                func.set_term(bb, Terminator::Goto(target));
                stats.branches_folded += 1;
                continue;
            }
        }
        let Some((t_join, t_args, t_insts)) =
            resolve_arm(func, &preds, then_t, allow_spec_load)
        else {
            continue;
        };
        let Some((e_join, e_args, e_insts)) =
            resolve_arm(func, &preds, else_t, allow_spec_load)
        else {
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
                        Opcode::UnaryOp | Opcode::Cast | Opcode::FieldAddr | Opcode::Load => {
                            rec.a = rm(rec.a, &remapped);
                        }
                        Opcode::BinOp | Opcode::IndexAddr => {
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
                let alias = func.value_ptr_alias(arg);
                func.insts_mut()[bp.index()] = InstRec::new(Opcode::Copy, alias, 0, arg.0, 0);
                func.facts_mut()[bp.index()] = func.fact(arg);
                func.blocks[bb.index()].insts.push(bp);
            }
            func.blocks[bb.index()].cold_path_hint |=
                func.blocks[target.block.index()].cold_path_hint;
            func.blocks[bb.index()].insts.extend(dst_insts);
            let err = func.blocks[dst.index()].returns_err;
            func.blocks[bb.index()].returns_err |= err;
            func.blocks[bb.index()].is_cold |= err;
            func.blocks[bb.index()].term = dst_term;
            merged_any = true;
            break;
        }
    }
}


/// An untagged constructor cannot have an all-zero representation when
/// that exact word encodes another variant. This is a layout property,
/// independent of the enum's *source* discriminant or the payload's IR type.
pub(super) fn excludes_zero_word(f: &Function, ty: TyId, variant: u32) -> bool {
    let Some(layout) = f.types.enum_layout(ty) else { return false };
    let kfrc_body::TagEncoding::Niche {
        untagged_variant, niche_variants, niche_start: 0
    } = &layout.encoding else { return false };
    let word = |ty| f.types.size_align(ty).is_some_and(|sa| sa.size == 8);
    variant == *untagged_variant && !niche_variants.contains(untagged_variant)
        && !niche_variants.is_empty() && word(ty)
        && layout.tag.is_some_and(|t| t.offset == 0 && word(t.ty))
}

// A zero niche cannot supply a reference for an unconditional non-ZST
// read. Inspect only the first two instructions: even a branch, a trap,
// or a call before the read would invalidate this proof.
fn reads_absent_reference(f: &Function, target: JumpTarget) -> bool {
    let b = &f.blocks[target.block.index()];
    let &[field, read, ..] = b.insts.as_slice() else { return false };
    let r = f.inst(field);
    let load = f.inst(read);
    if r.op != Opcode::VariantPayload || r.b != 0 || r.is_dead() || r.is_pinned()
        || load.op != Opcode::Load || load.a != field.0 || load.aux != 0
        || load.is_dead() || load.is_pinned()
    {
        return false;
    }
    let param = ValueId(r.a);
    let Some(i) = b.params.iter().position(|&v| v == param) else { return false };
    let Some(&arg) = f.edge_arg_slice(target.args).get(i) else { return false };
    if f.inst(arg).op != Opcode::Const || const_scalar_of(f, arg) != Some(0)
        || f.ty(arg) != f.ty(param)
    {
        return false;
    }
    let TypeShape::Reference { pointee, .. } = *f.types.shape(f.ty(field)) else {
        return false;
    };
    excludes_zero_word(f, f.ty(param), r.aux)
        && f.types.size_align(f.ty(field)).is_some_and(|sa| sa.size == 8)
        && pointee == f.ty(read)
        && f.types.size_align(pointee).is_some_and(|sa| sa.size > 0)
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
        if (matches!(blk.term, Terminator::Unreachable)
            || matches!(blk.term, Terminator::Goto(t) if !t.args.is_empty()
                && blk.insts.iter().all(|&v| func.inst(v).op == Opcode::Const)
                && reads_absent_reference(func, t)))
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
    let n_insts = func.num_insts();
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
        func.insts_mut()[vi] = new_rec;
        func.set_ty(ValueId(vi as u32), scalar_ty);
        func.facts_mut()[vi] = ValueFact::Unknown;
        for u in users {
            func.insts_mut()[u.index()] = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, vi as u32, 0);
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
            if !v.is_valid() || v.index() >= func.num_insts() {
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
            // L29: NEVER count `t2`/`e2` edge arguments as local uses inside `next_bb`!
            // If `t2` or `e2` passes a value defined inside `next_bb`, bypassing `next_bb`
            // would leave a dangling SSA edge argument whose defining block is now dead!
            let edge_uses_local_def = [t2, e2].iter().any(|t| {
                func.edge_arg_slice(t.args)
                    .iter()
                    .any(|&a| live_defs.iter().any(|&(_, dv)| dv == a))
            });
            let escapes = edge_uses_local_def
                || live_defs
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

/// Wave 6B (`phi_three_way_cmp`): Thread small `BlockParam` join blocks that branch/switch on a
/// merged three-way `Ordering` / `Option<Ordering>` (`BinaryOp::Cmp`) back into their incoming
/// edges so Wave 5B's `unwrap_three_way_cmp` lowers every predecessor directly to `cmp + jcc`
/// (eliminating `seta/setb/sub/and/movsbq/test` in `#[derive(PartialOrd, Ord)]`, `IntervalSet`,
/// `quicksort`, and `binary_search`).
pub(super) fn thread_three_way_cmp_joins(func: &mut Function, stats: &mut ForwardStats) {
    if PassEnv::get().is_disabled("phi_three_way_cmp") {
        return;
    }
    for _iter in 0..8 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let n_blocks = func.blocks.len();
        let mut in_rpo = vec![false; n_blocks];
        for &bb in &dom.rpo {
            in_rpo[bb.index()] = true;
        }
        let n_insts = func.num_insts();
        let mut def_block: Vec<Option<BlockId>> = vec![None; n_insts];
        for &p in &func.param_values {
            if p.index() < def_block.len() {
                def_block[p.index()] = Some(BlockId(0));
            }
        }
        for &bb in &dom.rpo {
            for &p in &func.blocks[bb.index()].params {
                if p.index() < def_block.len() {
                    def_block[p.index()] = Some(bb);
                }
            }
            for &v in &func.blocks[bb.index()].insts {
                if v.index() < def_block.len() {
                    def_block[v.index()] = Some(bb);
                }
            }
        }
        let mut used_outside = vec![false; n_insts];
        for &bb in &dom.rpo {
            let mut note = |op: ValueId| {
                if op.is_valid()
                    && op.index() < def_block.len()
                    && def_block[op.index()].is_some_and(|db| db != bb)
                {
                    used_outside[op.index()] = true;
                }
            };
            for &v in &func.blocks[bb.index()].insts {
                if !func.inst(v).is_dead() {
                    func.for_each_operand(v, &mut note);
                }
            }
            match &func.blocks[bb.index()].term {
                Terminator::Return(Some(rv)) => note(*rv),
                Terminator::Branch { cond, .. } => note(*cond),
                Terminator::Switch { discriminant, .. } => note(*discriminant),
                _ => {}
            }
            func.blocks[bb.index()].term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    note(a);
                }
            });
        }

        let mut threaded_any = false;
        'join_loop: for &join in &dom.rpo {
            if join == BlockId(0) {
                continue;
            }
            let jb = &func.blocks[join.index()];
            if jb.params.is_empty() || jb.is_feature_guard {
                continue;
            }
            let term_val = match &jb.term {
                Terminator::Branch { cond, .. } => *cond,
                Terminator::Switch { discriminant, .. } => *discriminant,
                _ => continue,
            };
            let mut has_self_loop = false;
            jb.term.for_each_target(|t| {
                if t.block == join {
                    has_self_loop = true;
                }
            });
            if has_self_loop {
                continue;
            }
            if jb.params.iter().any(|&p| used_outside[p.index()]) {
                continue;
            }
            let live_insts: Vec<ValueId> = jb
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if live_insts.len() > 6 {
                continue;
            }
            for &v in &live_insts {
                if used_outside[v.index()] {
                    continue 'join_loop;
                }
                let r = func.inst(v);
                if r.is_pinned()
                    || !matches!(
                        r.op,
                        Opcode::Const
                            | Opcode::Copy
                            | Opcode::Cast
                            | Opcode::BinOp
                            | Opcode::Discriminant
                            | Opcode::VariantPayload
                    )
                {
                    continue 'join_loop;
                }
            }

            // Trace `term_val` through transparent wrappers / single constant comparison to a `BlockParam`.
            let mut cur = term_val;
            let mut peeled_cmp = false;
            let mut matched_pi: Option<usize> = None;
            for _ in 0..8 {
                if let Some(pi) = jb.params.iter().position(|&p| p == cur) {
                    matched_pi = Some(pi);
                    break;
                }
                if def_block.get(cur.index()).copied().flatten() != Some(join) {
                    break;
                }
                let r = func.inst(cur);
                match r.op {
                    Opcode::Copy | Opcode::Discriminant | Opcode::VariantPayload => {
                        cur = ValueId(r.a);
                    }
                    Opcode::Cast
                        if matches!(
                            decode_cast(r.aux),
                            CastKind::IntToInt | CastKind::Transmute
                        ) =>
                    {
                        cur = ValueId(r.a);
                    }
                    Opcode::BinOp => {
                        let op = decode_binop(r.aux);
                        let (l, rr) = (ValueId(r.a), ValueId(r.b));
                        if op == BinaryOp::BitAnd {
                            if const_scalar_of(func, rr) == Some(0xff) {
                                cur = l;
                            } else if const_scalar_of(func, l) == Some(0xff) {
                                cur = rr;
                            } else {
                                break;
                            }
                        } else if !peeled_cmp
                            && matches!(
                                op,
                                BinaryOp::Eq
                                    | BinaryOp::Ne
                                    | BinaryOp::Lt
                                    | BinaryOp::Le
                                    | BinaryOp::Gt
                                    | BinaryOp::Ge
                            )
                        {
                            peeled_cmp = true;
                            if const_scalar_of(func, rr).is_some() {
                                cur = l;
                            } else if const_scalar_of(func, l).is_some() {
                                cur = rr;
                            } else {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            let Some(bp_pi) = matched_pi else {
                continue;
            };

            // Collect every reachable incoming edge into `join`.
            #[derive(Clone, Copy)]
            enum EdgeSlot {
                Goto,
                BranchThen,
                BranchElse,
                SwitchCase(usize),
                SwitchOther,
            }
            let mut incoming: Vec<(BlockId, EdgeSlot, Vec<ValueId>)> = Vec::new();
            let mut unique_preds: Vec<BlockId> = Vec::new();
            for &p in &preds[join.index()] {
                if !in_rpo[p.index()] {
                    continue;
                }
                if p == join {
                    continue 'join_loop;
                }
                if !unique_preds.contains(&p) {
                    unique_preds.push(p);
                }
            }
            for &p in &unique_preds {
                let pb = &func.blocks[p.index()];
                if pb.is_feature_guard || pb.required_features != jb.required_features {
                    continue 'join_loop;
                }
                match &pb.term {
                    Terminator::Goto(t) if t.block == join => {
                        incoming.push((p, EdgeSlot::Goto, func.edge_arg_slice(t.args).to_vec()));
                    }
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        if then_target.block == join {
                            incoming.push((
                                p,
                                EdgeSlot::BranchThen,
                                func.edge_arg_slice(then_target.args).to_vec(),
                            ));
                        }
                        if else_target.block == join {
                            incoming.push((
                                p,
                                EdgeSlot::BranchElse,
                                func.edge_arg_slice(else_target.args).to_vec(),
                            ));
                        }
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => {
                        for (ci, &(_, t)) in cases.iter().enumerate() {
                            if t.block == join {
                                incoming.push((
                                    p,
                                    EdgeSlot::SwitchCase(ci),
                                    func.edge_arg_slice(t.args).to_vec(),
                                ));
                            }
                        }
                        if otherwise.block == join {
                            incoming.push((
                                p,
                                EdgeSlot::SwitchOther,
                                func.edge_arg_slice(otherwise.args).to_vec(),
                            ));
                        }
                    }
                    _ => {}
                }
            }
            if incoming.len() < 2 || incoming.len() > 6 {
                continue;
            }
            let mut any_cmp = false;
            for (_, _, args) in &incoming {
                if args.len() != jb.params.len() {
                    continue 'join_loop;
                }
                let a = args[bp_pi];
                if reduce::unwrap_three_way_cmp(func, a).is_some() {
                    any_cmp = true;
                } else if const_scalar_of(func, a).is_none() {
                    continue 'join_loop;
                }
            }
            if !any_cmp {
                continue;
            }

            // Ensure every external operand used inside `join` dominates every predecessor `p`.
            let mut ext_ops: Vec<ValueId> = Vec::new();
            for &v in &live_insts {
                func.for_each_operand(v, |op| {
                    if op.is_valid()
                        && op.index() < def_block.len()
                        && def_block[op.index()].is_some_and(|db| db != join)
                    {
                        ext_ops.push(op);
                    }
                });
            }
            jb.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if a.is_valid()
                        && a.index() < def_block.len()
                        && def_block[a.index()].is_some_and(|db| db != join)
                    {
                        ext_ops.push(a);
                    }
                }
            });
            for &op in &ext_ops {
                let db = def_block[op.index()].unwrap();
                if unique_preds.iter().any(|&p| !dom.dominates(db, p)) {
                    continue 'join_loop;
                }
            }

            let join_params = jb.params.clone();
            let join_term = jb.term.clone();
            let clone_into = |func: &mut Function, dst_bb: BlockId, args: &[ValueId]| {
                let mut remap: HashMap<ValueId, ValueId> = HashMap::default();
                for (pi, &p) in join_params.iter().enumerate() {
                    remap.insert(p, args[pi]);
                }
                for &orig in &live_insts {
                    let r = func.inst(orig);
                    let ty = func.ty(orig);
                    let fact = func.fact(orig);
                    let sub = |v: ValueId| remap.get(&v).copied().unwrap_or(v);
                    let mut nr = r;
                    match nr.op {
                        Opcode::Copy
                        | Opcode::Cast
                        | Opcode::Discriminant
                        | Opcode::VariantPayload => {
                            nr.a = sub(ValueId(r.a)).0;
                        }
                        Opcode::BinOp => {
                            nr.a = sub(ValueId(r.a)).0;
                            nr.b = sub(ValueId(r.b)).0;
                        }
                        Opcode::Const => {}
                        _ => {}
                    }
                    let nv = func.append_inst(dst_bb, nr, ty, fact);
                    remap.insert(orig, nv);
                }
                let sub = |v: ValueId| remap.get(&v).copied().unwrap_or(v);
                let map_target = |func: &mut Function, t: JumpTarget| -> JumpTarget {
                    let old_a = func.edge_arg_slice(t.args);
                    if old_a.is_empty() {
                        return t;
                    }
                    let mapped: Vec<ValueId> = old_a.iter().map(|&a| sub(a)).collect();
                    JumpTarget {
                        block: t.block,
                        args: func.push_edge_args(&mapped),
                    }
                };
                let new_term = match join_term.clone() {
                    Terminator::Branch {
                        cond,
                        then_target,
                        else_target,
                    } => Terminator::Branch {
                        cond: sub(cond),
                        then_target: map_target(func, then_target),
                        else_target: map_target(func, else_target),
                    },
                    Terminator::Switch {
                        discriminant,
                        cases,
                        otherwise,
                    } => {
                        let new_cases = cases
                            .into_iter()
                            .map(|(k, t)| (k, map_target(func, t)))
                            .collect();
                        let new_other = map_target(func, otherwise);
                        Terminator::Switch {
                            discriminant: sub(discriminant),
                            cases: new_cases,
                            otherwise: new_other,
                        }
                    }
                    other => other,
                };
                func.set_term(dst_bb, new_term);
            };

            for (pred_bb, slot, args) in incoming {
                match slot {
                    EdgeSlot::Goto => {
                        clone_into(func, pred_bb, &args);
                    }
                    EdgeSlot::BranchThen
                    | EdgeSlot::BranchElse
                    | EdgeSlot::SwitchCase(_)
                    | EdgeSlot::SwitchOther => {
                        let edge_bb = func.new_block();
                        func.blocks[edge_bb.index()].loop_depth =
                            func.blocks[pred_bb.index()].loop_depth;
                        func.blocks[edge_bb.index()].is_cold =
                            func.blocks[pred_bb.index()].is_cold;
                        func.blocks[edge_bb.index()].required_features =
                            func.blocks[pred_bb.index()].required_features;
                        clone_into(func, edge_bb, &args);
                        let new_jt = JumpTarget {
                            block: edge_bb,
                            args: RangeU32::EMPTY,
                        };
                        match &mut func.blocks[pred_bb.index()].term {
                            Terminator::Branch {
                                then_target,
                                else_target,
                                ..
                            } => {
                                if matches!(slot, EdgeSlot::BranchThen) {
                                    *then_target = new_jt;
                                } else {
                                    *else_target = new_jt;
                                }
                            }
                            Terminator::Switch {
                                cases, otherwise, ..
                            } => match slot {
                                EdgeSlot::SwitchCase(ci) => cases[ci].1 = new_jt,
                                EdgeSlot::SwitchOther => *otherwise = new_jt,
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                }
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

#[cfg(test)]
mod thread_tests {
    use super::*;
    use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    #[test]
    fn absent_reference_requires_an_immediate_nonzero_read() {
        use kfrc_body::{EnumLayout, FieldLayout, Mutability, TagEncoding};
        let mut types = RecordedTypes::new();
        let layout = Some(SizeAlign { size: 8, align: 8 });
        let word = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false }, layout);
        let reference = types.intern(TypeShape::Reference {
            mutability: Mutability::Not, pointee: word,
        }, layout);
        let option = types.intern(TypeShape::Adt { name: "maybe".into() }, layout);
        types.enums.insert(option, EnumLayout {
            tag: Some(FieldLayout { offset: 0, ty: word }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1, niche_variants: 0..=0, niche_start: 0,
            },
        });
        let mut f = Function::new("read", FunctionAbi {
            args: vec![], ret: PassMode::Direct, c_variadic: false,
        }, word, types);
        let src = f.new_block();
        let join = f.new_block();
        let c = f.add_const(ConstData::Scalar(0));
        let zero = f.append_inst(src, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            option, ValueFact::Const(0));
        let p = f.add_block_param(join, option);
        let addr = f.append_inst(join, InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, p.0, 0),
            reference, ValueFact::NonNull);
        let read = f.append_inst(join, InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, addr.0, 0),
            word, ValueFact::Unknown);
        let target = JumpTarget { block: join, args: f.push_edge_args(&[zero]) };
        assert!(reads_absent_reference(&f, target));
        assert!(excludes_zero_word(&f, option, 1));
        assert!(!excludes_zero_word(&f, option, 0));
        let mut pinned = f.clone();
        pinned.inst_mut(read).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        assert!(!reads_absent_reference(&pinned, target));
        let mut delayed = f.clone();
        delayed.blocks[join.index()].insts.insert(0, zero);
        assert!(!reads_absent_reference(&delayed, target));
        f.types.enums.get_mut(&option).unwrap().encoding = TagEncoding::Niche {
            untagged_variant: 1, niche_variants: 0..=0, niche_start: 1,
        };
        assert!(!reads_absent_reference(&f, target));
        assert!(!excludes_zero_word(&f, option, 1));
    }

    #[test]
    fn a_location_used_only_on_failure_follows_the_failure_edge() {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "location",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let input = f.add_param(word, ValueFact::Unknown, 0);
        let [entry, left, right, join, pass, fail] = std::array::from_fn(|_| f.new_block());
        let flag = f.add_block_param(join, word);
        let edge = |block| JumpTarget {
            block,
            args: RangeU32::EMPTY,
        };
        f.set_term(
            entry,
            Terminator::Branch {
                cond: input,
                then_target: edge(left),
                else_target: edge(right),
            },
        );
        let emit = |f: &mut Function, bb, data| {
            let c = f.add_const(data);
            f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                word,
                ValueFact::Unknown,
            )
        };
        for (bb, n) in [(left, 1), (right, 0)] {
            let value = emit(&mut f, bb, ConstData::Scalar(n));
            let args = f.push_edge_args(&[value]);
            f.set_term(bb, Terminator::Goto(JumpTarget { block: join, args }));
        }
        let symbol = f.intern_symbol("location_data");
        let addr = emit(&mut f, join, ConstData::SymbolAddress { symbol, addend: 8 });
        f.set_term(
            join,
            Terminator::Branch {
                cond: flag,
                then_target: edge(pass),
                else_target: edge(fail),
            },
        );
        f.set_term(pass, Terminator::Return(Some(input)));
        f.set_term(fail, Terminator::Return(Some(addr)));
        thread_variant_branch_blocks(&mut f, &mut ForwardStats::default());
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();
        assert!(!f.compute_rpo().contains(&join));
        assert_eq!(f.blocks[fail.index()].insts, [addr]);
    }

    #[test]
    fn threading_preserves_literals_on_parallel_edges_and_in_successors() {
        let mut types = RecordedTypes::new();
        let word = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }));
        let err = types.intern(TypeShape::Adt { name: "Error".into() },
            Some(SizeAlign { size: 8, align: 8 }));
        types.record_semantic_enum(err, vec![0, 17]);
        let mut f = Function::new("two_edges", FunctionAbi {
            args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false,
        }, word, types);
        let input = f.add_param(word, ValueFact::Unknown, 0);
        let [entry, left, right, join, end] = std::array::from_fn(|_| f.new_block());
        let flag = f.add_block_param(join, word);
        let phi = f.add_block_param(end, word);
        let literal = |f: &mut Function, bb, n: u64| {
            let c = f.add_const(ConstData::Scalar(n.into()));
            f.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                word, ValueFact::Const(n))
        };
        let edge = |f: &mut Function, block, args: &[ValueId]| JumpTarget {
            block, args: f.push_edge_args(args),
        };
        let l = edge(&mut f, left, &[]);
        let r = edge(&mut f, right, &[]);
        f.set_term(entry, Terminator::Branch { cond: input, then_target: l, else_target: r });
        for (bb, n) in [(left, 1), (right, 0)] {
            let value = literal(&mut f, bb, n);
            let dest = edge(&mut f, join, &[value]);
            f.set_term(bb, Terminator::Goto(dest));
        }
        let a = literal(&mut f, join, 1097);
        let b = literal(&mut f, join, 1100);
        let error = f.append_inst(join, InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, 0, 0),
            err, ValueFact::Unknown);
        let first = edge(&mut f, end, &[a]);
        let second = edge(&mut f, end, &[b]);
        f.set_term(join, Terminator::Branch { cond: flag, then_target: first, else_target: second });
        let total = f.append_inst(end, InstRec::binop(BinaryOp::Add, false, phi.0, a.0),
            word, ValueFact::Unknown);
        let tag = f.append_inst(end, InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, error.0, 0),
            word, ValueFact::Unknown);
        let result = f.append_inst(end, InstRec::binop(BinaryOp::Add, false, total.0, tag.0),
            word, ValueFact::Unknown);
        f.set_term(end, Terminator::Return(Some(result)));

        thread_variant_branch_blocks(&mut f, &mut ForwardStats::default());
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();
        assert!(!f.compute_rpo().contains(&join));
        for (input, expected) in [(1, 2211), (0, 2214)] {
            assert_eq!(eval_function(&f, &[EvalValue::Scalar(input)], &Default::default())
                .unwrap().value, EvalValue::Scalar(expected));
        }
    }
}
