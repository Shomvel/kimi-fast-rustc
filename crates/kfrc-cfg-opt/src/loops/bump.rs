use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, IntegerWidth, SizeAlign, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    ValueFact, ValueId, decode_binop, encode_binop,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopExtStats {
    pub bump_rewrites: u32,
    pub rodata_loops_peeled: u32,
}

pub(super) fn scalar_const_i64(func: &Function, v: ValueId) -> Option<i64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c as i64);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let Some(ConstData::Scalar(c)) = func.consts.get(rec.aux as usize)
    {
        return Some(*c as i64);
    }
    None
}

pub(super) fn for_each_inst_use(func: &Function, v: ValueId, f: impl FnMut(ValueId)) {
    if func.inst(v).is_dead() {
        return;
    }
    func.for_each_operand(v, f);
}

pub(super) fn for_each_term_use(func: &Function, term: &Terminator, mut f: impl FnMut(ValueId)) {
    match term {
        Terminator::Goto(t) => {
            for &a in func.edge_arg_slice(t.args) {
                f(a);
            }
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            f(*cond);
            for &a in func.edge_arg_slice(then_target.args) {
                f(a);
            }
            for &a in func.edge_arg_slice(else_target.args) {
                f(a);
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            f(*discriminant);
            for &(_, t) in cases {
                for &a in func.edge_arg_slice(t.args) {
                    f(a);
                }
            }
            for &a in func.edge_arg_slice(otherwise.args) {
                f(a);
            }
        }
        Terminator::Return(Some(v)) => f(*v),
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
}

pub(super) fn rewrite_inst_operand(func: &mut Function, inst: ValueId, from: ValueId, to: ValueId) -> bool {
    let rec = func.inst(inst);
    if rec.is_dead() {
        return false;
    }
    let mut changed = false;
    match rec.op {
        Opcode::Param
        | Opcode::BlockParam
        | Opcode::Const
        | Opcode::SlotAddr
        | Opcode::StorageLive
        | Opcode::StorageDead
        | Opcode::SymbolAddr
        | Opcode::TlsAddr => {}
        Opcode::Copy
        | Opcode::Opaque
        | Opcode::UnaryOp
        | Opcode::Cast
        | Opcode::Field
        | Opcode::Discriminant
        | Opcode::VariantPayload
        | Opcode::SlicePtr
        | Opcode::SliceLen
        | Opcode::FieldAddr
        | Opcode::Load
        | Opcode::Escape
        | Opcode::Assume
        | Opcode::ExtractWord
        | Opcode::VecUnary => {
            if ValueId(rec.a) == from {
                func.insts_mut()[inst.index()].a = to.0;
                changed = true;
            }
        }
        Opcode::BinOp
        | Opcode::CheckedBinOp
        | Opcode::UpdateField
        | Opcode::MakeSlice
        | Opcode::IndexAddr
        | Opcode::Store
        | Opcode::BoundsCheck
        | Opcode::HeapAlloc
        | Opcode::PackWords
        | Opcode::VecBinOp => {
            if ValueId(rec.a) == from {
                func.insts_mut()[inst.index()].a = to.0;
                changed = true;
            }
            if ValueId(rec.b) == from {
                func.insts_mut()[inst.index()].b = to.0;
                changed = true;
            }
        }
        Opcode::Select => {
            if ValueId(rec.aux) == from {
                func.insts_mut()[inst.index()].aux = to.0;
                changed = true;
            }
            if ValueId(rec.a) == from {
                func.insts_mut()[inst.index()].a = to.0;
                changed = true;
            }
            if ValueId(rec.b) == from {
                func.insts_mut()[inst.index()].b = to.0;
                changed = true;
            }
        }
        Opcode::MakeAggregate
        | Opcode::MakeVariant
        | Opcode::Call
        | Opcode::CallIndirect
        | Opcode::InlineAsm
        | Opcode::CopyBytes
        | Opcode::HeapFree
        | Opcode::IntIntrinsic
        | Opcode::FloatIntrinsic
        | Opcode::VecOp3 => {
            let start = rec.a as usize;
            let len = rec.b as usize;
            for raw in &mut func.extra[start..start + len] {
                if ValueId(*raw) == from {
                    *raw = to.0;
                    changed = true;
                }
            }
        }
    }
    changed
}

pub(super) fn rewrite_term_operand(func: &mut Function, bb: BlockId, from: ValueId, to: ValueId) -> bool {
    let mut changed = false;
    let mut new_term = func.blocks[bb.index()].term.clone();
    let rewrite_args = |edge_args: &mut [ValueId], range: RangeU32| -> bool {
        let start = range.start as usize;
        let len = range.len as usize;
        let mut hit = false;
        for a in &mut edge_args[start..start + len] {
            if *a == from {
                *a = to;
                hit = true;
            }
        }
        hit
    };
    match &mut new_term {
        Terminator::Goto(t) => changed |= rewrite_args(&mut func.edge_args, t.args),
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if *cond == from {
                *cond = to;
                changed = true;
            }
            changed |= rewrite_args(&mut func.edge_args, then_target.args);
            changed |= rewrite_args(&mut func.edge_args, else_target.args);
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            if *discriminant == from {
                *discriminant = to;
                changed = true;
            }
            for (_, t) in cases.iter_mut() {
                changed |= rewrite_args(&mut func.edge_args, t.args);
            }
            changed |= rewrite_args(&mut func.edge_args, otherwise.args);
        }
        Terminator::Return(Some(v)) => {
            if *v == from {
                *v = to;
                changed = true;
            }
        }
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    if changed {
        func.blocks[bb.index()].term = new_term;
    }
    changed
}

/// Match `n = p + c` (constant non-zero byte/integer step `c` fitting in `i32`).
pub(super) fn match_const_increment(func: &Function, n: ValueId) -> Option<(ValueId, i64)> {
    let rec = func.inst(n);
    if rec.is_dead() {
        return None;
    }
    match rec.op {
        Opcode::FieldAddr => {
            let c = i64::from(rec.aux);
            (c != 0 && i32::try_from(c).is_ok()).then_some((ValueId(rec.a), c))
        }
        Opcode::IndexAddr => {
            let k = scalar_const_i64(func, ValueId(rec.b))?;
            let c = k.checked_mul(i64::from(rec.aux))?;
            (c != 0 && i32::try_from(c).is_ok()).then_some((ValueId(rec.a), c))
        }
        Opcode::BinOp => {
            let bop = decode_binop(rec.aux);
            match bop {
                BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                    if let Some(c) = scalar_const_i64(func, ValueId(rec.b)) {
                        (c != 0 && i32::try_from(c).is_ok()).then_some((ValueId(rec.a), c))
                    } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                        && let Some(c) = scalar_const_i64(func, ValueId(rec.a))
                    {
                        (c != 0 && i32::try_from(c).is_ok()).then_some((ValueId(rec.b), c))
                    } else {
                        None
                    }
                }
                BinaryOp::Sub | BinaryOp::SubUnchecked => {
                    let k = scalar_const_i64(func, ValueId(rec.b))?;
                    let c = k.checked_neg()?;
                    (c != 0 && i32::try_from(c).is_ok()).then_some((ValueId(rec.a), c))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn peel_copy(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..8 {
        let rec = func.inst(v);
        if rec.op == Opcode::Copy {
            v = ValueId(rec.a);
        } else {
            break;
        }
    }
    v
}

pub(super) fn term_targets(term: &Terminator) -> Vec<JumpTarget> {
    let mut out = Vec::new();
    match term {
        Terminator::Goto(t) => out.push(*t),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            out.push(*then_target);
            out.push(*else_target);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for &(_, t) in cases {
                out.push(t);
            }
            out.push(*otherwise);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    out
}

pub(super) fn natural_loop_blocks(_func: &Function, dom: &DomTree, preds: &[Vec<BlockId>], h: BlockId) -> HashSet<BlockId> {
    let mut in_loop = HashSet::default();
    in_loop.insert(h);
    let mut work: Vec<BlockId> = preds[h.index()]
        .iter()
        .copied()
        .filter(|&p| dom.dominates(h, p))
        .collect();
    while let Some(x) = work.pop() {
        if in_loop.insert(x) {
            for &p in &preds[x.index()] {
                if dom.rpo_pos[p.index()] != u32::MAX && !in_loop.contains(&p) {
                    work.push(p);
                }
            }
        }
    }
    in_loop
}

pub(super) fn alloc_scalar_const_in(func: &mut Function, val: u64, ty: kfrc_body::TyId) -> ValueId {
    let cid = func.add_const(ConstData::Scalar(u128::from(val)));
    func.alloc_inst(
        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
        ty,
        ValueFact::Const(val),
    )
}

pub(super) fn intern_u64(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    )
}


/// 1. `bump`: Rewrite uses of loop header pointer/IV params that are dominated by their
///    constant-step increment `n = p + c` to address off `n` (with negative-offset `[n - c]`
///    folding in `select_mem_op` or out-of-loop `q = n - c`).
pub fn run_bump(func: &mut Function) -> u32 {
    if !func.has_loops {
        return 0;
    }
    let mut rewrites = 0u32;
    let mut seen: HashSet<ValueId> = HashSet::default();

    // Up to 8 rounds so edge-splitting refreshes DomTree cleanly.
    for _round in 0..8 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();

        // Collect `(n, header, param, c)` candidates passed on a backedge to `header`.
        let mut cands: Vec<(ValueId, BlockId, ValueId, i64)> = Vec::new();
        for &h in &dom.rpo {
            if func.blocks[h.index()].params.is_empty() {
                continue;
            }
            for &p in &preds[h.index()] {
                if !dom.dominates(h, p) {
                    continue;
                }
                let targets = term_targets(&func.blocks[p.index()].term);
                for t in targets {
                    if t.block != h {
                        continue;
                    }
                    let eargs = func.edge_arg_slice(t.args);
                    for (k, &arg) in eargs.iter().enumerate() {
                        let Some(&param) = func.blocks[h.index()].params.get(k) else {
                            continue;
                        };
                        let n = peel_copy(func, arg);
                        if seen.contains(&n) {
                            continue;
                        }
                        if let Some((base, c)) = match_const_increment(func, n)
                            && peel_copy(func, base) == param
                            && !cands.iter().any(|x| x.0 == n)
                        {
                            // Require 64-bit scalar or pointer type so wrapping `Sub(n, c)` is exact.
                            let n_sz = func
                                .types
                                .size_align(func.ty(n))
                                .map_or(0, |sa| sa.size);
                            if n_sz == 8 {
                                cands.push((n, h, param, c));
                            }
                        }
                    }
                }
            }
        }
        if cands.is_empty() {
            break;
        }

        // Map every inst -> (block, position).
        let mut inst_loc: Vec<Option<(BlockId, usize)>> = vec![None; func.num_insts()];
        for &bb in &dom.rpo {
            for (pos, &v) in func.blocks[bb.index()].insts.iter().enumerate() {
                inst_loc[v.index()] = Some((bb, pos));
            }
        }

        let mut split_happened = false;
        for (n, h, param, c) in cands {
            seen.insert(n);
            let Some((nb, npos)) = inst_loc[n.index()] else {
                continue;
            };
            // Gather all uses of `param` across reachable blocks.
            let mut after_mem: Vec<(ValueId, BlockId)> = Vec::new();
            let mut after_other_insts: Vec<(ValueId, BlockId)> = Vec::new();
            let mut after_other_terms: Vec<BlockId> = Vec::new();
            let mut ok = true;

            'scan: for &ub in &dom.rpo {
                for (upos, &u) in func.blocks[ub.index()].insts.iter().enumerate() {
                    if u == n {
                        continue;
                    }
                    let mut uses_param = false;
                    for_each_inst_use(func, u, |op| {
                        if op == param {
                            uses_param = true;
                        }
                    });
                    if !uses_param {
                        continue;
                    }
                    let later = if ub == nb {
                        upos > npos
                    } else if dom.dominates(nb, ub) {
                        true
                    } else if dom.dominates(ub, nb) {
                        false
                    } else {
                        ok = false;
                        break 'scan;
                    };
                    if !later {
                        continue;
                    }
                    let urec = func.inst(u);
                    let is_mem_addr_only = match urec.op {
                        Opcode::Load | Opcode::FieldAddr => ValueId(urec.a) == param,
                        Opcode::Store => ValueId(urec.a) == param && ValueId(urec.b) != param,
                        _ => false,
                    };
                    if is_mem_addr_only {
                        let new_off = i64::from(urec.aux) - c;
                        if i32::try_from(new_off).is_ok() {
                            after_mem.push((u, ub));
                        } else {
                            after_other_insts.push((u, ub));
                        }
                    } else {
                        after_other_insts.push((u, ub));
                    }
                }
                let mut term_uses_param = false;
                for_each_term_use(func, &func.blocks[ub.index()].term, |op| {
                    if op == param {
                        term_uses_param = true;
                    }
                });
                if term_uses_param {
                    let later = if ub == nb {
                        true
                    } else if dom.dominates(nb, ub) {
                        true
                    } else if dom.dominates(ub, nb) {
                        false
                    } else {
                        ok = false;
                        break 'scan;
                    };
                    if later {
                        after_other_terms.push(ub);
                    }
                }
            }

            if !ok || (after_mem.is_empty() && after_other_insts.is_empty() && after_other_terms.is_empty()) {
                continue;
            }

            let in_loop = natural_loop_blocks(func, &dom, &preds, h);

            // Never introduce `q = n - c` inside the loop body for non-memory uses!
            // Allow non-memory uses only in blocks outside the loop, OR in `nb`'s own terminator
            // when `param` is only passed on edge(s) exiting the loop (not as branch cond/switch disc).
            let mut term_exit_edges: Vec<BlockId> = Vec::new();
            for &ub in &after_other_insts.iter().map(|&(_, b)| b).collect::<Vec<_>>() {
                if in_loop.contains(&ub) {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            for &ub in &after_other_terms {
                if !in_loop.contains(&ub) {
                    continue;
                }
                // `ub` is in the loop: only allowed if `param` is ONLY in outgoing edge args to blocks outside `in_loop`.
                let term = &func.blocks[ub.index()].term;
                let used_in_cond = match term {
                    Terminator::Branch { cond, .. } => *cond == param,
                    Terminator::Switch { discriminant, .. } => *discriminant == param,
                    Terminator::Return(Some(v)) => *v == param,
                    _ => false,
                };
                if used_in_cond {
                    ok = false;
                    break;
                }
                let targets = term_targets(term);
                let bad_in_loop_edge = targets.iter().any(|t| {
                    in_loop.contains(&t.block)
                        && func.edge_arg_slice(t.args).contains(&param)
                });
                if bad_in_loop_edge {
                    ok = false;
                    break;
                }
                term_exit_edges.push(ub);
            }
            if !ok {
                continue;
            }

            // Apply memory & `FieldAddr` rewrites first!
            let u64_ty = intern_u64(func);
            let n_ty = func.ty(n);
            for (u, ub) in after_mem {
                let urec = func.inst(u);
                let old_aux = urec.aux;
                let new_off = i64::from(old_aux) - c;
                if let Ok(uoff) = u32::try_from(new_off) {
                    func.insts_mut()[u.index()].a = n.0;
                    func.insts_mut()[u.index()].aux = uoff;
                } else if urec.op == Opcode::FieldAddr {
                    // Rewrite `FieldAddr(p, off)` with `off < c` in-place into `BinOp(Sub, n, c - off)`!
                    let delta = (-new_off) as u64;
                    let c_delta = alloc_scalar_const_in(func, delta, u64_ty);
                    if let Some(pos) = func.blocks[ub.index()].insts.iter().position(|&x| x == u) {
                        func.blocks[ub.index()].insts.insert(pos, c_delta);
                    }
                    func.insts_mut()[u.index()] = InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Sub),
                        n.0,
                        c_delta.0,
                    );
                } else {
                    // Negative offset on Load/Store: insert `adj = Sub(n, (-new_off))` immediately before `u`.
                    // `select_mem_op` folds `BinOp(Sub, n, Const(k))` directly into `[n - k]`!
                    let delta = (-new_off) as u64;
                    let c_delta = alloc_scalar_const_in(func, delta, u64_ty);
                    let adj = func.alloc_inst(
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Sub),
                            n.0,
                            c_delta.0,
                        ),
                        n_ty,
                        ValueFact::Unknown,
                    );
                    if let Some(pos) = func.blocks[ub.index()].insts.iter().position(|&x| x == u) {
                        func.blocks[ub.index()].insts.insert(pos, adj);
                        func.blocks[ub.index()].insts.insert(pos, c_delta);
                    }
                    func.insts_mut()[u.index()].a = adj.0;
                    func.insts_mut()[u.index()].aux = 0;
                }
            }

            // Apply non-memory rewrites in out-of-loop blocks (`q = Sub(n, c)` at top of each block).
            let mut out_q: HashMap<BlockId, ValueId> = HashMap::default();
            let mut get_or_insert_q = |func: &mut Function, ub: BlockId| -> ValueId {
                if let Some(&q) = out_q.get(&ub) {
                    return q;
                }
                let (op, imm) = if c >= 0 {
                    (BinaryOp::Sub, c as u64)
                } else {
                    (BinaryOp::Add, (-c) as u64)
                };
                let cv = alloc_scalar_const_in(func, imm, u64_ty);
                let q = func.alloc_inst(
                    InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), n.0, cv.0),
                    n_ty,
                    ValueFact::Unknown,
                );
                func.blocks[ub.index()].insts.insert(0, q);
                func.blocks[ub.index()].insts.insert(0, cv);
                out_q.insert(ub, q);
                q
            };

            for (u, ub) in after_other_insts {
                let q = get_or_insert_q(func, ub);
                rewrite_inst_operand(func, u, param, q);
            }
            for ub in after_other_terms {
                if !in_loop.contains(&ub) {
                    let q = get_or_insert_q(func, ub);
                    rewrite_term_operand(func, ub, param, q);
                }
            }

            // Split in-loop exit edges that pass `param` into tiny exit trampolines computing `q = n - c`.
            for ub in term_exit_edges {
                let mut term = func.blocks[ub.index()].term.clone();
                let mut split_target = |t: &mut JumpTarget, func: &mut Function| {
                    if in_loop.contains(&t.block) {
                        return;
                    }
                    let eargs: Vec<ValueId> = func.edge_arg_slice(t.args).to_vec();
                    if !eargs.contains(&param) {
                        return;
                    }
                    let tramp = func.new_block();
                    func.blocks[tramp.index()].loop_depth =
                        func.blocks[t.block.index()].loop_depth;
                    let (op, imm) = if c >= 0 {
                        (BinaryOp::Sub, c as u64)
                    } else {
                        (BinaryOp::Add, (-c) as u64)
                    };
                    let cv = alloc_scalar_const_in(func, imm, u64_ty);
                    let q = func.alloc_inst(
                        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), n.0, cv.0),
                        n_ty,
                        ValueFact::Unknown,
                    );
                    func.blocks[tramp.index()].insts.push(cv);
                    func.blocks[tramp.index()].insts.push(q);
                    let new_args: Vec<ValueId> = eargs
                        .into_iter()
                        .map(|a| if a == param { q } else { a })
                        .collect();
                    let r = func.push_edge_args(&new_args);
                    func.blocks[tramp.index()].term = Terminator::Goto(JumpTarget {
                        block: t.block,
                        args: r,
                    });
                    *t = JumpTarget {
                        block: tramp,
                        args: RangeU32::EMPTY,
                    };
                    split_happened = true;
                };
                match &mut term {
                    Terminator::Goto(t) => split_target(t, func),
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        split_target(then_target, func);
                        split_target(else_target, func);
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => {
                        for (_, t) in cases.iter_mut() {
                            split_target(t, func);
                        }
                        split_target(otherwise, func);
                    }
                    Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
                }
                func.blocks[ub.index()].term = term;
            }

            rewrites += 1;
            if split_happened {
                break;
            }
        }

        if !split_happened {
            break;
        }
    }

    if rewrites > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    rewrites
}

// ============================================================================
// 2. `peel`: Repeated peeling of loops walking immutable `.rodata`
