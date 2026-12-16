//! Resolve call targets and map MIR arguments to the rustc call ABI.

use super::Converter;
use kfrc_body::{
    Callee, Constant, ConstantKind, FieldIndex, HeapAllocDecl, HeapAllocKind, Operand, PassMode,
    Place, ProjectionElem, Rvalue, Terminator,
};
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, InstanceKind, TypingEnv};

impl<'tcx> Converter<'tcx> {
    pub(super) fn callee(
        &mut self,
        def_id: rustc_span::def_id::DefId,
        args: ty::GenericArgsRef<'tcx>,
        span: rustc_span::Span,
    ) -> Result<Callee, String> {
        let instance = Instance::expect_resolve(
            self.tcx,
            TypingEnv::fully_monomorphized(),
            def_id,
            args,
            span,
        );
        match instance.def {
            InstanceKind::Intrinsic(def_id) => Ok(Callee::Intrinsic {
                name: self.tcx.item_name(def_id).to_string(),
            }),
            InstanceKind::Virtual(..) => Err(format!(
                "virtual call `{instance}` (dyn arrives as an extension goal)"
            )),
            _ => self.function_callee(instance, None),
        }
    }

    fn function_callee(
        &mut self,
        instance: Instance<'tcx>,
        extra_args: Option<&'tcx ty::List<ty::Ty<'tcx>>>,
    ) -> Result<Callee, String> {
        crate::constants::require_direct_linkage(self.tcx, instance.def_id())?;
        if extra_args.is_none() {
            let (symbol, abi, hints) = {
                let mut cache = self.cache.borrow_mut();
                let meta = cache.instance_meta(self.tcx, instance)?;
                (meta.symbol.clone(), meta.abi.clone(), meta.hints.clone())
            };
            if symbol.starts_with("llvm.") {
                return Err(format!("LLVM intrinsic `{symbol}`"));
            }
            self.builder.record_callee_hints(symbol.clone(), hints);
            return Ok(Callee::Function { symbol, abi });
        }
        let symbol = self.tcx.symbol_name(instance).name.to_string();
        if symbol.starts_with("llvm.") {
            return Err(format!("LLVM intrinsic `{symbol}`"));
        }
        let abi = match extra_args {
            Some(extra_args) => crate::abi::call_instance_abi(self.tcx, instance, extra_args)?,
            None => crate::abi::instance_abi(self.tcx, instance)?,
        };
        let hints = crate::abi::instance_callee_hints(self.tcx, instance, extra_args);
        self.builder.record_callee_hints(symbol.clone(), hints);
        Ok(Callee::Function { symbol, abi })
    }

