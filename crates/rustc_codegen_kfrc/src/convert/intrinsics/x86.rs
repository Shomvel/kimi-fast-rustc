//! Lowering of x86 target LLVM intrinsics (`llvm.x86.*`) to Typed Body IR.

use super::*;
use rustc_middle::ty::{Instance, Ty};

impl<'tcx> Converter<'tcx> {
    /// Intercepts `llvm.x86.*` direct calls. Returns `Ok(Some(terminator))` when
    /// lowered, `Ok(None)` when `symbol` is not a handled x86 LLVM intrinsic.
    pub(in super::super) fn try_x86_llvm_intrinsic(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
        target: Option<BlockId>,
        unwind: UnwindAction,
    ) -> Result<Option<Terminator>, String> {
        match symbol {
            "llvm.x86.sse2.pause" => {
                let abi = crate::abi::instance_abi(self.tcx, instance)?;
                if !args.is_empty()
                    || !abi.args.is_empty()
                    || abi.ret != kfrc_body::PassMode::Ignore
                {
                    return Err("invalid llvm.x86.sse2.pause ABI".into());
                }
                let next = target.ok_or_else(|| "spin-loop hint has no successor".to_owned())?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.prefetch" | "llvm.x86.avx.vzeroupper" => {
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.sse3.ldu.dq" | "llvm.x86.avx.ldu.dq.256" => {
                if args.len() != 1 {
                    return Err(format!("{symbol} expects 1 argument"));
                }
                let bytes = if symbol == "llvm.x86.sse3.ldu.dq" { 16u128 } else { 32u128 };
                let dst_ptr = self.intrinsic_temp(
                    Ty::new_mut_ptr(self.tcx, self.tcx.types.u8),
                    Rvalue::RawPointer(Mutability::Mut, destination),
                );
                let src_ptr = self.intrinsic_cast(args[0], Ty::new_imm_ptr(self.tcx, self.tcx.types.u8));
                let count = self.intrinsic_constant(self.tcx.types.usize, bytes);
                self.builder.push_statement(StatementKind::CopyNonOverlapping {
                    src: src_ptr,
                    dst: dst_ptr,
                    count,
                    element_size: 1,
                });
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.avx2.permd" => {
                self.lower_x86_avx2_permd(symbol, instance, args, destination)?;
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.pclmulqdq" | "llvm.x86.pclmulqdq.256" | "llvm.x86.pclmulqdq.512" => {
                let pairs = match symbol {
                    "llvm.x86.pclmulqdq" => 1usize,
                    "llvm.x86.pclmulqdq.256" => 2usize,
                    _ => 4usize,
                };
                Ok(Some(self.lower_x86_pclmulqdq(
                    symbol,
                    instance,
                    args,
                    destination,
                    target,
                    unwind,
                    pairs,
                )?))
            }
            "llvm.x86.ssse3.pshuf.b.128" | "llvm.x86.avx2.pshuf.b" => {
                let total_lanes = if symbol == "llvm.x86.ssse3.pshuf.b.128" {
                    16usize
                } else {
                    32usize
                };
                self.lower_x86_pshufb(symbol, instance, args, destination, total_lanes)?;
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.sse2.psad.bw"
            | "llvm.x86.avx2.psad.bw"
            | "llvm.x86.avx512.psad.bw.512" => {
                self.lower_x86_psad_bw(symbol, instance, args, destination)?;
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.ssse3.pmadd.ub.sw.128"
            | "llvm.x86.avx2.pmadd.ub.sw"
            | "llvm.x86.avx512.pmaddubs.w.512" => {
                self.lower_x86_pmadd_ub_sw(symbol, instance, args, destination)?;
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.sse2.pmadd.wd"
            | "llvm.x86.avx2.pmadd.wd"
            | "llvm.x86.avx512.pmaddw.d.512" => {
                self.lower_x86_pmadd_wd(symbol, instance, args, destination)?;
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            "llvm.x86.sse2.pslli.d"
            | "llvm.x86.avx2.pslli.d"
            | "llvm.x86.avx512.pslli.d.512" => {
                self.lower_x86_pslli_d(symbol, instance, args, destination)?;
                let next = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
                Ok(Some(Terminator::Goto(next)))
            }
            _ => Ok(None),
        }
    }

    pub(in super::super) fn is_cfg_backend(&self) -> bool {
        std::env::var_os("KFRC_BACKEND").as_deref() == Some(std::ffi::OsStr::new("cfg"))
    }

    pub(in super::super) fn cfg_supports_simd_wide(&self, bits: u16) -> bool {
        if !self.is_cfg_backend() {
            return false;
        }
        let attrs = self.tcx.codegen_fn_attrs(self.instance.def_id());
        match bits {
            256 => attrs
                .target_features
                .iter()
                .any(|tf| matches!(tf.name.as_str(), "avx2" | "avx512f")),
            512 => attrs
                .target_features
                .iter()
                .any(|tf| tf.name.as_str() == "avx512f"),
            _ => false,
        }
    }

    /// Resolves a compile-time scalar constant operand, tracing through local
    /// copies or `IntToInt` casts in the current block (e.g. `IMM8 as i8` in
    /// `core::arch::x86_64::_mm_clmulepi64_si128`).
    fn resolve_const_scalar(&self, mut op: Operand) -> Option<u128> {
        for _ in 0..8 {
            match op {
                Operand::Constant(cid) => {
                    if let ConstantKind::Scalar(bits) = self.builder.constant(cid).kind {
                        return Some(bits);
                    }
                    return None;
                }
                Operand::Copy(place) | Operand::Move(place)
                    if self.builder.projection(place.projection).is_empty() =>
                {
                    let mut found = None;
                    for stmt in self.builder.open_statements().iter().rev() {
                        if let StatementKind::Assign(dst, rv) = stmt
                            && dst.local == place.local
                            && self.builder.projection(dst.projection).is_empty()
                        {
                            match rv {
                                Rvalue::Use(src) | Rvalue::Cast(CastKind::IntToInt, src, _) => {
                                    found = Some(*src);
                                }
                                _ => {}
                            }
                            break;
                        }
                    }
                    op = found?;
                }
                _ => return None,
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_x86_pclmulqdq(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
        target: Option<BlockId>,
        unwind: UnwindAction,
        pairs: usize,
    ) -> Result<Terminator, String> {
        if args.len() != 3 {
            return Err(format!("`{symbol}` expects 3 operands, got {}", args.len()));
        }
        let continuation = target.ok_or_else(|| format!("`{symbol}` has no successor"))?;
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let vec_ty = self.monomorphize(sig.output());
        let simd = self.simd_type(vec_ty)?;
        if simd.lanes as usize != pairs * 2 || simd.bits != 64 {
            return Err(format!(
                "`{symbol}` requires i64x{} vector, got `{vec_ty}`",
                pairs * 2
            ));
        }

        // Fast path: constant imm8 selector lowers directly to native SIMD instructions:
        // - 512-bit (`pairs == 4`, AVX-512 VPCLMULQDQ): single `SimdWide(512, Pclmul*)`
        // - 256-bit (`pairs == 2`, AVX2 VPCLMULQDQ): single `SimdWide(256, Pclmul*)`
        // - 128-bit (`pairs == 1`, SSE PCLMULQDQ): single `Simd128(Pclmul*)`
        if let Some(imm_bits) = self.resolve_const_scalar(args[2]) {
            let op = kfrc_body::Simd128Op::from_pclmul_imm(imm_bits as u8);
            if self.is_cfg_backend() && (pairs == 2 || pairs == 4) {
                let bits = (pairs as u16) * 128;
                self.builder.push_statement(StatementKind::Assign(
                    destination,
                    Rvalue::SimdWide {
                        bits,
                        op,
                        args: vec![args[0], args[1]],
                    },
                ));
                return Ok(Terminator::Goto(continuation));
            }
            let a_chunks = self.simd_read_chunks_128(args[0], simd, pairs);
            let b_chunks = self.simd_read_chunks_128(args[1], simd, pairs);
            let out: Vec<_> = a_chunks
                .into_iter()
                .zip(b_chunks)
                .map(|(a, b)| {
                    self.intrinsic_temp(self.tcx.types.u128, Rvalue::Simd128(op, vec![a, b]))
                })
                .collect();
            self.simd_write_chunks_128(destination, simd, &out)?;
            return Ok(Terminator::Goto(continuation));
        }

        let a_lanes = self.simd_read_lanes(args[0], simd);
        let b_lanes = self.simd_read_lanes(args[1], simd);
        let imm_u8 = self.intrinsic_cast(args[2], self.tcx.types.u8);
        let bit0_mask = self.intrinsic_constant(self.tcx.types.u8, 0x01);
        let bit4_mask = self.intrinsic_constant(self.tcx.types.u8, 0x10);
        let sel_a_bits =
            self.intrinsic_temp(self.tcx.types.u8, Rvalue::BinaryOp(BinaryOp::BitAnd, imm_u8, bit0_mask));
        let sel_b_bits =
            self.intrinsic_temp(self.tcx.types.u8, Rvalue::BinaryOp(BinaryOp::BitAnd, imm_u8, bit4_mask));
        let sel_a = self.simd_nonzero(sel_a_bits, self.tcx.types.u8);
        let sel_b = self.simd_nonzero(sel_b_bits, self.tcx.types.u8);

        let mut pair_inputs = Vec::with_capacity(pairs);
        let mut res_locals = Vec::with_capacity(pairs);
        let u128_ty_id = self.ty(self.tcx.types.u128);
        for k in 0..pairs {
            let ax = self.simd_choose(sel_a, simd.element, a_lanes[2 * k + 1], a_lanes[2 * k]);
            let by = self.simd_choose(sel_b, simd.element, b_lanes[2 * k + 1], b_lanes[2 * k]);
            let ax_u64 = self.intrinsic_cast(ax, self.tcx.types.u64);
            let by_u64 = self.intrinsic_cast(by, self.tcx.types.u64);
            pair_inputs.push((ax_u64, by_u64));
            let res_local = self.builder.add_local(LocalDecl {
                ty: u128_ty_id,
                mutability: Mutability::Mut,
                name: None,
            });
            res_locals.push(res_local);
        }

        let clmul_sym = crate::volatile::clmul_symbol(self.tcx);
        let unit_ty = self.ty(self.tcx.types.unit);
        let callee = Operand::Constant(self.builder.add_constant(Constant {
            ty: unit_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: clmul_sym,
                abi: FunctionAbi {
                    args: vec![PassMode::Direct, PassMode::Direct],
                    ret: PassMode::Direct,
                    c_variadic: false,
                },
            }),
        }));

        // Reserve block IDs:
        //   pending blocks for calls 1..pairs, then final unpack block.
        let base_block = self.original_blocks + self.pending_blocks.len();
        let next_for_first = BlockId(base_block as u32);
        for k in 1..pairs {
            let next_block = BlockId((base_block + k) as u32);
            let (ax_u64, by_u64) = pair_inputs[k];
            self.pending_blocks.push((
                Vec::new(),
                Terminator::Call {
                    callee,
                    args: vec![ax_u64, by_u64],
                    destination: Place::local(res_locals[k]),
                    target: Some(next_block),
                    unwind,
                },
            ));
        }

        // Build final block statements that unpack res_locals[0..pairs] into destination.
        let mut final_stmts = Vec::new();
        let shift64 = self.intrinsic_constant(self.tcx.types.u32, 64);
        let elem_ty_id = self.ty(simd.element);
        let u128_id = self.ty(self.tcx.types.u128);
        let mut out_lanes = Vec::with_capacity(pairs * 2);
        for &res_local in &res_locals {
            let res_op = Operand::Copy(Place::local(res_local));
            let lo_local = self.builder.add_local(LocalDecl {
                ty: elem_ty_id,
                mutability: Mutability::Not,
                name: None,
            });
            final_stmts.push(StatementKind::Assign(
                Place::local(lo_local),
                Rvalue::Cast(CastKind::IntToInt, res_op, elem_ty_id),
            ));
            let hi_u128 = self.builder.add_local(LocalDecl {
                ty: u128_id,
                mutability: Mutability::Not,
                name: None,
            });
            final_stmts.push(StatementKind::Assign(
                Place::local(hi_u128),
                Rvalue::BinaryOp(BinaryOp::Shr, res_op, shift64),
            ));
            let hi_local = self.builder.add_local(LocalDecl {
                ty: elem_ty_id,
                mutability: Mutability::Not,
                name: None,
            });
            final_stmts.push(StatementKind::Assign(
                Place::local(hi_local),
                Rvalue::Cast(CastKind::IntToInt, Operand::Copy(Place::local(hi_u128)), elem_ty_id),
            ));
            out_lanes.push(Operand::Copy(Place::local(lo_local)));
            out_lanes.push(Operand::Copy(Place::local(hi_local)));
        }

        // Emit pointer cast + lane stores into `final_stmts` for destination.
        let pointer_ty = Ty::new_mut_ptr(self.tcx, simd.ty);
        let pointer_id = self.ty(pointer_ty);
        let ptr_local = self.builder.add_local(LocalDecl {
            ty: pointer_id,
            mutability: Mutability::Not,
            name: None,
        });
        final_stmts.push(StatementKind::Assign(
            Place::local(ptr_local),
            Rvalue::RawPointer(Mutability::Mut, destination),
        ));
        let array_ty = Ty::new_array(self.tcx, simd.element, simd.lanes);
        let array_ptr_ty = Ty::new_mut_ptr(self.tcx, array_ty);
        let array_ptr_id = self.ty(array_ptr_ty);
        let arr_ptr_local = self.builder.add_local(LocalDecl {
            ty: array_ptr_id,
            mutability: Mutability::Not,
            name: None,
        });
        final_stmts.push(StatementKind::Assign(
            Place::local(arr_ptr_local),
            Rvalue::Cast(CastKind::PtrToPtr, Operand::Copy(Place::local(ptr_local)), array_ptr_id),
        ));
        for (lane_idx, lane_val) in out_lanes.into_iter().enumerate() {
            let proj = self.builder.add_projection(vec![
                ProjectionElem::Deref,
                ProjectionElem::ConstantIndex {
                    offset: lane_idx as u64,
                    min_length: simd.lanes,
                    from_end: false,
                },
            ]);
            final_stmts.push(StatementKind::Assign(
                Place {
                    local: arr_ptr_local,
                    projection: proj,
                },
                Rvalue::Use(lane_val),
            ));
        }

        self.pending_blocks
            .push((final_stmts, Terminator::Goto(continuation)));

        let (ax0, by0) = pair_inputs[0];
        Ok(Terminator::Call {
            callee,
            args: vec![ax0, by0],
            destination: Place::local(res_locals[0]),
            target: Some(next_for_first),
            unwind,
        })
    }

    fn lower_x86_pshufb(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
        total_lanes: usize,
    ) -> Result<(), String> {
        if args.len() != 2 {
            return Err(format!("`{symbol}` expects 2 operands, got {}", args.len()));
        }
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let vec_ty = self.monomorphize(sig.output());
        let simd = self.simd_type(vec_ty)?;
        if simd.lanes as usize != total_lanes || simd.bits != 8 {
            return Err(format!(
                "`{symbol}` requires 8-bit x {total_lanes} vector, got `{vec_ty}`"
            ));
        }
        // Native 256-bit AVX2 `vpshufb ymm, ymm, ymm` when lowering `llvm.x86.avx2.pshuf.b`.
        if self.is_cfg_backend() && total_lanes == 32 {
            self.builder.push_statement(StatementKind::Assign(
                destination,
                Rvalue::SimdWide {
                    bits: 256,
                    op: kfrc_body::Simd128Op::Pshufb,
                    args: vec![args[0], args[1]],
                },
            ));
            return Ok(());
        }
        // Native 128-bit `Pshufb` per 16-byte lane (exact SSSE3/AVX2 semantics).
        let chunks = total_lanes / 16;
        let a_chunks = self.simd_read_chunks_128(args[0], simd, chunks);
        let b_chunks = self.simd_read_chunks_128(args[1], simd, chunks);
        let mut out_chunks = Vec::with_capacity(chunks);
        for (a, b) in a_chunks.into_iter().zip(b_chunks) {
            out_chunks.push(self.intrinsic_temp(
                self.tcx.types.u128,
                Rvalue::Simd128(kfrc_body::Simd128Op::Pshufb, vec![a, b]),
            ));
        }
        self.simd_write_chunks_128(destination, simd, &out_chunks)
    }

    /// Lowers `llvm.x86.{sse2,avx2,avx512}.psad.bw` (sum of absolute differences
    /// of unsigned bytes in 8-byte groups, stored as u64 lanes).
    fn lower_x86_psad_bw(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if args.len() != 2 {
            return Err(format!("{symbol} expects 2 arguments"));
        }
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let in0_ty = self.monomorphize(sig.inputs()[0]);
        let in1_ty = self.monomorphize(sig.inputs()[1]);
        let out_ty = self.monomorphize(sig.output());
        let a_simd = self.simd_type(in0_ty)?;
        let b_simd = self.simd_type(in1_ty)?;
        let out_simd = self.simd_type(out_ty)?;
        if a_simd.bits != 8
            || b_simd.bits != 8
            || a_simd.lanes != b_simd.lanes
            || out_simd.bits != 64
            || a_simd.lanes != out_simd.lanes * 8
        {
            return Err(format!("{symbol} unexpected SIMD types `{in0_ty}`, `{in1_ty}` -> `{out_ty}`"));
        }
        let chunks = Self::simd_chunks_128_count(out_simd)
            .ok_or_else(|| format!("{symbol} unsupported vector width `{out_ty}`"))?;
        let a_chunks = self.simd_read_chunks_128(args[0], a_simd, chunks);
        let b_chunks = self.simd_read_chunks_128(args[1], b_simd, chunks);
        let out: Vec<_> = a_chunks
            .into_iter()
            .zip(b_chunks)
            .map(|(a, b)| {
                self.intrinsic_temp(
                    self.tcx.types.u128,
                    Rvalue::Simd128(kfrc_body::Simd128Op::PsadBw, vec![a, b]),
                )
            })
            .collect();
        self.simd_write_chunks_128(destination, out_simd, &out)
    }

    /// Lowers `llvm.x86.{ssse3,avx2,avx512}.pmadd.ub.sw` (multiply pairs of
    /// unsigned u8 * signed i8 and add with signed 16-bit saturation).
    fn lower_x86_pmadd_ub_sw(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if args.len() != 2 {
            return Err(format!("{symbol} expects 2 arguments"));
        }
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let in0_ty = self.monomorphize(sig.inputs()[0]);
        let in1_ty = self.monomorphize(sig.inputs()[1]);
        let out_ty = self.monomorphize(sig.output());
        let a_simd = self.simd_type(in0_ty)?;
        let b_simd = self.simd_type(in1_ty)?;
        let out_simd = self.simd_type(out_ty)?;
        if a_simd.bits != 8
            || b_simd.bits != 8
            || a_simd.lanes != b_simd.lanes
            || out_simd.bits != 16
            || a_simd.lanes != out_simd.lanes * 2
        {
            return Err(format!("{symbol} unexpected SIMD types `{in0_ty}`, `{in1_ty}` -> `{out_ty}`"));
        }
        let chunks = Self::simd_chunks_128_count(out_simd)
            .ok_or_else(|| format!("{symbol} unsupported vector width `{out_ty}`"))?;
        let a_chunks = self.simd_read_chunks_128(args[0], a_simd, chunks);
        let b_chunks = self.simd_read_chunks_128(args[1], b_simd, chunks);
        let out: Vec<_> = a_chunks
            .into_iter()
            .zip(b_chunks)
            .map(|(a, b)| {
                self.intrinsic_temp(
                    self.tcx.types.u128,
                    Rvalue::Simd128(kfrc_body::Simd128Op::PmaddUbSw, vec![a, b]),
                )
            })
            .collect();
        self.simd_write_chunks_128(destination, out_simd, &out)
    }

    /// Lowers `llvm.x86.{sse2,avx2,avx512}.pmadd.wd` (multiply pairs of
    /// signed i16 * i16 and add into i32).
    fn lower_x86_pmadd_wd(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if args.len() != 2 {
            return Err(format!("{symbol} expects 2 arguments"));
        }
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let in0_ty = self.monomorphize(sig.inputs()[0]);
        let in1_ty = self.monomorphize(sig.inputs()[1]);
        let out_ty = self.monomorphize(sig.output());
        let a_simd = self.simd_type(in0_ty)?;
        let b_simd = self.simd_type(in1_ty)?;
        let out_simd = self.simd_type(out_ty)?;
        if a_simd.bits != 16
            || b_simd.bits != 16
            || a_simd.lanes != b_simd.lanes
            || out_simd.bits != 32
            || a_simd.lanes != out_simd.lanes * 2
        {
            return Err(format!("{symbol} unexpected SIMD types `{in0_ty}`, `{in1_ty}` -> `{out_ty}`"));
        }
        let chunks = Self::simd_chunks_128_count(out_simd)
            .ok_or_else(|| format!("{symbol} unsupported vector width `{out_ty}`"))?;
        let a_chunks = self.simd_read_chunks_128(args[0], a_simd, chunks);
        let b_chunks = self.simd_read_chunks_128(args[1], b_simd, chunks);
        let out: Vec<_> = a_chunks
            .into_iter()
            .zip(b_chunks)
            .map(|(a, b)| {
                self.intrinsic_temp(
                    self.tcx.types.u128,
                    Rvalue::Simd128(kfrc_body::Simd128Op::PmaddWd, vec![a, b]),
                )
            })
            .collect();
        self.simd_write_chunks_128(destination, out_simd, &out)
    }

    /// Lowers `llvm.x86.{sse2,avx2,avx512}.pslli.d` (shift each 32-bit lane
    /// left logically by `count`; counts >= 32 produce 0).
    fn lower_x86_pslli_d(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if args.len() != 2 {
            return Err(format!("{symbol} expects 2 arguments"));
        }
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let simd = self.simd_type(self.monomorphize(sig.output()))?;
        if simd.bits != 32 {
            return Err(format!("{symbol} expects 32-bit lanes"));
        }
        let chunks = Self::simd_chunks_128_count(simd)
            .ok_or_else(|| format!("{symbol} unsupported vector width"))?;
        let a_chunks = self.simd_read_chunks_128(args[0], simd, chunks);
        let count_u32 = self.intrinsic_cast(args[1], self.tcx.types.u32);
        let out: Vec<_> = a_chunks
            .into_iter()
            .map(|a| {
                self.intrinsic_temp(
                    self.tcx.types.u128,
                    Rvalue::Simd128(kfrc_body::Simd128Op::Shl32, vec![a, count_u32]),
                )
            })
            .collect();
        self.simd_write_chunks_128(destination, simd, &out)
    }

    /// Lowers `llvm.x86.avx2.permd(a: i32x8, idx: i32x8) -> i32x8`:
    /// for each lane `i` in `0..8`, `out[i] = a[idx[i] & 7]`.
    fn lower_x86_avx2_permd(
        &mut self,
        symbol: &str,
        instance: Instance<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if args.len() != 2 {
            return Err(format!("{symbol} expects 2 arguments"));
        }
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_binder();
        let out_simd = self.simd_type(self.monomorphize(sig.output()))?;
        if out_simd.lanes != 8 || out_simd.bits != 32 {
            return Err(format!("{symbol} expects 8x32-bit vector"));
        }
        let src_lanes = self.simd_read_lanes(args[0], out_simd);
        let idx_lanes = self.simd_read_lanes(args[1], out_simd);
        let arr_ty = self.ty(Ty::new_array(self.tcx, out_simd.element, 8));
        let arr_local = self.builder.add_local(LocalDecl {
            ty: arr_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let arr_place = Place::local(arr_local);
        let elem_ty = self.ty(out_simd.element);
        self.builder.push_statement(StatementKind::Assign(
            arr_place,
            Rvalue::Aggregate(kfrc_body::AggregateKind::Array(elem_ty), src_lanes),
        ));
        let mask7 = self.intrinsic_constant(self.tcx.types.usize, 7);
        let mut out_lanes = Vec::with_capacity(8);
        for idx_op in idx_lanes {
            let idx_usize = self.intrinsic_cast(idx_op, self.tcx.types.usize);
            let clamped = self.intrinsic_temp(
                self.tcx.types.usize,
                Rvalue::BinaryOp(BinaryOp::BitAnd, idx_usize, mask7),
            );
            let idx_local = match clamped {
                Operand::Copy(p) | Operand::Move(p) if p.is_local() => p.local,
                other => {
                    let usize_ty = self.ty(self.tcx.types.usize);
                    let l = self.builder.add_local(LocalDecl {
                        ty: usize_ty,
                        mutability: Mutability::Not,
                        name: None,
                    });
                    self.builder
                        .push_statement(StatementKind::Assign(Place::local(l), Rvalue::Use(other)));
                    l
                }
            };
            let proj = self.builder.add_projection(vec![ProjectionElem::Index(idx_local)]);
            let elem_place = Place {
                local: arr_local,
                projection: proj,
            };
            out_lanes.push(Operand::Copy(elem_place));
        }
        self.simd_write_lanes(destination, out_simd, &out_lanes)
    }
}
