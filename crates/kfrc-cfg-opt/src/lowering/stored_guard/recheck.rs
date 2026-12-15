//! Once the constant constructor edge bypasses a join, its only remaining
//! predecessor may be the reload of the other variant. Proving it unequal
//! removes a spurious loop backedge through the error-copy block.
use super::*;

pub(super) fn redundant(
    f: &Function,
    preds: &[Vec<BlockId>],
    p: BlockId,
    join: BlockId,
) -> Option<(ValueId, JumpTarget)> {
    let g = guard(f, join)?;
    let Source::Argument(lane) = g.tag else {
        return None;
    };
    let [reload] = preds[join.index()][..] else {
        return None;
    };
    if reload == BlockId(0) || reload == p || preds[reload.index()] != [p] {
        return None;
    }
    let start = &f.blocks[p.index()];
    let mid = &f.blocks[reload.index()];
    let end = &f.blocks[join.index()];
    if mid.is_feature_guard
        || start.is_feature_guard
        || mid.required_features != start.required_features
        || end.required_features != start.required_features
    {
        return None;
    }
    let Terminator::Branch {
        cond: test,
        then_target,
        else_target,
    } = start.term
    else {
        return None;
    };
    let cmp = f.inst(test);
    if cmp.op != Opcode::BinOp {
        return None;
    }
    let (eq, ne) = match decode_binop(cmp.aux) {
        BinaryOp::Eq => (then_target, else_target),
        BinaryOp::Ne => (else_target, then_target),
        _ => return None,
    };
    if ne.block != reload || eq.block != g.equal.block {
        return None;
    }
    let lhs = if ValueId(cmp.b) == g.literal {
        ValueId(cmp.a)
    } else if ValueId(cmp.a) == g.literal {
        ValueId(cmp.b)
    } else {
        return None;
    };
    let Terminator::Goto(to) = mid.term else {
        return None;
    };
    if to.block != join {
        return None;
    }
    let rhs = *f.edge_arg_slice(to.args).get(lane)?;
    let Terminator::Branch { cond, .. } = end.term else {
        return None;
    };
    if f.inst(cond).uses != 1
        || f.ty(rhs) != f.ty(end.params[lane])
        || !matches!(f.types.shape(f.ty(lhs)), TypeShape::Int { .. })
        || f.scalar_int_info(f.ty(rhs)) != f.scalar_int_info(f.ty(lhs))
    {
        return None;
    }
    if lhs != rhs && !same_read(f, p, reload, lhs, rhs) {
        return None;
    }
    Some((cond, g.other))
}

fn same_read(f: &Function, p: BlockId, reload: BlockId, lhs: ValueId, rhs: ValueId) -> bool {
    let a = f.inst(lhs);
    let b = f.inst(rhs);
    if a.op != Opcode::Load
        || b.op != Opcode::Load
        || a.is_pinned()
        || b.is_pinned()
        || a.a != b.a
        || a.aux != b.aux
        || a.alias != b.alias
        || !a.alias.is_local()
        || f.inst(ValueId(a.a)).op != Opcode::SlotAddr
    {
        return false;
    }
    let first = &f.blocks[p.index()].insts;
    let next = &f.blocks[reload.index()].insts;
    let (Some(i), Some(j)) = (
        first.iter().rposition(|&v| v == lhs),
        next.iter().position(|&v| v == rhs),
    ) else {
        return false;
    };
    first[i + 1..].iter().chain(&next[..j]).all(|&v| {
        let r = f.inst(v);
        r.is_dead() || (!r.is_pinned() && !r.op.has_side_effects())
    })
}
