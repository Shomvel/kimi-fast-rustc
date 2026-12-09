use kfrc_cfg_regalloc::RegClass;

use super::*;

pub(super) enum PairArgLoc {
    Gpr(PReg),
    Xmm(u8),
    Stack,
}

/// rustc expands a Pair into two independent scalar parameters before the
/// platform ABI assigns registers. This differs from a single i128 or Cast
/// aggregate, which must fit as a unit.
pub(super) fn pair_arg_locs(
    mode: PassMode,
    gpr: &mut usize,
    xmm: &mut u8,
) -> [(Option<ScalarAbi>, PairArgLoc); 2] {
    let scalars = match mode {
        PassMode::Pair => [None; 2],
        PassMode::ScalarPair(pair) => pair.map(Some),
        _ => unreachable!("expected pair ABI"),
    };
    scalars.map(|scalar| {
        let loc = if scalar.is_some_and(|s| s.is_float) {
            if *xmm < 8 {
                *xmm += 1;
                PairArgLoc::Xmm(*xmm - 1)
            } else {
                PairArgLoc::Stack
            }
        } else if let Some(&r) = SYSV_ARG_REGS.get(*gpr) {
            *gpr += 1;
            PairArgLoc::Gpr(PReg::from_u8(r))
        } else {
            PairArgLoc::Stack
        };
        (scalar, loc)
    })
}

