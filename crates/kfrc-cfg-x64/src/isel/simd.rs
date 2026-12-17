use super::*;

/// SIMD has at most one operand outside the three vector registers.
enum Extra {
    None,
    Memory(MemOp),
    Mask(Reg),
    Xmm0(XmmOperand),
}

impl<'a> IselCtx<'a> {
    /// Emit a comparison (`CmpMI`, `CmpRM`, `CmpRI`, or `CmpRR`), folding a single-use
    /// same-block 4B/8B `Load` directly into the memory operand whenever eligible!
    pub(super) fn emit_cmp(
        &mut self,
        cmp_v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let crec = self.func.inst(cmp_v);
        let lhs_id = ValueId(crec.a);
        let rhs_id = ValueId(crec.b);
        let is_32 = self.is_32_cmp(self.func.ty(lhs_id), crec.is_signed());
        if let Some((load_v, mem_is_lhs)) = fused_load {
            let lrec = self.func.inst(load_v);
            let mem = self.select_mem_op(ValueId(lrec.a), lrec.aux as i32);
            let bytes = match self.func.scalar_int_info(self.func.ty(load_v)) {
                Some((1, _)) => 1,
                Some((bits, _)) => bits / 8,
                None => {
                    self.func
                        .types
                        .size_align(self.func.ty(load_v))
                        .unwrap()
                        .size as u8
                }
            };
            if mem_is_lhs {
                if let Some(imm) = self.const_i32(rhs_id) {
                    out.push(MInst::CmpMI { mem, imm, bytes });
                } else {
                    let rhs = self.vreg_of(rhs_id);
                    out.push(MInst::CmpRM {
                        reg: Reg::Virt(rhs),
                        mem,
                        mem_is_lhs: true,
                        bytes,
                    });
                }
            } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_cmp_mem_zero")
                && matches!(decode_binop(crec.aux), BinaryOp::Eq | BinaryOp::Ne)
                && let Some(imm) = self.const_i32(lhs_id)
            {
                out.push(MInst::CmpMI { mem, imm, bytes });
            } else {
                let lhs = self.vreg_of(lhs_id);
                out.push(MInst::CmpRM {
                    reg: Reg::Virt(lhs),
                    mem,
                    mem_is_lhs: false,
                    bytes,
                });
            }
            return;
        }
        let lhs = self.vreg_of(lhs_id);
        if let Some(imm) = self.const_i32(rhs_id) {
            out.push(MInst::CmpRI {
                lhs: Reg::Virt(lhs),
                imm,
                is_32,
            });
        } else {
            let rhs = self.vreg_of(rhs_id);
            out.push(MInst::CmpRR {
                lhs: Reg::Virt(lhs),
                rhs: Reg::Virt(rhs),
                is_32,
            });
        }
    }

    /// Lower `Select(Cmp(a, b), t, e)` directly into `Cmp(a, b) + CMov(cc, t, e)` without
    /// materializing the intermediate boolean (`setcc` + `test`)!
    pub(super) fn lower_fused_select(
        &mut self,
        sel_v: ValueId,
        cmp_v: ValueId,
        invert: bool,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let srec = self.func.inst(sel_v);
        let crec = self.func.inst(cmp_v);
        let base_cc = binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap();
        let cc = if invert { base_cc.invert() } else { base_cc };
        let dst = self.vreg_of(sel_v);
        let t_id = ValueId(srec.a);
        let e_id = ValueId(srec.b);
        let is_pair = self.val_to_vreg_hi[srec.a as usize].is_some()
            || self.val_to_vreg_hi[srec.b as usize].is_some()
            || self.vec_class_of_ty(self.func.ty(t_id)) == Some(RegClass::Vec128)
            || self.vec_class_of_ty(self.func.ty(e_id)) == Some(RegClass::Vec128);
        if !is_pair && let (Some(tc), Some(ec)) = (self.const_i32(t_id), self.const_i32(e_id)) {
            if tc == 1 && ec == 0 {
                self.emit_cmp(cmp_v, fused_load, out);
                out.push(MInst::setcc(dst, cc));
                return;
            }
            if tc == 0 && ec == 1 {
                self.emit_cmp(cmp_v, fused_load, out);
                out.push(MInst::setcc(dst, cc.invert()));
                return;
            }
        }
        let t = self.ensure_gpr_vreg(t_id, out);
        let e = self.ensure_gpr_vreg(e_id, out);
        let is_32_val = !is_pair
            && (matches!(
                self.func.scalar_int_info(self.func.ty(sel_v)),
                Some((32, _))
            ) || matches!(
                self.func.scalar_int_info(self.func.ty(sel_v)),
                Some((bits, false)) if bits <= 32
            ));
        self.emit_cmp(cmp_v, fused_load, out);
        out.push(MInst::CMov {
            dst: Reg::Virt(dst),
            cc,
            src: Reg::Virt(t),
            fallback: Reg::Virt(e),
            is_32: is_32_val,
        });
        if is_pair {
            let t_hi = self.ensure_gpr_hi_vreg(t_id, out);
            let e_hi = self.ensure_gpr_hi_vreg(e_id, out);
            let d_hi = self.val_to_vreg_hi[sel_v.index()].unwrap_or_else(|| {
                let h = self.alloc_vreg();
                self.val_to_vreg_hi[sel_v.index()] = Some(h);
                h
            });
            self.emit_cmp(cmp_v, None, out);
            out.push(MInst::cmov64(d_hi, cc, t_hi, e_hi));
        }
    }

