//! A lexicographic comparison often joins two Ordering values only to
//! test the sign of the result. Merge booleans instead. The original
//! operand comparison stays at its definition; in particular no load is
//! moved or speculated across the first unequal field.
use super::range_table::literal;
use kfrc_body::{BinaryOp, CastKind, TypeOracle, TypeShape};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{
        BlockId, Function, InstRec, Opcode, ValueFact, ValueId, decode_binop, decode_cast,
        encode_binop,
    },
};

fn byte(f: &Function, v: ValueId) -> bool {
    f.types.size_align(f.ty(v)).is_some_and(|sa| sa.size == 1)
}

// Strip only operations that preserve the entire low byte. ABI lowering
// may insert ExtractWord(0) followed by an i8 truncation for a direct tag.
fn source(f: &Function, mut v: ValueId) -> Option<ValueId> {
    for _ in 0..7 {
        let r = f.inst(v);
        if r.uses != 1 || r.is_dead() || r.is_pinned() {
            return None;
        }
        match r.op {
            Opcode::Copy => {}
            Opcode::Cast
                if decode_cast(r.aux) == CastKind::Transmute
                    && byte(f, v)
                    && byte(f, ValueId(r.a)) => {}
            Opcode::Cast
                if decode_cast(r.aux) == CastKind::IntToInt
                    && f.scalar_int_info(f.ty(v))?.0 >= 8
                    && f.scalar_int_info(f.ty(ValueId(r.a)))?.0 >= 8 => {}
            Opcode::ExtractWord if r.aux == 0 && byte(f, ValueId(r.a)) => {}
            _ => return byte(f, v).then_some(v),
        }
        v = ValueId(r.a);
    }
    None
}

fn predicate(f: &Function, bb: BlockId, v: ValueId) -> Option<(ValueId, usize, BinaryOp)> {
    let r = f.inst(v);
    if r.op != Opcode::BinOp || r.is_dead() || r.is_pinned() {
        return None;
    }
    let op = decode_binop(r.aux);
    match op {
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge if r.is_signed() => {}
        BinaryOp::Eq | BinaryOp::Ne => {}
        _ => return None,
    }
    let arg = ValueId(r.a);
    if f.scalar_int_info(f.ty(arg)) != Some((8, true))
        || literal(f, ValueId(r.b)) != Some(0)
        || !matches!(f.types.shape(f.ty(v)), TypeShape::Bool)
    {
        return None;
    }
    let param = source(f, arg)?;
    let lane = f.blocks[bb.index()]
        .params
        .iter()
        .position(|&p| p == param)?;
    Some((param, lane, op))
}

fn incoming(f: &Function, v: ValueId, op: BinaryOp) -> Option<InstRec> {
    if !byte(f, v) {
        return None;
    }
    let c = f.inst(source(f, v)?);
    if c.op != Opcode::BinOp || decode_binop(c.aux) != BinaryOp::Cmp {
        return None;
    }
    let ty = f.ty(ValueId(c.a));
    if ty != f.ty(ValueId(c.b))
        || !matches!(f.types.shape(ty), TypeShape::Int { .. } | TypeShape::Char)
        || !matches!(f.scalar_int_info(ty)?.0, 8 | 16 | 32 | 64)
    {
        return None;
    }
    Some(InstRec::binop(op, c.is_signed(), c.a, c.b))
}

// Do not rewrite a block parameter until every edge (including a
// switch default) supplies a single-use chain rooted at a three-way cmp.
fn project(
    f: &mut Function,
    bb: BlockId,
    preds: &[BlockId],
    test: ValueId,
    param: ValueId,
    lane: usize,
    op: BinaryOp,
) -> Option<()> {
    if !(2..=8).contains(&preds.len()) {
        return None;
    }
    let mut arms = Vec::with_capacity(preds.len());
    for &p in preds {
        let b = &f.blocks[p.index()];
        if p == bb
            || b.is_feature_guard
            || b.required_features != f.blocks[bb.index()].required_features
        {
            return None;
        }
        let mut edge = None;
        let mut count = 0;
        b.term.for_each_target(|t| {
            if t.block == bb {
                edge = Some(t);
                count += 1
            }
        });
        if count != 1 {
            return None;
        }
        let v = *f.edge_arg_slice(edge?.args).get(lane)?;
        if f.ty(v) != f.ty(param) {
            return None;
        }
        arms.push((v, incoming(f, v, op)?));
    }
    let ty = f.ty(test);
    let fact = ValueFact::UnsignedRange { min: 0, max: 1 };
    for (v, mut r) in arms {
        r.uses = 1;
        *f.inst_mut(v) = r;
        f.set_ty(v, ty);
        f.set_fact(v, fact);
    }
    // The test was the sole consumer of this chain. Retire it while
    // the parameter still has its original type.
    let mut old = ValueId(f.inst(test).a);
    while old != param {
        let next = ValueId(f.inst(old).a);
        f.mark_dead(old);
        old = next;
    }
    f.set_ty(param, ty);
    f.set_fact(param, fact);
    *f.inst_mut(test) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, param.0, 0);
    f.set_fact(test, fact);
    Some(())
}

// Called with live use counts immediately after the first LIR cleanup.
pub(super) fn fold(f: &mut Function) -> bool {
    if f.blocks.len() < 3
        || !f.insts().iter().any(|r| {
            r.op == Opcode::BinOp
                && r.aux == encode_binop(BinaryOp::Cmp)
                && r.uses == 1
                && !r.is_dead()
        })
    {
        return false;
    }
    let rpo = f.compute_rpo();
    let mut reachable = vec![false; f.blocks.len()];
    for bb in &rpo {
        reachable[bb.index()] = true;
    }
    let mut preds = None;
    let mut changed = false;
    for &bb in rpo.iter().skip(1) {
        let b = &f.blocks[bb.index()];
        if b.params.is_empty() || b.is_feature_guard {
            continue;
        }
        for pos in 0..b.insts.len() {
            let v = f.blocks[bb.index()].insts[pos];
            let Some((param, lane, op)) = predicate(f, bb, v) else {
                continue;
            };
            let incoming = &preds.get_or_insert_with(|| f.predecessors())[bb.index()];
            if incoming.iter().all(|p| reachable[p.index()])
                && project(f, bb, incoming, v, param, lane, op).is_some()
            {
                changed = true
            }
        }
    }
    if changed {
        f.bump_def_epoch();
        f.recompute_uses_in(&rpo);
    }
    changed
}

#[cfg(test)]
mod tests;
