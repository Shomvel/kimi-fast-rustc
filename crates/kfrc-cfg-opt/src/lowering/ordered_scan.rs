//! Put the continuing arm of a lexicographic comparison first.
//!
//! A nested "a != b ? a < b : compare_next()" has three outcomes. Test
//! the one that stays in the loop with a single branch. Test the opposite
//! order on the remaining edge, leaving equal keys to compare_next().
use kfrc_body::{BinaryOp, CastKind, TypeShape};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{
        BlockId, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
        decode_binop, decode_cast,
    },
};

fn branch(f: &Function, b: BlockId) -> Option<(ValueId, JumpTarget, JumpTarget)> {
    if let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = f.blocks[b.index()].term
        && then_target.block != else_target.block
        && then_target.args.is_empty()
        && else_target.args.is_empty()
    {
        Some((cond, then_target, else_target))
    } else {
        None
    }
}

fn integer(f: &Function, v: ValueId) -> Option<u8> {
    match f.types.shape(f.ty(v)) {
        TypeShape::Char => Some(32),
        TypeShape::Int {
            signed: false,
            width,
        } if width.bits(64) <= 64 => Some(width.bits(64)),
        _ => None,
    }
}

// On the continuing edge a <= b (or the reverse); both < and ==
// imply this. Only strip widening unsigned conversions, never narrowing.
fn source(f: &Function, v: ValueId) -> Option<ValueId> {
    let r = f.inst(v);
    if r.op == Opcode::Cast
        && !r.is_pinned()
        && decode_cast(r.aux) == CastKind::IntToInt
        && integer(f, ValueId(r.a))? <= integer(f, v)?
    {
        Some(ValueId(r.a))
    } else {
        Some(v)
    }
}

fn fold_min_max(f: &mut Function, join: BlockId, lo: ValueId, hi: ValueId) {
    for pos in 0..f.blocks[join.index()].insts.len() {
        let v = f.blocks[join.index()].insts[pos];
        let s = f.inst(v);
        if s.is_dead() || s.is_pinned() || s.op != Opcode::Select {
            continue;
        }
        let cmp = f.inst(ValueId(s.aux));
        if cmp.op != Opcode::BinOp || cmp.is_signed() || cmp.is_pinned() {
            continue;
        }
        let (x, y) = (ValueId(cmp.a), ValueId(cmp.b));
        if !((s.a == x.0 && s.b == y.0) || (s.a == y.0 && s.b == x.0))
            || f.ty(v) != f.ty(x)
            || f.ty(x) != f.ty(y)
            || integer(f, x).is_none()
        {
            continue;
        }
        let x_first = match (source(f, x), source(f, y)) {
            (Some(a), Some(b)) if (a, b) == (lo, hi) => true,
            (Some(a), Some(b)) if (a, b) == (hi, lo) => false,
            _ => continue,
        };
        // When the inputs are equal either arm gives exactly the same value.
        let take_true = match decode_binop(cmp.aux) {
            BinaryOp::Lt | BinaryOp::Le => x_first,
            BinaryOp::Gt | BinaryOp::Ge => !x_first,
            _ => continue,
        };
        let src = if take_true { s.a } else { s.b };
        *f.inst_mut(v) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, src, 0);
    }
}

