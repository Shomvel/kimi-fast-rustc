//! Keep comparisons and product projections exact across the u128 legalization boundary.
#[cfg(test)]
mod tests;
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, TypeShape, fx_hash::HashMap};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    ConstData, Function, InstRec, Opcode, ValueFact, ValueId, decode_binop, decode_cast,
};

fn literal(f: &Function, v: ValueId) -> Option<u128> {
    let r = f.inst(v);
    if r.op == Opcode::Const
        && let Some(ConstData::Scalar(n)) = f.consts.get(r.aux as usize)
    {
        Some(*n)
    } else {
        None
    }
}

fn bits128(f: &Function, v: ValueId) -> Option<u128> {
    if let Some(n) = literal(f, v) {
        return Some(n);
    }
    let r = f.inst(v);
    if r.op == Opcode::PackWords {
        let lo = u64::try_from(literal(f, ValueId(r.a))?).ok()?;
        let hi = u64::try_from(literal(f, ValueId(r.b))?).ok()?;
        return Some((u128::from(hi) << 64) | u128::from(lo));
    }
    None
}

pub(crate) fn compare(
    f: &Function,
    op: BinaryOp,
    signed: bool,
    a: ValueId,
    b: ValueId,
) -> Option<bool> {
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le
    ) || f.scalar_int_info(f.ty(a))?.0 != 128
        || f.scalar_int_info(f.ty(b))?.0 != 128
    {
        return None;
    }
    // Bias signed values into unsigned sort order. An unknown operand can take
    // the whole domain, so comparisons against an endpoint can still fold.
    let bias = if signed { 1 << 127 } else { 0 };
    let range = |v| bits128(f, v).map_or((0, u128::MAX), |x| (x ^ bias, x ^ bias));
    let ((lo, hi), (bl, bh)) = (range(a), range(b));
    let (yes, no) = match op {
        BinaryOp::Lt => (hi < bl, lo >= bh),
        BinaryOp::Ge => (lo >= bh, hi < bl),
        BinaryOp::Le => (hi <= bl, lo > bh),
        BinaryOp::Gt => (lo > bh, hi <= bl),
        BinaryOp::Eq => (lo == hi && lo == bl && bl == bh, hi < bl || bh < lo),
        BinaryOp::Ne => (hi < bl || bh < lo, lo == hi && lo == bl && bl == bh),
        _ => unreachable!(),
    };
    if yes {
        Some(true)
    } else if no {
        Some(false)
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Word {
    Val(u32),
    Bits(u64),
}

fn word(f: &Function, v: ValueId) -> Option<Word> {
    if !matches!(
        f.types.shape(f.ty(v)),
        TypeShape::Int {
            width: IntegerWidth::W64,
            ..
        }
    ) {
        return None;
    }
    Some(literal(f, v).map_or(Word::Val(v.0), |x| Word::Bits(x as u64)))
}

fn low_input(f: &Function, v: ValueId) -> Option<Word> {
    let r = f.inst(v);
    if !matches!(
        f.types.shape(f.ty(v)),
        TypeShape::Int {
            width: IntegerWidth::W128,
            ..
        }
    ) {
        return None;
    }
    if let Some(n) = literal(f, v) {
        return Some(Word::Bits(n as u64));
    }
    if r.op == Opcode::PackWords
        || (r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt)
    {
        return word(f, ValueId(r.a));
    }
    None
}

/// (a*b) mod 2^64 is independent of the high input words and signedness.
/// Restrict reuse to already live products earlier in the same block: no code
/// duplication, cross-branch speculation or loop-carried extra live ranges.
pub(crate) fn reuse_low_products(f: &mut Function) -> bool {
    let mut changed = false;
    let mut counted = false;
    for bi in 0..f.blocks.len() {
        let mut products = HashMap::default();
        for i in 0..f.blocks[bi].insts.len() {
            let v = f.blocks[bi].insts[i];
            let r = f.inst(v);
            if r.is_dead()
                || r.op != Opcode::BinOp
                || !matches!(decode_binop(r.aux), BinaryOp::Mul | BinaryOp::MulUnchecked)
            {
                continue;
            }
            let (a, b) = (ValueId(r.a), ValueId(r.b));
            if matches!(
                f.types.shape(f.ty(v)),
                TypeShape::Int {
                    width: IntegerWidth::W128,
                    ..
                }
            )
            {
                // Edge threading can remove the last use of a product.
                // Refresh lazily so ordinary functions pay no extra scan.
                if !counted {
                    f.recompute_uses();
                    counted = true;
                }
                if f.inst(v).uses == 0 || r.is_pinned() {
                    continue;
                }
                if let (Some(x), Some(y)) = (low_input(f, a), low_input(f, b)) {
                    products.insert((x.min(y), x.max(y)), v);
                }
            } else if !r.is_pinned() && !products.is_empty()
                && matches!(
                    f.types.shape(f.ty(v)),
                    TypeShape::Int {
                        width: IntegerWidth::W64,
                        ..
                    }
                )
                && let (Some(x), Some(y)) = (word(f, a), word(f, b))
                && let Some(&wide) = products.get(&(x.min(y), x.max(y)))
            {
                *f.inst_mut(v) = InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, wide.0, 0);
                f.set_fact(v, ValueFact::Unknown);
                changed = true;
            }
        }
    }
    changed
}
