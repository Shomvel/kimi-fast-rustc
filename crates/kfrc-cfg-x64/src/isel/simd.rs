use super::*;

/// Choose a reciprocal whose product fits one register. For 0 <= x <= max,
/// x * ceil(2^s / d) / 2^s overestimates x/d by at most x*(d-1)/(d*2^s).
/// Choose 2^s > max*(d-1), so the error is strictly below 1/d.
fn bounded_reciprocal(fact: ValueFact, d: u64) -> Option<(i32, i32)> {
    let ValueFact::UnsignedRange { max, .. } = fact else {
        return None;
    };
    if max < d || d < 3 {
        return None;
    }
    let scale = max.checked_mul(d - 1)?.checked_add(1)?
        .checked_next_power_of_two()?;
    let m = scale.div_ceil(d);
    max.checked_mul(m)?;
    Some((i32::try_from(m).ok()?, scale.ilog2() as i32))
}

#[test]
fn bounded_division_is_exact_at_and_between_multiples() {
    let range = |max| ValueFact::UnsignedRange { min: 0, max };
    for d in [3, 7, 10, 37, 100, 400, 65521] {
        let max = 65535;
        let (m, shift) = bounded_reciprocal(range(max), d).unwrap();
        for x in 0..=max {
            assert_eq!((x * m as u64) >> shift, x / d, "{x} / {d}");
        }
    }
    assert_eq!(bounded_reciprocal(range(u64::MAX), 7), None);
    assert_eq!(bounded_reciprocal(range(1 << 35), 100), None);
    assert_eq!(bounded_reciprocal(ValueFact::Unknown, 100), None);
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
                None => self.func.types.size_align(self.func.ty(load_v)).unwrap().size as u8,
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
        if !is_pair
            && let (Some(tc), Some(ec)) = (self.const_i32(t_id), self.const_i32(e_id))
        {
            if tc == 1 && ec == 0 {
                self.emit_cmp(cmp_v, fused_load, out);
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc,
                });
                return;
            }
            if tc == 0 && ec == 1 {
                self.emit_cmp(cmp_v, fused_load, out);
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: cc.invert(),
                });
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
            out.push(MInst::CMov {
                dst: Reg::Virt(d_hi),
                cc,
                src: Reg::Virt(t_hi),
                fallback: Reg::Virt(e_hi),
                is_32: false,
            });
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
        out.push(MInst::SetCc {
            dst: Reg::Virt(cond_bit),
            cc: CondCode::Ne,
        });
        out.push(MInst::UnaryNeg {
            dst: Reg::Virt(mask_g),
            src: Reg::Virt(cond_bit),
            is_32: false,
        });
        if cls == RegClass::Vec128 {
            let mask_lo = self.alloc_xmm_vreg(RegClass::Vec128);
            let vmask = self.alloc_xmm_vreg(RegClass::Vec128);
            let diff = self.alloc_xmm_vreg(RegClass::Vec128);
            let masked = self.alloc_xmm_vreg(RegClass::Vec128);
            out.push(MInst::MovToXmm {
                xmm: XmmOperand::Virt(mask_lo),
                src: Reg::Virt(mask_g),
                is_f32: false,
            });
            out.push(MInst::Simd128Xmm {
                op: Simd128Op::Splat64,
                dst: XmmOperand::Virt(vmask),
                lhs: XmmOperand::Virt(mask_lo),
                rhs: XmmOperand::Virt(mask_lo),
                bitmask_dst: None,
                tmp1: None,
                tmp2: None,
                aux_xmm0: None,
            });
            out.push(MInst::Simd128Xmm {
                op: Simd128Op::BitXor,
                dst: XmmOperand::Virt(diff),
                lhs: XmmOperand::Virt(t_x),
                rhs: XmmOperand::Virt(e_x),
                bitmask_dst: None,
                tmp1: None,
                tmp2: None,
                aux_xmm0: None,
            });
            out.push(MInst::Simd128Xmm {
                op: Simd128Op::BitAnd,
                dst: XmmOperand::Virt(masked),
                lhs: XmmOperand::Virt(diff),
                rhs: XmmOperand::Virt(vmask),
                bitmask_dst: None,
                tmp1: None,
                tmp2: None,
                aux_xmm0: None,
            });
            out.push(MInst::Simd128Xmm {
                op: Simd128Op::BitXor,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(masked),
                rhs: XmmOperand::Virt(e_x),
                bitmask_dst: None,
                tmp1: None,
                tmp2: None,
                aux_xmm0: None,
            });
        } else {
            let is_512 = cls == RegClass::Vec512;
            let vmask = self.alloc_xmm_vreg(cls);
            let diff = self.alloc_xmm_vreg(cls);
            let masked = self.alloc_xmm_vreg(cls);
            out.push(MInst::BroadcastVecWide {
                dst: XmmOperand::Virt(vmask),
                src: Reg::Virt(mask_g),
                elem_bytes: 8,
                is_512,
            });
            out.push(MInst::SimdWideXmm {
                op: Simd128Op::BitXor,
                dst: XmmOperand::Virt(diff),
                lhs: XmmOperand::Virt(t_x),
                rhs: XmmOperand::Virt(e_x),
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
                tmp: None,
            });
            out.push(MInst::SimdWideXmm {
                op: Simd128Op::BitAnd,
                dst: XmmOperand::Virt(masked),
                lhs: XmmOperand::Virt(diff),
                rhs: XmmOperand::Virt(vmask),
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
                tmp: None,
            });
            out.push(MInst::SimdWideXmm {
                op: Simd128Op::BitXor,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(masked),
                rhs: XmmOperand::Virt(e_x),
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
                tmp: None,
            });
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
                out.push(MInst::Simd128Xmm {
                    op: Simd128Op::Pslldq(sh),
                    dst: XmmOperand::Virt(tmp_x),
                    lhs: XmmOperand::Virt(src_x),
                    rhs: XmmOperand::Virt(src_x),
                    bitmask_dst: None,
                    tmp1: None,
                    tmp2: None,
                    aux_xmm0: None,
                });
                out.push(MInst::Simd128Xmm {
                    op: Simd128Op::Psrldq(sh),
                    dst: XmmOperand::Virt(dst_x),
                    lhs: XmmOperand::Virt(tmp_x),
                    rhs: XmmOperand::Virt(tmp_x),
                    bitmask_dst: None,
                    tmp1: None,
                    tmp2: None,
                    aux_xmm0: None,
                });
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
                if dst_bytes == 1 || dst_bytes == 2 {
                    let raw_g = self.alloc_vreg();
                    out.push(MInst::MovFromXmm {
                        dst: Reg::Virt(raw_g),
                        xmm: XmmOperand::Virt(src_x),
                        is_f32: true,
                    });
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst_g),
                        lhs: Reg::Virt(raw_g),
                        imm: if dst_bytes == 1 { 0xff } else { 0xffff },
                        is_32: true,
                    });
                } else {
                    out.push(MInst::MovFromXmm {
                        dst: Reg::Virt(dst_g),
                        xmm: XmmOperand::Virt(src_x),
                        is_f32: dst_bytes <= 4,
                    });
                }
            }
            return;
        }

        if width_bits <= 128 {
            if sop.splat_bits().is_some() && self.const_i32(a_id) == Some(0) {
                let dst_x = self.vreg_of(v);
                out.push(MInst::ZeroXmm {
                    dst: XmmOperand::Virt(dst_x),
                });
                return;
            }
            if sop.is_bitmask() {
                let lhs_x = self.ensure_vec_vreg(a_id, 128, out);
                let dst_g = self.vreg_of(v);
                let tmp1 = (sop == Simd128Op::Bitmask16)
                    .then(|| XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Vec128)));
                out.push(MInst::Simd128Xmm {
                    op: sop,
                    dst: XmmOperand::Virt(lhs_x),
                    lhs: XmmOperand::Virt(lhs_x),
                    rhs: XmmOperand::Virt(lhs_x),
                    bitmask_dst: Some(Reg::Virt(dst_g)),
                    tmp1,
                    tmp2: None,
                    aux_xmm0: None,
                });
                return;
            }
            let dst_x = self.vreg_of(v);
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
            let aux_xmm0 = if sop == Simd128Op::Sha256Rnds2
                && let Some(c_id) = c_id_opt
            {
                Some(XmmOperand::Virt(self.ensure_vec_vreg(c_id, 128, out)))
            } else {
                None
            };
            let (tmp1, tmp2) = match sop {
                Simd128Op::CmpEq64
                | Simd128Op::CmpLtS8
                | Simd128Op::CmpLtS16
                | Simd128Op::CmpLtS32 => (
                    Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Vec128))),
                    None,
                ),
                Simd128Op::CmpGtU8
                | Simd128Op::CmpGtU16
                | Simd128Op::CmpGtU32
                | Simd128Op::CmpLtU8
                | Simd128Op::CmpLtU16
                | Simd128Op::CmpLtU32
                | Simd128Op::MinS8
                | Simd128Op::MaxS8 => (
                    Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Vec128))),
                    Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Vec128))),
                ),
                _ => (None, None),
            };
            out.push(MInst::Simd128Xmm {
                op: sop,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(lhs_x),
                rhs: XmmOperand::Virt(rhs_x),
                bitmask_dst: None,
                tmp1,
                tmp2,
                aux_xmm0,
            });
            return;
        }

        // 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) pure-SSA lowering!
        let is_512 = width_bits == 512;
        let cls = if is_512 {
            RegClass::Vec512
        } else {
            RegClass::Vec256
        };
        if let Some(sbits) = sop.splat_bits() {
            let dst_x = self.vreg_of(v);
            if self.const_i32(a_id) == Some(0) {
                out.push(MInst::ZeroVecWide {
                    dst: XmmOperand::Virt(dst_x),
                    is_512,
                });
            } else {
                let src_g = self.ensure_gpr_vreg(a_id, out);
                out.push(MInst::BroadcastVecWide {
                    dst: XmmOperand::Virt(dst_x),
                    src: Reg::Virt(src_g),
                    elem_bytes: sbits / 8,
                    is_512,
                });
            }
            return;
        }
        if sop.is_bitmask() {
            let lhs_x = self.ensure_vec_vreg(a_id, width_bits, out);
            let dst_g = self.vreg_of(v);
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: XmmOperand::Virt(lhs_x),
                lhs: XmmOperand::Virt(lhs_x),
                rhs: XmmOperand::Virt(lhs_x),
                rhs_mem: None,
                is_512,
                bitmask_dst: Some(Reg::Virt(dst_g)),
                tmp: None,
            });
            return;
        }
        if matches!(sop, Simd128Op::ZeroExt128To256 | Simd128Op::Broadcast128) {
            let dst_x = self.vreg_of(v);
            let lhs_x = self.ensure_vec_vreg(a_id, 128, out);
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(lhs_x),
                rhs: XmmOperand::Virt(lhs_x),
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
                tmp: None,
            });
            return;
        }
        if matches!(sop, Simd128Op::Insert128(_)) {
            let dst_x = self.vreg_of(v);
            let lhs_x = self.ensure_vec_vreg(a_id, 256, out);
            let rhs_x = b_id_opt.map_or(lhs_x, |r| self.ensure_vec_vreg(r, 128, out));
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(lhs_x),
                rhs: XmmOperand::Virt(rhs_x),
                rhs_mem: None,
                is_512: false,
                bitmask_dst: None,
                tmp: None,
            });
            return;
        }
        if sop.is_unary() {
            let dst_x = self.vreg_of(v);
            let lhs_x = self.ensure_vec_vreg(a_id, width_bits, out);
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(lhs_x),
                rhs: XmmOperand::Virt(lhs_x),
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
                tmp: None,
            });
            return;
        }
        let dst_x = self.vreg_of(v);
        let (eff_lhs, eff_rhs_opt, rhs_mem) = if let Some((load_v, swapped)) = fused_vec_load {
            let lrec = self.func.inst(load_v);
            let mem = self.select_mem_op(ValueId(lrec.a), lrec.aux as i32);
            let reg_v = if swapped {
                b_id_opt.unwrap_or(a_id)
            } else {
                a_id
            };
            (reg_v, None, Some(mem))
        } else {
            (a_id, b_id_opt, None)
        };
        let lhs_x = self.ensure_vec_vreg(eff_lhs, width_bits, out);
        let rhs_x = eff_rhs_opt.map_or(lhs_x, |r| self.ensure_vec_vreg(r, width_bits, out));
        let tmp = matches!(sop, Simd128Op::CmpGtU8 | Simd128Op::CmpLtU8)
            .then(|| XmmOperand::Virt(self.alloc_xmm_vreg(cls)));
        out.push(MInst::SimdWideXmm {
            op: sop,
            dst: XmmOperand::Virt(dst_x),
            lhs: XmmOperand::Virt(lhs_x),
            rhs: XmmOperand::Virt(rhs_x),
            rhs_mem,
            is_512,
            bitmask_dst: None,
            tmp,
        });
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

    // For a difficult even divisor d = 2^k * odd, the same rounded-up
    // reciprocal works on y = x >> k with k fewer post-shift bits.
    // With N-bit x and l = floor(log2 d), the reciprocal is
    // ceil(2^(N+l-k) / odd). Its rounding error times y, in units of
    // 1/odd, is < 2^(N-k) * odd / 2^(N+l-k) <= 1, so the quotient
    // cannot round up. Odd divisors still need the add correction.
    fn reciprocal_input(
        &mut self,
        x: VReg,
        d: u64,
        is_32: bool,
        direct: bool,
        out: &mut Vec<MInst>,
    ) -> Option<(VReg, u32)> {
        if direct {
            return Some((x, 0));
        }
        let shift = d.trailing_zeros();
        if shift == 0 || kfrc_cfg_ir::PassEnv::get().is_disabled("div_preshift") {
            return None;
        }
        let y = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Shr,
            dst: Reg::Virt(y),
            lhs: Reg::Virt(x),
            imm: shift as i32,
            is_32,
        });
        Some((y, shift))
    }

    /// Granlund-Montgomery exact constant unsigned division & remainder strength reduction
    /// for `u8`/`u16`/`u32`/`u64` (eliminates slow 30–90 cycle hardware `div` instructions,
    /// e.g., `adler2` `% 65521`, `itoa`/`ryu` `/ 10`, `fastrand`, `hashbrown`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_lower_unsigned_const_div_rem(
        &mut self,
        dst: VReg,
        lhs: VReg,
        d: u64,
        bits: u8,
        is_rem: bool,
        dividend: ValueFact,
        out: &mut Vec<MInst>,
    ) -> bool {
        if d == 0 || bits > 64 {
            return false;
        }
        let x = if bits < 64 {
            self.emit_mask_bits(lhs, bits, out)
        } else {
            lhs
        };
        if d == 1 {
            if is_rem {
                out.push(MInst::MovImm {
                    dst: Reg::Virt(dst),
                    imm: 0,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(x),
                });
            }
            return true;
        }
        if !d.is_power_of_two()
            && let Some(&cached_q) = self.const_div_cache.get(&(lhs, d, bits, false))
        {
            if is_rem {
                let prod = self.alloc_vreg();
                if let Ok(d32) = i32::try_from(d) {
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(cached_q),
                        imm: d32,
                        is_32: bits <= 32,
                    });
                } else {
                    let dv = self.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dv),
                        imm: d as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(cached_q),
                        rhs: Reg::Virt(dv),
                        is_32: false,
                    });
                }
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(prod),
                    is_32: bits <= 32,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(cached_q),
                });
            }
            return true;
        }
        if d.is_power_of_two() {
            if is_rem {
                let mask = d - 1;
                if let Ok(imm32) = i32::try_from(mask) {
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(x),
                        imm: imm32,
                        is_32: bits <= 32,
                    });
                } else {
                    let mv = self.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(mv),
                        imm: mask as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(x),
                        rhs: Reg::Virt(mv),
                        is_32: false,
                    });
                }
            } else {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x),
                    imm: d.trailing_zeros() as i32,
                    is_32: bits <= 32,
                });
            }
            return true;
        }

        let emit_rem_from_q =
            |this: &mut Self, q: VReg, x_reg: VReg, d_val: u64, is_32: bool, out: &mut Vec<MInst>| {
                let prod = this.alloc_vreg();
                if let Ok(imm32) = i32::try_from(d_val) {
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(q),
                        imm: imm32,
                        is_32,
                    });
                } else {
                    let dv = this.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dv),
                        imm: d_val as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(q),
                        rhs: Reg::Virt(dv),
                        is_32,
                    });
                }
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x_reg),
                    rhs: Reg::Virt(prod),
                    is_32,
                });
            };

        if bits <= 32 {
            let max_x = if bits == 32 {
                u64::from(u32::MAX)
            } else {
                (1u64 << bits) - 1
            };
            if d > max_x {
                if is_rem {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(x),
                    });
                } else {
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst),
                        imm: 0,
                    });
                }
                return true;
            }
            let d32 = d as u32;
            let l = d32.ilog2();
            let q_max = u128::from(max_x / d);
            let shift1 = 32 + l;
            let m1 = ((1u128 << shift1) + u128::from(d32 - 1)) / u128::from(d32);
            let e1 = m1 * u128::from(d32) - (1u128 << shift1);
            let q_reg = if is_rem { self.alloc_vreg() } else { dst };
            if let Some((input, pre)) =
                self.reciprocal_input(x, d, true, (q_max + 1) * e1 < m1, out)
            {
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m1 as u64 as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(input),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(prod),
                    imm: (shift1 - pre) as i32,
                    is_32: false,
                });
            } else {
                let shift2 = 33 + l;
                let m2 = ((1u128 << shift2) + u128::from(d32 - 1)) / u128::from(d32);
                let m_lo = (m2 - (1u128 << 32)) as u64;
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m_lo as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                let t = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(t),
                    lhs: Reg::Virt(prod),
                    imm: 32,
                    is_32: false,
                });
                let sum = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Add,
                    dst: Reg::Virt(sum),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(t),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(sum),
                    imm: (l + 1) as i32,
                    is_32: false,
                });
            }
            self.const_div_cache.insert((lhs, d, bits, false), q_reg);
            if is_rem {
                emit_rem_from_q(self, q_reg, x, d, true, out);
            }
            return true;
        }

        // 64-bit unsigned constant division/remainder:
        if let Some((imm, shift)) = bounded_reciprocal(dividend, d)
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("bounded_div")
        {
            let prod = self.alloc_vreg();
            let q = if is_rem { self.alloc_vreg() } else { dst };
            out.push(MInst::AluRI {
                op: AluOp::Imul,
                dst: Reg::Virt(prod),
                lhs: Reg::Virt(x),
                imm,
                is_32: false,
            });
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(q),
                lhs: Reg::Virt(prod),
                imm: shift,
                is_32: false,
            });
            self.const_div_cache.insert((lhs, d, bits, false), q);
            if is_rem {
                emit_rem_from_q(self, q, x, d, false, out);
            }
            return true;
        }
        let l = d.ilog2();
        if l >= 63 {
            let dv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(dv),
                imm: d as i64,
            });
            if !is_rem {
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ae,
                });
            } else {
                let sub_v = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(sub_v),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ae,
                    src: Reg::Virt(sub_v),
                    fallback: Reg::Virt(x),
                    is_32: false,
                });
            }
            return true;
        }

        let q_max = u128::from(u64::MAX / d);
        let shift1 = 64 + l;
        let m1 = ((1u128 << shift1) + u128::from(d - 1)) / u128::from(d);
        let e1 = m1 * u128::from(d) - (1u128 << shift1);
        let q_reg = if is_rem { self.alloc_vreg() } else { dst };
        if let Some((input, pre)) =
            self.reciprocal_input(x, d, false, (q_max + 1) * e1 < m1, out)
        {
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m1 as u64 as i64,
            });
            // Powers of two were handled above, so l > pre.
            let hi = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(input),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(q_reg),
                lhs: Reg::Virt(hi),
                imm: (l - pre) as i32,
                is_32: false,
            });
        } else {
            let shift2 = 65 + l;
            let m2 = ((1u128 << shift2) + u128::from(d - 1)) / u128::from(d);
            let m_lo = (m2 - (1u128 << 64)) as u64;
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m_lo as i64,
            });
            let t = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(t),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            let diff = self.alloc_vreg();
            out.push(MInst::AluRR {
                op: AluOp::Sub,
                dst: Reg::Virt(diff),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(t),
                is_32: false,
            });
            let half = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(half),
                lhs: Reg::Virt(diff),
                imm: 1,
                is_32: false,
            });
            let sum = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::AluRR {
                op: AluOp::Add,
                dst: Reg::Virt(sum),
                lhs: Reg::Virt(t),
                rhs: Reg::Virt(half),
                is_32: false,
            });
            if l > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(sum),
                    imm: l as i32,
                    is_32: false,
                });
            }
        }
        self.const_div_cache.insert((lhs, d, bits, false), q_reg);
        if is_rem {
            emit_rem_from_q(self, q_reg, x, d, false, out);
        }
        true
    }

    /// Granlund–Montgomery exact constant signed division & remainder strength reduction
    /// for `i8`/`i16`/`i32`/`i64` (Hacker's Delight §10-3 / §10-4, eliminating hardware `idiv`
    /// in `humantime`, `ryu`, etc., and sharing quotient `q` with subsequent `SRem` via
    /// `const_div_cache`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_lower_signed_const_div_rem(
        &mut self,
        dst: VReg,
        lhs: VReg,
        d_raw: u64,
        bits: u8,
        is_rem: bool,
        out: &mut Vec<MInst>,
    ) -> bool {
        if !matches!(bits, 8 | 16 | 32 | 64) {
            return false;
        }
        let d: i64 = if bits >= 64 {
            d_raw as i64
        } else {
            let sh = 64 - u32::from(bits);
            ((d_raw << sh) as i64) >> sh
        };
        if d == 0 || d == -1 {
            return false;
        }
        let min_i = if bits == 64 {
            i64::MIN
        } else {
            -(1i64 << (bits - 1))
        };
        if d == min_i {
            return false;
        }

        let sx = if bits < 64 {
            self.emit_sext_from_bits(lhs, bits, out)
        } else {
            lhs
        };
        if d == 1 {
            if is_rem {
                out.push(MInst::MovImm {
                    dst: Reg::Virt(dst),
                    imm: 0,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(sx),
                });
            }
            return true;
        }

        let emit_srem_from_q =
            |this: &mut Self, q: VReg, sx_reg: VReg, d_val: i64, out: &mut Vec<MInst>| {
                let prod = this.alloc_vreg();
                if let Ok(imm32) = i32::try_from(d_val) {
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(q),
                        imm: imm32,
                        is_32: false,
                    });
                } else {
                    let dv = this.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dv),
                        imm: d_val,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(q),
                        rhs: Reg::Virt(dv),
                        is_32: false,
                    });
                }
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(sx_reg),
                    rhs: Reg::Virt(prod),
                    is_32: false,
                });
            };

        if let Some(&cached_q) = self.const_div_cache.get(&(lhs, d as u64, bits, true)) {
            if is_rem {
                emit_srem_from_q(self, cached_q, sx, d, out);
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(cached_q),
                });
            }
            return true;
        }

        let ad = d.unsigned_abs();
        if ad.is_power_of_two() {
            let k = ad.trailing_zeros() as i32;
            let q_pos = if !is_rem && d > 0 {
                dst
            } else {
                self.alloc_vreg()
            };
            if k == 1 {
                let t = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(t),
                    lhs: Reg::Virt(sx),
                    imm: 63,
                    is_32: false,
                });
                let sum = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Add,
                    dst: Reg::Virt(sum),
                    lhs: Reg::Virt(sx),
                    rhs: Reg::Virt(t),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Sar,
                    dst: Reg::Virt(q_pos),
                    lhs: Reg::Virt(sum),
                    imm: 1,
                    is_32: false,
                });
            } else {
                let sign = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Sar,
                    dst: Reg::Virt(sign),
                    lhs: Reg::Virt(sx),
                    imm: 63,
                    is_32: false,
                });
                let bias = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(bias),
                    lhs: Reg::Virt(sign),
                    imm: 64 - k,
                    is_32: false,
                });
                let sum = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Add,
                    dst: Reg::Virt(sum),
                    lhs: Reg::Virt(sx),
                    rhs: Reg::Virt(bias),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Sar,
                    dst: Reg::Virt(q_pos),
                    lhs: Reg::Virt(sum),
                    imm: k,
                    is_32: false,
                });
            }
            if is_rem {
                let shifted = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Shl,
                    dst: Reg::Virt(shifted),
                    lhs: Reg::Virt(q_pos),
                    imm: k,
                    is_32: false,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(sx),
                    rhs: Reg::Virt(shifted),
                    is_32: false,
                });
                if d > 0 {
                    self.const_div_cache.insert((lhs, d as u64, bits, true), q_pos);
                }
            } else if d < 0 {
                out.push(MInst::UnaryNeg {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(q_pos),
                    is_32: false,
                });
                self.const_div_cache.insert((lhs, d as u64, bits, true), dst);
            } else {
                self.const_div_cache.insert((lhs, d as u64, bits, true), q_pos);
            }
            return true;
        }

        let q_reg = if is_rem { self.alloc_vreg() } else { dst };
        if bits <= 32 {
            let (m, s) = signed_magic_u64(d, 32);
            let prod = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Imul,
                dst: Reg::Virt(prod),
                lhs: Reg::Virt(sx),
                imm: m as i32,
                is_32: false,
            });
            let shifted = if (d > 0 && m < 0) || (d < 0 && m > 0) {
                let hi = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Sar,
                    dst: Reg::Virt(hi),
                    lhs: Reg::Virt(prod),
                    imm: 32,
                    is_32: false,
                });
                let adj = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: if d > 0 { AluOp::Add } else { AluOp::Sub },
                    dst: Reg::Virt(adj),
                    lhs: Reg::Virt(hi),
                    rhs: Reg::Virt(sx),
                    is_32: false,
                });
                if s > 0 {
                    let sh = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Sar,
                        dst: Reg::Virt(sh),
                        lhs: Reg::Virt(adj),
                        imm: s as i32,
                        is_32: false,
                    });
                    sh
                } else {
                    adj
                }
            } else {
                let sh = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Sar,
                    dst: Reg::Virt(sh),
                    lhs: Reg::Virt(prod),
                    imm: (32 + s) as i32,
                    is_32: false,
                });
                sh
            };
            let sign = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(sign),
                lhs: Reg::Virt(shifted),
                imm: 63,
                is_32: false,
            });
            out.push(MInst::AluRR {
                op: AluOp::Add,
                dst: Reg::Virt(q_reg),
                lhs: Reg::Virt(shifted),
                rhs: Reg::Virt(sign),
                is_32: false,
            });
        } else {
            let (m, s) = signed_magic_u64(d, 64);
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m,
            });
            let hi = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(sx),
                rhs: Reg::Virt(mv),
                signed: true,
            });
            let adj = if d > 0 && m < 0 {
                let a = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Add,
                    dst: Reg::Virt(a),
                    lhs: Reg::Virt(hi),
                    rhs: Reg::Virt(sx),
                    is_32: false,
                });
                a
            } else if d < 0 && m > 0 {
                let a = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(a),
                    lhs: Reg::Virt(hi),
                    rhs: Reg::Virt(sx),
                    is_32: false,
                });
                a
            } else {
                hi
            };
            let shifted = if s > 0 {
                let sh = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Sar,
                    dst: Reg::Virt(sh),
                    lhs: Reg::Virt(adj),
                    imm: s as i32,
                    is_32: false,
                });
                sh
            } else {
                adj
            };
            let sign = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(sign),
                lhs: Reg::Virt(shifted),
                imm: 63,
                is_32: false,
            });
            out.push(MInst::AluRR {
                op: AluOp::Add,
                dst: Reg::Virt(q_reg),
                lhs: Reg::Virt(shifted),
                rhs: Reg::Virt(sign),
                is_32: false,
            });
        }
        self.const_div_cache.insert((lhs, d as u64, bits, true), q_reg);
        if is_rem {
            emit_srem_from_q(self, q_reg, sx, d, out);
        }
        true
    }
}

