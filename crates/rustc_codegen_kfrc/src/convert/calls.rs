//! Resolve call targets and map MIR arguments to the rustc call ABI.

use super::{BufferOwner, Converter};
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
                && let Some(item_name) = super::stdarch_intrinsic(self.tcx, instance.def_id())
            {
                use super::stdarch::{Site, StdarchOp};
                use kfrc_body::Simd128Op;
                let name = item_name.as_str();
                if let Some(intrinsic) = self.stdarch_op(instance, name, converted.len(), Site::Call) {
                    let dest = self.place(*destination)?;
                    self.builder.push_statement(kfrc_body::StatementKind::Assign(
                        dest, intrinsic.rvalue(converted),
                    ));
                    return Ok(Terminator::Goto(cont_bb));
                }
                // The remaining patterns require a call-site signature or
                // extra temporaries. Do not fast-path their definitions.
                // The 256-bit stdarch wrapper itself only requires AVX.
                // A caller with AVX2 can select the lane before inlining it.
                let view_bits = match name {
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
                let out = fn_sig.output();
                let mulhi_bits = match name {
                    "_mm_mulhi_epu16" => 128,
                    "_mm256_mulhi_epu16" if self.cfg_supports_simd_wide(256) => 256,
                    _ => 0,
                };
                if mulhi_bits != 0 && converted.len() == 2 && fn_sig.inputs() == [out, out]
                    && !kfrc_cfg::PassEnv::get().is_disabled("simd_mulhi16")
                    && self.simd_type(out).is_ok_and(|t| t.lanes * t.bits == u64::from(mulhi_bits))
                {
                    let dest = self.place(*destination)?;
                    let mulhi = StdarchOp { bits: mulhi_bits, op: Simd128Op::MulHiU16 };
                    self.builder.push_statement(kfrc_body::StatementKind::Assign(
                        dest, mulhi.rvalue(converted),
                    ));
                    return Ok(Terminator::Goto(cont_bb));
                }

                let pair = match (name, converted.as_slice()) {
                    ("_mm256_broadcastsi128_si256", &[v]) => Some((v, v)),
                    ("_mm256_set_m128i", &[hi, lo]) | ("_mm256_setr_m128i", &[lo, hi]) => Some((lo, hi)),
                    _ => None,
                };
                let wide = |op, args| Rvalue::SimdWide { bits: 256, op, args };
                if let Some((lo, hi)) = pair && self.cfg_supports_simd_wide(256) {
                    let dest = self.place(*destination)?;
                    let ret_ty = self.monomorphize(out);
                    let zext = self.intrinsic_temp(ret_ty, wide(Simd128Op::ZeroExt128To256, vec![lo]));
                    self.builder.push_statement(kfrc_body::StatementKind::Assign(
                        dest, wide(Simd128Op::Insert128(1), vec![zext, hi]),
                    ));
                    return Ok(Terminator::Goto(cont_bb));
                }
                if name == "_mm256_andnot_si256" && let &[a, b] = converted.as_slice()
                    && self.cfg_supports_simd_wide(256)
                {
                    let dest = self.place(*destination)?;
                    let ret_ty = self.monomorphize(out);
                    let ones = self.intrinsic_temp(ret_ty, wide(Simd128Op::CmpEq8, vec![a, a]));
                    let inv = self.intrinsic_temp(ret_ty, wide(Simd128Op::BitXor, vec![a, ones]));
                    self.builder.push_statement(kfrc_body::StatementKind::Assign(
                        dest, wide(Simd128Op::BitAnd, vec![inv, b]),
                    ));
                    return Ok(Terminator::Goto(cont_bb));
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

        let (kind, elem_rustc_ty) = match (is_exchange_malloc, self.buffer) {
            (false, BufferOwner::Typed(element)) => (HeapAllocKind::GrowableBuf, Some(element)),
            (false, BufferOwner::Erased) => (HeapAllocKind::GrowableBuf, None),
            // MIR lowers Box::new<T> to exchange_malloc returning *mut u8.
            // Only this constructor proves the allocated type from its arguments.
            (true, _)
                if self
                    .tcx
                    .is_diagnostic_item(rustc_span::sym::box_new, self.instance.def_id()) =>
            {
                (
                    HeapAllocKind::BoxedObject,
                    Some(self.instance.args.type_at(0)),
                )
            }
            _ => {
                let kind = if is_exchange_malloc {
                    HeapAllocKind::BoxedObject
                } else {
                    HeapAllocKind::RawBytes
                };
                let dst_ty = self.monomorphize(destination.ty(local_decls, self.tcx).ty);
                let element = match *dst_ty.kind() {
                    ty::RawPtr(inner, _) if inner != self.tcx.types.u8 => Some(inner),
                    _ => dst_ty.boxed_ty(),
                };
                (kind, element)
            }
        };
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
