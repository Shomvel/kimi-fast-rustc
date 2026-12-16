//! Checked arithmetic facts shared by SCCP and forward reduction. A pass
//! supplies its own constants and unsigned bounds and decides how to use
//! an identity (including whether a type conversion is legal).
use kfrc_body::BinaryOp;
use kfrc_cfg_ir::ir::{Function, InstRec, Opcode, ValueId, decode_binop};

pub(crate) enum Field {
    Constant(u64),
    Identity(ValueId),
    Range(u64, u64),
}

pub(crate) fn fold(
    f: &Function,
    rec: InstRec,
    index: u32,
    [l, r]: [Option<u64>; 2],
    bounds: impl FnOnce(u64) -> Option<[(u64, u64); 2]>,
) -> Option<Field> {
    use BinaryOp::*;
    use Field::*;

    if rec.op != Opcode::CheckedBinOp || index > 1 {
        return None;
    }
    let (a, b) = (ValueId(rec.a), ValueId(rec.b));
    let (bits @ (8 | 16 | 32 | 64), sign) = f.scalar_int_info(f.ty(a))? else {
        return None;
    };
    let signed = rec.is_signed() || sign;
    let op = decode_binop(rec.aux);
    let flag = index == 1;
    if let (Some(x), Some(y)) = (l, r) {
        let (value, overflow) =
            kfrc_cfg_ir::eval::eval_checked_binop_typed(op, x, y, bits, signed)?;
        return Some(Constant(if flag { u64::from(overflow) } else { value }));
    }
    let identity = |v| Some(if flag { Constant(0) } else { Identity(v) });
    match op.checked_value_op()? {
        Add | Sub if r == Some(0) => return identity(a),
        Add if l == Some(0) => return identity(b),
        Sub if a == b => return Some(Constant(0)),
        Mul if r == Some(1) => return identity(a),
        Mul if l == Some(1) => return identity(b),
        Mul if r == Some(0) || l == Some(0) => return Some(Constant(0)),
        _ => {}
    }
    if signed {
        return None;
    }

    // A non-wrapping interval proves both fields. An interval entirely
    // beyond the limit proves only the flag. Mixed intervals prove neither.
    let max = u64::MAX >> (64 - bits);
    let [(lo, hi), (rl, rh)] = bounds(max)?;
    if lo > hi || rl > rh {
        return None;
    }
    let fits = |x, y| Some(if flag { Constant(0) } else { Range(x, y) });
    if op == SubWithOverflow {
        return if lo >= rh {
            fits(lo - rh, hi - rl)
        } else {
            (flag && hi < rl).then_some(Constant(1))
        };
    }
    let eval = |x: u64, y: u64| {
        let (x, y) = (u128::from(x), u128::from(y));
        if op == AddWithOverflow { x + y } else { x * y }
    };
    let (min, end) = (eval(lo, rl), eval(hi, rh));
    if end <= u128::from(max) {
        fits(min as u64, end as u64)
    } else {
        (flag && min > u128::from(max)).then_some(Constant(1))
    }
}
