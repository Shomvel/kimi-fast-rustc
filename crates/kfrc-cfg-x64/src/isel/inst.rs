use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_inst(
        &mut self,
        v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        fused_vec_load: Option<(ValueId, bool)>,
        low_operands: Option<(ValueId, ValueId)>,
        out: &mut Vec<MInst>,
    ) {
        let rec = self.func.inst(v);
        match rec.op {
            Opcode::Const => {
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
                    // L11: Float constants live natively in Bank-1 `RegClass::Float` (never GPR `remat_consts`).
                    let dst = self.vreg_of(v);
                    match &self.func.consts[rec.aux as usize] {
                        ConstData::Scalar(c) => {
                            let bits = if is_f32 {
                                (*c as u32) as u64
                            } else {
                                *c as u64
                            };
                            if bits == 0 {
                                out.push(MInst::ZeroXmm {
                                    dst: XmmOperand::Virt(dst),
                                });
                            } else {
                                let g = self.alloc_vreg();
                                self.remat_consts.insert(g, bits as i64);
                                out.push(MInst::MovImm {
                                    dst: Reg::Virt(g),
                                    imm: bits as i64,
                                });
                                out.push(MInst::MovToXmm {
                                    xmm: XmmOperand::Virt(dst),
                                    src: Reg::Virt(g),
                                    is_f32,
                                });
                            }
                        }
                        ConstData::ZeroSized | ConstData::VecZero => {
                            out.push(MInst::ZeroXmm {
                                dst: XmmOperand::Virt(dst),
                            });
                        }
                        ConstData::SymbolAddress { symbol, addend } => {
                            let g = self.alloc_vreg();
                            out.push(MInst::LeaSymbol {
                                dst: Reg::Virt(g),
                                symbol: self.func.symbols[symbol.index()].clone(),
                                addend: *addend,
                                is_tls: false,
                            });
                            out.push(MInst::MovToXmm {
                                xmm: XmmOperand::Virt(dst),
                                src: Reg::Virt(g),
                                is_f32,
                            });
                        }
                    }
                    return;
                }
                if let Some(cls) = self.vec_class_of_ty(self.func.ty(v)) {
                    let dst_x = self.vreg_of(v);
                    match &self.func.consts[rec.aux as usize] {
                        ConstData::VecZero | ConstData::Scalar(0) | ConstData::ZeroSized => {
                            match cls {
                                RegClass::Vec256 => out.push(MInst::ZeroVecWide {
                                    dst: XmmOperand::Virt(dst_x),
                                    is_512: false,
                                }),
                                RegClass::Vec512 => out.push(MInst::ZeroVecWide {
                                    dst: XmmOperand::Virt(dst_x),
                                    is_512: true,
                                }),
                                _ => out.push(MInst::ZeroXmm {
                                    dst: XmmOperand::Virt(dst_x),
                                }),
                            }
                        }
                        ConstData::Scalar(c) => {
                            let lo_g = self.alloc_vreg();
                            let hi_g = self.alloc_vreg();
                            self.remat_consts.insert(lo_g, *c as i64);
                            self.remat_consts.insert(hi_g, (*c >> 64) as i64);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(lo_g),
                                imm: *c as i64,
                            });
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(hi_g),
                                imm: (*c >> 64) as i64,
                            });
                            let lo_x = self.alloc_xmm_vreg(RegClass::Vec128);
                            let tmp_x = self.alloc_xmm_vreg(RegClass::Vec128);
                            out.push(MInst::MovToXmm {
                                xmm: XmmOperand::Virt(lo_x),
                                src: Reg::Virt(lo_g),
                                is_f32: false,
                            });
                            out.push(MInst::MovHiToXmm {
                                dst: XmmOperand::Virt(dst_x),
                                lo: XmmOperand::Virt(lo_x),
                                src: Reg::Virt(hi_g),
                                tmp: XmmOperand::Virt(tmp_x),
                            });
                        }
                        ConstData::SymbolAddress { symbol, addend } => {
                            let g = self.alloc_vreg();
                            out.push(MInst::LeaSymbol {
                                dst: Reg::Virt(g),
                                symbol: self.func.symbols[symbol.index()].clone(),
                                addend: *addend,
                                is_tls: false,
                            });
                            out.push(MInst::MovToXmm {
                                xmm: XmmOperand::Virt(dst_x),
                                src: Reg::Virt(g),
                                is_f32: false,
                            });
                        }
                    }
                    return;
                }
                let dst = self.vreg_of(v);
                match &self.func.consts[rec.aux as usize] {
                    ConstData::Scalar(c) => {
                        let imm = *c as i64;
                        self.remat_consts.insert(dst, imm);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm,
                        });
                        if self
                            .func
                            .types
                            .size_align(self.func.ty(v))
                            .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                        {
                            let hi = self.alloc_vreg();
                            let hi_imm = (*c >> 64) as i64;
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            self.remat_consts.insert(hi, hi_imm);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(hi),
                                imm: hi_imm,
                            });
                        }
                    }
                    ConstData::ZeroSized | ConstData::VecZero => {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                    }
                    ConstData::SymbolAddress { symbol, addend } => {
                        out.push(MInst::LeaSymbol {
                            dst: Reg::Virt(dst),
                            symbol: self.func.symbols[symbol.index()].clone(),
                            addend: *addend,
                            is_tls: false,
                        });
                    }
                }
            }
            Opcode::SymbolAddr | Opcode::TlsAddr => {
                let dst = self.vreg_of(v);
                out.push(MInst::LeaSymbol {
                    dst: Reg::Virt(dst),
                    symbol: self.func.symbols[rec.aux as usize].clone(),
                    addend: 0,
                    is_tls: rec.op == Opcode::TlsAddr,
                });
            }
            Opcode::Copy | Opcode::Opaque | Opcode::Cast => {
                let src_id = ValueId(rec.a);
                if rec.op == Opcode::Cast {
                    let ckind = decode_cast(rec.aux);
                    match ckind {
                        CastKind::FloatToFloat => {
                            let dst = self.vreg_of(v);
                            let src_is_f32 =
                                self.float_bits_of_ty(self.func.ty(src_id)).unwrap_or(false);
                            let dst_is_f32 =
                                self.float_bits_of_ty(self.func.ty(v)).unwrap_or(false);
                            let src_f = self.ensure_float_vreg(src_id, src_is_f32, out);
                            out.push(MInst::FloatToFloatXmm {
                                src_is_f32,
                                dst_is_f32,
                                dst: XmmOperand::Virt(dst),
                                src: XmmOperand::Virt(src_f),
                            });
                            return;
                        }
                        CastKind::IntToFloat => {
                            let dst = self.vreg_of(v);
                            let src_g = self.ensure_gpr_vreg(src_id, out);
                            let (src_bits, mut src_signed) = self
                                .func
                                .scalar_int_info(self.func.ty(src_id))
                                .unwrap_or((64, false));
                            let dst_is_f32 =
                                self.float_bits_of_ty(self.func.ty(v)).unwrap_or(false);
                            // Wave 21 (`x64_float_u64_nonneg`): when a `u64` value is proven
                            // `<= i64::MAX`, its unsigned and signed bit patterns represent the
                            // exact same integer, so we can emit a single `cvtsi2sd`/`cvtsi2ss`
                            // instead of the 7-instruction high-bit test/branch sequence.
                            if src_bits == 64
                                && !src_signed
                                && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_float_u64_nonneg")
                                && matches!(
                                    self.func.fact(src_id),
                                    kfrc_cfg_ir::ir::ValueFact::Const(c) if c <= i64::MAX as u64
                                )
                                || (src_bits == 64
                                    && !src_signed
                                    && !kfrc_cfg_ir::PassEnv::get()
                                        .is_disabled("x64_float_u64_nonneg")
                                    && matches!(
                                        self.func.fact(src_id),
                                        kfrc_cfg_ir::ir::ValueFact::UnsignedRange { max, .. }
                                            if max <= i64::MAX as u64
                                    ))
                            {
                                src_signed = true;
                            }
                            let tmp_gpr = (src_bits == 64 && !src_signed)
                                .then(|| Reg::Virt(self.alloc_vreg()));
                            out.push(MInst::IntToFloatXmm {
                                src_bits,
                                src_signed,
                                dst_is_f32,
                                dst: XmmOperand::Virt(dst),
                                src: Reg::Virt(src_g),
                                tmp_gpr,
                            });
                            return;
                        }
                        CastKind::FloatToInt => {
                            let dst = self.vreg_of(v);
                            let src_is_f32 =
                                self.float_bits_of_ty(self.func.ty(src_id)).unwrap_or(false);
                            let src_f = self.ensure_float_vreg(src_id, src_is_f32, out);
                            let (dst_bits, dst_signed) = self
                                .func
                                .scalar_int_info(self.func.ty(v))
                                .unwrap_or((64, true));
                            let (tmp_xmm1, tmp_xmm2) = if dst_bits == 64 && !dst_signed {
                                (
                                    Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Float))),
                                    Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Float))),
                                )
                            } else {
                                (None, None)
                            };
                            out.push(MInst::FloatToIntXmm {
                                src_is_f32,
                                dst_bits,
                                dst_signed,
                                dst: Reg::Virt(dst),
                                src: XmmOperand::Virt(src_f),
                                tmp_xmm1,
                                tmp_xmm2,
                            });
                            return;
                        }
                        _ => {}
                    }
                }
                // L8: Explicit Bank 0 <-> Bank 1 transitions for Float destinations!
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
                    if self.is_float_val(src_id) {
                        let sf = self.vreg_of(src_id);
                        if self.val_to_vreg[v.index()].is_none() {
                            self.val_to_vreg[v.index()] = Some(sf);
                        } else {
                            let df = self.vreg_of(v);
                            if df != sf {
                                out.push(MInst::MovXmm {
                                    dst: XmmOperand::Virt(df),
                                    src: XmmOperand::Virt(sf),
                                });
                            }
                        }
                    } else {
                        let sg = self.ensure_gpr_vreg(src_id, out);
                        let df = self.vreg_of(v);
                        out.push(MInst::MovToXmm {
                            xmm: XmmOperand::Virt(df),
                            src: Reg::Virt(sg),
                            is_f32,
                        });
                    }
                    return;
                }
                // Bank-1 128/256/512-bit SIMD destinations (`Copy`/`Opaque`/`Transmute`).
                if let Some(cls) = self.vec_class_of_ty(self.func.ty(v)) {
                    let bits = match cls {
                        RegClass::Vec512 => 512,
                        RegClass::Vec256 => 256,
                        _ => 128,
                    };
                    let sx = self.ensure_vec_vreg(src_id, bits, out);
                    let src_same_class = self.vreg_classes[sx.0 as usize] == cls;
                    if self.val_to_vreg[v.index()].is_none() && src_same_class {
                        self.val_to_vreg[v.index()] = Some(sx);
                    } else {
                        let dx = self.vreg_of(v);
                        if dx != sx {
                            match cls {
                                RegClass::Vec256 => out.push(MInst::MovVecWide {
                                    dst: XmmOperand::Virt(dx),
                                    src: XmmOperand::Virt(sx),
                                    is_512: false,
                                }),
                                RegClass::Vec512 => out.push(MInst::MovVecWide {
                                    dst: XmmOperand::Virt(dx),
                                    src: XmmOperand::Virt(sx),
                                    is_512: true,
                                }),
                                _ => out.push(MInst::MovXmm {
                                    dst: XmmOperand::Virt(dx),
                                    src: XmmOperand::Virt(sx),
                                }),
                            }
                        }
                    }
                    return;
                }
                let src = self.ensure_gpr_vreg(src_id, out);
                if rec.op == Opcode::Cast {
                    let ckind = decode_cast(rec.aux);
                    if ckind == CastKind::IntToInt {
                        let dst_128 = self.is_128_int(self.func.ty(v));
                        let src_128 = self.is_128_int(self.func.ty(src_id));
                        if dst_128.is_some() && src_128.is_none() {
                            let (src_bits, src_signed) = self
                                .func
                                .scalar_int_info(self.func.ty(src_id))
                                .unwrap_or((64, false));
                            let lo = if src_signed && src_bits < 64 {
                                self.emit_sext_from_bits(src, src_bits, out)
                            } else if !src_signed && src_bits < 64 {
                                self.emit_mask_bits(src, src_bits, out)
                            } else {
                                src
                            };
                            let dst = self.vreg_of(v);
                            if dst != lo {
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(lo),
                                });
                            }
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            if src_signed {
                                out.push(MInst::AluRI {
                                    op: AluOp::Sar,
                                    dst: Reg::Virt(hi),
                                    lhs: Reg::Virt(lo),
                                    imm: 63,
                                    is_32: false,
                                });
                            } else {
                                self.remat_consts.insert(hi, 0);
                                out.push(MInst::MovImm {
                                    dst: Reg::Virt(hi),
                                    imm: 0,
                                });
                            }
                            return;
                        }
                        if dst_128.is_none()
                            && let Some((src_bits, true)) = self.func.scalar_int_info(self.func.ty(src_id))
                            && let Some((dst_bits, dst_signed)) = self.func.scalar_int_info(self.func.ty(v))
                            && src_bits < 64
                            && src_bits < dst_bits
                        {
                            let sext = self.emit_sext_from_bits(src, src_bits, out);
                            let fin = if !dst_signed && dst_bits < 64 {
                                self.emit_mask_bits(sext, dst_bits, out)
                            } else {
                                sext
                            };
                            if self.val_to_vreg[v.index()].is_none() {
                                self.val_to_vreg[v.index()] = Some(fin);
                            } else {
                                let dst = self.vreg_of(v);
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(fin),
                                });
                            }
                            return;
                        }
                    }
                    // Signed narrowing (`u64/u32/u8/i64/i32 -> i8/i16/i32`) for IntToInt & Transmute:
                    // must sign-extend from `dst_bits` so comparisons & `Div` see canonical signed bits!
                    // Skip sign-extension when `ValueFact` already proves the source fits in signed
                    // `dst_bits` (`[0 .. 2^(dst_bits-1)-1]` or signed range within `dst_bits`)!
                    if matches!(ckind, CastKind::IntToInt | CastKind::Transmute)
                        && self.is_128_int(self.func.ty(v)).is_none()
                        && self.float_bits_of_ty(self.func.ty(v)).is_none()
                        && let Some((dst_bits, true)) = self.func.scalar_int_info(self.func.ty(v))
                        && dst_bits < 64
                    {
                        let s_max = (1i64 << (dst_bits - 1)) - 1;
                        let fact_fits_signed = match self.func.fact(src_id) {
                            ValueFact::Const(c) => (c as i64) >= 0 && (c as i64) <= s_max,
                            ValueFact::UnsignedRange { max, .. } => max <= (s_max as u64),
                            _ => false,
                        };
                        let sole_32b_cmp_use = dst_bits == 32
                            && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_dead_sext32")
                            && rec.uses == 1
                            && self
                                .func
                                .scalar_int_info(self.func.ty(src_id))
                                .is_some_and(|(sb, _)| sb == 32)
                            && {
                                let lo = v.0.saturating_add(1);
                                let hi = lo.saturating_add(16).min(self.func.num_insts() as u32);
                                (lo..hi).any(|uid| {
                                    let u = self.func.inst(ValueId(uid));
                                    !u.is_dead()
                                        && u.op == Opcode::BinOp
                                        && matches!(
                                            decode_binop(u.aux),
                                            BinaryOp::Eq
                                                | BinaryOp::Ne
                                                | BinaryOp::Lt
                                                | BinaryOp::Le
                                                | BinaryOp::Gt
                                                | BinaryOp::Ge
                                        )
                                        && (u.a == v.0 || u.b == v.0)
                                        && self.is_32_cmp(self.func.ty(ValueId(u.a)), u.is_signed())
                                })
                            };
                        let already_narrow_signed = fact_fits_signed
                            || sole_32b_cmp_use
                            || self
                                .func
                                .scalar_int_info(self.func.ty(src_id))
                                .is_some_and(|(sb, ss)| {
                                    (ss && sb <= dst_bits) || (!ss && sb < dst_bits)
                                });
                        if !already_narrow_signed {
                            let sext = self.emit_sext_from_bits(src, dst_bits, out);
                            if self.val_to_vreg[v.index()].is_none() {
                                self.val_to_vreg[v.index()] = Some(sext);
                            } else {
                                let dst = self.vreg_of(v);
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(sext),
                                });
                            }
                            return;
                        }
                    }
                }
                let dst_trunc_bits = if rec.op == Opcode::Cast
                    && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
                {
                    if let Some((dst_bits, false)) = self.func.scalar_int_info(self.func.ty(v))
                        && dst_bits < 64
                        && dst_bits <= 31
                    {
                        Some(dst_bits)
                    } else if decode_cast(rec.aux) == CastKind::Transmute
                        && self.func.scalar_int_info(self.func.ty(v)).is_none()
                        && self.float_bits_of_ty(self.func.ty(v)).is_none()
                        && self.vec_class_of_ty(self.func.ty(v)).is_none()
                        && self
                            .func
                            .scalar_int_info(self.func.ty(src_id))
                            .is_some_and(|(_, src_signed)| src_signed)
                        && let Some(sa) = self.func.types.size_align(self.func.ty(v))
                        && matches!(sa.size, 1 | 2)
                    {
                        Some((sa.size * 8) as u8)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let need_trunc_mask = if let Some(dst_bits) = dst_trunc_bits {
                    // Skip redundant `and $mask` when widening an already-narrow unsigned value
                    // OR when `ValueFact` already proves the source fits in `0..=(1<<dst_bits)-1`!
                    let u_max = (1u64 << dst_bits) - 1;
                    let fact_fits_unsigned = match self.func.fact(src_id) {
                        ValueFact::Const(c) => c <= u_max,
                        ValueFact::UnsignedRange { max, .. } => max <= u_max,
                        _ => false,
                    };
                    let already_narrow_unsigned = fact_fits_unsigned
                        || self
                            .func
                            .scalar_int_info(self.func.ty(src_id))
                            .is_some_and(|(src_bits, src_signed)| !src_signed && src_bits <= dst_bits);
                    if already_narrow_unsigned {
                        None
                    } else {
                        Some(u_max as i32)
                    }
                } else {
                    None
                };
                let dst_is_4b_adt_from_signed = decode_cast(rec.aux) == CastKind::Transmute
                    && self.func.scalar_int_info(self.func.ty(v)).is_none()
                    && self.float_bits_of_ty(self.func.ty(v)).is_none()
                    && self.vec_class_of_ty(self.func.ty(v)).is_none()
                    && self
                        .func
                        .scalar_int_info(self.func.ty(src_id))
                        .is_some_and(|(_, src_signed)| src_signed)
                    && self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size == 4);
                let need_zext_32 = rec.op == Opcode::Cast
                    && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
                    && (self.func.scalar_int_info(self.func.ty(v)) == Some((32, false))
                        || dst_is_4b_adt_from_signed)
                    && !matches!(
                        self.func.fact(src_id),
                        ValueFact::Const(c) if c <= u32::MAX as u64
                    )
                    && !matches!(
                        self.func.fact(src_id),
                        ValueFact::UnsignedRange { max, .. } if max <= u32::MAX as u64
                    )
                    && self
                        .func
                        .scalar_int_info(self.func.ty(src_id))
                        .is_none_or(|(sb, ss)| ss || sb > 32);
                let dst_keeps_hi = rec.op != Opcode::Cast
                    || self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_none_or(|sa| sa.size > 8);
                if let Some(mask) = need_trunc_mask {
                    let dst = self.vreg_of(v);
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(src),
                        imm: mask,
                        is_32: true,
                    });
                } else if need_zext_32 {
                    // 32-bit `mov r32, r32` zero-extends to 64-bit in 2 bytes & 0 cycles on Zen 4!
                    let dst = self.vreg_of(v);
                    out.push(MInst::Mov32 {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    });
                } else {
                    let src_has_hi = self.val_to_vreg_hi[rec.a as usize].is_some()
                        || self.vec_class_of_ty(self.func.ty(src_id)) == Some(RegClass::Vec128);
                    if self.val_to_vreg[v.index()].is_none() {
                        // Zero-copy VReg aliasing: no `mov` instruction emitted!
                        self.val_to_vreg[v.index()] = Some(src);
                        if dst_keeps_hi && src_has_hi {
                            let hi = self.ensure_gpr_hi_vreg(src_id, out);
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                        }
                    } else {
                        let dst = self.vreg_of(v);
                        if dst != src {
                            out.push(MInst::Mov {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(src),
                            });
                        }
                        if dst_keeps_hi && src_has_hi {
                            let s_hi = self.ensure_gpr_hi_vreg(src_id, out);
                            if let Some(d_hi) = self.val_to_vreg_hi[v.index()] {
                                if d_hi != s_hi {
                                    out.push(MInst::Mov {
                                        dst: Reg::Virt(d_hi),
                                        src: Reg::Virt(s_hi),
                                    });
                                }
                            } else {
                                self.val_to_vreg_hi[v.index()] = Some(s_hi);
                            }
                        }
                    }
                }
            }
            Opcode::BinOp => {
                let op = decode_binop(rec.aux);
                let (lhs_id, rhs_id) = low_operands.unwrap_or((ValueId(rec.a), ValueId(rec.b)));
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(lhs_id)) {
                    let dst = self.vreg_of(v);
                    let lhs_f = self.ensure_float_vreg(lhs_id, is_f32, out);
                    let rhs_f = self.ensure_float_vreg(rhs_id, is_f32, out);
                    if matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                    ) {
                        out.push(MInst::FloatCmpXmm {
                            op,
                            is_f32,
                            dst: Reg::Virt(dst),
                            lhs: XmmOperand::Virt(lhs_f),
                            rhs: XmmOperand::Virt(rhs_f),
                        });
                    } else if op == BinaryOp::Rem {
                        self.has_calls = true;
                        out.push(MInst::CallDirect {
                            symbol: if is_f32 { "fmodf" } else { "fmod" }.to_owned(),
                            args: Vec::new(),
                            stack_args: Vec::new(),
                            ret: None,
                            ret2: None,
                            xmm_args: vec![
                                (0, XmmOperand::Virt(lhs_f)),
                                (1, XmmOperand::Virt(rhs_f)),
                            ],
                            xmm_rets: vec![(0, XmmOperand::Virt(dst))],
                            has_wide_vec_arg: false,
                            varargs_al: None,
                            preserve_most: false,
                            extra_rets: Vec::new(),
                        });
                    } else {
                        out.push(MInst::FloatBinOpXmm {
                            op,
                            is_f32,
                            dst: XmmOperand::Virt(dst),
                            lhs: XmmOperand::Virt(lhs_f),
                            rhs: XmmOperand::Virt(rhs_f),
                        });
                    }
                    return;
                }
                if let Some(signed_128) = self.is_128_int(self.func.ty(lhs_id)) {
                    self.lower_binop_128(v, op, signed_128, lhs_id, rhs_id, out);
                    return;
                }
                let dst = self.vreg_of(v);
                let lhs = self.ensure_gpr_vreg(lhs_id, out);
                if let Some(cc) = binop_to_cc(op, rec.is_signed()) {
                    self.emit_cmp(v, fused_load, out);
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc,
                    });
                } else if op == BinaryOp::Cmp {
                    let is_32 = self.is_32_cmp(self.func.ty(lhs_id), rec.is_signed());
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
                    let (gt_cc, lt_cc) = if rec.is_signed() {
                        (CondCode::G, CondCode::L)
                    } else {
                        (CondCode::A, CondCode::B)
                    };
                    let tmp_lt = self.alloc_vreg();
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc: gt_cc,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(tmp_lt),
                        cc: lt_cc,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(dst),
                        rhs: Reg::Virt(tmp_lt),
                        is_32: true,
                    });
                    // `Ordering` is `#[repr(i8)]` (`0xff` for Less, `0x00` for Equal, `0x01` for Greater).
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(dst),
                        imm: 0xff,
                        is_32: true,
                    });
                } else if matches!(op, BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem) {
                    let int_info = self.func.scalar_int_info(self.func.ty(lhs_id));
                    let is_signed_div = rec.is_signed()
                        || matches!(int_info, Some((_, true)));
                    let bits = int_info.map_or(64, |(b, _)| b);
                    let allow_sdiv_const =
                        !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_sdiv_const");
                    let signed_nonneg_pos_const = if allow_sdiv_const
                        && is_signed_div
                        && matches!(bits, 8 | 16 | 32 | 64)
                        && let Some(d_raw) = self.const_u64(rhs_id)
                    {
                        let d_signed = if bits == 64 {
                            d_raw as i64
                        } else {
                            let sh = 64 - u32::from(bits);
                            ((d_raw << sh) as i64) >> sh
                        };
                        let signed_max = (1u64 << (bits - 1)) - 1;
                        let lhs_nonneg = match self.func.fact(lhs_id) {
                            ValueFact::Const(c) => (c & (u64::MAX >> (64 - bits))) <= signed_max,
                            ValueFact::UnsignedRange { max, .. } => max <= signed_max,
                            _ => false,
                        };
                        if d_signed >= 1 && lhs_nonneg {
                            Some(d_signed as u64)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(d_pos) = signed_nonneg_pos_const
                        && self.try_lower_unsigned_const_div_rem(
                            dst,
                            lhs,
                            d_pos,
                            bits,
                            op == BinaryOp::Rem,
                            self.func.fact(lhs_id),
                            out,
                        )
                    {
                        if bits < 32 {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    } else if !is_signed_div
                        && let Some(d_const) = self.const_u64(rhs_id)
                        && d_const >= 1
                        && self.try_lower_unsigned_const_div_rem(
                            dst,
                            lhs,
                            d_const,
                            bits,
                            op == BinaryOp::Rem,
                            self.func.fact(lhs_id),
                            out,
                        )
                    {
                        if let Some((bits, _)) = int_info
                            && bits < 32
                        {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    } else if allow_sdiv_const
                        && is_signed_div
                        && let Some(d_raw) = self.const_u64(rhs_id)
                        && self.try_lower_signed_const_div_rem(
                            dst,
                            lhs,
                            d_raw,
                            bits,
                            op == BinaryOp::Rem,
                            out,
                        )
                    {
                        if bits < 32 {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        let allow_div32 = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_div32");
                        let fits_u32 = |vid: ValueId| -> bool {
                            matches!(
                                self.func.fact(vid),
                                ValueFact::Const(c) if c <= u32::MAX as u64
                            ) || matches!(
                                self.func.fact(vid),
                                ValueFact::UnsignedRange { max, .. } if max <= u32::MAX as u64
                            )
                        };
                        let is_32_div = allow_div32
                            && match int_info {
                                Some((bits, _)) if bits <= 32 => true,
                                Some((64, false)) if !is_signed_div => {
                                    fits_u32(lhs_id) && fits_u32(rhs_id)
                                }
                                _ => false,
                            };
                        let (div_lhs, div_rhs) = if let Some((bits, signed)) = int_info
                            && bits < if is_32_div { 32 } else { 64 }
                        {
                            if signed || rec.is_signed() {
                                (
                                    self.emit_sext_from_bits(lhs, bits, out),
                                    self.emit_sext_from_bits(rhs, bits, out),
                                )
                            } else {
                                (
                                    self.emit_mask_bits(lhs, bits, out),
                                    self.emit_mask_bits(rhs, bits, out),
                                )
                            }
                        } else {
                            (lhs, rhs)
                        };
                        out.push(MInst::Div {
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(div_lhs),
                            rhs: Reg::Virt(div_rhs),
                            signed: is_signed_div,
                            is_rem: op == BinaryOp::Rem,
                            is_32: is_32_div,
                        });
                        if let Some((bits, _)) = int_info {
                            if bits < 32 {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            } else if bits == 32 && is_signed_div && is_32_div {
                                out.push(MInst::Movsx {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(dst),
                                    src_bits: 32,
                                });
                            }
                        }
                    }
                } else if let Some(alu) = binop_to_alu(op, rec.is_signed()) {
                    let dst_ty = self.func.ty(v);
                    // Wave E3: Fuse 64-bit `(lo >> k) | (hi << (64 - k))` (including `legalize_i128`
                    // constant 128-bit shifts!) into a single hardware `shrdq $k, hi, dst`.
                    if alu == AluOp::Or
                        && matches!(self.func.scalar_int_info(dst_ty), Some((64, _)))
                        && let Some((lo_id, hi_id, imm)) = self.match_shrd64_or(lhs_id, rhs_id)
                    {
                        let lo = self.vreg_of(lo_id);
                        let hi = self.vreg_of(hi_id);
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(lo),
                            hi: Reg::Virt(hi),
                            imm,
                        });
                        return;
                    }
                    let narrow_info = self
                        .func
                        .scalar_int_info(dst_ty)
                        .filter(|&(bits, _)| bits < 32);
                    let is_32 = self.is_32_alu(dst_ty, alu);
                    let is_shift = matches!(alu, AluOp::Shl | AluOp::Shr | AluOp::Sar);
                    if let Some(imm) = self.const_i32(rhs_id) {
                        let eff_imm = if is_shift
                            && let Some((bits, _)) = narrow_info
                            && bits.is_power_of_two()
                        {
                            imm & (i32::from(bits) - 1)
                        } else {
                            imm
                        };
                        let lowered_lea_mul = alu == AluOp::Imul
                            && narrow_info.is_none()
                            && !kfrc_cfg_ir::PassEnv::get().is_disabled("lea_mul")
                            && match (eff_imm, is_32) {
                                (3, false) => {
                                    out.push(MInst::Lea {
                                        dst: Reg::Virt(dst),
                                        mem: MemOp {
                                            base: Reg::Virt(lhs),
                                            index: Some((Reg::Virt(lhs), 2)),
                                            disp: 0,
                                        },
                                    });
                                    true
                                }
                                (5, false) => {
                                    out.push(MInst::Lea {
                                        dst: Reg::Virt(dst),
                                        mem: MemOp {
                                            base: Reg::Virt(lhs),
                                            index: Some((Reg::Virt(lhs), 4)),
                                            disp: 0,
                                        },
                                    });
                                    true
                                }
                                (9, false) => {
                                    out.push(MInst::Lea {
                                        dst: Reg::Virt(dst),
                                        mem: MemOp {
                                            base: Reg::Virt(lhs),
                                            index: Some((Reg::Virt(lhs), 8)),
                                            disp: 0,
                                        },
                                    });
                                    true
                                }
                                // `x * 10 = (x + x * 4) * 2`: 2-cycle fast-LEA + add on ALU/AGU
                                // ports instead of 3-cycle serial `imul` (exact for both 32b and 64b).
                                (10, _) => {
                                    let tmp = self.alloc_vreg();
                                    out.push(MInst::Lea {
                                        dst: Reg::Virt(tmp),
                                        mem: MemOp {
                                            base: Reg::Virt(lhs),
                                            index: Some((Reg::Virt(lhs), 4)),
                                            disp: 0,
                                        },
                                    });
                                    out.push(MInst::AluRR {
                                        op: AluOp::Add,
                                        dst: Reg::Virt(dst),
                                        lhs: Reg::Virt(tmp),
                                        rhs: Reg::Virt(tmp),
                                        is_32,
                                    });
                                    true
                                }
                                // Wave 20 (`x64_mul_lea_3x`): Strength-reduce `*3*2^k`, `*5*2^k`,
                                // `*9*2^k` (`6, 12, 24, 20, 40, 18, 36, 72`) to fast `lea + add/shl`.
                                (k @ (6 | 12 | 24 | 20 | 40 | 18 | 36 | 72), false)
                                    if !kfrc_cfg_ir::PassEnv::get()
                                        .is_disabled("x64_mul_lea_3x") =>
                                {
                                    let (scale, shift): (u8, i32) = match k {
                                        6 => (2, 1),
                                        12 => (2, 2),
                                        24 => (2, 3),
                                        20 => (4, 2),
                                        40 => (4, 3),
                                        18 => (8, 1),
                                        36 => (8, 2),
                                        72 => (8, 3),
                                        _ => unreachable!(),
                                    };
                                    let tmp = self.alloc_vreg();
                                    out.push(MInst::Lea {
                                        dst: Reg::Virt(tmp),
                                        mem: MemOp {
                                            base: Reg::Virt(lhs),
                                            index: Some((Reg::Virt(lhs), scale)),
                                            disp: 0,
                                        },
                                    });
                                    if shift == 1 {
                                        out.push(MInst::AluRR {
                                            op: AluOp::Add,
                                            dst: Reg::Virt(dst),
                                            lhs: Reg::Virt(tmp),
                                            rhs: Reg::Virt(tmp),
                                            is_32: false,
                                        });
                                    } else {
                                        out.push(MInst::AluRI {
                                            op: AluOp::Shl,
                                            dst: Reg::Virt(dst),
                                            lhs: Reg::Virt(tmp),
                                            imm: shift,
                                            is_32: false,
                                        });
                                    }
                                    true
                                }
                                _ => false,
                            };
                        if !lowered_lea_mul {
                            out.push(MInst::AluRI {
                                op: alu,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(lhs),
                                imm: eff_imm,
                                is_32,
                            });
                        }
                    } else {
                        let rhs_raw = self.vreg_of(rhs_id);
                        let rhs = if is_shift
                            && let Some((bits, _)) = narrow_info
                            && bits.is_power_of_two()
                        {
                            let masked = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(masked),
                                lhs: Reg::Virt(rhs_raw),
                                imm: i32::from(bits) - 1,
                                is_32: true,
                            });
                            masked
                        } else {
                            rhs_raw
                        };
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                            is_32,
                        });
                    }
                    if low_operands.is_none() && narrow_info.is_some()
                        && matches!(alu, AluOp::Add | AluOp::Sub | AluOp::Imul | AluOp::Shl)
                    {
                        self.emit_canonicalize_narrow_in_place(dst, dst_ty, out);
                    }
                }
            }
            Opcode::UnaryOp => {
                let src_id = ValueId(rec.a);
                // L9: Float negation flips the IEEE-754 sign bit via GPR XOR and returns to Bank 1.
                if decode_unop(rec.aux) == UnaryOp::Neg
                    && let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v))
                {
                    let dst_f = self.vreg_of(v);
                    let src_g = self.ensure_gpr_vreg(src_id, out);
                    let mask_v = self.alloc_vreg();
                    let mask = if is_f32 {
                        0x8000_0000u64 as i64
                    } else {
                        0x8000_0000_0000_0000u64 as i64
                    };
                    self.remat_consts.insert(mask_v, mask);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(mask_v),
                        imm: mask,
                    });
                    let res_g = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Xor,
                        dst: Reg::Virt(res_g),
                        lhs: Reg::Virt(src_g),
                        rhs: Reg::Virt(mask_v),
                        is_32: is_f32,
                    });
                    out.push(MInst::MovToXmm {
                        xmm: XmmOperand::Virt(dst_f),
                        src: Reg::Virt(res_g),
                        is_f32,
                    });
                    return;
                }
                let dst = self.vreg_of(v);
                let src = self.ensure_gpr_vreg(src_id, out);
                let is_32 = matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((32, _))
                ) || matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((bits, false)) if bits <= 32
                );
                if self.is_128_int(self.func.ty(v)).is_some() {
                    let s_lo = src;
                    let s_hi = self.ensure_gpr_hi_vreg(src_id, out);
                    let d_hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(d_hi);
                    match decode_unop(rec.aux) {
                        UnaryOp::Not => {
                            out.push(MInst::UnaryNot {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(s_lo),
                                is_32: false,
                            });
                            out.push(MInst::UnaryNot {
                                dst: Reg::Virt(d_hi),
                                src: Reg::Virt(s_hi),
                                is_32: false,
                            });
                        }
                        UnaryOp::Neg => {
                            let z = self.alloc_vreg();
                            self.remat_consts.insert(z, 0);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(z),
                                imm: 0,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Sub,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(z),
                                rhs: Reg::Virt(s_lo),
                                is_32: false,
                            });
                            let borrow = self.alloc_vreg();
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(s_lo),
                                imm: 0,
                                is_32: false,
                            });
                            out.push(MInst::SetCc {
                                dst: Reg::Virt(borrow),
                                cc: CondCode::Ne,
                            });
                            let neg_hi = self.alloc_vreg();
                            out.push(MInst::UnaryNeg {
                                dst: Reg::Virt(neg_hi),
                                src: Reg::Virt(s_hi),
                                is_32: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Sub,
                                dst: Reg::Virt(d_hi),
                                lhs: Reg::Virt(neg_hi),
                                rhs: Reg::Virt(borrow),
                                is_32: false,
                            });
                        }
                        UnaryOp::PtrMetadata => {
                            out.push(MInst::Mov {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(s_hi),
                            });
                        }
                    }
                    return;
                }
                match decode_unop(rec.aux) {
                    UnaryOp::Neg => {
                        out.push(MInst::UnaryNeg {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(src),
                            is_32,
                        });
                        if self
                            .func
                            .scalar_int_info(self.func.ty(v))
                            .is_some_and(|(bits, _)| bits < 32)
                        {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    }
                    UnaryOp::Not => {
                        let dst_ty = self.func.ty(v);
                        if matches!(self.func.types.shape(dst_ty), TypeShape::Bool) {
                            // Logical `!bool` in Rust MIR is `UnaryOp::Not` — flip bit 0 only!
                            out.push(MInst::AluRI {
                                op: AluOp::Xor,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(src),
                                imm: 1,
                                is_32: true,
                            });
                        } else {
                            out.push(MInst::UnaryNot {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(src),
                                is_32,
                            });
                            if self
                                .func
                                .scalar_int_info(dst_ty)
                                .is_some_and(|(bits, signed)| !signed && bits < 32)
                            {
                                self.emit_canonicalize_narrow_in_place(dst, dst_ty, out);
                            }
                        }
                    }
                    UnaryOp::PtrMetadata => out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    }),
                }
            }
            Opcode::Select => {
                let c_id = ValueId(rec.aux);
                let c = self.ensure_gpr_vreg(c_id, out);
                let t_id = ValueId(rec.a);
                let e_id = ValueId(rec.b);
                let is_32_cmp = self.is_32_cmp(self.func.ty(c_id), false);
                // L10: Float Select transfers through GPR CMov and returns to Bank 1.
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
                    let dst_f = self.vreg_of(v);
                    let t_g = self.ensure_gpr_vreg(t_id, out);
                    let e_g = self.ensure_gpr_vreg(e_id, out);
                    let sel_g = self.alloc_vreg();
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(c),
                        imm: 0,
                        is_32: is_32_cmp,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(sel_g),
                        cc: CondCode::Ne,
                        src: Reg::Virt(t_g),
                        fallback: Reg::Virt(e_g),
                        is_32: is_f32,
                    });
                    out.push(MInst::MovToXmm {
                        xmm: XmmOperand::Virt(dst_f),
                        src: Reg::Virt(sel_g),
                        is_f32,
                    });
                    return;
                }
                if let Some(cls) = self.vec_class_of_ty(self.func.ty(v)) {
                    self.lower_vec_select(v, cls, c, is_32_cmp, t_id, e_id, out);
                    return;
                }
                let dst = self.vreg_of(v);
                let t = self.ensure_gpr_vreg(t_id, out);
                let e = self.ensure_gpr_vreg(e_id, out);
                let is_32_val = matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((32, _))
                ) || matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((bits, false)) if bits <= 32
                );
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(c),
                    imm: 0,
                    is_32: is_32_cmp,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(t),
                    fallback: Reg::Virt(e),
                    is_32: is_32_val,
                });
                if self.val_to_vreg_hi[rec.a as usize].is_some()
                    || self.val_to_vreg_hi[rec.b as usize].is_some()
                    || self.vec_class_of_ty(self.func.ty(t_id)) == Some(RegClass::Vec128)
                    || self.vec_class_of_ty(self.func.ty(e_id)) == Some(RegClass::Vec128)
                {
                    let t_hi = self.ensure_gpr_hi_vreg(t_id, out);
                    let e_hi = self.ensure_gpr_hi_vreg(e_id, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(c),
                        imm: 0,
                        is_32: is_32_cmp,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(d_hi),
                        cc: CondCode::Ne,
                        src: Reg::Virt(t_hi),
                        fallback: Reg::Virt(e_hi),
                        is_32: false,
                    });
                }
            }
            Opcode::CheckedBinOp => {
                self.lower_checked_binop(v, out);
            }
            Opcode::IntIntrinsic => {
                self.lower_int_intrinsic(v, out);
            }
            Opcode::CopyBytes => {
                self.lower_copy_bytes(v, out);
            }
            Opcode::SlotAddr => {
                let dst = self.vreg_of(v);
                let off = self.slot_offsets[rec.aux as usize];
                out.push(MInst::SlotAddr {
                    dst: Reg::Virt(dst),
                    slot_offset: off,
                });
            }
            Opcode::FieldAddr => {
                let dst = self.vreg_of(v);
                let base = self.vreg_of(ValueId(rec.a));
                out.push(MInst::Lea {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Virt(base), rec.aux as i32),
                });
            }
            Opcode::IndexAddr => {
                let dst = self.vreg_of(v);
                let base = self.vreg_of(ValueId(rec.a));
                let stride = rec.aux;
                // Wave 6C (`wave6_algebra`): Fold constant-index `IndexAddr` (including negative
                // offsets with stride > 8 such as `hashbrown` `idx = -1, stride = 16`) into a
                // single `lea dst, [base + disp]` instead of runtime `shl/imul + add`!
                if !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra")
                    && let Some(k) = self.const_i32(ValueId(rec.b))
                    && let Some(scaled64) = i64::from(k).checked_mul(i64::from(stride))
                    && let Ok(disp) = i32::try_from(scaled64)
                {
                    if disp == 0 {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(base),
                        });
                    } else {
                        out.push(MInst::Lea {
                            dst: Reg::Virt(dst),
                            mem: MemOp::base_disp(Reg::Virt(base), disp),
                        });
                    }
                    return;
                }
                let idx = self.vreg_of(ValueId(rec.b));
                if matches!(stride, 1 | 2 | 4 | 8) {
                    // Addressing-mode SIB LEA fusion: `lea dst, [base + idx * stride]`!
                    out.push(MInst::Lea {
                        dst: Reg::Virt(dst),
                        mem: MemOp {
                            base: Reg::Virt(base),
                            index: Some((Reg::Virt(idx), stride as u8)),
                            disp: 0,
                        },
                    });
                } else if stride.is_power_of_two() && stride > 8 {
                    let scaled = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Shl,
                        dst: Reg::Virt(scaled),
                        lhs: Reg::Virt(idx),
                        imm: stride.trailing_zeros() as i32,
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(base),
                        rhs: Reg::Virt(scaled),
                        is_32: false,
                    });
                } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_mul_lea_3x")
                    && let Some((mul_scale, sib_scale)) = match stride {
                        3 => Some((2u8, 1u8)),
                        5 => Some((4, 1)),
                        9 => Some((8, 1)),
                        6 => Some((2, 2)),
                        12 => Some((2, 4)),
                        24 => Some((2, 8)),
                        10 => Some((4, 2)),
                        20 => Some((4, 4)),
                        40 => Some((4, 8)),
                        18 => Some((8, 2)),
                        36 => Some((8, 4)),
                        72 => Some((8, 8)),
                        _ => None,
                    }
                {
                    // Wave 20 (`x64_mul_lea_3x`): 2-cycle `lea (idx, idx, m-1), tmp; lea (base, tmp, s), dst`
                    // instead of 4-cycle `imul + add` for 12B/24B/etc. struct indexing!
                    let tmp = self.alloc_vreg();
                    out.push(MInst::Lea {
                        dst: Reg::Virt(tmp),
                        mem: MemOp {
                            base: Reg::Virt(idx),
                            index: Some((Reg::Virt(idx), mul_scale)),
                            disp: 0,
                        },
                    });
                    out.push(MInst::Lea {
                        dst: Reg::Virt(dst),
                        mem: MemOp {
                            base: Reg::Virt(base),
                            index: Some((Reg::Virt(tmp), sib_scale)),
                            disp: 0,
                        },
                    });
                } else {
                    let scaled = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(scaled),
                        lhs: Reg::Virt(idx),
                        imm: stride as i32,
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(base),
                        rhs: Reg::Virt(scaled),
                        is_32: false,
                    });
                }
            }
            Opcode::Load => self.lower_load_inst(v, rec, out),
            Opcode::Store => self.lower_store_inst(rec, out),
            Opcode::PackWords => {
                // L12: Pack two scalar words (converting Bank-1 floats into Bank-0 GPR bits).
                let lo = self.ensure_gpr_vreg(ValueId(rec.a), out);
                let hi = self.ensure_gpr_vreg(ValueId(rec.b), out);
                self.val_to_vreg[v.index()] = Some(lo);
                self.val_to_vreg_hi[v.index()] = Some(hi);
            }
            Opcode::ExtractWord => {
                let src_id = ValueId(rec.a);
                if rec.aux == 0
                    && let Some(cls) = self.vec_class_of_ty(self.func.ty(v))
                {
                    let bits = match cls {
                        RegClass::Vec512 => 512,
                        RegClass::Vec256 => 256,
                        _ => 128,
                    };
                    let sx = self.ensure_vec_vreg(src_id, bits, out);
                    self.val_to_vreg[v.index()] = Some(sx);
                    return;
                }
                let chosen_gpr = if rec.aux == 1 {
                    self.ensure_gpr_hi_vreg(src_id, out)
                } else {
                    self.ensure_gpr_vreg(src_id, out)
                };
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
                    let dst_f = self.vreg_of(v);
                    out.push(MInst::MovToXmm {
                        xmm: XmmOperand::Virt(dst_f),
                        src: Reg::Virt(chosen_gpr),
                        is_f32,
                    });
                    return;
                }
                let dst_is_pair = self
                    .func
                    .types
                    .size_align(self.func.ty(v))
                    .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                if self.val_to_vreg[v.index()].is_none() {
                    self.val_to_vreg[v.index()] = Some(chosen_gpr);
                } else {
                    let dst = self.vreg_of(v);
                    if dst != chosen_gpr {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(chosen_gpr),
                        });
                    }
                }
                if rec.aux == 0
                    && dst_is_pair
                    && (self.val_to_vreg_hi[src_id.index()].is_some()
                        || self.vec_class_of_ty(self.func.ty(src_id)) == Some(RegClass::Vec128))
                {
                    let s_hi = self.ensure_gpr_hi_vreg(src_id, out);
                    if let Some(d_hi) = self.val_to_vreg_hi[v.index()] {
                        if d_hi != s_hi {
                            out.push(MInst::Mov {
                                dst: Reg::Virt(d_hi),
                                src: Reg::Virt(s_hi),
                            });
                        }
                    } else {
                        self.val_to_vreg_hi[v.index()] = Some(s_hi);
                    }
                }
            }
            Opcode::FloatIntrinsic => {
                let fop = decode_float_intrinsic(rec.aux);
                let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
                let dst = self.vreg_of(v);
                let op0_ty = ops
                    .first()
                    .map(|&raw| self.func.ty(ValueId(raw)))
                    .unwrap_or_else(|| self.func.ty(v));
                let is_f32 = self
                    .float_bits_of_ty(op0_ty)
                    .or_else(|| self.float_bits_of_ty(self.func.ty(v)))
                    .unwrap_or(false);
                match fop {
                    FloatIntrinsic::Abs => {
                        // L9: Clear sign bit via Bank-0 GPR and move back to Bank-1 Float.
                        let a = self.ensure_gpr_vreg(ValueId(ops[0]), out);
                        let res_g = self.alloc_vreg();
                        if is_f32 {
                            out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(res_g),
                                lhs: Reg::Virt(a),
                                imm: 0x7fff_ffff,
                                is_32: true,
                            });
                        } else {
                            let tmp = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Shl,
                                dst: Reg::Virt(tmp),
                                lhs: Reg::Virt(a),
                                imm: 1,
                                is_32: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Shr,
                                dst: Reg::Virt(res_g),
                                lhs: Reg::Virt(tmp),
                                imm: 1,
                                is_32: false,
                            });
                        }
                        out.push(MInst::MovToXmm {
                            xmm: XmmOperand::Virt(dst),
                            src: Reg::Virt(res_g),
                            is_f32,
                        });
                    }
                    FloatIntrinsic::CopySign => {
                        let a = self.ensure_gpr_vreg(ValueId(ops[0]), out);
                        let b = self.ensure_gpr_vreg(ValueId(ops[1]), out);
                        let sign_mask = if is_f32 {
                            0x8000_0000u64 as i64
                        } else {
                            0x8000_0000_0000_0000u64 as i64
                        };
                        let mag_mask = !sign_mask;
                        let sm_v = self.alloc_vreg();
                        self.remat_consts.insert(sm_v, sign_mask);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(sm_v),
                            imm: sign_mask,
                        });
                        let mm_v = self.alloc_vreg();
                        self.remat_consts.insert(mm_v, mag_mask);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(mm_v),
                            imm: mag_mask,
                        });
                        let mag = self.alloc_vreg();
                        let sgn = self.alloc_vreg();
                        let res_g = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(mag),
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(mm_v),
                            is_32: is_f32,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(sgn),
                            lhs: Reg::Virt(b),
                            rhs: Reg::Virt(sm_v),
                            is_32: is_f32,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst: Reg::Virt(res_g),
                            lhs: Reg::Virt(mag),
                            rhs: Reg::Virt(sgn),
                            is_32: is_f32,
                        });
                        out.push(MInst::MovToXmm {
                            xmm: XmmOperand::Virt(dst),
                            src: Reg::Virt(res_g),
                            is_f32,
                        });
                    }
                    FloatIntrinsic::FloatToIntUnchecked => {
                        let a_f = self.ensure_float_vreg(ValueId(ops[0]), is_f32, out);
                        let (dst_bits, dst_signed) = self
                            .func
                            .scalar_int_info(self.func.ty(v))
                            .unwrap_or((64, true));
                        let (tmp_xmm1, tmp_xmm2) = if dst_bits == 64 && !dst_signed {
                            (
                                Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Float))),
                                Some(XmmOperand::Virt(self.alloc_xmm_vreg(RegClass::Float))),
                            )
                        } else {
                            (None, None)
                        };
                        out.push(MInst::FloatToIntXmm {
                            src_is_f32: is_f32,
                            dst_bits,
                            dst_signed,
                            dst: Reg::Virt(dst),
                            src: XmmOperand::Virt(a_f),
                            tmp_xmm1,
                            tmp_xmm2,
                        });
                    }
                    FloatIntrinsic::Sqrt
                    | FloatIntrinsic::MinNum
                    | FloatIntrinsic::MaxNum
                    | FloatIntrinsic::Minimum
                    | FloatIntrinsic::Maximum => {
                        let lhs_f = self.ensure_float_vreg(ValueId(ops[0]), is_f32, out);
                        let rhs_f = ops.get(1).map(|&raw| {
                            XmmOperand::Virt(self.ensure_float_vreg(ValueId(raw), is_f32, out))
                        });
                        out.push(MInst::FloatUnaryXmm {
                            op: fop,
                            is_f32,
                            dst: XmmOperand::Virt(dst),
                            lhs: XmmOperand::Virt(lhs_f),
                            rhs: rhs_f,
                        });
                    }
                    FloatIntrinsic::Floor
                    | FloatIntrinsic::Ceil
                    | FloatIntrinsic::Trunc
                    | FloatIntrinsic::Round
                    | FloatIntrinsic::RoundTiesEven
                    | FloatIntrinsic::Fma => {
                        self.has_calls = true;
                        let mut xmm_args = Vec::with_capacity(ops.len());
                        for (idx, &raw) in ops.iter().enumerate() {
                            let fv = self.ensure_float_vreg(ValueId(raw), is_f32, out);
                            xmm_args.push((idx as u8, XmmOperand::Virt(fv)));
                        }
                        let sym = match (fop, is_f32) {
                            (FloatIntrinsic::Floor, true) => "floorf",
                            (FloatIntrinsic::Floor, false) => "floor",
                            (FloatIntrinsic::Ceil, true) => "ceilf",
                            (FloatIntrinsic::Ceil, false) => "ceil",
                            (FloatIntrinsic::Trunc, true) => "truncf",
                            (FloatIntrinsic::Trunc, false) => "trunc",
                            (FloatIntrinsic::Round, true) => "roundf",
                            (FloatIntrinsic::Round, false) => "round",
                            (FloatIntrinsic::RoundTiesEven, true) => "rintf",
                            (FloatIntrinsic::RoundTiesEven, false) => "rint",
                            (FloatIntrinsic::Fma, true) => "fmaf",
                            _ => "fma",
                        };
                        out.push(MInst::CallDirect {
                            symbol: sym.to_owned(),
                            args: Vec::new(),
                            stack_args: Vec::new(),
                            ret: None,
                            ret2: None,
                            xmm_args,
                            xmm_rets: vec![(0, XmmOperand::Virt(dst))],
                            has_wide_vec_arg: false,
                            varargs_al: None,
                            preserve_most: false,
                            extra_rets: Vec::new(),
                        });
                    }
                }
            }
            Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 => {
                self.lower_vec_op(v, rec, fused_vec_load, out);
            }
            Opcode::Call => {
                self.rodata_xmm_cache.clear();
                self.lower_call_inst(v, rec, out);
            }
            Opcode::CallIndirect => {
                self.rodata_xmm_cache.clear();
                self.lower_call_indirect_inst(v, rec, out);
            }
            Opcode::InlineAsm => {
                self.lower_inline_asm_inst(rec, out);
            }
            Opcode::Param | Opcode::BlockParam => {}
            op if op.is_sir_only() => {
                unreachable!(
                    "S-IR-only opcode {op:?} must be lowered before x86-64 isel (function `{}`)",
                    self.func.symbol
                );
            }
            _ => unreachable!("unexpected opcode {:?} in x86-64 isel", rec.op),
        }
    }

}