// Candidates have no block arguments and both comparisons have a
// single use. Do not move flags or the second field's loads across blocks.
fn rewrite(f: &mut Function, start: BlockId, incoming: &[u8]) -> Option<()> {
    let (first, yes, no) = branch(f, start)?;
    let eq = f.inst(first);
    if eq.op != Opcode::BinOp || eq.is_dead() || eq.is_pinned() || eq.uses != 1 {
        return None;
    }
    let (order, tie) = match decode_binop(eq.aux) {
        BinaryOp::Ne => (yes, no),
        BinaryOp::Eq => (no, yes),
        _ => return None,
    };
    let a = ValueId(eq.a);
    let b = ValueId(eq.b);
    integer(f, a)?;
    if f.ty(a) != f.ty(b)
        || a == b
        || order.block == start
        || tie.block == start
        || incoming[order.block.index()] != 1
        || incoming[tie.block.index()] != 1
    {
        return None;
    }
    let (second, gt, lt) = branch(f, order.block)?;
    let ordered = f.inst(second);
    let data = &f.blocks[order.block.index()];
    if ordered.op != Opcode::BinOp
        || ordered.is_dead()
        || ordered.is_signed()
        || ordered.is_pinned()
        || ordered.uses != 1
        || ordered.a != eq.a
        || ordered.b != eq.b
        || !data.params.is_empty()
        || data.is_feature_guard
        || data
            .insts
            .iter()
            .any(|&v| v != second && !f.inst(v).is_dead())
        || !data.insts.contains(&second)
        || !f.blocks[start.index()].insts.contains(&first)
    {
        return None;
    }
    let (lt, gt) = match decode_binop(ordered.aux) {
        BinaryOp::Gt | BinaryOp::Ge => (lt, gt),
        BinaryOp::Lt | BinaryOp::Le => (gt, lt),
        _ => return None,
    };
    let (_, x, y) = branch(f, tie.block)?;
    if (x, y) != (lt, gt) && (x, y) != (gt, lt) {
        return None;
    }
    let depth = f.blocks[start.index()].loop_depth;
    let (fast, exit, lo, hi) = if f.blocks[lt.block.index()].loop_depth == depth {
        (lt, gt, a, b)
    } else {
        (gt, lt, b, a)
    };
    if fast.block == BlockId(0)
        || fast.block == start
        || incoming[fast.block.index()] != 2
        || f.blocks[fast.block.index()].loop_depth != depth
        || f.blocks[exit.block.index()].loop_depth >= depth
        || [start, order.block, tie.block].iter().any(|b| {
            let block = &f.blocks[b.index()];
            block.is_feature_guard
                || block.required_features != data.required_features
                || block.loop_depth != depth
        })
    {
        return None;
    }
    fold_min_max(f, fast.block, lo, hi);
    *f.inst_mut(first) = InstRec::binop(BinaryOp::Lt, false, lo.0, hi.0);
    *f.inst_mut(second) = InstRec::binop(BinaryOp::Gt, false, lo.0, hi.0);
    f.set_fact(first, ValueFact::Unknown);
    f.set_fact(second, ValueFact::Unknown);
    f.set_term(
        start,
        Terminator::Branch {
            cond: first,
            then_target: fast,
            else_target: order,
        },
    );
    f.set_term(
        order.block,
        Terminator::Branch {
            cond: second,
            then_target: exit,
            else_target: tie,
        },
    );
    f.bump_def_epoch();
    Some(())
}

pub(super) fn fold(f: &mut Function) -> bool {
    if !f.has_loops || f.blocks.len() < 5 {
        return false;
    }
    let mut incoming = None;
    for i in 0..f.blocks.len() {
        let start = BlockId(i as u32);
        if f.blocks[i].loop_depth == 0 || f.blocks[i].infrequent() {
            continue;
        }
        let Some((first, yes, no)) = branch(f, start) else {
            continue;
        };
        let r = f.inst(first);
        if r.op != Opcode::BinOp
            || !matches!(decode_binop(r.aux), BinaryOp::Eq | BinaryOp::Ne)
            || branch(f, yes.block).is_none()
            || branch(f, no.block).is_none()
        {
            continue;
        }
        let counts = incoming.get_or_insert_with(|| {
            f.recompute_uses();
            let mut n = vec![0u8; f.blocks.len()];
            n[0] = 1;
            for block in &f.blocks {
                block.term.for_each_target(|t| {
                    let count = &mut n[t.block.index()];
                    *count = count.saturating_add(1);
                });
            }
            n
        });
        if rewrite(f, start, counts).is_some() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