    pub(super) fn is_32_alu(&self, ty: kfrc_body::TyId, alu: AluOp) -> bool {
        match self.func.scalar_int_info(ty) {
            Some((32, _)) => true,
            Some((bits, false)) if bits <= 32 => alu != AluOp::Sar,
            _ => false,
        }
    }

    pub(super) fn is_32_cmp(&self, ty: kfrc_body::TyId, signed_cmp: bool) -> bool {
        match self.func.scalar_int_info(ty) {
            Some((32, _)) => true,
            Some((bits, false)) if bits <= 32 && !signed_cmp => true,
            _ => false,
        }
    }

    /// Addressing-mode folding: delegates to `match_dag::resolve_mem_addr` (single source of
    /// truth shared with the reverse-RPO DAG matcher), folding `SlotAddr`, `FieldAddr`, `Copy`,
    /// `PtrToPtr`/`Transmute`, `IndexAddr`, and complex SIB `Add(base, Shl/Mul(idx, scale))`
    /// directly into native x86-64 `[base + idx*scale + disp]` memory operands!
    pub(super) fn select_mem_op(&mut self, addr: ValueId, extra_disp: i32) -> MemOp {
        let resolved =
            super::match_dag::resolve_mem_addr(self.func, &self.slot_offsets, addr, extra_disp);
        self.materialize_mem_addr(resolved)
    }

    /// Branchless Bank-1 vector select (`cond != 0 ? t : e`) for `Vec128`/`Vec256`/`Vec512`:
    /// computes `vmask = broadcast_i64(-(cond != 0))` and `((t ^ e) & vmask) ^ e`.
    pub(super) fn lower_vec_select(
        &mut self,
        v: ValueId,
        cls: RegClass,
        c: VReg,
        is_32_cmp: bool,
        t_id: ValueId,
        e_id: ValueId,
        out: &mut Vec<MInst>,
    ) {
        let bits = match cls {
            RegClass::Vec512 => 512u16,
            RegClass::Vec256 => 256u16,
            _ => 128u16,
        };
        let dst_x = self.vreg_of(v);
        let t_x = self.ensure_vec_vreg(t_id, bits, out);
        let e_x = self.ensure_vec_vreg(e_id, bits, out);
        let cond_bit = self.alloc_vreg();
        let mask_g = self.alloc_vreg();
        out.push(MInst::CmpRI {
            lhs: Reg::Virt(c),
            imm: 0,
            is_32: is_32_cmp,
        });
        out.push(MInst::setcc(cond_bit, CondCode::Ne));
        out.push(MInst::UnaryNeg {
            dst: Reg::Virt(mask_g),
            src: Reg::Virt(cond_bit),
            is_32: false,
        });
        let mask_lo = (cls == RegClass::Vec128).then(|| self.alloc_xmm_vreg(cls));
        let vmask = self.alloc_xmm_vreg(cls);
        let diff = self.alloc_xmm_vreg(cls);
        let masked = self.alloc_xmm_vreg(cls);
        if let Some(lo) = mask_lo {
            out.push(MInst::MovToXmm {
                xmm: XmmOperand::Virt(lo),
                src: Reg::Virt(mask_g),
                is_f32: false,
            });
            out.push(self.vector_op(cls, Simd128Op::Splat64, vmask, lo, lo, Extra::None));
        } else {
            out.push(MInst::BroadcastVecWide {
                dst: XmmOperand::Virt(vmask),
                src: Reg::Virt(mask_g),
                elem_bytes: 8,
                is_512: cls == RegClass::Vec512,
            });
        }
        let mut binary = |op, dst, lhs, rhs| {
            out.push(self.vector_op(cls, op, dst, lhs, rhs, Extra::None));
        };
        binary(Simd128Op::BitXor, diff, t_x, e_x);
        binary(Simd128Op::BitAnd, masked, diff, vmask);
        binary(Simd128Op::BitXor, dst_x, masked, e_x);
    }

