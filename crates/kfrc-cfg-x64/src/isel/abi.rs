use kfrc_cfg_regalloc::RegClass;

use super::*;

/// Result of expanding call arguments according to the target ABI.
pub(super) struct ExpandedCallArgs {
    /// Register-passed GPR arguments (`<= 6`, mapped to `rdi, rsi, rdx, rcx, r8, r9`).
    pub(super) gpr_args: Vec<Reg>,
    /// Register-passed Bank-1 XMM arguments (`<= 8`, mapped to `xmm0..xmm7`).
    pub(super) xmm_args: Vec<(u8, XmmOperand)>,
    /// Overflow 8-byte stack arguments placed at `[rsp + si*8]` in argument order.
    pub(super) stack_args: Vec<Reg>,
    /// Count of XMM registers used (`0..=8`), for SysV C variadic `%al`.
    pub(super) xmm_used: u8,
}

impl<'a> IselCtx<'a> {
    pub(super) fn alloc_synth_label(&mut self) -> u32 {
        let lbl = self.next_synth_label;
        self.next_synth_label += 1;
        lbl
    }

    /// Allocate a Bank-0 GPR virtual register (`RegClass::Int`).
    pub(super) fn alloc_vreg(&mut self) -> VReg {
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        self.vreg_classes.push(RegClass::Int);
        v
    }

    /// Allocate a Bank-1 XMM/YMM/ZMM virtual register (`Float` / `Vec128` / `Vec256` / `Vec512`).
    pub(super) fn alloc_xmm_vreg(&mut self, cls: RegClass) -> VReg {
        debug_assert_ne!(cls, RegClass::Int, "alloc_xmm_vreg requires a Bank-1 RegClass");
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        self.vreg_classes.push(cls);
        v
    }

    #[inline]
    pub(super) fn is_float_val(&self, v: ValueId) -> bool {
        self.float_bits_of_ty(self.func.ty(v)).is_some()
    }

    #[inline]
    pub(super) fn is_vec128_val(&self, v: ValueId) -> bool {
        self.vec128_vals.contains(&v)
    }

    /// Return (or allocate) the primary `VReg` for IR value `v`:
    /// - `TypeShape::Float` gets a Bank-1 `RegClass::Float` VReg.
    /// - All other scalar/pointer/GPR values get a Bank-0 `RegClass::Int` VReg.
    pub(super) fn vreg_of(&mut self, v: ValueId) -> VReg {
        if let Some(existing) = self.val_to_vreg[v.index()] {
            return existing;
        }
        let vr = if self.is_float_val(v) {
            self.alloc_xmm_vreg(RegClass::Float)
        } else {
            self.alloc_vreg()
        };
        self.val_to_vreg[v.index()] = Some(vr);
        vr
    }

    /// Return (or allocate) the Bank-1 `RegClass::Vec128` VReg for a 128-bit SIMD IR value.
    pub(super) fn vec128_vreg_of(&mut self, v: ValueId) -> VReg {
        if let Some(existing) = self.val_to_vec128_vreg[v.index()] {
            return existing;
        }
        let vr = self.alloc_xmm_vreg(RegClass::Vec128);
        self.val_to_vec128_vreg[v.index()] = Some(vr);
        vr
    }