    pub(super) fn call_terminator(
        &mut self,
        terminator: &mir::Terminator<'tcx>,
    ) -> Result<Terminator, String> {
        let mir::TerminatorKind::Call {
            func,
            args,
            destination,
            target,
            unwind,
            ..
        } = &terminator.kind
        else {
            return Err("call converter received a non-call terminator".into());
        };
        let block = |target: &mir::BasicBlock| kfrc_body::BlockId(target.as_u32());
        let mir = self.tcx.instance_mir(self.instance.def);
        let function_ty = self.monomorphize(func.ty(&mir.local_decls, self.tcx));
        let tuple_fields = crate::abi::call_tuple_fields(self.tcx, function_ty)?;
        let fn_sig = function_ty.fn_sig(self.tcx).skip_binder();
        let extra_args = if fn_sig.c_variadic {
            let fixed = fn_sig.inputs().len();
            if args.len() < fixed {
                return Err(format!(
                    "C-variadic call passes {} arguments, fewer than the {fixed} fixed parameters",
                    args.len()
                ));
            }
            self.tcx.mk_type_list_from_iter(
                args[fixed..]
                    .iter()
                    .map(|arg| self.monomorphize(arg.node.ty(&mir.local_decls, self.tcx))),
            )
        } else {
            ty::List::empty()
        };
        let mut converted = Vec::with_capacity(args.len());
        for (index, arg) in args.iter().enumerate() {
            let operand = self.operand(&arg.node)?;
            if index + 1 == args.len()
                && let Some(fields) = &tuple_fields
            {
                if fields.is_empty() {
                    continue;
                }
                let place = match operand {
                    Operand::Copy(place) | Operand::Move(place) => place,
                    Operand::Constant(_) => {
                        // CTFE may represent a nonempty tuple as one scalar
                        // (e.g. (&mut Formatter,)) or as a zero-sized value.
                        // Give it typed storage before projecting its fields;
                        // indirect and pair constants already arrive in places.
                        let tuple_ty = self.monomorphize(arg.node.ty(&mir.local_decls, self.tcx));
                        let tuple_ty = self.ty(tuple_ty);
                        let Operand::Copy(place) =
                            self.cast_temporary(tuple_ty, Rvalue::Use(operand))
                        else {
                            unreachable!()
                        };
                        place
                    }
                };
                for (field, ty) in fields.iter().enumerate() {
                    let field_ty = self.ty(*ty);
                    let mut projection = self.builder.projection(place.projection).to_vec();
                    projection.push(ProjectionElem::Field(FieldIndex(field as u32), field_ty));
                    let projection = self.builder.add_projection(projection);
                    converted.push(Operand::Copy(Place {
                        local: place.local,
                        projection,
                    }));
                }
            } else {
                converted.push(operand);
            }
        }
        if let ty::FnDef(def_id, generic_args) = *function_ty.kind() {
            let instance = Instance::expect_resolve(
                self.tcx,
                TypingEnv::fully_monomorphized(),
                def_id,
                generic_args,
                terminator.source_info.span,
            );
            if matches!(instance.def, InstanceKind::Intrinsic(_)) {
                let destination = self.place(*destination)?;
                return self.intrinsic_call(
                    instance,
                    converted,
                    args,
                    destination,
                    target.as_ref().map(block),
                    self.unwind(unwind),
                    terminator.source_info,
                );
            }
            if matches!(instance.def, InstanceKind::DropGlue(_, None)) {
                // rustc's collector omits no-op drop glue for direct calls,
                // while still collecting it when its address is taken.
                return target
                    .as_ref()
                    .map(|target| Terminator::Goto(block(target)))
                    .ok_or_else(|| "trivial drop_in_place call has no successor".to_owned());
            }
            if matches!(instance.def, InstanceKind::Virtual(..)) {
                let receiver = args.first().ok_or("virtual call has no receiver")?;
                let receiver_ty = self.monomorphize(receiver.node.ty(&mir.local_decls, self.tcx));
                let destination = self.place(*destination)?;
                return self.virtual_call(
                    instance,
                    receiver_ty,
                    converted,
                    destination,
                    target.as_ref().map(block),
                    self.unwind(unwind),
                    terminator.source_info,
                );
            }
            // FnDef values are zero-sized even when held in a MIR local or
            // projected aggregate field. Their nominal type identifies the
            // direct target; reading their operand cannot supply an address.
            let sym_name = self.tcx.symbol_name(instance).name;
            if converted.is_empty()
                && fn_sig.output().is_unit()
                && !fn_sig.c_variadic
                && let Some(next) = target.as_ref()
                && crate::allocator::is_empty_marker(self.tcx, instance.def_id(), sym_name)
            {
                return Ok(Terminator::Goto(block(next)));
            }
            if sym_name.starts_with("llvm.") {
                let dest = self.place(*destination)?;
                if let Some(term) = self.try_x86_llvm_intrinsic(
                    sym_name,
                    instance,
                    &converted,
                    dest,
                    target.as_ref().map(block),
                    self.unwind(unwind),
                )? {
                    return Ok(term);
                }
            }
            // Intercept 256-bit AVX2 stdarch helpers when the current function already has
            // AVX2 enabled so L-IR `simd_legality` never receives illegal 256-bit ops inside
            // baseline/SSE2 `#[inline(always)]` wrappers (e.g. `aho-corasick::Mask<__m256i>`,
            // `ppv_lite86::u32x4x2_avx2::transpose`). When the caller lacks AVX2, keep the
            // normal call to the AVX2-gated stdarch callee so it verifies cleanly standalone
            // and inlines once the wrapper is inlined into an AVX2 caller.
            if let Some(cont_bb) = target.as_ref().map(block)
                && matches!(
                    self.tcx.crate_name(instance.def_id().krate).as_str(),
                    "core" | "std" | "core_arch"
                )
                && let Some(item_name) = self.tcx.opt_item_name(instance.def_id())
                && self.tcx.def_path_str(instance.def_id()).contains("arch::")
            {
                // The 256-bit stdarch wrapper itself only requires AVX.
                // A caller with AVX2 can select the lane before inlining it.
                let view_bits = match item_name.as_str() {
                    "_mm256_castsi256_si128"
                    | "_mm256_castps256_ps128"
                    | "_mm256_castpd256_pd128" => 256,
                    "_mm512_castsi512_si128"
                    | "_mm512_castps512_ps128"
                    | "_mm512_castpd512_pd128" => 512,
                    _ => 0,
                };
                if view_bits != 0
                    && self.cfg_supports_simd_wide(view_bits)
                    && !kfrc_cfg::PassEnv::get().is_disabled("simd_lane_view")
                    && self
                        .tcx
                        .lang_items()
                        .sized_trait()
                        .is_some_and(|t| t.krate == instance.def_id().krate)
                    && let [src] = converted.as_slice()
                    && let [input] = fn_sig.inputs()
                    && self
                        .simd_type_any(*input)
                        .is_ok_and(|t| t.lanes * t.bits == u64::from(view_bits))
                    && self
                        .simd_type_any(fn_sig.output())
                        .is_ok_and(|t| t.lanes * t.bits == 128)
                {
                    let dest = self.place(*destination)?;
                    self.builder
                        .push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: view_bits,
                                op: kfrc_body::Simd128Op::Extract128(0),
                                args: vec![*src],
                            },
                        ));
                    return Ok(Terminator::Goto(cont_bb));
                }
                // stdarch implements unsigned high multiply by widening each
                // u16 lane to u32, multiplying, shifting, then truncating. Keep
                // the native width: a 256-bit input otherwise creates 512-bit
                // intermediates in an AVX2-only function.
                let native_mulhi = |width: u64| {
                    let out = fn_sig.output();
                    !kfrc_cfg::PassEnv::get().is_disabled("simd_mulhi16")
                        && self.tcx.lang_items().sized_trait().is_some_and(|sized| {
                            sized.krate == instance.def_id().krate
                        })
                        && fn_sig.inputs() == [out, out]
                        && self.simd_type(out).is_ok_and(|t| t.lanes * t.bits == width)
                };
                let imm8_const = || {
                    instance
                        .args
                        .first()
                        .and_then(|a| a.as_const())
                        .and_then(|c| self.monomorphize(c).try_to_leaf())
                        .and_then(|s| u8::try_from(s.to_bits_unchecked()).ok())
                };
                if converted.len() == 1 {
                    let op_128 = match item_name.as_str() {
                        "_mm_shuffle_epi32" => imm8_const().map(kfrc_body::Simd128Op::Pshufd),
                        "_mm_bslli_si128" | "_mm_slli_si128" => {
                            imm8_const().map(kfrc_body::Simd128Op::Pslldq)
                        }
                        "_mm_bsrli_si128" | "_mm_srli_si128" => {
                            imm8_const().map(kfrc_body::Simd128Op::Psrldq)
                        }
                        "_mm_srli_epi16" => imm8_const().map(kfrc_body::Simd128Op::ShrU16Imm),
                        "_mm_slli_epi16" => imm8_const().map(kfrc_body::Simd128Op::Shl16Imm),
                        "_mm_srli_epi32" => imm8_const().map(kfrc_body::Simd128Op::ShrU32Imm),
                        "_mm_slli_epi32" => imm8_const().map(kfrc_body::Simd128Op::Shl32Imm),
                        "_mm_srli_epi64" => imm8_const().map(kfrc_body::Simd128Op::ShrU64Imm),
                        "_mm_slli_epi64" => imm8_const().map(kfrc_body::Simd128Op::Shl64Imm),
                        _ => None,
                    };
                    if let Some(op) = op_128 {
                        let dest = self.place(*destination)?;
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::Simd128(op, vec![converted[0]]),
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                } else if converted.len() == 2 {
                    let op_128 = match item_name.as_str() {
                        "_mm_mulhi_epu16" if native_mulhi(128) => {
                            Some(kfrc_body::Simd128Op::MulHiU16)
                        }
                        "_mm_unpacklo_epi64" => Some(kfrc_body::Simd128Op::PunpcklQdq),
                        "_mm_unpackhi_epi64" => Some(kfrc_body::Simd128Op::PunpckhQdq),
                        _ => None,
                    };
                    if let Some(op) = op_128 {
                        let dest = self.place(*destination)?;
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::Simd128(op, vec![converted[0], converted[1]]),
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                }
                if self.cfg_supports_simd_wide(256) && converted.len() == 1 {
                    if item_name.as_str() == "_mm256_set1_epi8" {
                        let dest = self.place(*destination)?;
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::Splat8,
                                args: vec![converted[0]],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                    if item_name.as_str() == "_mm256_broadcastsi128_si256" {
                        let dest = self.place(*destination)?;
                        let ret_ty = self.monomorphize(fn_sig.output());
                        let zext = self.intrinsic_temp(
                            ret_ty,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::ZeroExt128To256,
                                args: vec![converted[0]],
                            },
                        );
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::Insert128(1),
                                args: vec![zext, converted[0]],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                    let shift_op = match item_name.as_str() {
                        "_mm256_srli_epi16" => imm8_const().map(kfrc_body::Simd128Op::ShrU16Imm),
                        "_mm256_slli_epi16" => imm8_const().map(kfrc_body::Simd128Op::Shl16Imm),
                        "_mm256_srli_epi32" => imm8_const().map(kfrc_body::Simd128Op::ShrU32Imm),
                        "_mm256_slli_epi32" => imm8_const().map(kfrc_body::Simd128Op::Shl32Imm),
                        "_mm256_srli_epi64" => imm8_const().map(kfrc_body::Simd128Op::ShrU64Imm),
                        "_mm256_slli_epi64" => imm8_const().map(kfrc_body::Simd128Op::Shl64Imm),
                        "_mm256_shuffle_epi32" => imm8_const().map(kfrc_body::Simd128Op::Pshufd),
                        "_mm256_bslli_epi128" | "_mm256_slli_si256" => {
                            imm8_const().map(kfrc_body::Simd128Op::Pslldq)
                        }
                        "_mm256_bsrli_epi128" | "_mm256_srli_si256" => {
                            imm8_const().map(kfrc_body::Simd128Op::Psrldq)
                        }
                        "_mm256_extracti128_si256" | "_mm256_extractf128_si256" => {
                            imm8_const().map(|imm| kfrc_body::Simd128Op::Extract128(imm & 1))
                        }
                        "_mm256_castsi128_si256" | "_mm256_zextsi128_si256" => {
                            Some(kfrc_body::Simd128Op::ZeroExt128To256)
                        }
                        _ => None,
                    };
                    if let Some(op) = shift_op {
                        let dest = self.place(*destination)?;
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 256,
                                op,
                                args: vec![converted[0]],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                }
                if self.cfg_supports_simd_wide(512)
                    && converted.len() == 1
                    && !kfrc_cfg::PassEnv::get().is_disabled("x64_avx512_lane_ops")
                {
                    let op_512 = match item_name.as_str() {
                        "_mm512_extracti32x4_epi32"
                        | "_mm512_extractf32x4_ps"
                        | "_mm512_extracti64x2_epi64"
                        | "_mm512_extractf64x2_pd" => {
                            imm8_const().map(|imm| kfrc_body::Simd128Op::Extract128(imm & 3))
                        }
                        "_mm512_castsi128_si512" | "_mm512_zextsi128_si512" => {
                            Some(kfrc_body::Simd128Op::ZeroExt128To256)
                        }
                        "_mm512_broadcast_i32x4" | "_mm512_broadcast_i64x2" => {
                            Some(kfrc_body::Simd128Op::Broadcast128)
                        }
                        _ => None,
                    };
                    if let Some(op) = op_512 {
                        let dest = self.place(*destination)?;
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 512,
                                op,
                                args: vec![converted[0]],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                }
                if self.cfg_supports_simd_wide(256) && converted.len() == 2 {
                    if matches!(item_name.as_str(), "_mm256_set_m128i" | "_mm256_setr_m128i") {
                        let (lo_arg, hi_arg) = if item_name.as_str() == "_mm256_set_m128i" {
                            (converted[1], converted[0])
                        } else {
                            (converted[0], converted[1])
                        };
                        let dest = self.place(*destination)?;
                        let ret_ty = self.monomorphize(fn_sig.output());
                        let zext = self.intrinsic_temp(
                            ret_ty,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::ZeroExt128To256,
                                args: vec![lo_arg],
                            },
                        );
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::Insert128(1),
                                args: vec![zext, hi_arg],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                    let simple_op = match item_name.as_str() {
                        "_mm256_mulhi_epu16" if native_mulhi(256) => {
                            Some(kfrc_body::Simd128Op::MulHiU16)
                        }
                        "_mm256_max_epu8" => Some(kfrc_body::Simd128Op::MaxU8),
                        "_mm256_min_epu8" => Some(kfrc_body::Simd128Op::MinU8),
                        "_mm256_max_epi8" => Some(kfrc_body::Simd128Op::MaxS8),
                        "_mm256_min_epi8" => Some(kfrc_body::Simd128Op::MinS8),
                        "_mm256_unpacklo_epi64" => Some(kfrc_body::Simd128Op::PunpcklQdq),
                        "_mm256_unpackhi_epi64" => Some(kfrc_body::Simd128Op::PunpckhQdq),
                        "_mm256_inserti128_si256" | "_mm256_insertf128_si256" => {
                            imm8_const().map(|imm| kfrc_body::Simd128Op::Insert128(imm & 1))
                        }
                        "_mm256_permute2x128_si256" | "_mm256_permute2f128_si256" => {
                            imm8_const().map(kfrc_body::Simd128Op::Perm2x128)
                        }
                        "_mm256_alignr_epi8" => imm8_const()
                            .filter(|&imm| imm < 16)
                            .map(kfrc_body::Simd128Op::Palignr),
                        _ => None,
                    };
                    if let Some(op) = simple_op {
                        let dest = self.place(*destination)?;
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 256,
                                op,
                                args: vec![converted[0], converted[1]],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                    if item_name.as_str() == "_mm256_andnot_si256" {
                        let dest = self.place(*destination)?;
                        let ret_ty = self.monomorphize(fn_sig.output());
                        let ones = self.intrinsic_temp(
                            ret_ty,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::CmpEq8,
                                args: vec![converted[0], converted[0]],
                            },
                        );
                        let inv = self.intrinsic_temp(
                            ret_ty,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::BitXor,
                                args: vec![converted[0], ones],
                            },
                        );
                        self.builder.push_statement(kfrc_body::StatementKind::Assign(
                            dest,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::BitAnd,
                                args: vec![inv, converted[1]],
                            },
                        ));
                        return Ok(Terminator::Goto(cont_bb));
                    }
                }
            }
            let is_c_variadic = function_ty.fn_sig(self.tcx).skip_binder().c_variadic;
            let extra = (!extra_args.is_empty() || is_c_variadic).then_some(extra_args);
            let callee = self.function_callee(instance, extra)?;
            let Callee::Function { abi, symbol } = &callee else {
                unreachable!()
            };
            if instance.def.requires_caller_location(self.tcx) {
                converted.push(self.caller_location(terminator.source_info)?);
            }
            if abi.args.len() != converted.len() {
                return Err(format!(
                    "call to `{symbol}` passes {} arguments but its ABI has {}",
                    converted.len(),
                    abi.args.len()
                ));
            }
            self.maybe_record_heap_alloc_decl(
                instance,
                *destination,
                &mir.local_decls,
                converted.len(),
                abi.ret,
            );
            let ty = self.ty(function_ty);
            let callee = Operand::Constant(self.builder.add_constant(Constant {
                ty,
                kind: ConstantKind::Function(callee),
            }));
            return Ok(Terminator::Call {
                callee,
                args: converted,
                destination: self.place(*destination)?,
                target: target.as_ref().map(block),
                unwind: self.unwind(unwind),
            });
        }
        // call_tuple_fields already rejects non-function types. A genuine
        // function pointer carries its dynamic address and a pointer ABI;
        // track-caller adapters are supplied when the pointer is reified.
        let function = self.operand(func)?;
        let abi = crate::abi::call_fn_pointer_abi(
            self.tcx,
            function_ty.fn_sig(self.tcx),
            extra_args,
        )?;
        if abi.args.len() != converted.len() {
            return Err(format!(
                "indirect call passes {} arguments but its ABI has {}",
                converted.len(),
                abi.args.len()
            ));
        }
        Ok(Terminator::CallIndirect {
            function,
            abi,
            args: converted,
            destination: self.place(*destination)?,
            target: target.as_ref().map(block),
            unwind: self.unwind(unwind),
        })
    }

