//! Typed construction of the common instruction shapes. Exceptional field
//! combinations (e.g. narrowed facts or nonstandard aliases) use append_inst.
use super::{
    BlockId, ConstData, Function, InstRec, Opcode, SlotId, ValueFact, ValueId, encode_cast,
};
use crate::alias::AliasDomain;
use kfrc_body::{BinaryOp, CastKind, TyId};

impl Function {
    /// Append without asserting a value fact.
    #[inline]
    pub fn emit(&mut self, block: BlockId, rec: InstRec, ty: TyId) -> ValueId {
        self.append_inst(block, rec, ty, ValueFact::Unknown)
    }

    /// Keep the constant pool entry and the fact in agreement, even for wide scalars.
    #[inline]
    pub fn emit_scalar(&mut self, block: BlockId, bits: u128, ty: TyId) -> ValueId {
        let id = self.add_const(ConstData::Scalar(bits));
        let rec = InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0);
        self.append_inst(block, rec, ty, ValueFact::from_scalar(bits))
    }

    #[inline]
    pub fn emit_binop(
        &mut self,
        block: BlockId,
        op: BinaryOp,
        lhs: ValueId,
        rhs: ValueId,
        ty: TyId,
    ) -> ValueId {
        self.emit(block, InstRec::binop(op, false, lhs.0, rhs.0), ty)
    }

    #[inline]
    pub fn emit_cast(&mut self, block: BlockId, kind: CastKind, src: ValueId, ty: TyId) -> ValueId {
        self.emit(
            block,
            InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(kind), src.0, 0),
            ty,
        )
    }

    #[inline]
    pub fn emit_slot_addr(
        &mut self,
        block: BlockId,
        slot: SlotId,
        domain: AliasDomain,
        ty: TyId,
    ) -> ValueId {
        let rec = InstRec::new(Opcode::SlotAddr, domain, slot.0, 0, 0);
        self.append_inst(block, rec, ty, ValueFact::NonNull)
    }

    #[inline]
    pub fn emit_load(
        &mut self,
        block: BlockId,
        domain: AliasDomain,
        addr: ValueId,
        offset: u32,
        ty: TyId,
    ) -> ValueId {
        self.emit(
            block,
            InstRec::new(Opcode::Load, domain, offset, addr.0, 0),
            ty,
        )
    }

    #[inline]
    pub fn emit_store(
        &mut self,
        block: BlockId,
        domain: AliasDomain,
        addr: ValueId,
        offset: u32,
        value: ValueId,
        ty: TyId,
    ) -> ValueId {
        self.emit(
            block,
            InstRec::new(Opcode::Store, domain, offset, addr.0, value.0),
            ty,
        )
    }
}