/// Hacker's Delight (2nd ed., Fig. 10-1) signed division magic multiplier & shift for
/// `w in {32, 64}` and `|d| >= 3` (non-power-of-two).
fn signed_magic_u64(d: i64, w: u8) -> (i64, u32) {
    let two_w_m1: u64 = 1u64 << (w - 1);
    let ad: u64 = d.unsigned_abs();
    let t: u64 = two_w_m1.wrapping_add(u64::from(d < 0));
    let anc: u64 = t.wrapping_sub(1).wrapping_sub(t % ad);
    let mut p: u32 = u32::from(w) - 1;
    let mut q1: u64 = two_w_m1 / anc;
    let mut r1: u64 = two_w_m1 - q1 * anc;
    let mut q2: u64 = two_w_m1 / ad;
    let mut r2: u64 = two_w_m1 - q2 * ad;
    loop {
        p += 1;
        q1 = q1.wrapping_mul(2);
        r1 = r1.wrapping_mul(2);
        if r1 >= anc {
            q1 = q1.wrapping_add(1);
            r1 = r1.wrapping_sub(anc);
        }
        q2 = q2.wrapping_mul(2);
        r2 = r2.wrapping_mul(2);
        if r2 >= ad {
            q2 = q2.wrapping_add(1);
            r2 = r2.wrapping_sub(ad);
        }
        let delta = ad - r2;
        if !(q1 < delta || (q1 == delta && r1 == 0)) {
            break;
        }
    }
    let mag = q2.wrapping_add(1);
    let magic = if d < 0 {
        0u64.wrapping_sub(mag) as i64
    } else {
        mag as i64
    };
    let magic = if w == 32 {
        (magic as i32) as i64
    } else {
        magic
    };
    let shift = p - u32::from(w);
    (magic, shift)
}

