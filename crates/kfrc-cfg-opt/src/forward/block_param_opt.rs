use super::*;

/// Narrow enum/variant `BlockParam`s whose ONLY live uses across the entire function are
/// `Opcode::Discriminant(bp)` (e.g. `Result::is_ok()`, `Option::is_some()`, `binary_search().is_ok()`).
/// Replaces the 16-byte `Result`/`Option` block parameter with its scalar discriminant type and
/// projects incoming `MakeVariant(tag, payload)` edges directly to `Const(tag)`, making the dead
/// payload computation (`Err(base + (val < c))`) vanish completely in DCE!
pub(super) fn narrow_discriminant_only_block_params(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let n_insts = func.num_insts();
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
                    func.set_ty(bp, disc_ty);
                    func.facts_mut()[bp.index()] = ValueFact::Unknown;
                    for &u in &disc_uses[bp.index()] {
                        func.insts_mut()[u.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
                        func.facts_mut()[u.index()] = ValueFact::Unknown;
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
    let n_insts = func.num_insts();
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
            func.set_ty(bp, cmp_ty);
            func.facts_mut()[bp.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
            func.insts_mut()[cmp_v.index()] =
                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
            func.facts_mut()[cmp_v.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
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
                    func.insts_mut()[bp.index()].mark_dead();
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
                        let alias = func.value_ptr_alias(v);
                        func.insts_mut()[bp.index()] =
                            InstRec::new(Opcode::Copy, alias, 0, v.0, 0);
                        func.facts_mut()[bp.index()] = func.fact(v);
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
                for (new_idx, &p) in new_params.iter().enumerate() {
                    func.inst_table.get_mut(p).aux = new_idx as u32;
                }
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