    /// Inject authoritative `rustc` allocator metadata (`LangItem::ExchangeMalloc`,
    /// `RawVec`/`Vec`/`String` -> `HeapAllocKind::GrowableBuf`, `elem_ty`, and
    /// `Ty::needs_drop(tcx, TypingEnv::fully_monomorphized())`) onto the current
    /// block's `Call` terminator so `kfrc-cfg-ir` does not rely on brittle symbol
    /// matching or placeholder `elem_needs_drop: false` defaults.
    fn maybe_record_heap_alloc_decl(
        &mut self,
        callee_inst: Instance<'tcx>,
        destination: mir::Place<'tcx>,
        local_decls: &mir::LocalDecls<'tcx>,
        arg_count: usize,
        ret_mode: PassMode,
    ) {
        if arg_count != 2 || ret_mode != PassMode::Direct {
            return;
        }
        let is_exchange_malloc = self
            .tcx
            .is_lang_item(callee_inst.def_id(), rustc_hir::LangItem::ExchangeMalloc);
        use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as Attr;
        let flags = self.tcx.codegen_fn_attrs(callee_inst.def_id()).flags;
        let is_std_alloc = flags.contains(Attr::ALLOCATOR);
        let is_std_alloc_zeroed = flags.contains(Attr::ALLOCATOR_ZEROED);
        if !is_exchange_malloc && !is_std_alloc && !is_std_alloc_zeroed {
            return;
        }

        let enclosing_path = self.tcx.def_path_str(self.instance.def_id());
        let is_growable_buf = enclosing_path.contains("raw_vec::")
            || enclosing_path.contains("RawVec")
            || enclosing_path.contains("alloc::vec::")
            || enclosing_path.contains("alloc::string::");
        let kind = if is_exchange_malloc {
            HeapAllocKind::BoxedObject
        } else if is_growable_buf {
            HeapAllocKind::GrowableBuf
        } else {
            HeapAllocKind::RawBytes
        };

        let is_allocator_ty = |t: ty::Ty<'tcx>| -> bool {
            if let ty::Adt(adt_def, _) = *t.kind() {
                let p = self.tcx.def_path_str(adt_def.did());
                return p == "alloc::alloc::Global"
                    || p.ends_with("::Global")
                    || p.contains("alloc::alloc::");
            }
            false
        };

