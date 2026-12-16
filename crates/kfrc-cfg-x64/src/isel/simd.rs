use super::*;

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
}
