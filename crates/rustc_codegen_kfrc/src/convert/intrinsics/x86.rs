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

        // Snapshot `a` as an indexable `[i8; total_lanes]` array view.
        let a_snapshot = self.intrinsic_temp(simd.ty, Rvalue::Use(args[0]));
        let Operand::Copy(a_snapshot) = a_snapshot else {
            unreachable!()
        };
        let a_array = self.simd_array_view(a_snapshot, simd);
        let b_lanes = self.simd_read_lanes(args[1], simd);

        let zero_elem = self.intrinsic_constant(simd.element, 0);
        let mask_hi = self.intrinsic_constant(self.tcx.types.u8, 0x80);
        let mask_lo = self.intrinsic_constant(self.tcx.types.u8, 0x0f);
        let mut out_lanes = Vec::with_capacity(total_lanes);

        for (i, b_val) in b_lanes.into_iter().enumerate() {
            let b_u8 = self.intrinsic_cast(b_val, self.tcx.types.u8);
            let hi = self.intrinsic_temp(
                self.tcx.types.u8,
                Rvalue::BinaryOp(BinaryOp::BitAnd, b_u8, mask_hi),
            );
            let is_zero = self.simd_nonzero(hi, self.tcx.types.u8);
            let lo = self.intrinsic_temp(
                self.tcx.types.u8,
                Rvalue::BinaryOp(BinaryOp::BitAnd, b_u8, mask_lo),
            );
            let lane_base = (i / 16) * 16;
            let idx_usize = if lane_base == 0 {
                self.intrinsic_cast(lo, self.tcx.types.usize)
            } else {
                let base_c = self.intrinsic_constant(self.tcx.types.usize, lane_base as u128);
                let lo_u = self.intrinsic_cast(lo, self.tcx.types.usize);
                self.intrinsic_temp(
                    self.tcx.types.usize,
                    Rvalue::BinaryOp(BinaryOp::Add, lo_u, base_c),
                )
            };
            let Operand::Copy(idx_place) = idx_usize else {
                unreachable!()
            };
            let mut proj = self.builder.projection(a_array.projection).to_vec();
            proj.push(ProjectionElem::Index(idx_place.local));
            let elem_place = Place {
                local: a_array.local,
                projection: self.builder.add_projection(proj),
            };
            let fetched = self.intrinsic_temp(simd.element, Rvalue::Use(Operand::Copy(elem_place)));
            let chosen = self.simd_choose(is_zero, simd.element, zero_elem, fetched);
            out_lanes.push(chosen);
        }

        self.simd_write_lanes(destination, simd, &out_lanes)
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
        let a = self.simd_read_lanes(args[0], a_simd);
        let b = self.simd_read_lanes(args[1], b_simd);
        let mut out_lanes = Vec::with_capacity(out_simd.lanes as usize);
        for group in 0..(out_simd.lanes as usize) {
            let mut sum = self.intrinsic_constant(self.tcx.types.u16, 0);
            for j in 0..8 {
                let av = self.intrinsic_cast(a[group * 8 + j], self.tcx.types.u8);
                let bv = self.intrinsic_cast(b[group * 8 + j], self.tcx.types.u8);
                let gt = self.intrinsic_temp(
                    self.tcx.types.bool,
                    Rvalue::BinaryOp(BinaryOp::Gt, av, bv),
                );
                let d1 = self.intrinsic_temp(
                    self.tcx.types.u8,
                    Rvalue::BinaryOp(BinaryOp::Sub, av, bv),
                );
                let d2 = self.intrinsic_temp(
                    self.tcx.types.u8,
                    Rvalue::BinaryOp(BinaryOp::Sub, bv, av),
                );
                let diff = self.simd_choose(gt, self.tcx.types.u8, d1, d2);
                let diff16 = self.intrinsic_cast(diff, self.tcx.types.u16);
                sum = self.intrinsic_temp(
                    self.tcx.types.u16,
                    Rvalue::BinaryOp(BinaryOp::Add, sum, diff16),
                );
            }
            let lane = self.intrinsic_cast(sum, out_simd.element);
            out_lanes.push(lane);
        }
        self.simd_write_lanes(destination, out_simd, &out_lanes)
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
        let a = self.simd_read_lanes(args[0], a_simd);
        let b = self.simd_read_lanes(args[1], b_simd);
        let i16_min = self.intrinsic_constant(self.tcx.types.i32, (-32768i32) as u32 as u128);
        let i16_max = self.intrinsic_constant(self.tcx.types.i32, 32767u128);
        let mut out_lanes = Vec::with_capacity(out_simd.lanes as usize);
        for i in 0..(out_simd.lanes as usize) {
            let a0_u8 = self.intrinsic_cast(a[2 * i], self.tcx.types.u8);
            let a0 = self.intrinsic_cast(a0_u8, self.tcx.types.i32);
            let b0_i8 = self.intrinsic_cast(b[2 * i], self.tcx.types.i8);
            let b0 = self.intrinsic_cast(b0_i8, self.tcx.types.i32);
            let p0 = self.intrinsic_temp(
                self.tcx.types.i32,
                Rvalue::BinaryOp(BinaryOp::Mul, a0, b0),
            );
            let a1_u8 = self.intrinsic_cast(a[2 * i + 1], self.tcx.types.u8);
            let a1 = self.intrinsic_cast(a1_u8, self.tcx.types.i32);
            let b1_i8 = self.intrinsic_cast(b[2 * i + 1], self.tcx.types.i8);
            let b1 = self.intrinsic_cast(b1_i8, self.tcx.types.i32);
            let p1 = self.intrinsic_temp(
                self.tcx.types.i32,
                Rvalue::BinaryOp(BinaryOp::Mul, a1, b1),
            );
            let sum = self.intrinsic_temp(
                self.tcx.types.i32,
                Rvalue::BinaryOp(BinaryOp::Add, p0, p1),
            );
            let too_high = self.intrinsic_temp(
                self.tcx.types.bool,
                Rvalue::BinaryOp(BinaryOp::Gt, sum, i16_max),
            );
            let clamped_hi = self.simd_choose(too_high, self.tcx.types.i32, i16_max, sum);
            let too_low = self.intrinsic_temp(
                self.tcx.types.bool,
                Rvalue::BinaryOp(BinaryOp::Lt, clamped_hi, i16_min),
            );
            let clamped = self.simd_choose(too_low, self.tcx.types.i32, i16_min, clamped_hi);
            let lane = self.intrinsic_cast(clamped, out_simd.element);
            out_lanes.push(lane);
        }
        self.simd_write_lanes(destination, out_simd, &out_lanes)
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
        let a = self.simd_read_lanes(args[0], a_simd);
        let b = self.simd_read_lanes(args[1], b_simd);
        let mut out_lanes = Vec::with_capacity(out_simd.lanes as usize);
        for i in 0..(out_simd.lanes as usize) {
            let a0_i16 = self.intrinsic_cast(a[2 * i], self.tcx.types.i16);
            let a0 = self.intrinsic_cast(a0_i16, self.tcx.types.i32);
            let b0_i16 = self.intrinsic_cast(b[2 * i], self.tcx.types.i16);
            let b0 = self.intrinsic_cast(b0_i16, self.tcx.types.i32);
            let p0 = self.intrinsic_temp(
                self.tcx.types.i32,
                Rvalue::BinaryOp(BinaryOp::Mul, a0, b0),
            );
            let a1_i16 = self.intrinsic_cast(a[2 * i + 1], self.tcx.types.i16);
            let a1 = self.intrinsic_cast(a1_i16, self.tcx.types.i32);
            let b1_i16 = self.intrinsic_cast(b[2 * i + 1], self.tcx.types.i16);
            let b1 = self.intrinsic_cast(b1_i16, self.tcx.types.i32);
            let p1 = self.intrinsic_temp(
                self.tcx.types.i32,
                Rvalue::BinaryOp(BinaryOp::Mul, a1, b1),
            );
            let sum = self.intrinsic_temp(
                self.tcx.types.i32,
                Rvalue::BinaryOp(BinaryOp::Add, p0, p1),
            );
            let lane = self.intrinsic_cast(sum, out_simd.element);
            out_lanes.push(lane);
        }
        self.simd_write_lanes(destination, out_simd, &out_lanes)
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
        let a = self.simd_read_lanes(args[0], simd);
        let count_u32 = self.intrinsic_cast(args[1], self.tcx.types.u32);
        let limit = self.intrinsic_constant(self.tcx.types.u32, 32);
        let in_range = self.intrinsic_temp(
            self.tcx.types.bool,
            Rvalue::BinaryOp(BinaryOp::Lt, count_u32, limit),
        );
        let zero = self.intrinsic_constant(simd.element, 0);
        let mask31 = self.intrinsic_constant(self.tcx.types.u32, 31);
        let safe_count = self.intrinsic_temp(
            self.tcx.types.u32,
            Rvalue::BinaryOp(BinaryOp::BitAnd, count_u32, mask31),
        );
        let mut out_lanes = Vec::with_capacity(simd.lanes as usize);
        for lane in a {
            let shifted = self.intrinsic_temp(
                simd.element,
                Rvalue::BinaryOp(BinaryOp::Shl, lane, safe_count),
            );
            out_lanes.push(self.simd_choose(in_range, simd.element, shifted, zero));
        }
        self.simd_write_lanes(destination, simd, &out_lanes)
    }
}