        let mut elem_rustc_ty: Option<ty::Ty<'tcx>> = None;
        if enclosing_path.contains("alloc::string::String") {
            elem_rustc_ty = Some(self.tcx.types.u8);
        } else if is_exchange_malloc || is_growable_buf {
            for t in self.instance.args.types() {
                let mono_t = self.monomorphize(t);
                if !is_allocator_ty(mono_t) {
                    elem_rustc_ty = Some(mono_t);
                    break;
                }
            }
        }
        if elem_rustc_ty.is_none() {
            let dst_ty = self.monomorphize(destination.ty(local_decls, self.tcx).ty);
            if let Some(inner) = dst_ty.boxed_ty() {
                elem_rustc_ty = Some(inner);
            } else if let ty::RawPtr(inner, _) = *dst_ty.kind()
                && inner != self.tcx.types.u8
            {
                elem_rustc_ty = Some(inner);
            }
        }

        let typing_env = TypingEnv::fully_monomorphized();
        let (elem_ty, elem_needs_drop) = match elem_rustc_ty {
            Some(et) => {
                let needs_drop = et.needs_drop(self.tcx, typing_env);
                let tid = self.ty(et);
                (Some(tid), needs_drop)
            }
            // Type-erased `RawVecInner` has no visible `T`: conservatively treat as
            // `elem_needs_drop = true` so Loop-Carried Perceus (S3) never drops live elements.
            None => (None, kind == HeapAllocKind::GrowableBuf),
        };

        self.builder.record_call_heap_alloc(
            self.current_block,
            HeapAllocDecl {
                kind,
                elem_ty,
                zeroed: is_std_alloc_zeroed,
                elem_needs_drop,
                elidable_std_alloc: true,
                alloc_sym: None,
            },
        );
    }
}