/// Result of expanding call arguments according to the target ABI.
pub(super) struct ExpandedCallArgs {
    /// Register-passed GPR arguments (`<= 6`, mapped to `rdi, rsi, rdx, rcx, r8, r9`).
    pub(super) gpr_args: Vec<Reg>,
    /// Register-passed Bank-1 XMM/YMM/ZMM arguments (`<= 8`, mapped to `xmm0..xmm7`).
    pub(super) xmm_args: Vec<(u8, XmmOperand)>,
    /// Overflow / stack-only call arguments placed at `[rsp + offset]` in argument order.
    pub(super) stack_args: Vec<CallStackArg>,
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
    pub(super) fn vec_class_of_ty(&self, ty: kfrc_body::TyId) -> Option<RegClass> {
        match self.func.vec_width_bits(ty) {
            Some(128) => Some(RegClass::Vec128),
            Some(256) => Some(RegClass::Vec256),
            Some(512) => Some(RegClass::Vec512),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn is_vec_val(&self, v: ValueId) -> bool {
        self.vec_class_of_ty(self.func.ty(v)).is_some()
    }

    #[inline]
    pub(super) fn is_bank1_val(&self, v: ValueId) -> bool {
        self.is_float_val(v) || self.is_vec_val(v)
    }

    pub(super) fn indirect_on_stack_layout(&self, ptr_ty: kfrc_body::TyId) -> (u32, u32) {
        let pointee = match self.func.types.shape(ptr_ty) {
            TypeShape::PlaceAddress { pointee }
            | TypeShape::RawPointer { pointee, .. }
            | TypeShape::Reference { pointee, .. } => Some(*pointee),
            _ => None,
        };
        if let Some(pty) = pointee
            && let Some(sa) = self.func.types.size_align(pty)
        {
            return (
                sa.size.min(u64::from(u32::MAX)) as u32,
                (sa.align as u32).max(8),
            );
        }
        (8, 8)
    }

    /// Return (or allocate) the primary `VReg` for IR value `v`:
    /// - `TypeShape::Float` -> Bank-1 `RegClass::Float`.
    /// - `TypeShape::Simd` (128/256/512-bit) -> Bank-1 `Vec128`/`Vec256`/`Vec512`.
    /// - All other scalar/pointer/GPR values -> Bank-0 `RegClass::Int`.
    pub(super) fn vreg_of(&mut self, v: ValueId) -> VReg {
        if let Some(existing) = self.val_to_vreg[v.index()] {
            return existing;
        }
        let ty = self.func.ty(v);
        let vr = if self.float_bits_of_ty(ty).is_some() {
            self.alloc_xmm_vreg(RegClass::Float)
        } else if let Some(cls) = self.vec_class_of_ty(ty) {
            self.alloc_xmm_vreg(cls)
        } else {
            self.alloc_vreg()
        };
        self.val_to_vreg[v.index()] = Some(vr);
        vr
    }

    /// Ensure `v`'s low 64 bits are available in a Bank-0 `RegClass::Int` GPR VReg,
    /// inserting an explicit `MovFromXmm` if `v` lives in Bank 1 (`Float` or `Vec*`).
    pub(super) fn ensure_gpr_vreg(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        let vr = self.vreg_of(v);
        let cls = self.vreg_classes[vr.0 as usize];
        if cls == RegClass::Int {
            return vr;
        }
        let is_f32 = self.float_bits_of_ty(self.func.ty(v)).unwrap_or(false);
        let g = self.alloc_vreg();
        out.push(MInst::MovFromXmm {
            dst: Reg::Virt(g),
            xmm: XmmOperand::Virt(vr),
            is_f32,
        });
        g
    }

    /// Ensure `v`'s high 64 bits are available in a Bank-0 `RegClass::Int` GPR VReg,
    /// inserting `MovHiFromXmm` if `v` lives in Bank-1 `Vec128`, or zero-initializing if absent.
    pub(super) fn ensure_gpr_hi_vreg(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        if let Some(hi) = self.val_to_vreg_hi[v.index()] {
            return hi;
        }
        if let Some(vr) = self.val_to_vreg[v.index()]
            && self.vreg_classes[vr.0 as usize] == RegClass::Vec128
        {
            let g = self.alloc_vreg();
            let tmp = self.alloc_xmm_vreg(RegClass::Vec128);
            out.push(MInst::MovHiFromXmm {
                dst: Reg::Virt(g),
                xmm: XmmOperand::Virt(vr),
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

    /// Ensure `v` is available in a Bank-1 vector VReg of width `bits` (`128 | 256 | 512`),
    /// packing from Bank-0 GPR `(lo, hi)` for 128-bit `u128`/pair inputs or emitting zero.
    pub(super) fn ensure_vec_vreg(
        &mut self,
        v: ValueId,
        bits: u16,
        out: &mut Vec<MInst>,
    ) -> VReg {
        if self.vec_class_of_ty(self.func.ty(v)).is_some() {
            return self.vreg_of(v);
        }
        if let Some(vr) = self.val_to_vreg[v.index()]
            && self.vreg_classes[vr.0 as usize].is_bank1()
        {
            return vr;
        }
        let cls = match bits {
            512 => RegClass::Vec512,
            256 => RegClass::Vec256,
            _ => RegClass::Vec128,
        };
        let rec = self.func.inst(v);
        if rec.op == Opcode::Const
            && matches!(
                self.func.consts.get(rec.aux as usize),
                Some(ConstData::VecZero | ConstData::Scalar(0) | ConstData::ZeroSized)
            )
        {
            let z = self.alloc_xmm_vreg(cls);
            match cls {
                RegClass::Vec256 => out.push(MInst::ZeroVecWide {
                    dst: XmmOperand::Virt(z),
                    is_512: false,
                }),
                RegClass::Vec512 => out.push(MInst::ZeroVecWide {
                    dst: XmmOperand::Virt(z),
                    is_512: true,
                }),
                _ => out.push(MInst::ZeroXmm {
                    dst: XmmOperand::Virt(z),
                }),
            }
            return z;
        }
        let lo_g = self.ensure_gpr_vreg(v, out);
        let lo_x = self.alloc_xmm_vreg(cls);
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
        if bits == 128 && has_hi {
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
        if matches!(src_bits, 8 | 16 | 32) {
            let dst = self.alloc_vreg();
            out.push(MInst::Movsx {
                dst: Reg::Virt(dst),
                src: Reg::Virt(src),
                src_bits,
            });
            return dst;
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
            if matches!(bits, 8 | 16 | 32) {
                out.push(MInst::Movsx {
                    dst: Reg::Virt(reg),
                    src: Reg::Virt(reg),
                    src_bits: bits,
                });
                return;
            }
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
    /// - Keeps GPR register args (`<= 6`), Bank-1 XMM/YMM/ZMM register args (`<= 8`), and
    ///   aligned `CallStackArg`s strictly separated so `>8` vectors/floats never steal `%rdi..%r9`.
    /// - Propagates >16B stack-arg alignment to `self.max_local_slot_align` (L44).
    /// - Allocates scalar-pair lanes independently; whole `Cast` arguments and i128 require a fit.
    pub(super) fn expand_call_args_abi(
        &mut self,
        raw_args: &[u32],
        abi: Option<&FunctionAbi>,
        out: &mut Vec<MInst>,
    ) -> ExpandedCallArgs {
        let mut gpr_args = Vec::with_capacity(SYSV_ARG_REGS.len());
        let mut xmm_args: Vec<(u8, XmmOperand)> = Vec::new();
        let mut stack_args: Vec<CallStackArg> = Vec::new();
        let mut xmm_idx = 0u8;
        let mut stack_off = 0u32;

        let push_stack_gpr = |stack_args: &mut Vec<CallStackArg>, stack_off: &mut u32, val: Reg| {
            *stack_off = align_up(*stack_off, 8);
            stack_args.push(CallStackArg::Gpr {
                val,
                offset: *stack_off,
            });
            *stack_off += 8;
        };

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
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(g));
                    }
                }
                Some(PassMode::Vector { bytes }) => {
                    let bits = u16::from(bytes) * 8;
                    let xv = self.ensure_vec_vreg(av, bits, out);
                    if xmm_idx < 8 {
                        xmm_args.push((xmm_idx, XmmOperand::Virt(xv)));
                        xmm_idx += 1;
                    } else {
                        let align = u32::from(bytes).max(16);
                        stack_off = align_up(stack_off, align);
                        self.max_local_slot_align = self.max_local_slot_align.max(align);
                        stack_args.push(CallStackArg::Vec {
                            val: XmmOperand::Virt(xv),
                            offset: stack_off,
                            bytes,
                        });
                        stack_off += u32::from(bytes);
                    }
                }
                Some(PassMode::IndirectOnStack) => {
                    let (size, align) = self.indirect_on_stack_layout(self.func.ty(av));
                    stack_off = align_up(stack_off, align);
                    self.max_local_slot_align = self.max_local_slot_align.max(align);
                    let ptr_g = self.ensure_gpr_vreg(av, out);
                    if size > 0 {
                        stack_args.push(CallStackArg::ByVal {
                            src_ptr: Reg::Virt(ptr_g),
                            offset: stack_off,
                            bytes: size,
                        });
                    }
                    stack_off += align_up(size, 8);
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
                            push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(lo));
                        }
                        if cast.lanes[1].is_some() {
                            let hi = self.ensure_gpr_hi_vreg(av, out);
                            push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(hi));
                        }
                    }
                }
                Some(pair @ (PassMode::Pair | PassMode::ScalarPair(_))) => {
                    let mut gp = gpr_args.len();
                    let locations = pair_arg_locs(pair, &mut gp, &mut xmm_idx);
                    for (word, (scalar, loc)) in locations.into_iter().enumerate() {
                        let raw = if word == 0 {
                            self.ensure_gpr_vreg(av, out)
                        } else {
                            self.ensure_gpr_hi_vreg(av, out)
                        };
                        match loc {
                            PairArgLoc::Xmm(index) => {
                                let fx = self.alloc_xmm_vreg(RegClass::Float);
                                out.push(MInst::MovToXmm {
                                    xmm: XmmOperand::Virt(fx),
                                    src: Reg::Virt(raw),
                                    is_f32: scalar.is_some_and(|s| s.bits == 32),
                                });
                                xmm_args.push((index, XmmOperand::Virt(fx)));
                            }
                            PairArgLoc::Gpr(_) | PairArgLoc::Stack => {
                                let reg = scalar.map_or(Reg::Virt(raw), |s| {
                                    self.maybe_extend_outgoing_scalar(raw, s, out)
                                });
                                match loc {
                                    PairArgLoc::Gpr(_) => gpr_args.push(reg),
                                    _ => push_stack_gpr(&mut stack_args, &mut stack_off, reg),
                                }
                            }
                        }
                    }
                }
                Some(PassMode::Direct) if self.is_128_int(self.func.ty(av)).is_some() => {
                    let lo = self.ensure_gpr_vreg(av, out);
                    let hi = self.ensure_gpr_hi_vreg(av, out);
                    if gpr_args.len() + 2 <= SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(lo));
                        gpr_args.push(Reg::Virt(hi));
                    } else {
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(lo));
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(hi));
                    }
                }
                Some(PassMode::Direct) => {
                    let g = self.ensure_gpr_vreg(av, out);
                    if gpr_args.len() < SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(g));
                    } else {
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(g));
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
                        push_stack_gpr(&mut stack_args, &mut stack_off, reg);
                    }
                }
                Some(PassMode::DirectScalar(ScalarAbi {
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
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(lo));
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(hi));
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
                            || self.vec_class_of_ty(self.func.ty(av)) == Some(RegClass::Vec128));
                    if is_pair {
                        let hi = self.ensure_gpr_hi_vreg(av, out);
                        if gpr_args.len() + 2 <= SYSV_ARG_REGS.len() {
                            gpr_args.push(Reg::Virt(lo));
                            gpr_args.push(Reg::Virt(hi));
                        } else {
                            push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(lo));
                            push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(hi));
                        }
                    } else if gpr_args.len() < SYSV_ARG_REGS.len() {
                        gpr_args.push(Reg::Virt(lo));
                    } else {
                        push_stack_gpr(&mut stack_args, &mut stack_off, Reg::Virt(lo));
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
