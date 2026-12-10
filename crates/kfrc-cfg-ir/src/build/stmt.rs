use super::*;

impl<'a> BlockLowerCtx<'a> {
    pub(super) fn load_abi_arg(&mut self, op: &Operand, orig_mode: PassMode) -> Result<ValueId, BuildError> {
        let ty = self.operand_ty(op);
        match orig_mode {
            PassMode::Ignore => Ok(emit_undef_or_zero(self.func, self.bb, ty)),
            PassMode::Indirect | PassMode::IndirectOnStack => {
                // SysV/Rust `PassMode::Indirect` / `IndirectOnStack` passes a pointer to a
                // caller-owned temporary copy (for `IndirectOnStack`, x64 ISel copies the bytes
                // into the outgoing stack arg area).
                let sa = self
                    .func
                    .types
                    .size_align(ty)
                    .unwrap_or(kfrc_body::SizeAlign { size: 8, align: 8 });
                let slot_idx = self.func.slots.len() as u32;
                let alias = AliasDomain::local(slot_idx);
                let slot = self.func.add_slot(StackSlotDecl {
                    ty,
                    size: sa.size as u32,
                    align: sa.align.max(1) as u32,
                    alias,
                    is_indirect_ret: false,
                });
                let addr_ty = self
                    .func
                    .types
                    .intern_shape(TypeShape::PlaceAddress { pointee: ty });
                let tmp_addr = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    addr_ty,
                    ValueFact::NonNull,
                );
                self.store_operand_to_addr(op, tmp_addr, ty, alias)?;
                Ok(tmp_addr)
            }
            PassMode::ScalarPair(_) | PassMode::Pair
                if !can_be_pure_ssa(&self.func.types, ty) =>
            {
                if let Operand::Copy(p) | Operand::Move(p) = op
                    && self.can_place_address(*p)
                    && let Some([f0, f1]) = self.func.types.abi_pair(ty)
                {
                    let (addr, alias) = self.place_address(*p)?;
                    let a0 = self.field_addr(addr, alias, f0.offset, f0.ty);
                    let w0 = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, a0.0, 0),
                        f0.ty,
                        ValueFact::Unknown,
                    );
                    let a1 = self.field_addr(addr, alias, f1.offset, f1.ty);
                    let w1 = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, a1.0, 0),
                        f1.ty,
                        ValueFact::Unknown,
                    );
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0),
                        ty,
                        ValueFact::Unknown,
                    ));
                }
                self.lower_operand(op)
            }
            _ => self.lower_operand(op),
        }
    }

    pub(super) fn store_abi_call_result(
        &mut self,
        res: ValueId,
        destination: Place,
        orig_ret_mode: PassMode,
    ) -> Result<(), BuildError> {
        if orig_ret_mode == PassMode::Indirect || orig_ret_mode == PassMode::Ignore {
            return Ok(());
        }
        let dst_ty = self.place_ty(destination);
        if matches!(orig_ret_mode, PassMode::ScalarPair(_) | PassMode::Pair)
            && !can_be_pure_ssa(&self.func.types, dst_ty)
            && self.can_place_address(destination)
            && let Some([f0, f1]) = self.func.types.abi_pair(dst_ty)
        {
            let (addr, alias) = self.place_address(destination)?;
            let w0 = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, res.0, 0),
                f0.ty,
                ValueFact::Unknown,
            );
            let a0 = self.field_addr(addr, alias, f0.offset, f0.ty);
            self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Store, alias, 0, a0.0, w0.0),
                self.unit_ty,
                ValueFact::Unknown,
            );
            let w1 = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, res.0, 0),
                f1.ty,
                ValueFact::Unknown,
            );
            let a1 = self.field_addr(addr, alias, f1.offset, f1.ty);
            self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Store, alias, 0, a1.0, w1.0),
                self.unit_ty,
                ValueFact::Unknown,
            );
            return Ok(());
        }
        self.write_place(destination, res)
    }

    pub(super) fn lower_statement(&mut self, stmt: &StatementKind) -> Result<(), BuildError> {
        match stmt {
            StatementKind::Assign(place, rv) => {
                let dst_ty = self.place_ty(*place);
                if !can_be_pure_ssa(&self.func.types, dst_ty) && self.can_place_address(*place) {
                    match rv {
                        Rvalue::Use(op)
                        | Rvalue::Expect(op, _) | Rvalue::Opaque(op)
                        | Rvalue::Cast(kfrc_body::CastKind::Transmute, op, _) => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            self.store_operand_to_addr(op, dst_addr, dst_ty, dst_alias)?;
                            return Ok(());
                        }
                        Rvalue::Aggregate(kind, ops) => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            match kind {
                                AggregateKind::Union { ty, field } => {
                                    if let Some(op) = ops.first() {
                                        let off = self.field_byte_offset(*ty, None, field.0);
                                        let fty = self.operand_ty(op);
                                        let faddr = self.field_addr(dst_addr, dst_alias, off, fty);
                                        self.store_operand_to_addr(op, faddr, fty, dst_alias)?;
                                    }
                                }
                                AggregateKind::Array(elem_ty) => {
                                    let stride = self
                                        .func
                                        .types
                                        .size_align(*elem_ty)
                                        .map_or(8, |sa| sa.size);
                                    if !self.try_emit_uniform_splat_stores(
                                        ops, *elem_ty, stride, dst_addr, dst_alias,
                                    )? {
                                        for (i, op) in ops.iter().enumerate() {
                                            let faddr = self.field_addr(
                                                dst_addr,
                                                dst_alias,
                                                (i as u64) * stride,
                                                *elem_ty,
                                            );
                                            self.store_operand_to_addr(
                                                op, faddr, *elem_ty, dst_alias,
                                            )?;
                                        }
                                    }
                                }
                                AggregateKind::Adt { ty, variant }
                                    if self.func.types.semantic().is_enum(*ty) =>
                                {
                                    for (i, op) in ops.iter().enumerate() {
                                        let off = self.field_byte_offset(
                                            *ty,
                                            Some(variant.0),
                                            i as u32,
                                        );
                                        let fty = self.operand_ty(op);
                                        let faddr = self.field_addr(dst_addr, dst_alias, off, fty);
                                        self.store_operand_to_addr(op, faddr, fty, dst_alias)?;
                                    }
                                    self.write_discriminant_to_addr(
                                        dst_addr,
                                        *ty,
                                        variant.0,
                                        dst_alias,
                                    );
                                }
                                _ => {
                                    // Detect uniform SIMD / vector struct splats (`_mm_set1_epi8`,
                                    // `_mm256_set1_epi8`, `i8x16(a, a, ..., a)`, `i16x8`, `i32x4`)
                                    // where all fields share the exact same scalar operand at
                                    // contiguous `0, stride, 2*stride, ...` offsets!
                                    let mut handled_splat = false;
                                    if ops.len() >= 2 {
                                        let f0_ty = self.operand_ty(&ops[0]);
                                        let stride = self
                                            .func
                                            .types
                                            .size_align(f0_ty)
                                            .map_or(0, |sa| sa.size);
                                        let contiguous = matches!(stride, 1 | 2 | 4)
                                            && ops.iter().enumerate().all(|(i, op)| {
                                                self.operand_ty(op) == f0_ty
                                                    && self.field_byte_offset(dst_ty, None, i as u32)
                                                        == (i as u64) * stride
                                            });
                                        if contiguous {
                                            handled_splat = self.try_emit_uniform_splat_stores(
                                                ops, f0_ty, stride, dst_addr, dst_alias,
                                            )?;
                                        }
                                    }
                                    if !handled_splat {
                                        for (i, op) in ops.iter().enumerate() {
                                            let off = self.field_byte_offset(dst_ty, None, i as u32);
                                            let fty = self.operand_ty(op);
                                            let faddr =
                                                self.field_addr(dst_addr, dst_alias, off, fty);
                                            self.store_operand_to_addr(
                                                op, faddr, fty, dst_alias,
                                            )?;
                                        }
                                    }
                                }
                            }
                            return Ok(());
                        }
                        Rvalue::Repeat(op, count) => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            let elem_ty = match self.func.types.shape(dst_ty) {
                                TypeShape::Array { element, .. } => *element,
                                _ => self.operand_ty(op),
                            };
                            let elem_sz = self
                                .func
                                .types
                                .size_align(elem_ty)
                                .map_or(8, |sa| sa.size);
                            if *count == 0 || elem_sz == 0 {
                                return Ok(());
                            }
                            let total_bytes = count.saturating_mul(elem_sz);
                            if matches!(elem_sz, 1 | 2 | 4)
                                && total_bytes >= 8
                                && total_bytes <= 64
                                && total_bytes.is_multiple_of(8)
                                && matches!(
                                    self.func.types.shape(elem_ty),
                                    TypeShape::Int { .. } | TypeShape::Bool
                                )
                            {
                                let elem_val = self.lower_operand(op)?;
                                self.emit_word_splat_stores(
                                    elem_val, elem_sz, total_bytes, dst_addr, dst_alias,
                                );
                                return Ok(());
                            }
                            if elem_sz == 1 && *count > 32 {
                                let byte_val = self.lower_operand(op)?;
                                let cid = self
                                    .func
                                    .add_const(ConstData::Scalar(u128::from(*count)));
                                let cnt = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(*count),
                                );
                                let callee_id = self.func.add_callee(CalleeDecl {
                                    symbol: "memset".to_owned(),
                                    abi: FunctionAbi {
                                        args: vec![PassMode::Direct; 3],
                                        ret: PassMode::Direct,
                                        c_variadic: false,
                                    },
                                    calling_conv: CallingConv::SysV,
                                    atomic_kind: None,
                                });
                                let (start, len) =
                                    self.func.push_extra(&[dst_addr.0, byte_val.0, cnt.0]);
                                self.func.append_inst(
                                    self.bb,
                                    InstRec::new(
                                        Opcode::Call,
                                        dst_alias,
                                        callee_id.0,
                                        start,
                                        len,
                                    ),
                                    self.usize_ty,
                                    ValueFact::Unknown,
                                );
                            } else if *count <= 64 {
                                for i in 0..*count {
                                    let faddr = self.field_addr(
                                        dst_addr,
                                        dst_alias,
                                        i * elem_sz,
                                        elem_ty,
                                    );
                                    self.store_operand_to_addr(op, faddr, elem_ty, dst_alias)?;
                                }
                            } else {
                                // Store element 0, then double with `CopyBytes` in O(log count) ops!
                                self.store_operand_to_addr(op, dst_addr, elem_ty, dst_alias)?;
                                let mut filled = 1u64;
                                while filled < *count {
                                    let chunk_elems = filled.min(*count - filled);
                                    let chunk_bytes = chunk_elems * elem_sz;
                                    let next_addr = self.field_addr(
                                        dst_addr,
                                        dst_alias,
                                        filled * elem_sz,
                                        elem_ty,
                                    );
                                    self.emit_copy_bytes(
                                        next_addr,
                                        dst_addr,
                                        chunk_bytes,
                                        dst_alias,
                                    );
                                    filled += chunk_elems;
                                }
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                let val = self.lower_rvalue(rv, dst_ty)?;
                self.write_place(*place, val)?;
            }
            StatementKind::Assume(op) => {
                let cond = self.lower_operand(op)?;
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, cond.0, 0),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
            StatementKind::CopyNonOverlapping {
                src,
                dst,
                count,
                element_size,
            } => {
                let s = self.lower_operand(src)?;
                let d = self.lower_operand(dst)?;
                let n = self.lower_operand(count)?;
                let (start, len) = self.func.push_extra(&[d.0, s.0, n.0]);
                let dom = self.func.ptr_access_alias(d);
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::CopyBytes, dom, *element_size as u32, start, len),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
            StatementKind::SetDiscriminant(place, variant) => {
                if place.is_local() && self.local_slots[place.local.index()].is_none() {
                    let ty = self.body.locals[place.local.index()].ty;
                    let (start, len) = self.func.push_extra(&[]);
                    let v = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, variant.0, start, len),
                        ty,
                        ValueFact::KnownVariant(variant.0),
                    );
                    self.env[place.local.index()] = Some(v);
                } else {
                    let ty = self.place_ty(*place);
                    let (addr, alias) = self.place_address(*place)?;
                    self.write_discriminant_to_addr(addr, ty, variant.0, alias);
                }
            }
            StatementKind::StorageLive(local) => {
                // A5 (`rust-semantics.md`): preserve local slot lifetime markers in S-IR.
                if let Some(slot) = self.local_slots[local.index()] {
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(
                            Opcode::StorageLive,
                            AliasDomain::local(slot.0),
                            slot.0,
                            0,
                            0,
                        ),
                        self.unit_ty,
                        ValueFact::Unknown,
                    );
                }
            }
            StatementKind::StorageDead(local) => {
                if let Some(slot) = self.local_slots[local.index()] {
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(
                            Opcode::StorageDead,
                            AliasDomain::local(slot.0),
                            slot.0,
                            0,
                            0,
                        ),
                        self.unit_ty,
                        ValueFact::Unknown,
                    );
                }
            }
            StatementKind::Nop => {}
        }
        Ok(())
    }

    pub(super) fn lower_terminator_prefix(&mut self, term: &BodyTerm) -> Result<(), BuildError> {
        match term {
            BodyTerm::Call {
                callee,
                args,
                destination,
                ..
            } => {
                let dst_ty = self.place_ty(*destination);

                // Resolve static callee if constant.
                if let Operand::Constant(cid) = callee {
                    let c = self.body.constant(*cid);
                    match &c.kind {
                        ConstantKind::Function(Callee::Intrinsic { name }) => {
                            let mut arg_vals = Vec::with_capacity(args.len());
                            for a in args {
                                arg_vals.push(self.lower_operand(a)?);
                            }
                            if let Some(res) =
                                self.try_lower_intrinsic(name, &arg_vals, dst_ty)?
                            {
                                self.write_place(*destination, res)?;
                                return Ok(());
                            }
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: name.clone(),
                                abi: kfrc_body::FunctionAbi {
                                    args: vec![PassMode::Direct; arg_vals.len()],
                                    ret: PassMode::Direct,
                                    c_variadic: false,
                                },
                                calling_conv: CallingConv::SysV,
                                atomic_kind: None,
                            });
                            let raw: Vec<u32> = arg_vals.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::SHARED_UNKNOWN,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                dst_ty,
                                ValueFact::Unknown,
                            );
                            self.write_place(*destination, res)?;
                            return Ok(());
                        }
                        ConstantKind::Function(Callee::Function { symbol, abi }) => {
                            // B2 (`rust-semantics.md` + L46): Recognize real Rust MIR `GlobalAlloc`
                            // `Callee::Function` calls (`__rust_alloc`, `__rust_alloc_zeroed`,
                            // `__rust_dealloc`) directly as semantic `HeapAlloc`/`HeapFree`,
                            // preserving fallible `ValueFact::Unknown`, zeroed flag `aux = 1`,
                            // and all 3 `__rust_dealloc(ptr, size, align)` arguments!
                            let frontend_decl = self.body.call_heap_alloc(self.src_bb);
                            let is_std_alloc = symbol == "__rust_alloc"
                                || (symbol.contains("___rustc")
                                    && symbol.ends_with("12___rust_alloc"));
                            let is_std_alloc_zeroed = symbol == "__rust_alloc_zeroed"
                                || (symbol.contains("___rustc")
                                    && symbol.ends_with("19___rust_alloc_zeroed"));
                            let is_exchange_malloc = symbol.ends_with("exchange_malloc");
                            if (frontend_decl.is_some()
                                || is_std_alloc
                                || is_std_alloc_zeroed
                                || is_exchange_malloc)
                                && args.len() == 2
                                && abi.ret == PassMode::Direct
                            {
                                let sz = self.lower_operand(&args[0])?;
                                let al = self.lower_operand(&args[1])?;
                                let dom = AliasDomain::unique(*self.unique_counter);
                                *self.unique_counter = self.unique_counter.saturating_add(1);
                                let sym_id = if symbol != "__rust_alloc"
                                    && symbol != "__rust_alloc_zeroed"
                                {
                                    Some(self.func.intern_symbol(symbol).0)
                                } else {
                                    None
                                };
                                let decl = if let Some(mut d) = frontend_decl {
                                    d.alloc_sym = sym_id;
                                    d
                                } else {
                                    let is_zeroed = is_std_alloc_zeroed;
                                    let kind = if is_exchange_malloc {
                                        crate::ir::HeapAllocKind::BoxedObject
                                    } else {
                                        crate::ir::HeapAllocKind::RawBytes
                                    };
                                    crate::ir::HeapAllocDecl {
                                        kind,
                                        elem_ty: None,
                                        zeroed: is_zeroed,
                                        elem_needs_drop: false,
                                        elidable_std_alloc: true,
                                        alloc_sym: sym_id,
                                    }
                                };
                                let hid = self.func.add_heap_alloc(decl);
                                let res = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::HeapAlloc, dom, hid, sz.0, al.0),
                                    dst_ty,
                                    ValueFact::Unknown,
                                );
                                self.write_place(*destination, res)?;
                                return Ok(());
                            }
                            let is_std_dealloc = symbol == "__rust_dealloc"
                                || (symbol.contains("___rustc")
                                    && symbol.ends_with("14___rust_dealloc"));
                            if is_std_dealloc && args.len() == 3 {
                                let ptr = self.lower_operand(&args[0])?;
                                let sz = self.lower_operand(&args[1])?;
                                let al = self.lower_operand(&args[2])?;
                                let dom = self.func.ptr_access_alias(ptr);
                                let (s, l) = self.func.push_extra(&[ptr.0, sz.0, al.0]);
                                let dealloc_aux = if symbol == "__rust_dealloc" {
                                    0
                                } else {
                                    self.func.intern_symbol(symbol).0 + 1
                                };
                                self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::HeapFree, dom, dealloc_aux, s, l),
                                    self.unit_ty,
                                    ValueFact::Unknown,
                                );
                                return Ok(());
                            }
                            let orig_abi = abi.clone();
                            let norm_abi = normalize_abi(&orig_abi);
                            let mut call_args = Vec::with_capacity(
                                args.len() + usize::from(orig_abi.ret == PassMode::Indirect),
                            );
                            let mut temp_sret: Option<(ValueId, AliasDomain)> = None;
                            let call_ret_ty = if orig_abi.ret == PassMode::Indirect {
                                let dst_addr = if self.can_place_address(*destination) {
                                    self.place_address(*destination)?.0
                                } else {
                                    let sa = self
                                        .func
                                        .types
                                        .size_align(dst_ty)
                                        .unwrap_or(kfrc_body::SizeAlign { size: 32, align: 32 });
                                    let slot_idx = self.func.slots.len() as u32;
                                    let alias = AliasDomain::local(slot_idx);
                                    let slot = self.func.add_slot(StackSlotDecl {
                                        ty: dst_ty,
                                        size: sa.size as u32,
                                        align: sa.align.max(1) as u32,
                                        alias,
                                        is_indirect_ret: false,
                                    });
                                    let pty = self.func.types.intern_shape(
                                        TypeShape::PlaceAddress { pointee: dst_ty },
                                    );
                                    let a = self.func.append_inst(
                                        self.bb,
                                        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                                        pty,
                                        ValueFact::NonNull,
                                    );
                                    temp_sret = Some((a, alias));
                                    a
                                };
                                call_args.push(dst_addr);
                                self.func
                                    .types
                                    .intern_shape(TypeShape::PlaceAddress { pointee: dst_ty })
                            } else {
                                dst_ty
                            };
                            for (i, a) in args.iter().enumerate() {
                                let mode = orig_abi
                                    .args
                                    .get(i)
                                    .copied()
                                    .unwrap_or(PassMode::Direct);
                                call_args.push(self.load_abi_arg(a, mode)?);
                            }
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: symbol.clone(),
                                abi: norm_abi,
                                calling_conv: CallingConv::SysV,
                                atomic_kind: None,
                            });
                            let raw: Vec<u32> = call_args.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::SHARED_UNKNOWN,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                call_ret_ty,
                                ValueFact::Unknown,
                            );
                            if let Some((addr, alias)) = temp_sret {
                                let loaded = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                                    dst_ty,
                                    ValueFact::Unknown,
                                );
                                self.write_place(*destination, loaded)?;
                            } else {
                                self.store_abi_call_result(res, *destination, orig_abi.ret)?;
                            }
                            return Ok(());
                        }
                        ConstantKind::Function(Callee::RuntimeComparison(cmp)) => {
                            let mut arg_vals = Vec::with_capacity(args.len());
                            for a in args {
                                arg_vals.push(self.lower_operand(a)?);
                            }
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: cmp.symbol().to_owned(),
                                abi: cmp.abi(),
                                calling_conv: CallingConv::SysV,
                                atomic_kind: None,
                            });
                            let raw: Vec<u32> = arg_vals.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::READONLY_CONST,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                dst_ty,
                                ValueFact::Unknown,
                            );
                            self.write_place(*destination, res)?;
                            return Ok(());
                        }
                        _ => {}
                    }
                }

                // Fallback: indirect call through operand.
                let fn_val = self.lower_operand(callee)?;
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.lower_operand(a)?);
                }
                let mut raw = Vec::with_capacity(arg_vals.len() + 1);
                raw.push(fn_val.0);
                raw.extend(arg_vals.iter().map(|v| v.0));
                let (start, len) = self.func.push_extra(&raw);
                let abi_idx = self.func.indirect_abis.len() as u32;
                self.func.indirect_abis.push(kfrc_body::FunctionAbi {
                    args: vec![PassMode::Direct; arg_vals.len()],
                    ret: PassMode::Direct,
                    c_variadic: false,
                });
                let res = self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::CallIndirect,
                        AliasDomain::SHARED_UNKNOWN,
                        abi_idx,
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                );
                self.write_place(*destination, res)?;
            }
            BodyTerm::CallIndirect {
                function,
                abi,
                args,
                destination,
                ..
            } => {
                let dst_ty = self.place_ty(*destination);
                let orig_abi = abi.clone();
                let norm_abi = normalize_abi(&orig_abi);
                let fn_val = self.lower_operand(function)?;
                let mut call_args = Vec::with_capacity(
                    args.len() + usize::from(orig_abi.ret == PassMode::Indirect),
                );
                let mut temp_sret: Option<(ValueId, AliasDomain)> = None;
                let call_ret_ty = if orig_abi.ret == PassMode::Indirect {
                    let dst_addr = if self.can_place_address(*destination) {
                        self.place_address(*destination)?.0
                    } else {
                        let sa = self
                            .func
                            .types
                            .size_align(dst_ty)
                            .unwrap_or(kfrc_body::SizeAlign { size: 32, align: 32 });
                        let slot_idx = self.func.slots.len() as u32;
                        let alias = AliasDomain::local(slot_idx);
                        let slot = self.func.add_slot(StackSlotDecl {
                            ty: dst_ty,
                            size: sa.size as u32,
                            align: sa.align.max(1) as u32,
                            alias,
                            is_indirect_ret: false,
                        });
                        let pty = self
                            .func
                            .types
                            .intern_shape(TypeShape::PlaceAddress { pointee: dst_ty });
                        let a = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                            pty,
                            ValueFact::NonNull,
                        );
                        temp_sret = Some((a, alias));
                        a
                    };
                    call_args.push(dst_addr);
                    self.func
                        .types
                        .intern_shape(TypeShape::PlaceAddress { pointee: dst_ty })
                } else {
                    dst_ty
                };
                for (i, a) in args.iter().enumerate() {
                    let mode = orig_abi.args.get(i).copied().unwrap_or(PassMode::Direct);
                    call_args.push(self.load_abi_arg(a, mode)?);
                }
                let mut raw = Vec::with_capacity(call_args.len() + 1);
                raw.push(fn_val.0);
                raw.extend(call_args.iter().map(|v| v.0));
                let (start, len) = self.func.push_extra(&raw);
                let abi_idx = self.func.indirect_abis.len() as u32;
                self.func.indirect_abis.push(norm_abi);
                let res = self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::CallIndirect,
                        AliasDomain::SHARED_UNKNOWN,
                        abi_idx,
                        start,
                        len,
                    ),
                    call_ret_ty,
                    ValueFact::Unknown,
                );
                if let Some((addr, alias)) = temp_sret {
                    let loaded = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                        dst_ty,
                        ValueFact::Unknown,
                    );
                    self.write_place(*destination, loaded)?;
                } else {
                    self.store_abi_call_result(res, *destination, orig_abi.ret)?;
                }
            }
            BodyTerm::InlineAsm(asm) => {
                self.lower_inline_asm(asm)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn lower_inline_asm(&mut self, asm: &kfrc_body::InlineAsmStmt) -> Result<(), BuildError> {
        let mut ir_operands = Vec::with_capacity(asm.operands.len());
        let mut extra_vals: Vec<u32> = Vec::new();
        let mut pending_outs: Vec<(Place, TyId, ValueId, AliasDomain, u8, bool)> = Vec::new();

        let ty_info = |func: &Function, ty: TyId| -> (u8, bool, bool) {
            let bytes = func
                .types
                .size_align(ty)
                .map_or(8, |l| l.size.clamp(1, 64) as u8);
            let is_float = matches!(func.types.shape(ty), TypeShape::Float { .. });
            let is_ssa_wide = matches!(
                func.types.shape(ty),
                TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W128,
                    ..
                }
            ) || func.vec_width_bits(ty).is_some();
            (bytes, is_float, is_ssa_wide)
        };

        let lower_asm_in = |this: &mut Self,
                            extra_vals: &mut Vec<u32>,
                            val: &Operand,
                            ty: TyId|
         -> Result<(u16, u8, bool, bool), BuildError> {
            let (bytes, is_float, is_ssa_wide) = ty_info(this.func, ty);
            let idx = extra_vals.len() as u16;
            if bytes <= 8 || this.func.vec_width_bits(ty).is_some() {
                let v = this.lower_operand(val)?;
                extra_vals.push(v.0);
                Ok((idx, bytes, is_float, false))
            } else {
                let slot_id = this.func.slots.len() as u32;
                let alias = AliasDomain::local(slot_id);
                let align = u32::from(bytes).clamp(8, 64);
                this.func.add_slot(StackSlotDecl {
                    ty,
                    size: u32::from(bytes),
                    align,
                    alias,
                    is_indirect_ret: false,
                });
                let pty = this
                    .func
                    .types
                    .intern_shape(TypeShape::PlaceAddress { pointee: ty });
                let slot_addr = this.func.append_inst(
                    this.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot_id, 0, 0),
                    pty,
                    ValueFact::NonNull,
                );
                if is_ssa_wide {
                    let v = this.lower_operand(val)?;
                    this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::Store, alias, 0, slot_addr.0, v.0),
                        this.unit_ty,
                        ValueFact::Unknown,
                    );
                } else if let Operand::Copy(p) | Operand::Move(p) = val {
                    let (src_addr, _) = this.place_address(*p)?;
                    let c_sz = this.func.add_const(ConstData::Scalar(u128::from(bytes)));
                    let sz_v = this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c_sz.0, 0, 0),
                        this.usize_ty,
                        ValueFact::Const(u64::from(bytes)),
                    );
                    let (es, el) = this.func.push_extra(&[slot_addr.0, src_addr.0, sz_v.0]);
                    this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::CopyBytes, alias, 1, es, el),
                        this.unit_ty,
                        ValueFact::Unknown,
                    );
                } else {
                    let v = this.lower_operand(val)?;
                    this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::Store, alias, 0, slot_addr.0, v.0),
                        this.unit_ty,
                        ValueFact::Unknown,
                    );
                }
                extra_vals.push(slot_addr.0);
                Ok((idx, bytes, is_float, true))
            }
        };

        let mut alloc_asm_out = |this: &mut Self,
                                 extra_vals: &mut Vec<u32>,
                                 place: Option<Place>,
                                 ty: Option<TyId>|
         -> (Option<u16>, u8, bool) {
            if let (Some(p), Some(out_ty)) = (place, ty) {
                let (bytes, is_float, is_ssa_wide) = ty_info(this.func, out_ty);
                let slot_id = this.func.slots.len() as u32;
                let alias = AliasDomain::local(slot_id);
                let slot_size = u32::from(bytes).max(8);
                let align = u32::from(bytes).clamp(8, 64);
                this.func.add_slot(StackSlotDecl {
                    ty: out_ty,
                    size: slot_size,
                    align,
                    alias,
                    is_indirect_ret: false,
                });
                let pty = this
                    .func
                    .types
                    .intern_shape(TypeShape::PlaceAddress { pointee: out_ty });
                let slot_addr = this.func.append_inst(
                    this.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot_id, 0, 0),
                    pty,
                    ValueFact::NonNull,
                );
                let idx = extra_vals.len() as u16;
                extra_vals.push(slot_addr.0);
                pending_outs.push((p, out_ty, slot_addr, alias, bytes, is_ssa_wide));
                (Some(idx), bytes, is_float)
            } else {
                (None, 8, false)
            }
        };

        for op in &asm.operands {
            match op {
                kfrc_body::AsmOperand::In { reg, val, ty } => {
                    let (extra_idx, bytes, is_float, is_slot) =
                        lower_asm_in(self, &mut extra_vals, val, *ty)?;
                    ir_operands.push(crate::ir::IrAsmOperand::In {
                        reg: *reg,
                        extra_idx,
                        bytes,
                        is_float,
                        is_slot,
                    });
                }
                kfrc_body::AsmOperand::Out {
                    reg,
                    late,
                    place,
                    ty,
                } => {
                    let (extra_idx, bytes, is_float) =
                        alloc_asm_out(self, &mut extra_vals, *place, *ty);
                    ir_operands.push(crate::ir::IrAsmOperand::Out {
                        reg: *reg,
                        late: *late,
                        extra_idx,
                        bytes,
                        is_float,
                    });
                }
                kfrc_body::AsmOperand::InOut {
                    reg,
                    late,
                    in_val,
                    out_place,
                    in_ty,
                    out_ty,
                } => {
                    let (in_extra_idx, in_bytes, in_is_float, in_is_slot) =
                        lower_asm_in(self, &mut extra_vals, in_val, *in_ty)?;
                    let (out_extra_idx, out_bytes, out_is_float) =
                        alloc_asm_out(self, &mut extra_vals, *out_place, *out_ty);
                    ir_operands.push(crate::ir::IrAsmOperand::InOut {
                        reg: *reg,
                        late: *late,
                        in_extra_idx,
                        in_bytes,
                        in_is_float,
                        in_is_slot,
                        out_extra_idx,
                        out_bytes,
                        out_is_float,
                    });
                }
                kfrc_body::AsmOperand::Const(s) => {
                    ir_operands.push(crate::ir::IrAsmOperand::Const(s.clone()));
                }
                kfrc_body::AsmOperand::SymFn(s) => {
                    ir_operands.push(crate::ir::IrAsmOperand::SymFn(s.clone()));
                }
                kfrc_body::AsmOperand::SymStatic(s) => {
                    ir_operands.push(crate::ir::IrAsmOperand::SymStatic(s.clone()));
                }
            }
        }

        let asm_idx = self.func.inline_asms.len() as u32;
        self.func.inline_asms.push(crate::ir::InlineAsmDecl {
            template: asm.template.clone(),
            operands: ir_operands,
            options: asm.options,
        });
        let (start, len) = self.func.push_extra(&extra_vals);
        let alias = if asm.options.nomem {
            AliasDomain::NONE
        } else {
            AliasDomain::SHARED_UNKNOWN
        };
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::InlineAsm, alias, asm_idx, start, len),
            self.unit_ty,
            ValueFact::Unknown,
        );

        for (out_place, out_ty, slot_addr, slot_alias, bytes, is_128_int) in pending_outs {
            if bytes <= 8 || is_128_int {
                let loaded = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, slot_alias, 0, slot_addr.0, 0),
                    out_ty,
                    ValueFact::Unknown,
                );
                self.write_place(out_place, loaded)?;
            } else {
                let (dst_addr, dst_alias) = self.place_address(out_place)?;
                let c_sz = self.func.add_const(ConstData::Scalar(u128::from(bytes)));
                let sz_v = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c_sz.0, 0, 0),
                    self.usize_ty,
                    ValueFact::Const(u64::from(bytes)),
                );
                let (es, el) = self.func.push_extra(&[dst_addr.0, slot_addr.0, sz_v.0]);
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::CopyBytes, dst_alias, 1, es, el),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
        }
        Ok(())
    }

    pub(super) fn try_lower_intrinsic(
        &mut self,
        name: &str,
        args: &[ValueId],
        dst_ty: TyId,
    ) -> Result<Option<ValueId>, BuildError> {
        let short = name.rsplit("::").next().unwrap_or(name);
        match short {
            "wrapping_add" | "unchecked_add" if args.len() == 2 => {
                let op = if short == "wrapping_add" {
                    BinaryOp::Add
                } else {
                    BinaryOp::AddUnchecked
                };
                Ok(Some(self.emit_binop(op, args[0], args[1], dst_ty)))
            }
            "wrapping_sub" | "unchecked_sub" if args.len() == 2 => {
                let op = if short == "wrapping_sub" {
                    BinaryOp::Sub
                } else {
                    BinaryOp::SubUnchecked
                };
                Ok(Some(self.emit_binop(op, args[0], args[1], dst_ty)))
            }
            "wrapping_mul" | "unchecked_mul" if args.len() == 2 => {
                let op = if short == "wrapping_mul" {
                    BinaryOp::Mul
                } else {
                    BinaryOp::MulUnchecked
                };
                Ok(Some(self.emit_binop(op, args[0], args[1], dst_ty)))
            }
            "likely" | "unlikely" if args.len() == 1 => Ok(Some(self.expect_bool(args[0], short == "likely"))),
            "assume" if args.len() == 1 => {
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, args[0].0, 0),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
                Ok(Some(emit_undef_or_zero(self.func, self.bb, self.unit_ty)))
            }
            "black_box" if args.len() == 1 => Ok(Some(self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, args[0].0, 0),
                dst_ty,
                ValueFact::Unknown,
            ))),
            "__rust_alloc" | "kfrc_heap_alloc" | "__rust_alloc_zeroed" | "exchange_malloc"
                if args.len() == 2 =>
            {
                // Semantic heap allocation: gets its own Unique alias domain and a structured
                // `HeapAllocDecl` in `Function::heap_allocs` (Backend v3 M4).
                // L46: `GlobalAlloc` is fallible and may return null; NEVER stamp `ValueFact::NonNull`!
                let dom = AliasDomain::unique(*self.unique_counter);
                *self.unique_counter = self.unique_counter.saturating_add(1);
                let is_zeroed = short == "__rust_alloc_zeroed";
                let kind = if short == "exchange_malloc" {
                    crate::ir::HeapAllocKind::BoxedObject
                } else {
                    crate::ir::HeapAllocKind::RawBytes
                };
                let hid = self.func.add_heap_alloc(crate::ir::HeapAllocDecl {
                    kind,
                    elem_ty: None,
                    zeroed: is_zeroed,
                    elem_needs_drop: false,
                    elidable_std_alloc: true,
                    alloc_sym: None,
                });
                Ok(Some(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::HeapAlloc, dom, hid, args[0].0, args[1].0),
                    dst_ty,
                    ValueFact::Unknown,
                )))
            }
            "__rust_dealloc" | "kfrc_heap_free" if args.len() >= 2 => {
                let dom = self.func.ptr_access_alias(args[0]);
                let align_v = if args.len() >= 3 {
                    args[2]
                } else {
                    let cid = self.func.add_const(ConstData::Scalar(1));
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        self.usize_ty,
                        ValueFact::Const(1),
                    )
                };
                let (s, l) = self.func.push_extra(&[args[0].0, args[1].0, align_v.0]);
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::HeapFree, dom, 0, s, l),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
                Ok(Some(emit_undef_or_zero(self.func, self.bb, self.unit_ty)))
            }
            _ => Ok(None),
        }
    }

}
