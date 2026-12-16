//! Typed construction shared by builders, detached instruction lists and
//! simple block emission. Passes can still supply their own alias and fact.
use super::{
    BlockId, ConstData, Function, InstRec, Opcode, SlotId, ValueFact, ValueId, encode_cast,
    encode_simd_op, encode_unop,
};
use crate::alias::AliasDomain;
use kfrc_body::{BinaryOp, CastKind, Simd128Op, TyId, UnaryOp};

impl InstRec {
    #[inline]
    pub fn cast(kind: CastKind, src: ValueId) -> Self {
        Self::new(Opcode::Cast, AliasDomain::NONE, encode_cast(kind), src.0, 0)
    }

    #[inline]
    pub fn unary(op: UnaryOp, src: ValueId) -> Self {
        Self::new(
            Opcode::UnaryOp,
            AliasDomain::NONE,
            encode_unop(op),
            src.0,
            0,
        )
    }

    #[inline]
    pub fn select(cond: ValueId, yes: ValueId, no: ValueId) -> Self {
        Self::new(Opcode::Select, AliasDomain::NONE, cond.0, yes.0, no.0)
    }

    #[inline]
    pub fn load(domain: AliasDomain, addr: ValueId, offset: u32) -> Self {
        Self::new(Opcode::Load, domain, offset, addr.0, 0)
    }

    #[inline]
    pub fn store(domain: AliasDomain, addr: ValueId, offset: u32, value: ValueId) -> Self {
        Self::new(Opcode::Store, domain, offset, addr.0, value.0)
    }

    #[inline]
    pub fn extract_word(base: ValueId, word: u32) -> Self {
        Self::new(Opcode::ExtractWord, AliasDomain::NONE, word, base.0, 0)
    }

    #[inline]
    pub fn pack_words(low: ValueId, high: ValueId) -> Self {
        Self::new(Opcode::PackWords, AliasDomain::NONE, 0, low.0, high.0)
    }

    #[inline]
    pub fn field_addr(domain: AliasDomain, base: ValueId, offset: u32) -> Self {
        Self::new(Opcode::FieldAddr, domain, offset, base.0, 0)
    }

    #[inline]
    pub fn index_addr(domain: AliasDomain, base: ValueId, index: ValueId, stride: u32) -> Self {
        Self::new(Opcode::IndexAddr, domain, stride, base.0, index.0)
    }

    #[inline]
    pub fn vec_unary(op: Simd128Op, src: ValueId) -> Self {
        Self::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd_op(op),
            src.0,
            0,
        )
    }

    #[inline]
    pub fn vec_binary(op: Simd128Op, lhs: ValueId, rhs: ValueId) -> Self {
        Self::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd_op(op),
            lhs.0,
            rhs.0,
        )
    }
}

impl Function {
    /// Allocate a detached value for passes that build their own instruction lists.
    #[inline]
    pub fn alloc_value(&mut self, rec: InstRec, ty: TyId) -> ValueId {
        self.alloc_inst(rec, ty, ValueFact::Unknown)
    }

    #[inline]
    pub fn alloc_scalar(&mut self, bits: u128, ty: TyId) -> ValueId {
        let id = self.add_const(ConstData::Scalar(bits));
        let rec = InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0);
        self.alloc_inst(rec, ty, ValueFact::from_scalar(bits))
    }

    /// Append without asserting a value fact.
    #[inline]
    pub fn emit(&mut self, block: BlockId, rec: InstRec, ty: TyId) -> ValueId {
        self.append_inst(block, rec, ty, ValueFact::Unknown)
    }

    /// Keep the constant pool entry and the fact in agreement, even for wide scalars.
    #[inline]
    pub fn emit_scalar(&mut self, block: BlockId, bits: u128, ty: TyId) -> ValueId {
        let v = self.alloc_scalar(bits, ty);
        self.blocks[block.index()].insts.push(v);
        v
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
        self.emit(block, InstRec::cast(kind, src), ty)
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
        self.emit(block, InstRec::load(domain, addr, offset), ty)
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
        self.emit(block, InstRec::store(domain, addr, offset, value), ty)
    }
}
