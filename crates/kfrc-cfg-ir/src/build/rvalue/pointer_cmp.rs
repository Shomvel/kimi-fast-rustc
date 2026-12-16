//! Rust compares wide raw pointers in (data address, metadata) order.
//! Split both operands before scalar folding or branch selection sees
//! them. Integer u128 order would give priority to the second word.
use super::*;

pub(super) fn wide(f: &Function, ty: TyId) -> bool {
    matches!(
        f.types.shape(ty),
        TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
    ) && f.types.semantic().thin_pointee(ty).is_none()
}

pub(super) fn emit(
    f: &mut Function,
    bb: BlockId,
    op: BinaryOp,
    inputs: [ValueId; 2],
    word: TyId,
    result: TyId,
) -> ValueId {
    // A raw slice need not be dereferenceable. Do not assert that its
    // data address is non-null or its length is bounded by isize::MAX.
    let [[a, am], [b, bm]] = inputs.map(|p| {
        [Opcode::SlicePtr, Opcode::SliceLen].map(|projection| {
            let r = InstRec::new(projection, AliasDomain::NONE, 0, p.0, 0);
            f.emit(bb, r, word)
        })
    });
    let mut cmp = |op, x: ValueId, y: ValueId, ty| {
        f.emit_binop(bb, op, x, y, ty)
    };
    let address = cmp(op, a, b, result);
    let metadata = cmp(op, am, bm, result);
    let rec = match op {
        BinaryOp::Eq => InstRec::binop(BinaryOp::BitAnd, false, address.0, metadata.0),
        BinaryOp::Ne => InstRec::binop(BinaryOp::BitOr, false, address.0, metadata.0),
        _ => {
            let boolean = f.types.intern_shape(TypeShape::Bool);
            let tie = f.emit_binop(bb, BinaryOp::Eq, a, b, boolean);
            InstRec::new(
                Opcode::Select,
                AliasDomain::NONE,
                tie.0,
                metadata.0,
                address.0,
            )
        }
    };
    f.emit(bb, rec, result)
}

#[cfg(test)]
mod tests;