    /// Ensure `v`'s low 64 bits are available in a Bank-0 `RegClass::Int` GPR VReg,
    /// inserting an explicit `MovFromXmm` if `v` lives in Bank 1 (`Float` or `Vec128`).
    pub(super) fn ensure_gpr_vreg(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        if let Some(vec_vr) = self.val_to_vec128_vreg[v.index()] {
            if let Some(existing_gpr) = self.val_to_vreg[v.index()]
                && self.vreg_classes[existing_gpr.0 as usize] == RegClass::Int
            {
                return existing_gpr;
            }
            let g = self.alloc_vreg();
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(g),
                xmm: XmmOperand::Virt(vec_vr),
                is_f32: false,
            });
            return g;
        }
        if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
            let f_vr = self.vreg_of(v);
            let g = self.alloc_vreg();
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(g),
                xmm: XmmOperand::Virt(f_vr),
                is_f32,
            });
            return g;
        }
        self.vreg_of(v)
    }

    /// Ensure `v`'s high 64 bits are available in a Bank-0 `RegClass::Int` GPR VReg,
    /// inserting `MovHiFromXmm` if `v` lives in Bank-1 `Vec128`, or zero-initializing if absent.
    pub(super) fn ensure_gpr_hi_vreg(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        if let Some(hi) = self.val_to_vreg_hi[v.index()] {
            return hi;
        }
        if let Some(vec_vr) = self.val_to_vec128_vreg[v.index()] {
            let g = self.alloc_vreg();
            let tmp = self.alloc_xmm_vreg(RegClass::Vec128);
            out.push(MInst::MovHiFromXmm {
                dst: Reg::Virt(g),
                xmm: XmmOperand::Virt(vec_vr),
                tmp: XmmOperand::Virt(tmp),
            });
            return g;
        }
        let z = self.alloc_vreg();
        self.remat_consts.insert(z, 0);
        out.push(MInst::MovImm {
            dst: Reg::Virt(z),
            imm: 0,
        });
        z
    }

    /// Ensure `v` is available in a Bank-1 `RegClass::Float` VReg (handling both native
    /// `TypeShape::Float` values and transparent `Adt(f32/f64)` GPR wrappers!).
    pub(super) fn ensure_float_vreg(
        &mut self,
        v: ValueId,
        is_f32: bool,
        out: &mut Vec<MInst>,
    ) -> VReg {
        if self.is_float_val(v) {
            return self.vreg_of(v);
        }
        let g = self.ensure_gpr_vreg(v, out);
        let f_vr = self.alloc_xmm_vreg(RegClass::Float);
        out.push(MInst::MovToXmm {
            xmm: XmmOperand::Virt(f_vr),
            src: Reg::Virt(g),
            is_f32,
        });
        f_vr
    }

    /// Ensure `v` is available in a Bank-1 `RegClass::Vec128` VReg, packing from GPR `(lo, hi)`
    /// via `MovToXmm` + `MovHiToXmm` (or `ZeroXmm` for constant zero) if not already in Bank 1.
    pub(super) fn ensure_vec128_vreg(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        if let Some(vec_vr) = self.val_to_vec128_vreg[v.index()] {
            return vec_vr;
        }
        let rec = self.func.inst(v);
        if rec.op == Opcode::Const
            && matches!(
                self.func.consts.get(rec.aux as usize),
                Some(ConstData::Scalar(0) | ConstData::ZeroSized)
            )
        {
            let z = self.alloc_xmm_vreg(RegClass::Vec128);
            out.push(MInst::ZeroXmm {
                dst: XmmOperand::Virt(z),
            });
            return z;
        }
        let lo_g = self.ensure_gpr_vreg(v, out);
        let lo_x = self.alloc_xmm_vreg(RegClass::Vec128);
        out.push(MInst::MovToXmm {
            xmm: XmmOperand::Virt(lo_x),
            src: Reg::Virt(lo_g),
            is_f32: false,
        });
        let has_hi = self.val_to_vreg_hi[v.index()].is_some()
            || self
                .func
                .types
                .size_align(self.func.ty(v))
                .is_some_and(|sa| sa.size > 8);
        if has_hi {
            let hi_g = self.ensure_gpr_hi_vreg(v, out);
            let dst = self.alloc_xmm_vreg(RegClass::Vec128);
            let tmp = self.alloc_xmm_vreg(RegClass::Vec128);
            out.push(MInst::MovHiToXmm {
                dst: XmmOperand::Virt(dst),
                lo: XmmOperand::Virt(lo_x),
                src: Reg::Virt(hi_g),
                tmp: XmmOperand::Virt(tmp),
            });
            dst
        } else {
            lo_x
        }
    }

    pub(super) fn ptr_is_narrow_written_slot(&self, mut ptr: ValueId) -> bool {
        if self.narrow_written_slots.is_empty() {
            return false;
        }
        for _ in 0..6 {
            let rec = self.func.inst(ptr);
            match rec.op {
                Opcode::SlotAddr => return self.narrow_written_slots.contains(&(rec.aux as usize)),
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => ptr = ValueId(rec.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(rec.a);
                }
                _ => return false,
            }
        }
        false
    }

    pub(super) fn is_128_int(&self, ty: kfrc_body::TyId) -> Option<bool> {
        match self.func.types.shape(ty) {
            TypeShape::Int { width, signed } if width.bits(64) == 128 => Some(*signed),
            _ => None,
        }
    }

    /// Match 64-bit `(lo >> k) | (hi << (64 - k))` (either operand order) for `1 <= k <= 63`,
    /// returning `(lo, hi, k)` for single-instruction `shrdq $k, hi, dst`.
    pub(super) fn match_shrd64_or(&self, a: ValueId, b: ValueId) -> Option<(ValueId, ValueId, u8)> {
        let try_pair = |shr_v: ValueId, shl_v: ValueId| -> Option<(ValueId, ValueId, u8)> {
            let sr = self.func.inst(shr_v);
            let sl = self.func.inst(shl_v);
            if sr.op != Opcode::BinOp || sl.op != Opcode::BinOp {
                return None;
            }
            let sr_op = decode_binop(sr.aux);
            let sl_op = decode_binop(sl.aux);
            if !matches!(sr_op, BinaryOp::Shr | BinaryOp::ShrUnchecked)
                || sr.is_signed()
                || !matches!(self.func.scalar_int_info(self.func.ty(shr_v)), Some((64, false)))
            {
                return None;
            }
            if !matches!(sl_op, BinaryOp::Shl | BinaryOp::ShlUnchecked)
                || !matches!(self.func.scalar_int_info(self.func.ty(shl_v)), Some((64, _)))
            {
                return None;
            }
            let k_r = self.const_i32(ValueId(sr.b))?;
            let k_l = self.const_i32(ValueId(sl.b))?;
            if (1..=63).contains(&k_r) && k_l == 64 - k_r {
                Some((ValueId(sr.a), ValueId(sl.a), k_r as u8))
            } else {
                None
            }
        };
        try_pair(a, b).or_else(|| try_pair(b, a))
    }

    pub(super) fn vreg_hi_or_zero(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        self.ensure_gpr_hi_vreg(v, out)
    }

    pub(super) fn emit_sext_from_bits(&mut self, src: VReg, src_bits: u8, out: &mut Vec<MInst>) -> VReg {
        if src_bits >= 64 {
            return src;
        }
        let shift = (64 - src_bits) as i32;
        let tmp = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Shl,
            dst: Reg::Virt(tmp),
            lhs: Reg::Virt(src),
            imm: shift,
            is_32: false,
        });
        let dst = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Sar,
            dst: Reg::Virt(dst),
            lhs: Reg::Virt(tmp),
            imm: shift,
            is_32: false,
        });
        dst
    }

    pub(super) fn emit_mask_bits(&mut self, src: VReg, bits: u8, out: &mut Vec<MInst>) -> VReg {
        if bits >= 64 {
            return src;
        }
        if bits == 32 {
            let dst = self.alloc_vreg();
            out.push(MInst::Mov32 {
                dst: Reg::Virt(dst),
                src: Reg::Virt(src),
            });
            return dst;
        }
        let dst = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::And,
            dst: Reg::Virt(dst),
            lhs: Reg::Virt(src),
            imm: ((1u64 << bits) - 1) as i32,
            is_32: true,
        });
        dst
    }

    pub(super) fn emit_canonicalize_bits_in_place(
        &mut self,
        reg: VReg,
        bits: u8,
        signed: bool,
        out: &mut Vec<MInst>,
    ) {
        if bits == 0 || bits >= 64 {
            return;
        }
        if signed {
            let shift = (64 - bits) as i32;
            out.push(MInst::AluRI {
                op: AluOp::Shl,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: shift,
                is_32: false,
            });
            out.push(MInst::AluRI {
                op: AluOp::Sar,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: shift,
                is_32: false,
            });
        } else if bits == 32 {
            out.push(MInst::Mov32 {
                dst: Reg::Virt(reg),
                src: Reg::Virt(reg),
            });
        } else {
            out.push(MInst::AluRI {
                op: AluOp::And,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: ((1u64 << bits) - 1) as i32,
                is_32: true,
            });
        }
    }

    pub(super) fn emit_canonicalize_narrow_in_place(
        &mut self,
        reg: VReg,
        ty: kfrc_body::TyId,
        out: &mut Vec<MInst>,
    ) {
        let Some((bits, signed)) = self.func.scalar_int_info(ty) else {
            return;
        };
        self.emit_canonicalize_bits_in_place(reg, bits, signed, out);
    }

    pub(super) fn emit_canonicalize_scalar_abi_in_place(
        &mut self,
        reg: VReg,
        scalar: ScalarAbi,
        fallback_ty: Option<kfrc_body::TyId>,
        out: &mut Vec<MInst>,
    ) {
        if scalar.is_float || scalar.bits == 0 || scalar.bits >= 64 {
            return;
        }
        let (bits, signed) = fallback_ty
            .and_then(|ty| self.func.scalar_int_info(ty))
            .filter(|&(tb, _)| tb == scalar.bits)
            .unwrap_or((
                scalar.bits,
                scalar.extension == kfrc_body::CastExtension::Sign,
            ));
        self.emit_canonicalize_bits_in_place(reg, bits, signed, out);
    }

    pub(super) fn float_bits_of_ty(&self, ty: kfrc_body::TyId) -> Option<bool> {
        match self.func.types.shape(ty) {
            TypeShape::Float { bits: 32 } => Some(true),
            TypeShape::Float { bits: 64 } => Some(false),
            _ => None,
        }
    }

    fn maybe_extend_outgoing_scalar(
        &mut self,
        raw: VReg,
        s: ScalarAbi,
        out: &mut Vec<MInst>,
    ) -> Reg {
        if !s.is_float && s.bits < 64 && s.extension != kfrc_body::CastExtension::None {
            let ext = self.alloc_vreg();
            out.push(MInst::Mov {
                dst: Reg::Virt(ext),
                src: Reg::Virt(raw),
            });
            self.emit_canonicalize_bits_in_place(
                ext,
                s.bits,
                s.extension == kfrc_body::CastExtension::Sign,
                out,
            );
            Reg::Virt(ext)
        } else {
            Reg::Virt(raw)
        }
    }

    /// Expand outgoing call arguments per SysV AMD64 psABI §3.2.3:
    /// - Keeps GPR register args (`<= 6`), Bank-1 XMM register args (`<= 8`), and overflow
    ///   `stack_args` strictly separated so `>8` floats never steal `%rdi..%r9` (L17 #2).
    /// - Enforces the all-or-nothing rule for 2-lane `ScalarPair` / `Cast` / `Pair` / 128-bit ints.
    pub(super) fn expand_call_args_abi(
        &mut self,
        raw_args: &[u32],
        abi: Option<&FunctionAbi>,
        out: &mut Vec<MInst>,
    ) -> ExpandedCallArgs {
        let mut gpr_args = Vec::with_capacity(SYSV_ARG_REGS.len());
        let mut xmm_args: Vec<(u8, XmmOperand)> = Vec::new();
        let mut stack_args: Vec<Reg> = Vec::new();
        let mut xmm_idx = 0u8;

        for (i, &raw) in raw_args.iter().enumerate() {
            let av = ValueId(raw);
            let mode = abi.and_then(|a| a.args.get(i).copied());
            if mode == Some(PassMode::Ignore)
                || (mode.is_none()
                    && self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_some_and(|sa| sa.size == 0))
            {
                continue;
            }
            match mode {
                Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: true,
                    bits,
                    ..
                })) => {
                    if xmm_idx < 8 {
                        let fv = self.ensure_float_vreg(av, bits == 32, out);
                        xmm_args.push((xmm_idx, XmmOperand::Virt(fv)));
                        xmm_idx += 1;
                    } else {
                        let g = self.ensure_gpr_vreg(av, out);
                        stack_args.push(Reg::Virt(g));
                    }
                }
                Some(PassMode::Vector { bytes: 16 }) => {
                    if xmm_idx < 8 {
                        let xv = self.ensure_vec128_vreg(av, out);
                        xmm_args.push((xmm_idx, XmmOperand::Virt(xv)));
                        xmm_idx += 1;
                    } else {
                        let lo = self.ensure_gpr_vreg(av, out);
                        let hi = self.ensure_gpr_hi_vreg(av, out);
                        stack_args.push(Reg::Virt(lo));
                        stack_args.push(Reg::Virt(hi));
                    }
                }
                Some(PassMode::Cast(cast)) => {
                    let mut need_gpr = 0usize;
                    let mut need_xmm = 0usize;
                    for lane in cast.lanes.into_iter().flatten() {
                        if lane.is_float {
                            need_xmm += 1;
                        } else {
                            need_gpr += 1;
                        }
                    }
                    let fits_regs = gpr_args.len() + need_gpr <= SYSV_ARG_REGS.len()
                        && usize::from(xmm_idx) + need_xmm <= 8;
                    if fits_regs {
                        if let Some(l0) = cast.lanes[0] {
                            if l0.is_float {
                                let fv = self.ensure_float_vreg(av, l0.bytes <= 4, out);
                                xmm_args.push((xmm_idx, XmmOperand::Virt(fv)));
                                xmm_idx += 1;
                            } else {
                                let g = self.ensure_gpr_vreg(av, out);
                                gpr_args.push(Reg::Virt(g));
                            }
                        }
                        if let Some(l1) = cast.lanes[1] {
                            let hi_g = self.ensure_gpr_hi_vreg(av, out);
                            if l1.is_float {
                                let fx = self.alloc_xmm_vreg(RegClass::Float);
                                out.push(MInst::MovToXmm {
                                    xmm: XmmOperand::Virt(fx),
                                    src: Reg::Virt(hi_g),
                                    is_f32: l1.bytes <= 4,
                                });
                                xmm_args.push((xmm_idx, XmmOperand::Virt(fx)));
                                xmm_idx += 1;
                            } else {
                                gpr_args.push(Reg::Virt(hi_g));
                            }
                        }
                    } else {
                        if cast.lanes[0].is_some() {
                            let lo = self.ensure_gpr_vreg(av, out);
                            stack_args.push(Reg::Virt(lo));
                        }
                        if cast.lanes[1].is_some() {
                            let hi = self.ensure_gpr_hi_vreg(av, out);
                            stack_args.push(Reg::Virt(hi));
                        }
                    }
                }
                Some(PassMode::ScalarPair(p)) => {
                    let need_xmm = usize::from(p[0].is_float) + usize::from(p[1].is_float);
                    let need_gpr = 2 - need_xmm;
                    let fits_regs = gpr_args.len() + need_gpr <= SYSV_ARG_REGS.len()
                        && usize::from(xmm_idx) + need_xmm <= 8;
                    if fits_regs {
                        if p[0].is_float {
                            let fv = self.ensure_float_vreg(av, p[0].bits == 32, out);
                            xmm_args.push((xmm_idx, XmmOperand::Virt(fv)));
                            xmm_idx += 1;
                        } else {
                            let lo = self.ensure_gpr_vreg(av, out);
                            let reg = self.maybe_extend_outgoing_scalar(lo, p[0], out);
                            gpr_args.push(reg);
                        }
                        let hi_g = self.ensure_gpr_hi_vreg(av, out);
                        if p[1].is_float {
                            let fx = self.alloc_xmm_vreg(RegClass::Float);
                            out.push(MInst::MovToXmm {
                                xmm: XmmOperand::Virt(fx),
                                src: Reg::Virt(hi_g),
                                is_f32: p[1].bits == 32,
                            });
                            xmm_args.push((xmm_idx, XmmOperand::Virt(fx)));
                            xmm_idx += 1;
                        } else {
                            let reg = self.maybe_extend_outgoing_scalar(hi_g, p[1], out);
                            gpr_args.push(reg);
                        }
                    } else {
                        let lo = self.ensure_gpr_vreg(av, out);
                        let reg0 = self.maybe_extend_outgoing_scalar(lo, p[0], out);
                        stack_args.push(reg0);
                        let hi = self.ensure_gpr_hi_vreg(av, out);
                        let reg1 = self.maybe_extend_outgoing_scalar(hi, p[1], out);
                        stack_args.push(reg1);
                    }
                }
                Some(PassMode::Direct) if self.is_128_int(self.func.ty(av)).is_some() => {
                    let lo = self.ensure_gpr_vreg(av, out);
                    let hi = self.ensure_gpr_hi_vreg(av, out);
                    if gpr_args.len() + 2 <= SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(lo));
                        gpr_args.push(Reg::Virt(hi));
                    } else {
                        stack_args.push(Reg::Virt(lo));
                        stack_args.push(Reg::Virt(hi));
                    }
                }
                Some(PassMode::Direct) => {
                    let g = self.ensure_gpr_vreg(av, out);
                    if gpr_args.len() < SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(g));
                    } else {
                        stack_args.push(Reg::Virt(g));
                    }
                }
                Some(PassMode::DirectScalar(
                    s @ ScalarAbi {
                        is_float: false,
                        bits: 1..=64,
                        ..
                    },
                )) => {
                    let g = self.ensure_gpr_vreg(av, out);
                    let reg = self.maybe_extend_outgoing_scalar(g, s, out);
                    if gpr_args.len() < SYSV_ARG_REGS.len() {
                        gpr_args.push(reg);
                    } else {
                        stack_args.push(reg);
                    }
                }
                Some(PassMode::Pair)
                | Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: false,
                    bits: 128,
                    ..
                })) => {
                    let lo = self.ensure_gpr_vreg(av, out);
                    let hi = self.ensure_gpr_hi_vreg(av, out);
                    if gpr_args.len() + 2 <= SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(lo));
                        gpr_args.push(Reg::Virt(hi));
                    } else {
                        stack_args.push(Reg::Virt(lo));
                        stack_args.push(Reg::Virt(hi));
                    }
                }
                _ => {
                    let lo = self.ensure_gpr_vreg(av, out);
                    let is_pair = self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_none_or(|sa| sa.size > 8)
                        && (self.val_to_vreg_hi[av.index()].is_some()
                            || self.val_to_vec128_vreg[av.index()].is_some());
                    if is_pair {
                        let hi = self.ensure_gpr_hi_vreg(av, out);
                        if gpr_args.len() + 2 <= SYSV_ARG_REGS.len() {
                            gpr_args.push(Reg::Virt(lo));
                            gpr_args.push(Reg::Virt(hi));
                        } else {
                            stack_args.push(Reg::Virt(lo));
                            stack_args.push(Reg::Virt(hi));
                        }
                    } else if gpr_args.len() < SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(lo));
                    } else {
                        stack_args.push(Reg::Virt(lo));
                    }
                }
            }
        }
        ExpandedCallArgs {
            gpr_args,
            xmm_args,
            stack_args,
            xmm_used: xmm_idx,
        }
    }
}