#[cfg(test)]
mod signed_div_tests {
    use super::*;

    fn eval_magic32(x: i32, d: i32) -> i32 {
        let (m, s) = signed_magic_u64(i64::from(d), 32);
        let sx = i64::from(x);
        let prod = sx.wrapping_mul(m);
        let shifted = if (d > 0 && m < 0) || (d < 0 && m > 0) {
            let hi = prod >> 32;
            let adj = if d > 0 { hi.wrapping_add(sx) } else { hi.wrapping_sub(sx) };
            adj >> s
        } else {
            prod >> (32 + s)
        };
        let sign = ((shifted as u64) >> 63) as i64;
        shifted.wrapping_add(sign) as i32
    }

    fn eval_magic64(x: i64, d: i64) -> i64 {
        let (m, s) = signed_magic_u64(d, 64);
        let hi = ((i128::from(x) * i128::from(m)) >> 64) as i64;
        let adj = if d > 0 && m < 0 {
            hi.wrapping_add(x)
        } else if d < 0 && m > 0 {
            hi.wrapping_sub(x)
        } else {
            hi
        };
        let shifted = adj >> s;
        let sign = ((shifted as u64) >> 63) as i64;
        shifted.wrapping_add(sign)
    }

    #[test]
    fn signed_magic_exact_32_and_64() {
        let divs32 = [
            3, -3, 5, -5, 7, -7, 9, -9, 10, -10, 12, -12, 60, -60, 100, -100, 300, -300, 400,
            -400, 1000, -1000, 3600, -3600, 86400, -86400, 1_000_000_000, -1_000_000_000,
            i32::MAX, i32::MIN + 1,
        ];
        for &d in &divs32 {
            let mut xs = vec![
                i32::MIN,
                i32::MIN + 1,
                i32::MIN + 2,
                i32::MAX,
                i32::MAX - 1,
                i32::MAX - 2,
                0,
                1,
                -1,
                d,
                -d,
                d.saturating_sub(1),
                d.saturating_add(1),
                (-d).saturating_sub(1),
                (-d).saturating_add(1),
            ];
            for k in -256..=256 {
                xs.push(k);
            }
            for &x in &xs {
                assert_eq!(eval_magic32(x, d), x / d, "32-bit {x} / {d}");
            }
        }
        let divs64 = [
            3i64, -3, 5, -5, 7, -7, 10, -10, 60, -60, 100, -100, 300, -300, 400, -400, 1000,
            -1000, 3600, -3600, 86400, -86400, 1_000_000_000, -1_000_000_000, i64::MAX,
            i64::MIN + 1,
        ];
        for &d in &divs64 {
            let mut xs = vec![
                i64::MIN,
                i64::MIN + 1,
                i64::MIN + 2,
                i64::MAX,
                i64::MAX - 1,
                i64::MAX - 2,
                0,
                1,
                -1,
                d,
                -d,
                d.saturating_sub(1),
                d.saturating_add(1),
                (-d).saturating_sub(1),
                (-d).saturating_add(1),
            ];
            for k in -256..=256 {
                xs.push(k);
            }
            for &x in &xs {
                assert_eq!(eval_magic64(x, d), x / d, "64-bit {x} / {d}");
            }
        }
    }
}