    /// Allocate scratch only after all inputs have been materialized. Unary
    /// operations use lhs for the otherwise unused right-hand register.
    fn vector_op(
        &mut self,
        cls: RegClass,
        op: Simd128Op,
        dst: VReg,
        lhs: VReg,
        rhs: VReg,
        extra: Extra,
    ) -> MInst {
        let (rhs_mem, bitmask_dst, aux_xmm0) = match extra {
            Extra::None => (None, None, None),
            Extra::Mask(mask) => (None, Some(mask), None),
            Extra::Memory(mem) => (Some(mem), None, None),
            Extra::Xmm0(src) => (None, None, Some(src)),
        };
        let (dst, lhs, rhs) = (
            XmmOperand::Virt(dst),
            XmmOperand::Virt(lhs),
            XmmOperand::Virt(rhs),
        );
        let mut temp = || XmmOperand::Virt(self.alloc_xmm_vreg(cls));
        if cls == RegClass::Vec128 {
            debug_assert!(rhs_mem.is_none());
            let count = crate::mir::simd128_scratch(op);
            MInst::Simd128Xmm {
                op,
                dst,
                lhs,
                rhs,
                bitmask_dst,
                tmp1: (count > 0).then(&mut temp),
                tmp2: (count > 1).then(temp),
                aux_xmm0,
            }
        } else {
            debug_assert!(aux_xmm0.is_none());
            MInst::SimdWideXmm {
                op,
                dst,
                lhs,
                rhs,
                rhs_mem,
                bitmask_dst,
                is_512: cls == RegClass::Vec512,
                tmp: matches!(op, Simd128Op::CmpGtU8 | Simd128Op::CmpLtU8).then(temp),
            }
        }
    }

