use kfrc_cfg_regalloc::RegClass;

use super::*;

#[derive(Clone, Copy)]
pub(super) enum ArgLoc {
    Gpr(PReg),
    Xmm(u8, bool), // register and whether to transport just the low f32
    Stack,
}

/// One SysV assignment rule for entry bindings, entry moves and outgoing calls.
/// Dead parameters consume their ABI location just like live ones.
#[derive(Clone, Copy, Default)]
pub(super) struct ArgCursor {
    gpr: usize,
    xmm: u8,
    stack: u32,
}

impl ArgCursor {
    pub(super) fn stack_slot(&mut self, size: u32, align: u32) -> u32 {
        let offset = align_up(self.stack, align);
        self.stack = offset + size;
        offset
    }

    fn lane(&mut self, float: bool, f32: bool) -> ArgLoc {
        if float {
            if self.xmm < 8 {
                self.xmm += 1;
                return ArgLoc::Xmm(self.xmm - 1, f32);
            }
        } else if let Some(&r) = SYSV_ARG_REGS.get(self.gpr) {
            self.gpr += 1;
            return ArgLoc::Gpr(PReg::from_u8(r));
        }
        ArgLoc::Stack
    }

    fn assign(&mut self, mode: PassMode, wide_align: Option<u32>) -> [Option<ArgLoc>; 2] {
        let mut trial = *self;
        let wide_align = match mode {
            PassMode::DirectScalar(ScalarAbi { bits: 128, is_float: false, .. }) => Some(16),
            _ => wide_align,
        };
        let words = match mode {
            PassMode::Ignore | PassMode::IndirectOnStack => return [None; 2],
            PassMode::Vector { .. } => return [Some(self.lane(true, false)), None],
            PassMode::DirectScalar(s) if s.is_float => {
                return [Some(self.lane(true, s.bits == 32)), None];
            }
            // rustc expands Pair into independent scalars before placing them.
            PassMode::Pair => return [(); 2].map(|_| Some(self.lane(false, false))),
            PassMode::ScalarPair(pair) => {
                return pair.map(|s| Some(self.lane(s.is_float, s.bits == 32)));
            }
            PassMode::Cast(cast) => cast.lanes.map(|lane| {
                lane.map(|l| trial.lane(l.is_float, l.bytes <= 4))
            }),
            _ if wide_align.is_some() => [(); 2].map(|_| Some(trial.lane(false, false))),
            _ => return [Some(self.lane(false, false)), None],
        };
        // A single Cast or i128 must fit in its entirety. A failed trial
        // consumes no registers, including those of the other register class.
        if words.iter().any(|loc| matches!(loc, Some(ArgLoc::Stack))) {
            // SysV §3.2.3 requires a 16-byte boundary for a spilled i128,
            // even following an odd number of stack words.
            self.stack = align_up(self.stack, wide_align.unwrap_or(8));
            words.map(|lane| lane.map(|_| ArgLoc::Stack))
        } else {
            *self = trial;
            words
        }
    }
}

/// A scalar, cast or pair using at least one XMM return register has at
/// most one integer lane, in RAX regardless of its position in the value.
#[derive(Clone, Copy)]
pub(super) enum ReturnLane {
    Rax,
    Xmm(XmmReg, bool),
}

pub(super) fn float_return(mode: PassMode) -> Option<[Option<ReturnLane>; 2]> {
    let mut index = 0;
    let mut lane = |float: bool, is_f32| {
        if float {
            let reg = XmmReg(index);
            index += 1;
            ReturnLane::Xmm(reg, is_f32)
        } else {
            ReturnLane::Rax
        }
    };
    let lanes = match mode {
        PassMode::DirectScalar(s) => [Some(lane(s.is_float, s.bits == 32)), None],
        PassMode::ScalarPair(pair) => pair.map(|s| Some(lane(s.is_float, s.bits == 32))),
        PassMode::Cast(c) => c.lanes.map(|part| part.map(|l| lane(l.is_float, l.bytes <= 4))),
        _ => return None,
    };
    (index != 0).then_some(lanes)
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
    pub(super) varargs_al: Option<u8>,
    pub(super) has_wide_vec_arg: bool,
}

