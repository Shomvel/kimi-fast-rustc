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
            if mem_is_lhs {
                if let Some(imm) = self.const_i32(rhs_id) {
                    out.push(MInst::CmpMI { mem, imm, is_32 });
                } else {
                    let rhs = self.vreg_of(rhs_id);
                    out.push(MInst::CmpRM {
                        reg: Reg::Virt(rhs),
                        mem,
                        mem_is_lhs: true,
                        is_32,
                    });
                }
            } else {
                let lhs = self.vreg_of(lhs_id);
                out.push(MInst::CmpRM {
                    reg: Reg::Virt(lhs),
                    mem,
                    mem_is_lhs: false,
                    is_32,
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
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let srec = self.func.inst(sel_v);
        let crec = self.func.inst(cmp_v);
        self.emit_cmp(cmp_v, fused_load, out);
        let cc = binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap();
        let dst = self.vreg_of(sel_v);
        let t_id = ValueId(srec.a);
        let e_id = ValueId(srec.b);
        if let (Some(tc), Some(ec)) = (self.const_i32(t_id), self.const_i32(e_id)) {
            if tc == 1 && ec == 0 {
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc,
                });
                return;
            }
            if tc == 0 && ec == 1 {
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: cc.invert(),
                });
                return;
            }
        }
        let t = self.vreg_of(t_id);
        let e = self.vreg_of(e_id);
        let is_32_val = matches!(
            self.func.scalar_int_info(self.func.ty(sel_v)),
            Some((32, _))
        ) || matches!(
            self.func.scalar_int_info(self.func.ty(sel_v)),
            Some((bits, false)) if bits <= 32
        );
        out.push(MInst::CMov {
            dst: Reg::Virt(dst),
            cc,
            src: Reg::Virt(t),
            fallback: Reg::Virt(e),
            is_32: is_32_val,
        });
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

    /// Addressing-mode folding: recursively fuses `SlotAddr`, `FieldAddr`, `Copy`, `PtrToPtr`/`Transmute`,
    /// and `IndexAddr` directly into native x86-64 `[base + idx*scale + disp]` memory operands!
    pub(super) fn select_mem_op(&mut self, mut addr: ValueId, mut extra_disp: i32) -> MemOp {
        for _ in 0..8 {
            let arec = self.func.inst(addr);
            match arec.op {
                Opcode::Copy => {
                    addr = ValueId(arec.a);
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(arec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    addr = ValueId(arec.a);
                }
                Opcode::FieldAddr => {
                    if let Ok(aux_i32) = i32::try_from(arec.aux)
                        && let Some(next_disp) = extra_disp.checked_add(aux_i32)
                    {
                        extra_disp = next_disp;
                        addr = ValueId(arec.a);
                    } else {
                        break;
                    }
                }
                Opcode::BinOp => {
                    let bop = decode_binop(arec.aux);
                    let delta_and_base = match bop {
                        BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                            if let Some(k) = self.const_i32(ValueId(arec.b)) {
                                Some((k, ValueId(arec.a)))
                            } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                                && let Some(k) = self.const_i32(ValueId(arec.a))
                            {
                                Some((k, ValueId(arec.b)))
                            } else {
                                None
                            }
                        }
                        BinaryOp::Sub | BinaryOp::SubUnchecked => self
                            .const_i32(ValueId(arec.b))
                            .and_then(|k| k.checked_neg().map(|nk| (nk, ValueId(arec.a)))),
                        _ => None,
                    };
                    if let Some((d, base_v)) = delta_and_base
                        && let Some(next_disp) = extra_disp.checked_add(d)
                    {
                        extra_disp = next_disp;
                        addr = base_v;
                        continue;
                    }
                    break;
                }
                Opcode::SlotAddr => {
                    let off = self.slot_offsets[arec.aux as usize];
                    if let Some(disp) = off.checked_add(extra_disp) {
                        return MemOp::base_disp(Reg::Phys(PReg::Rbp), disp);
                    }
                    break;
                }
                Opcode::IndexAddr if matches!(arec.aux, 1 | 2 | 4 | 8) => {
                    let stride = arec.aux as i32;
                    let idx_id = ValueId(arec.b);
                    if let Some(k) = self.const_i32(idx_id)
                        && let Some(scaled) = k.checked_mul(stride)
                        && let Some(next_disp) = extra_disp.checked_add(scaled)
                    {
                        extra_disp = next_disp;
                        addr = ValueId(arec.a);
                        continue;
                    }
                    let irec = self.func.inst(idx_id);
                    let mut final_idx = idx_id;
                    if irec.op == Opcode::BinOp
                        && let Some(k) = self.const_i32(ValueId(irec.b))
                    {
                        let op = decode_binop(irec.aux);
                        let delta = match op {
                            BinaryOp::Add | BinaryOp::AddUnchecked => k.checked_mul(stride),
                            BinaryOp::Sub | BinaryOp::SubUnchecked => {
                                k.checked_neg().and_then(|nk| nk.checked_mul(stride))
                            }
                            _ => None,
                        };
                        if let Some(d) = delta
                            && let Some(next_disp) = extra_disp.checked_add(d)
                        {
                            extra_disp = next_disp;
                            final_idx = ValueId(irec.a);
                        }
                    }
                    let base = self.vreg_of(ValueId(arec.a));
                    let idx = self.vreg_of(final_idx);
                    return MemOp {
                        base: Reg::Virt(base),
                        index: Some((Reg::Virt(idx), arec.aux as u8)),
                        disp: extra_disp,
                    };
                }
                _ => break,
            }
        }
        let base = self.vreg_of(addr);
        MemOp::base_disp(Reg::Virt(base), extra_disp)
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
        if sop == Simd128Op::ZeroExt128To256 {
            let dst_x = self.vreg_of(v);
            let lhs_x = self.ensure_vec_vreg(a_id, 128, out);
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: XmmOperand::Virt(dst_x),
                lhs: XmmOperand::Virt(lhs_x),
                rhs: XmmOperand::Virt(lhs_x),
                rhs_mem: None,
                is_512: false,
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
        _ty: kfrc_body::TyId,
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
            && let Some(&cached_q) = self.const_div_cache.get(&(lhs, d, bits))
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
            if (q_max + 1) * e1 < m1 && m1 <= (1u128 << 32) {
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m1 as u64 as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(prod),
                    imm: shift1 as i32,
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
            self.const_div_cache.insert((lhs, d, bits), q_reg);
            if is_rem {
                emit_rem_from_q(self, q_reg, x, d, true, out);
            }
            return true;
        }

        // 64-bit unsigned constant division/remainder:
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
        if (q_max + 1) * e1 < m1 && m1 <= u128::from(u64::MAX) {
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m1 as u64 as i64,
            });
            let hi = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            if l > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(hi),
                    imm: l as i32,
                    is_32: false,
                });
            }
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
        self.const_div_cache.insert((lhs, d, bits), q_reg);
        if is_rem {
            emit_rem_from_q(self, q_reg, x, d, false, out);
        }
        true
    }
}
