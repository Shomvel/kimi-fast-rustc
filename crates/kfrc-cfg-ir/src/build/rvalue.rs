use super::*;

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
        if matches!(op, BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem) {
            rec.flags |= inst_flags::PINNED;
        }
        self.func.append_inst(self.bb, rec, ty, ValueFact::Unknown)
    }

    pub(super) fn lower_rvalue(&mut self, rv: &Rvalue, dst_ty: TyId) -> Result<ValueId, BuildError> {
        match rv {
            Rvalue::Use(op) => self.lower_operand(op),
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
                    let meta_val = meta.unwrap_or_else(|| {
                        let cid = self.func.add_const(ConstData::Scalar(0));
                        self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            self.usize_ty,
                            ValueFact::Const(0),
                        )
                    });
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
                    let meta_val = meta.unwrap_or_else(|| {
                        let cid = self.func.add_const(ConstData::Scalar(0));
                        self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            self.usize_ty,
                            ValueFact::Const(0),
                        )
                    });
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
                let v = self.lower_operand(op)?;
                let mut rec = InstRec::new(
                    Opcode::Cast,
                    self.func.value_ptr_alias(v),
                    encode_cast(*kind),
                    v.0,
                    0,
                );
                if let Some((_, true)) = self.func.scalar_int_info(self.func.ty(v)) {
                    rec.flags |= inst_flags::SIGNED;
                }
                Ok(self
                    .func
                    .append_inst(self.bb, rec, *target_ty, ValueFact::Unknown))
            }
            Rvalue::Aggregate(kind, ops) => {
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
                    if let Some(m) = meta {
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
            Rvalue::Simd128(op, ops) => {
                let mut vals = Vec::with_capacity(ops.len());
                for o in ops {
                    vals.push(self.lower_operand(o)?.0);
                }
                let (start, len) = self.func.push_extra(&vals);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Simd128, AliasDomain::NONE, op.to_payload(), start, len),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::SimdWide { bits, op, args } if op.is_bitmask() && args.len() == 1 => {
                let (src_addr, src_alias) = self.operand_address(&args[0])?;
                let (start, len) = self.func.push_extra(&[src_addr.0]);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::SimdWide,
                        src_alias,
                        crate::ir::encode_simd_wide(*bits == 512, *op),
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::SimdWide { bits, .. } => Err(BuildError::new(format!(
                "non-bitmask SimdWide({bits}) requires addressable destination"
            ))),
            Rvalue::Unsupported(name) => Err(BuildError::new(format!("unsupported rvalue `{name}`"))),
        }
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
                            ValueFact::NonNull,
                        )
                    }
                };
                let const_id = self.func.add_const(data);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, const_id.0, 0, 0),
                    c.ty,
                    fact,
                ))
            }
        }
    }

}
