use super::*;

mod pointer_cmp;

impl<'a> BlockLowerCtx<'a> {
    pub(super) fn emit_binop(&mut self, op: BinaryOp, lhs: ValueId, rhs: ValueId, ty: TyId) -> ValueId {
        if op == BinaryOp::Offset {
            let pointee = match self.func.types.shape(self.func.ty(lhs)) {
                TypeShape::RawPointer { pointee, .. }
                | TypeShape::Reference { pointee, .. }
                | TypeShape::PlaceAddress { pointee } => Some(*pointee),
                _ => None,
            };
            let stride = pointee
                .and_then(|p| self.func.types.size_align(p))
                .map_or(1, |sa| sa.size) as u32;
            let alias = self.func.value_ptr_alias(lhs);
            if stride == 0 {
                return self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Copy, alias, 0, lhs.0, 0),
                    ty,
                    self.func.fact(lhs),
                );
            }
            return self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::IndexAddr, alias, stride, lhs.0, rhs.0),
                ty,
                ValueFact::Unknown,
            );
        }
        let mut rec = InstRec::new(
            if matches!(
                op,
                BinaryOp::AddWithOverflow | BinaryOp::SubWithOverflow | BinaryOp::MulWithOverflow
            ) {
                Opcode::CheckedBinOp
            } else {
                Opcode::BinOp
            },
            AliasDomain::NONE,
            encode_binop(op),
            lhs.0,
            rhs.0,
        );
        if let Some((_, true)) = self.func.scalar_int_info(self.func.ty(lhs)) {
            rec.flags |= inst_flags::SIGNED;
        }
        let is_float = matches!(self.func.types.shape(ty), TypeShape::Float { .. });
        if !is_float && matches!(op, BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem) {
            rec.flags |= inst_flags::PINNED;
        }
        self.func.append_inst(self.bb, rec, ty, ValueFact::Unknown)
    }

    pub(super) fn lower_rvalue(&mut self, rv: &Rvalue, dst_ty: TyId) -> Result<ValueId, BuildError> {
        match rv {
            Rvalue::Use(op) => self.lower_operand(op),
            Rvalue::Expect(op, expected) => {
                let input = self.lower_operand(op)?;
                Ok(self.expect_bool(input, *expected))
            }
            Rvalue::Opaque(op) => {
                let v = self.lower_operand(op)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, v.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::ThreadLocalRef { symbol } => {
                let sid = self.func.intern_symbol(symbol);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::TlsAddr, AliasDomain::SHARED_UNKNOWN, sid.0, 0, 0),
                    dst_ty,
                    ValueFact::NonNull,
                ))
            }
            Rvalue::Ref(_kind, place) => {
                let is_fat_dst = self
                    .func
                    .types
                    .size_align(dst_ty)
                    .is_some_and(|sa| sa.size > 8);
                let projs = self.body.projection(place.projection);
                if is_fat_dst
                    && projs.len() == 1
                    && matches!(projs[0], ProjectionElem::Deref)
                    && self.local_slots[place.local.index()].is_none()
                {
                    let fat = self.read_local_value(place.local)?;
                    let dom = self.func.value_ptr_alias(fat);
                    let rec = InstRec::new(Opcode::Copy, dom, 0, fat.0, 0);
                    return Ok(self.func.append_inst(self.bb, rec, dst_ty, ValueFact::NonNull));
                }
                let (addr, meta, alias) = self.place_address_with_meta(*place)?;
                if is_fat_dst {
                    let meta_val = meta.value().ok_or_else(|| {
                        BuildError::new(format!(
                            "L48: fat Ref to {dst_ty:?} missing pointer metadata"
                        ))
                    })?;
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeSlice, alias, 0, addr.0, meta_val.0),
                        dst_ty,
                        ValueFact::NonNull,
                    ));
                }
                let rec = InstRec::new(Opcode::Copy, alias, 0, addr.0, 0);
                Ok(self.func.append_inst(self.bb, rec, dst_ty, ValueFact::NonNull))
            }
            Rvalue::RawPointer(_, place) => {
                let is_fat_dst = self
                    .func
                    .types
                    .size_align(dst_ty)
                    .is_some_and(|sa| sa.size > 8);
                let projs = self.body.projection(place.projection);
                if is_fat_dst
                    && projs.len() == 1
                    && matches!(projs[0], ProjectionElem::Deref)
                    && self.local_slots[place.local.index()].is_none()
                {
                    let fat = self.read_local_value(place.local)?;
                    let alias = self.func.value_ptr_alias(fat);
                    if alias.is_local() || alias.unique_index().is_some() {
                        self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Escape, alias, 0, fat.0, 0),
                            self.unit_ty,
                            ValueFact::Unknown,
                        );
                    }
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Copy, AliasDomain::SHARED_UNKNOWN, 0, fat.0, 0),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
                }
                let (addr, meta, alias) = self.place_address_with_meta(*place)?;
                if alias.is_local() || alias.unique_index().is_some() {
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Escape, alias, 0, addr.0, 0),
                        self.unit_ty,
                        ValueFact::Unknown,
                    );
                }
                if is_fat_dst {
                    let meta_val = meta.value().ok_or_else(|| {
                        BuildError::new(format!(
                            "L48: fat RawPointer to {dst_ty:?} missing pointer metadata"
                        ))
                    })?;
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(
                            Opcode::MakeSlice,
                            AliasDomain::SHARED_UNKNOWN,
                            0,
                            addr.0,
                            meta_val.0,
                        ),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
                }
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Copy, AliasDomain::SHARED_UNKNOWN, 0, addr.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::BinaryOp(op, lhs, rhs) => {
                let l = self.lower_operand(lhs)?;
                let r = self.lower_operand(rhs)?;
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le
                    | BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Cmp)
                {
                    let wide = pointer_cmp::wide(self.func, self.func.ty(l));
                    if wide != pointer_cmp::wide(self.func, self.func.ty(r)) {
                        return Err(BuildError::new("comparison of wide and thin pointers"));
                    }
                    if wide {
                        return Ok(pointer_cmp::emit(self.func, self.bb, *op, [l, r], self.usize_ty, dst_ty));
                    }
                }
                Ok(self.emit_binop(*op, l, r, dst_ty))
            }
            Rvalue::UnaryOp(op, operand) => {
                let v = self.lower_operand(operand)?;
                if *op == UnaryOp::PtrMetadata {
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, v.0, 0),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
                }
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::UnaryOp, AliasDomain::NONE, encode_unop(*op), v.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::IntegerIntrinsic(intr, ops) => {
                let mut raw = Vec::with_capacity(ops.len());
                for o in ops {
                    raw.push(self.lower_operand(o)?.0);
                }
                let idx = self.func.add_intrinsic(intr.clone());
                let (start, len) = self.func.push_extra(&raw);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, idx, start, len),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Cast(kind, op, target_ty) => {
                // Stage 2b #1: Transmuting a non-SSA place (e.g. `[u8; 32]`) into a pure-SSA
                // `TypeShape::Simd` loads the vector directly from the source place address.
                if *kind == CastKind::Transmute
                    && can_be_pure_ssa(&self.func.types, *target_ty)
                    && let Operand::Copy(p) | Operand::Move(p) = op
                    && !can_be_pure_ssa(&self.func.types, self.place_ty(*p))
                    && self.can_place_address(*p)
                {
                    let (src_addr, src_alias) = self.place_address(*p)?;
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, src_alias, 0, src_addr.0, 0),
                        *target_ty,
                        ValueFact::Unknown,
                    ));
                }
                let v = self.lower_operand(op)?;
                // L30: `Opcode::Cast` signedness is determined solely by source/target `TyId`;
                // leave `inst_flags::SIGNED` cleared so GVN/ShapeKey never diverge on Cast flags.
                let rec = InstRec::new(
                    Opcode::Cast,
                    self.func.value_ptr_alias(v),
                    encode_cast(*kind),
                    v.0,
                    0,
                );
                Ok(self
                    .func
                    .append_inst(self.bb, rec, *target_ty, ValueFact::Unknown))
            }
            Rvalue::Aggregate(kind, ops) => {
                // Stage 2b #1: Pure-SSA `TypeShape::Simd` construction (`_mm*_set1_*` uniform
                // splat -> `ConstData::VecZero` / `VecUnary(Splat*)`; non-uniform -> temp slot + Load).
                if let Some(vec_bits) = self.func.vec_width_bits(dst_ty) {
                    if !ops.is_empty() && ops[1..].iter().all(|o| o == &ops[0]) {
                        if let Operand::Constant(cid) = &ops[0]
                            && matches!(self.body.constant(*cid).kind, ConstantKind::Scalar(0))
                        {
                            let c = self.func.add_const(ConstData::VecZero);
                            return Ok(self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                                dst_ty,
                                ValueFact::Unknown,
                            ));
                        }
                        let elem_ty = self.operand_ty(&ops[0]);
                        let elem_sz = self
                            .func
                            .types
                            .size_align(elem_ty)
                            .map_or(0, |sa| sa.size);
                        let splat_op = match (vec_bits, elem_sz) {
                            (128 | 256, 1) => Some(kfrc_body::SimdOp::Splat8),
                            (128, 2) => Some(kfrc_body::SimdOp::Splat16),
                            (128, 4) => Some(kfrc_body::SimdOp::Splat32),
                            (128, 8) => Some(kfrc_body::SimdOp::Splat64),
                            _ => None,
                        };
                        if let Some(sop) = splat_op {
                            let elem_val = self.lower_operand(&ops[0])?;
                            return Ok(self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::VecUnary,
                                    AliasDomain::NONE,
                                    crate::ir::encode_simd_op(sop),
                                    elem_val.0,
                                    0,
                                ),
                                dst_ty,
                                ValueFact::Unknown,
                            ));
                        }
                    }
                    // Non-uniform SIMD literal (e.g. `_mm256_setr_epi8`): materialize lanes into
                    // a temp slot and emit one aligned vector `Load`.
                    let vec_bytes = u32::from(vec_bits / 8);
                    let slot_idx = self.func.slots.len() as u32;
                    let alias = AliasDomain::local(slot_idx);
                    let slot = self.func.add_slot(StackSlotDecl {
                        ty: dst_ty,
                        size: vec_bytes,
                        align: vec_bytes,
                        alias,
                        is_indirect_ret: false,
                    });
                    let pty = self
                        .func
                        .types
                        .intern_shape(TypeShape::PlaceAddress { pointee: dst_ty });
                    let dst_addr = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                        pty,
                        ValueFact::NonNull,
                    );
                    let lane_stride = ops
                        .first()
                        .and_then(|o| self.func.types.size_align(self.operand_ty(o)))
                        .map_or(1, |sa| sa.size);
                    for (i, op) in ops.iter().enumerate() {
                        let fty = self.operand_ty(op);
                        let faddr = self.field_addr(dst_addr, alias, (i as u64) * lane_stride, fty);
                        self.store_operand_to_addr(op, faddr, fty, alias)?;
                    }
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, dst_addr.0, 0),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
                }
                let mut vals = Vec::with_capacity(ops.len());
                for o in ops {
                    vals.push(self.lower_operand(o)?.0);
                }
                let (start, len) = self.func.push_extra(&vals);
                match kind {
                    AggregateKind::Adt { ty, variant } if self.func.types.semantic().is_enum(*ty) => {
                        Ok(self.func.append_inst(
                            self.bb,
                            InstRec::new(
                                Opcode::MakeVariant,
                                AliasDomain::NONE,
                                variant.0,
                                start,
                                len,
                            ),
                            *ty,
                            ValueFact::KnownVariant(variant.0),
                        ))
                    }
                    AggregateKind::Tuple
                        if vals.len() == 2
                            && matches!(
                                self.func.types.shape(dst_ty),
                                TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                            )
                            && self
                                .func
                                .types
                                .size_align(dst_ty)
                                .is_some_and(|sa| sa.size > 8) =>
                    {
                        let ptr_alias = self.func.value_ptr_alias(ValueId(vals[0]));
                        Ok(self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::MakeSlice, ptr_alias, 0, vals[0], vals[1]),
                            dst_ty,
                            ValueFact::Unknown,
                        ))
                    }
                    _ => Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
                        dst_ty,
                        ValueFact::Unknown,
                    )),
                }
            }
            Rvalue::Repeat(op, count) => {
                if let Some(vec_bits) = self.func.vec_width_bits(dst_ty) {
                    if let Operand::Constant(cid) = op
                        && matches!(self.body.constant(*cid).kind, ConstantKind::Scalar(0))
                    {
                        let c = self.func.add_const(ConstData::VecZero);
                        return Ok(self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                            dst_ty,
                            ValueFact::Unknown,
                        ));
                    }
                    let elem_ty = self.operand_ty(op);
                    let elem_sz = self.func.types.size_align(elem_ty).map_or(0, |sa| sa.size);
                    if let Some(sop) = match (vec_bits, elem_sz) {
                        (128 | 256, 1) => Some(kfrc_body::SimdOp::Splat8),
                        (128, 2) => Some(kfrc_body::SimdOp::Splat16),
                        (128, 4) => Some(kfrc_body::SimdOp::Splat32),
                        (128, 8) => Some(kfrc_body::SimdOp::Splat64),
                        _ => None,
                    } {
                        let elem = self.lower_operand(op)?;
                        return Ok(self.func.append_inst(
                            self.bb,
                            InstRec::new(
                                Opcode::VecUnary,
                                AliasDomain::NONE,
                                crate::ir::encode_simd_op(sop),
                                elem.0,
                                0,
                            ),
                            dst_ty,
                            ValueFact::Unknown,
                        ));
                    }
                }
                let elem = self.lower_operand(op)?;
                let vals = vec![elem.0; *count as usize];
                let (start, len) = self.func.push_extra(&vals);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Discriminant(place) => {
                let pty = self.place_ty(*place);
                if self.can_place_address(*place) {
                    let (addr, alias) = self.place_address(*place)?;
                    return Ok(self.read_discriminant_from_addr(addr, pty, dst_ty, alias));
                }
                let v = self.read_place(*place)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, v.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Len(place) => {
                let pty = self.place_ty(*place);
                if let TypeShape::Array { length, .. } = self.func.types.shape(pty) {
                    let len_val = *length;
                    let cid = self.func.add_const(ConstData::Scalar(u128::from(len_val)));
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        self.usize_ty,
                        ValueFact::Const(len_val),
                    ));
                }
                // Slice length: walk the full projection chain to extract exact metadata
                // (handles `*slice`, `*(*self).slice`, `(*slice)[from..to]`, etc.)!
                if self.can_place_address(*place) {
                    let (_, meta, _) = self.place_address_with_meta(*place)?;
                    if let Some(m) = meta.value() {
                        return Ok(m);
                    }
                }
                let v = self.read_place(*place)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, v.0, 0),
                    self.usize_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::FloatIntrinsic(op, ops) => {
                let mut vals = Vec::with_capacity(ops.len());
                for o in ops {
                    vals.push(self.lower_operand(o)?.0);
                }
                let (start, len) = self.func.push_extra(&vals);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::FloatIntrinsic,
                        AliasDomain::NONE,
                        crate::ir::encode_float_intrinsic(*op),
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Simd128(op, ops) => self.lower_simd_value_op(*op, 128, ops, dst_ty),
            Rvalue::SimdWide { bits, op, args } => {
                self.lower_simd_value_op(*op, *bits, args, dst_ty)
            }
            Rvalue::Unsupported(name) => Err(BuildError::new(format!("unsupported rvalue `{name}`"))),
        }
    }

    fn lower_simd_value_op(
        &mut self,
        op: kfrc_body::SimdOp,
        bits: u16,
        ops: &[Operand],
        dst_ty: TyId,
    ) -> Result<ValueId, BuildError> {
        let arity = op.arity() as usize;
        if ops.len() < arity {
            return Err(BuildError::new(format!(
                "SimdOp {op:?} requires {arity} operands, got {}",
                ops.len()
            )));
        }
        let mut vals = Vec::with_capacity(arity);
        let is_splat = matches!(
            op,
            kfrc_body::Simd128Op::Splat8
                | kfrc_body::Simd128Op::Splat16
                | kfrc_body::Simd128Op::Splat32
                | kfrc_body::Simd128Op::Splat64
        );
        for (oi, o) in ops.iter().take(arity).enumerate() {
            let op_bits = match (op, oi) {
                (kfrc_body::Simd128Op::ZeroExt128To256, 0)
                | (kfrc_body::Simd128Op::Broadcast128, 0)
                | (kfrc_body::Simd128Op::Insert128(_), 1) => 128,
                _ => bits,
            };
            let v = if !is_splat
                && let Operand::Copy(p) | Operand::Move(p) = o
                && !can_be_pure_ssa(&self.func.types, self.place_ty(*p))
                && self.can_place_address(*p)
            {
                let (addr, alias) = self.place_address(*p)?;
                let u8_ty = self.func.types.intern(
                    TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W8,
                        signed: false,
                    },
                    Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                );
                let vec_ty = self.func.intern_simd_ty(u8_ty, op_bits / 8);
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                    vec_ty,
                    ValueFact::Unknown,
                )
            } else {
                self.lower_operand(o)?
            };
            vals.push(v);
        }
        let res_bits = if matches!(op, kfrc_body::Simd128Op::Extract128(_)) {
            128
        } else {
            bits
        };
        let res_ty = if op.is_scalar_result() || self.func.vec_width_bits(dst_ty).is_some() {
            dst_ty
        } else {
            let u8_ty = self.func.types.intern(
                TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W8,
                    signed: false,
                },
                Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
            );
            self.func.intern_simd_ty(u8_ty, res_bits / 8)
        };
        let payload = crate::ir::encode_simd_op(op);
        let rec = match arity {
            1 => InstRec::new(Opcode::VecUnary, AliasDomain::NONE, payload, vals[0].0, 0),
            2 => InstRec::new(
                Opcode::VecBinOp,
                AliasDomain::NONE,
                payload,
                vals[0].0,
                vals[1].0,
            ),
            3 => {
                let (start, len) = self.func.push_extra(&[vals[0].0, vals[1].0, vals[2].0]);
                InstRec::new(Opcode::VecOp3, AliasDomain::NONE, payload, start, len)
            }
            n => {
                return Err(BuildError::new(format!(
                    "unsupported SimdOp arity {n} for {op:?}"
                )));
            }
        };
        Ok(self
            .func
            .append_inst(self.bb, rec, res_ty, ValueFact::Unknown))
    }

    pub(super) fn lower_operand(&mut self, op: &Operand) -> Result<ValueId, BuildError> {
        match op {
            Operand::Copy(p) | Operand::Move(p) => self.read_place(*p),
            Operand::Constant(cid) => {
                let c = self.body.constant(*cid);
                let (data, fact) = match &c.kind {
                    ConstantKind::Scalar(bits) => {
                        if self
                            .func
                            .types
                            .size_align(c.ty)
                            .is_some_and(|sa| sa.size > 8)
                        {
                            // Never truncate 128-bit (`u128`/`i128`) scalars into 64-bit `ValueFact::Const`!
                            (ConstData::Scalar(*bits), ValueFact::Unknown)
                        } else if let Some((w, signed)) = self.func.scalar_int_info(c.ty)
                            && w < 64
                        {
                            let norm = crate::eval::mask_or_sext(*bits as u64, w, signed);
                            (ConstData::Scalar(u128::from(norm)), ValueFact::Const(norm))
                        } else {
                            (ConstData::Scalar(*bits), ValueFact::Const(*bits as u64))
                        }
                    }
                    ConstantKind::ZeroSized | ConstantKind::Function(_) => {
                        (ConstData::ZeroSized, ValueFact::Const(0))
                    }
                    ConstantKind::Address { symbol, addend } => {
                        let sid = self.func.intern_symbol(symbol);
                        (
                            ConstData::SymbolAddress {
                                symbol: sid,
                                addend: *addend,
                            },
                            if self.func.is_weak_extern_symbol(sid) {
                                ValueFact::Unknown
                            } else {
                                ValueFact::NonNull
                            },
                        )
                    }
                };
                let alias = match &data {
                    ConstData::SymbolAddress { symbol, .. } => self.func.symbol_alias(*symbol),
                    _ => AliasDomain::NONE,
                };
                let const_id = self.func.add_const(data);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, alias, const_id.0, 0, 0),
                    c.ty,
                    fact,
                ))
            }
        }
    }

}