impl<'a> IselCtx<'a> {
    pub(super) fn assign_param(
        &self, args: &mut ArgCursor, mode: PassMode, param: ValueId,
    ) -> [Option<ArgLoc>; 2] {
        let wide = mode == PassMode::Direct && self.is_128_int(self.func.ty(param)).is_some();
        args.assign(mode, wide.then_some(16))
    }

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
        out.push(MInst::mov_imm(z, 0));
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
        self.move_to_float(g, is_f32, out)
    }

    pub(super) fn move_to_float(&mut self, g: VReg, is_f32: bool, out: &mut Vec<MInst>) -> VReg {
        let f_vr = self.alloc_xmm_vreg(RegClass::Float);
        out.push(MInst::MovToXmm {
            xmm: XmmOperand::Virt(f_vr),
            src: Reg::Virt(g),
            is_f32,
        });
        f_vr
    }

    /// Delay GPR unpacking until all ABI register copies have finished.
    pub(super) fn unpack_xmm_words(
        &mut self,
        scalars: Vec<(VReg, VReg, bool)>,
        vectors: Vec<(VReg, VReg, VReg)>,
        out: &mut Vec<MInst>,
    ) {
        for (dst, tmp_x, is_f32) in scalars {
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(dst),
                xmm: XmmOperand::Virt(tmp_x),
                is_f32,
            });
        }
        for (lo, hi, tmp_x) in vectors {
            let scratch = self.alloc_xmm_vreg(RegClass::Vec128);
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(lo),
                xmm: XmmOperand::Virt(tmp_x),
                is_f32: false,
            });
            out.push(MInst::MovHiFromXmm {
                dst: Reg::Virt(hi),
                xmm: XmmOperand::Virt(tmp_x),
                tmp: XmmOperand::Virt(scratch),
            });
        }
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

    pub(super) fn constant_reg(&mut self, imm: i64, out: &mut Vec<MInst>) -> VReg {
        let dst = self.alloc_vreg();
        self.remat_consts.insert(dst, imm);
        out.push(MInst::mov_imm(dst, imm));
        dst
    }

    pub(super) fn extend_int(&mut self, src: VReg, bits: u8, signed: bool, out: &mut Vec<MInst>) -> VReg {
        if signed {
            self.emit_sext_from_bits(src, bits, out)
        } else {
            self.emit_mask_bits(src, bits, out)
        }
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
        out.push(MInst::alu_imm64(AluOp::Shl, tmp, src, shift));
        let dst = self.alloc_vreg();
        out.push(MInst::alu_imm64(AluOp::Sar, dst, tmp, shift));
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
        out.push(MInst::alu_imm32(AluOp::And, dst, src, ((1u64 << bits) - 1) as i32));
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
            out.push(MInst::alu_imm64(AluOp::Shl, reg, reg, shift));
            out.push(MInst::alu_imm64(AluOp::Sar, reg, reg, shift));
        } else if bits == 32 {
            out.push(MInst::Mov32 {
                dst: Reg::Virt(reg),
                src: Reg::Virt(reg),
            });
        } else {
            out.push(MInst::alu_imm32(AluOp::And, reg, reg, ((1u64 << bits) - 1) as i32));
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
            out.push(MInst::mov(ext, raw));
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
        modes: &[PassMode],
        variadic: bool,
        out: &mut Vec<MInst>,
    ) -> ExpandedCallArgs {
        let mut gpr_args = Vec::with_capacity(SYSV_ARG_REGS.len());
        let mut xmm_args: Vec<(u8, XmmOperand)> = Vec::new();
        let mut stack_args: Vec<CallStackArg> = Vec::new();
        let mut regs = ArgCursor::default();
        for (i, &raw) in raw_args.iter().enumerate() {
            let av = ValueId(raw);
            let mode = modes.get(i).copied();
            let ty = self.func.ty(av);
            if mode == Some(PassMode::Ignore)
                || (mode.is_none() && self.func.types.size_align(ty).is_some_and(|sa| sa.size == 0))
            {
                continue;
            }
            // Unguided calls and indirect arguments use the physical value
            // width. A declared Direct only expands an actual i128.
            let wide_align = match mode {
                Some(PassMode::Direct) => self.is_128_int(ty).map(|_| 16),
                Some(PassMode::DirectScalar(s)) if s.is_float || (1..=64).contains(&s.bits) || s.bits == 128 => None,
                None | Some(PassMode::Indirect | PassMode::DirectScalar(_))
                    if self.func.types.size_align(ty).is_none_or(|sa| sa.size > 8)
                        && (self.val_to_vreg_hi[av.index()].is_some()
                            || self.vec_class_of_ty(ty) == Some(RegClass::Vec128)) =>
                {
                    Some(if self.is_128_int(ty).is_some() { 16 } else { 8 })
                }
                _ => None,
            };
            let mode = mode.unwrap_or(PassMode::Direct);
            let locations = regs.assign(mode, wide_align);
            if let PassMode::Vector { bytes } = mode {
                let val = XmmOperand::Virt(self.ensure_vec_vreg(av, u16::from(bytes) * 8, out));
                if let Some(ArgLoc::Xmm(index, _)) = locations[0] {
                    xmm_args.push((index, val));
                } else {
                    let align = u32::from(bytes).max(16);
                    self.max_local_slot_align = self.max_local_slot_align.max(align);
                    let offset = regs.stack_slot(bytes.into(), align);
                    stack_args.push(CallStackArg::Vec { val, offset, bytes });
                }
                continue;
            }
            if mode == PassMode::IndirectOnStack {
                let (size, align) = self.indirect_on_stack_layout(ty);
                self.max_local_slot_align = self.max_local_slot_align.max(align);
                let offset = regs.stack_slot(align_up(size, 8), align);
                let src_ptr = Reg::Virt(self.ensure_gpr_vreg(av, out));
                if size > 0 {
                    stack_args.push(CallStackArg::ByVal { src_ptr, offset, bytes: size });
                }
                continue;
            }

            for (word, loc) in locations.into_iter().enumerate() {
                let Some(loc) = loc else { continue };
                if let ArgLoc::Xmm(index, f32) = loc
                    && word == 0 && !matches!(mode, PassMode::ScalarPair(_))
                {
                    let reg = self.ensure_float_vreg(av, f32, out);
                    xmm_args.push((index, XmmOperand::Virt(reg)));
                    continue;
                }
                let raw = if word == 0 {
                    self.ensure_gpr_vreg(av, out)
                } else {
                    self.ensure_gpr_hi_vreg(av, out)
                };
                if let ArgLoc::Xmm(index, is_f32) = loc {
                    let xmm = XmmOperand::Virt(self.move_to_float(raw, is_f32, out));
                    xmm_args.push((index, xmm));
                    continue;
                }
                let val = match mode {
                    PassMode::ScalarPair(pair) => self.maybe_extend_outgoing_scalar(raw, pair[word], out),
                    PassMode::DirectScalar(s) if (1..=64).contains(&s.bits) => {
                        self.maybe_extend_outgoing_scalar(raw, s, out)
                    }
                    _ => Reg::Virt(raw),
                };
                if matches!(loc, ArgLoc::Gpr(_)) {
                    gpr_args.push(val);
                } else {
                    stack_args.push(CallStackArg::Gpr { val, offset: regs.stack_slot(8, 8) });
                }
            }
        }

        ExpandedCallArgs {
            gpr_args,
            xmm_args,
            stack_args,
            varargs_al: variadic.then_some(regs.xmm),
            has_wide_vec_arg: modes.iter().any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16)),
        }
    }
}
