//! Unified pointer/offset provenance analysis shared across `kfrc-cfg-opt` and `kfrc-cfg-x64`.
//!
//! Consolidates pointer tracing (`Copy`, `Cast(PtrToPtr | Transmute)`, `FieldAddr`,
//! constant `IndexAddr`, and constant `BinOp::{Add, AddUnchecked, Offset, Sub, SubUnchecked}`)
//! with consistent overflow-checked semantics.

use kfrc_body::{BinaryOp, CastKind, TypeShape};

use crate::ir::{
    ConstData, Function, Opcode, SlotId, ValueFact, ValueId, decode_binop, decode_cast,
};

/// Extract a non-float, non-vector scalar constant as `u64` from `ValueFact::Const` or `Opcode::Const`.
#[inline]
pub fn scalar_const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    let ty = func.ty(v);
    if matches!(func.types.shape(ty), TypeShape::Float { .. }) || func.vec_width_bits(ty).is_some()
    {
        return None;
    }
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    let rec = func.inst(v);
    if !rec.is_dead()
        && rec.op == Opcode::Const
        && let Some(ConstData::Scalar(c)) = func.consts.get(rec.aux as usize)
    {
        return Some(*c as u64);
    }
    None
}

/// Trace a pointer value `ptr` plus `extra_off` through `Copy`, `Cast(PtrToPtr | Transmute)`,
/// `FieldAddr`, constant `IndexAddr`, and constant pointer `Add`/`Offset`/`Sub` into
/// `(root_base, signed_byte_offset)`.
pub fn trace_base_offset_signed(func: &Function, mut ptr: ValueId, extra_off: u32) -> (ValueId, i64) {
    let mut off = i64::from(extra_off);
    for _ in 0..8 {
        if !ptr.is_valid() || ptr.index() >= func.num_insts() {
            break;
        }
        let rec = func.inst(ptr);
        if rec.is_dead() {
            break;
        }
        match rec.op {
            Opcode::Copy => ptr = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                ptr = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                if let Some(n) = off.checked_add(i64::from(rec.aux)) {
                    off = n;
                    ptr = ValueId(rec.a);
                } else {
                    break;
                }
            }
            Opcode::IndexAddr => {
                if let Some(k) = scalar_const_u64(func, ValueId(rec.b))
                    && let Some(step) = (k as i64).checked_mul(i64::from(rec.aux))
                    && let Some(n) = off.checked_add(step)
                {
                    off = n;
                    ptr = ValueId(rec.a);
                } else {
                    break;
                }
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = scalar_const_u64(func, ValueId(rec.b))
                            && let Some(n) = off.checked_add(k as i64)
                        {
                            off = n;
                            ptr = ValueId(rec.a);
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = scalar_const_u64(func, ValueId(rec.a))
                            && let Some(n) = off.checked_add(k as i64)
                        {
                            off = n;
                            ptr = ValueId(rec.b);
                        } else {
                            break;
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        if let Some(k) = scalar_const_u64(func, ValueId(rec.b))
                            && let Some(n) = off.checked_sub(k as i64)
                        {
                            off = n;
                            ptr = ValueId(rec.a);
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            _ => break,
        }
    }
    (ptr, off)
}

/// Trace a pointer value `v` through `Copy`, `Cast(PtrToPtr | Transmute)`, `FieldAddr`,
/// and constant `IndexAddr` into `(root_base, non_negative_u64_offset)`.
pub fn trace_base_offset_u64(func: &Function, v: ValueId) -> Option<(ValueId, u64)> {
    trace_offset(func, v, true)
}

/// Trace only copies, pointer reborrows and constant field offsets. Keep
/// the intermediate SSA root at the depth limit; equal offsets alone do
/// not establish that different roots have the same lifetime.
pub fn trace_field_offset(func: &Function, v: ValueId) -> Option<(ValueId, u64)> {
    trace_offset(func, v, false)
}

#[inline]
fn trace_offset(func: &Function, mut v: ValueId, extended: bool) -> Option<(ValueId, u64)> {
    let mut off = 0u64;
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            break;
        }
        let rec = func.inst(v);
        if rec.is_dead() {
            break;
        }
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if decode_cast(rec.aux) == CastKind::PtrToPtr
                    || (extended && decode_cast(rec.aux) == CastKind::Transmute) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                off = off.checked_add(u64::from(rec.aux))?;
                v = ValueId(rec.a);
            }
            Opcode::IndexAddr if extended => {
                let Some(k) = scalar_const_u64(func, ValueId(rec.b)) else {
                    break;
                };
                let delta = k.checked_mul(u64::from(rec.aux))?;
                off = off.checked_add(delta)?;
                v = ValueId(rec.a);
            }
            _ => break,
        }
    }
    Some((v, off))
}

/// Trace `v` to a local `StackSlot` base and exact non-negative byte offset, if provable.
pub fn trace_slot_offset(func: &Function, v: ValueId) -> Option<(SlotId, u64)> {
    let (base, off) = trace_base_offset_u64(func, v)?;
    if !base.is_valid() || base.index() >= func.num_insts() {
        return None;
    }
    let rec = func.inst(base);
    if !rec.is_dead() && rec.op == Opcode::SlotAddr && (rec.aux as usize) < func.slots.len() {
        Some((SlotId(rec.aux), off))
    } else {
        None
    }
}
