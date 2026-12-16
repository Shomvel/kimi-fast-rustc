//! Shared tests for the actual instructions that lowering may rewrite.
use kfrc_body::{BinaryOp, TypeShape};
use kfrc_cfg_ir::ir::{Function, Opcode, ValueId, decode_binop};

pub(super) fn op(f: &Function, v: ValueId, op: BinaryOp) -> Option<(ValueId, ValueId)> {
    let r = f.inst(v);
    (r.op == Opcode::BinOp
        && !r.is_dead()
        && !r.is_signed()
        && !r.is_pinned()
        && decode_binop(r.aux) == op)
        .then_some((ValueId(r.a), ValueId(r.b)))
}

pub(super) fn literal(f: &Function, v: ValueId) -> Option<u64> {
    f.scalar_literal(v)?.try_into().ok()
}

/// Unsigned table keys may also be Unicode scalar values.
pub(super) fn key_bits(f: &Function, v: ValueId) -> Option<u8> {
    if matches!(f.types.shape(f.ty(v)), TypeShape::Char) {
        return Some(32);
    }
    let (bits, signed) = crate::util::integer(f, v)?;
    (!signed).then_some(bits)
}