    /// Unified SSA SIMD lowering for `VecUnary`, `VecBinOp`, and `VecOp3` across
    /// 128-bit (`Simd128Xmm`), 256-bit (`SimdWideXmm`/`BroadcastVecWide`), and 512-bit widths!
    pub(super) fn lower_vec_op(
        &mut self,
        v: ValueId,
        rec: kfrc_cfg_ir::ir::InstRec,
        fused_vec_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let sop = decode_simd128(rec.aux);
        let (a_id, b_id_opt, c_id_opt) = match rec.op {
            Opcode::VecUnary => (ValueId(rec.a), None, None),
            Opcode::VecBinOp => (ValueId(rec.a), Some(ValueId(rec.b)), None),
            Opcode::VecOp3 => {
                let ops = self.func.extra_slice(rec.a, rec.b);
                (
                    ValueId(ops[0]),
                    ops.get(1).map(|&r| ValueId(r)),
                    ops.get(2).map(|&r| ValueId(r)),
                )
            }
            _ => unreachable!("lower_vec_op called on non-vector opcode {:?}", rec.op),
        };
        let width_bits = if sop.is_scalar_result() || matches!(sop, Simd128Op::Extract128(_)) {
            self.func.vec_width_bits(self.func.ty(a_id)).unwrap_or(128)
        } else {
            self.func.vec_width_bits(self.func.ty(v)).unwrap_or(128)
        };

        if sop == Simd128Op::ScalarToVecZero {
            let dst_x = self.vreg_of(v);
            let src_ty = self.func.ty(a_id);
            if let TypeShape::Float { bits } = self.func.types.shape(src_ty) {
                let is_f32 = *bits == 32;
                let src_x = self.ensure_float_vreg(a_id, is_f32, out);
                let sh = if is_f32 { 12u8 } else { 8u8 };
                let tmp_x = self.alloc_xmm_vreg(RegClass::Vec128);
                let mut shift = |op, dst, src| {
                    out.push(self.vector_op(RegClass::Vec128, op, dst, src, src, Extra::None));
                };
                shift(Simd128Op::Pslldq(sh), tmp_x, src_x);
                shift(Simd128Op::Psrldq(sh), dst_x, tmp_x);
            } else {
                let src_bytes = kfrc_cfg_ir::summary::mem_access_bytes(self.func, src_ty);
                let raw_g = self.ensure_gpr_vreg(a_id, out);
                let clean_g = if src_bytes == 1 || src_bytes == 2 {
                    let mg = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(mg),
                        lhs: Reg::Virt(raw_g),
                        imm: if src_bytes == 1 { 0xff } else { 0xffff },
                        is_32: true,
                    });
                    mg
                } else {
                    raw_g
                };
                out.push(MInst::MovToXmm {
                    xmm: XmmOperand::Virt(dst_x),
                    src: Reg::Virt(clean_g),
                    is_f32: src_bytes <= 4,
                });
            }
            return;
        }
        if sop == Simd128Op::ExtractLane0 {
            let dst_ty = self.func.ty(v);
            let src_x = self.ensure_vec_vreg(a_id, width_bits, out);
            if matches!(self.func.types.shape(dst_ty), TypeShape::Float { .. }) {
                let dst_x = self.vreg_of(v);
                out.push(MInst::MovXmm {
                    dst: XmmOperand::Virt(dst_x),
                    src: XmmOperand::Virt(src_x),
                });
            } else {
                let dst_bytes = kfrc_cfg_ir::summary::mem_access_bytes(self.func, dst_ty);
                let dst_g = self.vreg_of(v);
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(dst_g),
                    xmm: XmmOperand::Virt(src_x),
                    is_f32: dst_bytes <= 4,
                });
                // MOVD already zero-extends u32. Narrow signed lanes need
                // the same representation as scalar loads and switch keys.
                let signed = matches!(self.func.scalar_int_info(dst_ty), Some((_, true)));
                if dst_bytes < 4 || (dst_bytes == 4 && signed) {
                    self.emit_canonicalize_bits_in_place(dst_g, (dst_bytes * 8) as u8, signed, out);
                }
            }
            return;
        }

        let cls = match width_bits {
            0..=128 => RegClass::Vec128,
            512 => RegClass::Vec512,
            _ => RegClass::Vec256,
        };
        if sop.is_bitmask() {
            let lhs = self.ensure_vec_vreg(a_id, width_bits.max(128), out);
            let dst = Reg::Virt(self.vreg_of(v));
            out.push(self.vector_op(cls, sop, lhs, lhs, lhs, Extra::Mask(dst)));
            return;
        }
        let dst = self.vreg_of(v);
        if let Some(bits) = sop.splat_bits() {
            let dst = XmmOperand::Virt(dst);
            let is_512 = cls == RegClass::Vec512;
            if self.const_i32(a_id) == Some(0) {
                out.push(if cls == RegClass::Vec128 {
                    MInst::ZeroXmm { dst }
                } else {
                    MInst::ZeroVecWide { dst, is_512 }
                });
                return;
            }
            if cls != RegClass::Vec128 {
                let src = Reg::Virt(self.ensure_gpr_vreg(a_id, out));
                out.push(MInst::BroadcastVecWide {
                    dst,
                    src,
                    elem_bytes: bits / 8,
                    is_512,
                });
                return;
            }
        }
        if cls == RegClass::Vec128 {
            let lhs_x = if sop.splat_bits().is_some() {
                let a_g = self.ensure_gpr_vreg(a_id, out);
                let lx = self.alloc_xmm_vreg(RegClass::Vec128);
                out.push(MInst::MovToXmm {
                    xmm: XmmOperand::Virt(lx),
                    src: Reg::Virt(a_g),
                    is_f32: false,
                });
                lx
            } else {
                self.ensure_vec_vreg(a_id, 128, out)
            };
            let rhs_x = if let Some(b_id) = b_id_opt {
                if sop.is_shift_i32() {
                    let b_g = self.ensure_gpr_vreg(b_id, out);
                    let rx = self.alloc_xmm_vreg(RegClass::Vec128);
                    out.push(MInst::MovToXmm {
                        xmm: XmmOperand::Virt(rx),
                        src: Reg::Virt(b_g),
                        is_f32: true,
                    });
                    rx
                } else {
                    self.ensure_vec_vreg(b_id, 128, out)
                }
            } else {
                lhs_x
            };
            let extra = if sop == Simd128Op::Sha256Rnds2
                && let Some(c_id) = c_id_opt
            {
                Extra::Xmm0(XmmOperand::Virt(self.ensure_vec_vreg(c_id, 128, out)))
            } else {
                Extra::None
            };
            out.push(self.vector_op(cls, sop, dst, lhs_x, rhs_x, extra));
            return;
        }

        // Lane insert and widening read a narrower source. Only ordinary
        // binary ops may use the load selected for the memory operand.
        let (cls, lhs, rhs, extra) = if matches!(sop, Simd128Op::Insert128(_)) {
            let lhs = self.ensure_vec_vreg(a_id, 256, out);
            let rhs = b_id_opt.map_or(lhs, |r| self.ensure_vec_vreg(r, 128, out));
            (RegClass::Vec256, lhs, rhs, Extra::None)
        } else if sop.is_unary() {
            let bits = match sop {
                Simd128Op::ZeroExt128To256 | Simd128Op::Broadcast128 => 128,
                _ => width_bits,
            };
            let lhs = self.ensure_vec_vreg(a_id, bits, out);
            (cls, lhs, lhs, Extra::None)
        } else if let Some((load_v, swapped)) = fused_vec_load {
            let rec = self.func.inst(load_v);
            let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
            let reg = if swapped {
                b_id_opt.unwrap_or(a_id)
            } else {
                a_id
            };
            let lhs = self.ensure_vec_vreg(reg, width_bits, out);
            (cls, lhs, lhs, Extra::Memory(mem))
        } else {
            let lhs = self.ensure_vec_vreg(a_id, width_bits, out);
            let rhs = b_id_opt.map_or(lhs, |r| self.ensure_vec_vreg(r, width_bits, out));
            (cls, lhs, rhs, Extra::None)
        };
        out.push(self.vector_op(cls, sop, dst, lhs, rhs, extra));
    }

    pub(super) fn const_i32(&self, mut v: ValueId) -> Option<i32> {
        for _ in 0..4 {
            if let kfrc_cfg_ir::ir::ValueFact::Const(c) = self.func.fact(v) {
                return i32::try_from(c as i64).ok();
            }
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize] {
                        return i32::try_from(c as i64).ok();
                    }
                    return None;
                }
                Opcode::Copy => {
                    v = ValueId(rec.a);
                }
                _ => return None,
            }
        }
        None
    }

    pub(super) fn const_u64(&self, mut v: ValueId) -> Option<u64> {
        for _ in 0..4 {
            if let kfrc_cfg_ir::ir::ValueFact::Const(c) = self.func.fact(v) {
                return Some(c);
            }
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize]
                        && self.is_128_int(self.func.ty(v)).is_none()
                    {
                        return Some(c as u64);
                    }
                    return None;
                }
                Opcode::Copy => {
                    v = ValueId(rec.a);
                }
                _ => return None,
            }
        }
        None
    }

    pub(super) fn const_u128(&self, mut v: ValueId) -> Option<u128> {
        for _ in 0..4 {
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize] {
                        return Some(c);
                    }
                    return None;
                }
                Opcode::Copy => {
                    v = ValueId(rec.a);
                }
                _ => {
                    if self.is_128_int(self.func.ty(v)).is_none()
                        && let kfrc_cfg_ir::ir::ValueFact::Const(c) = self.func.fact(v)
                    {
                        return Some(u128::from(c));
                    }
                    return None;
                }
            }
        }
        None
    }
}
