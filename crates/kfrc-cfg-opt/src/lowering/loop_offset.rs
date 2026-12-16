//! Turn len - (end - cursor) on both incoming edges of a loop
//! into (len - end) + cursor, sharing the invariant difference.
use kfrc_body::{BinaryOp, TypeShape};
use kfrc_cfg_ir::ir::{
    BlockId, DomTree, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop,
};

pub(super) mod paired;

struct Offset {
    index: usize,
    value: ValueId,
    remaining: ValueId,
    len: ValueId,
    end: ValueId,
    cursor: ValueId,
}

fn offset(f: &Function, block: BlockId) -> Option<Offset> {
    let b = &f.blocks[block.index()];
    let Terminator::Goto(edge) = b.term else {
        return None;
    };
    let &[.., remaining, value] = b.insts.as_slice() else {
        return None;
    };
    let sub = |v| {
        let r = f.inst(v);
        (r.op == Opcode::BinOp
            && !r.is_dead()
            && !r.is_pinned()
            && !r.is_signed()
            && matches!(decode_binop(r.aux), BinaryOp::Sub | BinaryOp::SubUnchecked))
        .then_some((ValueId(r.a), ValueId(r.b)))
    };
    let (len, rhs) = sub(value)?;
    if rhs != remaining {
        return None;
    }
    let (end, cursor) = sub(remaining)?;
    let ty = f.ty(value);
    if !matches!(f.types.shape(ty),TypeShape::Int {width,signed:false} if width.bits(64)==64)
        || [len, end, remaining, cursor].iter().any(|&v| f.ty(v) != ty)
    {
        return None;
    }
    let index = f
        .edge_arg_slice(edge.args)
        .iter()
        .position(|&v| v == value)?;
    Some(Offset {
        index,
        value,
        remaining,
        len,
        end,
        cursor,
    })
}

pub(super) fn fold(f: &mut Function) -> bool {
    if !f.has_loops {
        return false;
    }
    let mut analysis = None;
    for latch in 0..f.blocks.len() {
        let b = &f.blocks[latch];
        let Terminator::Goto(edge) = b.term else {
            continue;
        };
        if b.loop_depth == 0
            || edge.args.is_empty()
            || f.blocks[edge.block.index()].loop_depth != b.loop_depth
        {
            continue;
        }
        let Some(next) = offset(f, BlockId(latch as u32)) else {
            continue;
        };
        let (dom, preds) = analysis.get_or_insert_with(|| DomTree::build_with_predecessors(f));
        let &[p, q] = preds[edge.block.index()].as_slice() else {
            continue;
        };
        let pre = if p.index() == latch { q } else { p };
        if f.blocks[pre.index()].loop_depth >= b.loop_depth
            || !dom.dominates(pre, edge.block)
            || !dom.dominates(edge.block, BlockId(latch as u32))
        {
            continue;
        }
        let Some(seed) = offset(f, pre) else { continue };
        if (seed.index, seed.len, seed.end) != (next.index, next.len, next.end) {
            continue;
        }
        f.recompute_uses_in(&dom.rpo);
        if f.inst(seed.remaining).uses != 1 || f.inst(next.remaining).uses != 1 {
            continue;
        }
        // The invariant difference itself may underflow, even if neither
        // original subtraction did. Use wrapping arithmetic for both new
        // operations, never propagate unchecked flags into a regrouping.
        let base = seed.remaining;
        *f.inst_mut(base) = InstRec::binop(BinaryOp::Sub, false, seed.len.0, seed.end.0);
        f.set_fact(base, ValueFact::Unknown);
        for off in [&seed, &next] {
            *f.inst_mut(off.value) = InstRec::binop(BinaryOp::Add, false, off.cursor.0, base.0);
        }
        f.inst_mut(next.remaining).mark_dead();
        let body = &mut f.blocks[latch].insts;
        body.remove(body.len() - 2);
        f.bump_def_epoch();
        f.recompute_uses_in(&dom.rpo);
        return true;
    }
    false
}

#[cfg(test)]
mod tests;
