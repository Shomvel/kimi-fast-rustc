use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_inst(
        &mut self,
        v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let rec = self.func.inst(v);
        match rec.op {
            Opcode::Const => {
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
                    ConstData::ZeroSized => {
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
                let src = self.vreg_of(src_id);
                if rec.op == Opcode::Cast {
                    let ckind = decode_cast(rec.aux);
                    if matches!(
                        ckind,
                        CastKind::IntToFloat | CastKind::FloatToInt | CastKind::FloatToFloat
                    ) {
                        let dst = self.vreg_of(v);
                        let (src_bits, src_signed) = match self.func.types.shape(self.func.ty(src_id)) {
                            TypeShape::Float { bits } => (*bits as u8, true),
                            _ => self.func.scalar_int_info(self.func.ty(src_id)).unwrap_or((64, false)),
                        };
                        let (dst_bits, dst_signed) = match self.func.types.shape(self.func.ty(v)) {
                            TypeShape::Float { bits } => (*bits as u8, true),
                            _ => self.func.scalar_int_info(self.func.ty(v)).unwrap_or((64, false)),
                        };
                        out.push(MInst::FloatCastXmm {
                            kind: ckind,
                            src_bits,
                            src_signed,
                            dst_bits,
                            dst_signed,
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(src),
                        });
                        return;
                    }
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
                        let already_narrow_signed = fact_fits_signed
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
                let need_trunc_mask = if rec.op == Opcode::Cast
                    && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
                    && let Some((dst_bits, false)) = self.func.scalar_int_info(self.func.ty(v))
                    && dst_bits < 64
                    && dst_bits <= 31
                {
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
                let need_zext_32 = rec.op == Opcode::Cast
                    && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
                    && self.func.scalar_int_info(self.func.ty(v)) == Some((32, false))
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
                    let dst_is_pair = self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size == 16);
                    if (dst_is_pair || self.float_bits_of_ty(self.func.ty(v)).is_some())
                        && let Some(&rx) = self.val_to_xmm.get(&src_id)
                    {
                        self.alias_xmm(v, rx);
                        if dst_is_pair && self.xmm_only_vals.contains(&v) {
                            return;
                        }
                    }
                    if self.val_to_vreg[v.index()].is_none() {
                        // Zero-copy VReg aliasing: no `mov` instruction emitted!
                        self.val_to_vreg[v.index()] = Some(src);
                        if dst_keeps_hi
                            && let Some(hi) = self.val_to_vreg_hi[rec.a as usize]
                        {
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
                        if dst_keeps_hi
                            && let Some(s_hi) = self.val_to_vreg_hi[rec.a as usize]
                        {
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
                let dst = self.vreg_of(v);
                let op = decode_binop(rec.aux);
                let lhs_id = ValueId(rec.a);
                let lhs = self.vreg_of(lhs_id);
                let rhs_id = ValueId(rec.b);
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(lhs_id)) {
                    let rhs = self.vreg_of(rhs_id);
                    if matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                    ) {
                        let lhs_x = if let Some(&rx) = self.val_to_xmm.get(&lhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lhs),
                                is_f32,
                            });
                            0
                        };
                        let rhs_x = if let Some(&rx) = self.val_to_xmm.get(&rhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(rhs),
                                is_f32,
                            });
                            1
                        };
                        out.push(MInst::FloatCmpXmm {
                            op,
                            is_f32,
                            dst: Reg::Virt(dst),
                            lhs: lhs_x,
                            rhs: rhs_x,
                        });
                    } else if op == BinaryOp::Rem {
                        self.has_calls = true;
                        if let Some(&rx) = self.val_to_xmm.get(&lhs_id) {
                            out.push(MInst::MovXmm { dst: 0, src: rx });
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lhs),
                                is_f32,
                            });
                        }
                        if let Some(&rx) = self.val_to_xmm.get(&rhs_id) {
                            out.push(MInst::MovXmm { dst: 1, src: rx });
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(rhs),
                                is_f32,
                            });
                        }
                        out.push(MInst::CallDirect {
                            symbol: if is_f32 { "fmodf" } else { "fmod" }.to_owned(),
                            args: Vec::new(),
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg: false,
                        });
                        self.invalidate_xmm_cache();
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32,
                        });
                    } else {
                        let lhs_x = if let Some(&rx) = self.val_to_xmm.get(&lhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lhs),
                                is_f32,
                            });
                            0
                        };
                        let rhs_x = if let Some(&rx) = self.val_to_xmm.get(&rhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(rhs),
                                is_f32,
                            });
                            1
                        };
                        let dst_x = if self.can_reuse_xmm_in_place(lhs_id, lhs_x, rhs_x) {
                            lhs_x
                        } else if let Some(rx) = self.alloc_xmm_reg(lhs_x, rhs_x) {
                            rx
                        } else {
                            0
                        };
                        if dst_x != lhs_x {
                            out.push(MInst::MovXmm {
                                dst: dst_x,
                                src: lhs_x,
                            });
                        }
                        out.push(MInst::FloatBinOpXmm {
                            op,
                            is_f32,
                            dst: dst_x,
                            rhs: rhs_x,
                        });
                        if dst_x >= 3 {
                            self.bind_xmm(v, dst_x);
                        }
                        if !self.xmm_only_vals.contains(&v) || dst_x < 3 {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: dst_x,
                                is_f32,
                            });
                        }
                    }
                    return;
                }
                if let Some(signed_128) = self.is_128_int(self.func.ty(lhs_id)) {
                    self.lower_binop_128(v, op, signed_128, lhs_id, rhs_id, out);
                    return;
                }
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
                    if !is_signed_div
                        && let Some(d_const) = self.const_u64(rhs_id)
                        && d_const >= 1
                        && self.try_lower_unsigned_const_div_rem(
                            dst,
                            lhs,
                            d_const,
                            int_info.map_or(64, |(b, _)| b),
                            op == BinaryOp::Rem,
                            self.func.ty(v),
                            out,
                        )
                    {
                        if let Some((bits, _)) = int_info
                            && bits < 32
                        {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        let (div_lhs, div_rhs) = if let Some((bits, signed)) = int_info
                            && bits < 64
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
                            signed: rec.is_signed(),
                            is_rem: op == BinaryOp::Rem,
                        });
                        if let Some((bits, _)) = int_info
                            && bits < 32
                        {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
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
                        out.push(MInst::AluRI {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            imm: eff_imm,
                            is_32,
                        });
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
                    if narrow_info.is_some()
                        && matches!(alu, AluOp::Add | AluOp::Sub | AluOp::Imul | AluOp::Shl)
                    {
                        self.emit_canonicalize_narrow_in_place(dst, dst_ty, out);
                    }
                }
            }
            Opcode::UnaryOp => {
                let dst = self.vreg_of(v);
                let src = self.vreg_of(ValueId(rec.a));
                let is_32 = matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((32, _))
                ) || matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((bits, false)) if bits <= 32
                );
                if self.is_128_int(self.func.ty(v)).is_some() {
                    let s_lo = src;
                    let s_hi = self.vreg_hi_or_zero(ValueId(rec.a), out);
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
                        if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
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
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(src),
                                rhs: Reg::Virt(mask_v),
                                is_32: is_f32,
                            });
                        } else {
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
                let dst = self.vreg_of(v);
                let c_id = ValueId(rec.aux);
                let c = self.vreg_of(c_id);
                let t = self.vreg_of(ValueId(rec.a));
                let e = self.vreg_of(ValueId(rec.b));
                let is_32_cmp = self.is_32_cmp(self.func.ty(c_id), false);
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
                {
                    let t_hi = self.vreg_hi_or_zero(ValueId(rec.a), out);
                    let e_hi = self.vreg_hi_or_zero(ValueId(rec.b), out);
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
                let idx = self.vreg_of(ValueId(rec.b));
                let stride = rec.aux;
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
            Opcode::Load => {
                let dst = self.vreg_of(v);
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let ty = self.func.ty(v);
                let sa_size = self.func.types.size_align(ty).map_or(8, |sa| sa.size);
                if sa_size == 0 {
                    self.remat_consts.insert(dst, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst),
                        imm: 0,
                    });
                } else if sa_size == 16
                    && let Some(prx) = self.pinned_xmm_slot_reg(ValueId(rec.a), rec.aux)
                {
                    self.alias_xmm(v, prx);
                    if !self.xmm_only_vals.contains(&v) {
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: prx,
                            is_f32: false,
                        });
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: prx,
                        });
                    }
                } else if sa_size == 16
                    && self.xmm_only_vals.contains(&v)
                    && !self.ptr_is_narrow_written_slot(ValueId(rec.a))
                {
                    if let Some(rx) = self.alloc_xmm_reg(0, 0) {
                        out.push(MInst::LoadXmm128 { xmm: rx, mem });
                        self.bind_xmm(v, rx);
                    } else {
                        out.push(MInst::Load {
                            dst: Reg::Virt(dst),
                            mem,
                            bytes: 8,
                        });
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut mem_hi = mem;
                        mem_hi.disp = mem.disp.wrapping_add(8);
                        self.emit_load_exact(Reg::Virt(hi), mem_hi, 8, out);
                    }
                } else if sa_size > 8 && sa_size <= 16 {
                    // 2-word load (`&[T]`, `&str`, 16B enum/struct/tuple): load lo @ +0 and hi @ +8!
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes: 8,
                    });
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    self.emit_load_exact(Reg::Virt(hi), mem_hi, sa_size - 8, out);
                } else if let Some((bits, signed)) = self.func.scalar_int_info(ty) {
                    let bytes = (bits.div_ceil(8)).clamp(1, 8);
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes,
                    });
                    if signed && bits < 64 {
                        let shift = (64 - bits) as i32;
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(dst),
                            imm: shift,
                            is_32: false,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Sar,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(dst),
                            imm: shift,
                            is_32: false,
                        });
                    }
                } else {
                    self.emit_load_exact(Reg::Virt(dst), mem, sa_size.min(8), out);
                }
            }
            Opcode::Store => {
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let val_id = ValueId(rec.b);
                let val_ty = self.func.ty(val_id);
                let sa_size = self.func.types.size_align(val_ty).map_or(8, |sa| sa.size);
                if sa_size == 0 {
                    return;
                }
                if sa_size == 16
                    && let Some(prx) = self.pinned_xmm_slot_reg(ValueId(rec.a), rec.aux)
                {
                    if let Some(&vrx) = self.val_to_xmm.get(&val_id) {
                        if vrx != prx {
                            out.push(MInst::MovXmm { dst: prx, src: vrx });
                        }
                    } else {
                        let lo = self.vreg_of(val_id);
                        let hi = self.vreg_hi_or_zero(val_id, out);
                        out.push(MInst::MovToXmm {
                            xmm: prx,
                            src: Reg::Virt(lo),
                            is_f32: false,
                        });
                        out.push(MInst::MovHiToXmm {
                            xmm: prx,
                            src: Reg::Virt(hi),
                        });
                    }
                    return;
                }
                if sa_size == 16
                    && let Some(&rx) = self.val_to_xmm.get(&val_id)
                {
                    out.push(MInst::StoreXmm128 { mem, xmm: rx });
                    return;
                }
                if sa_size > 8 && sa_size <= 16 {
                    let lo = self.vreg_of(val_id);
                    let hi = self.vreg_hi_or_zero(val_id, out);
                    out.push(MInst::Store {
                        mem,
                        src: Reg::Virt(lo),
                        bytes: 8,
                    });
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    self.emit_store_exact(mem_hi, Reg::Virt(hi), sa_size - 8, out);
                } else if let Some((bits, _)) = self.func.scalar_int_info(val_ty) {
                    let bytes = (bits.div_ceil(8)).clamp(1, 8);
                    if let Some(imm) = self.const_i32(val_id) {
                        out.push(MInst::StoreImm { mem, imm, bytes });
                    } else {
                        let val = self.vreg_of(val_id);
                        out.push(MInst::Store {
                            mem,
                            src: Reg::Virt(val),
                            bytes,
                        });
                    }
                } else {
                    let sz = sa_size.min(8);
                    if matches!(sz, 1 | 2 | 4 | 8)
                        && let Some(imm) = self.const_i32(val_id)
                    {
                        out.push(MInst::StoreImm {
                            mem,
                            imm,
                            bytes: sz as u8,
                        });
                    } else {
                        let val = self.vreg_of(val_id);
                        self.emit_store_exact(mem, Reg::Virt(val), sz, out);
                    }
                }
            }
            Opcode::BoundsCheck => {
                // If not eliminated by Phase 2 Semantic BCE, lower to `cmp idx, len; jae trap`!
                // Here we emit an inline comparison; a cold trap guard is guaranteed safe.
                let idx = self.vreg_of(ValueId(rec.a));
                let len = self.vreg_of(ValueId(rec.b));
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(idx),
                    rhs: Reg::Virt(len),
                    is_32: false,
                });
            }
            Opcode::PackWords => {
                let lo = self.vreg_of(ValueId(rec.a));
                let hi = self.vreg_of(ValueId(rec.b));
                self.val_to_vreg[v.index()] = Some(lo);
                self.val_to_vreg_hi[v.index()] = Some(hi);
            }
            Opcode::ExtractWord => {
                let src_id = ValueId(rec.a);
                let dst_is_pair = self
                    .func
                    .types
                    .size_align(self.func.ty(v))
                    .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                let chosen = if rec.aux == 1 {
                    self.vreg_hi_or_zero(src_id, out)
                } else {
                    self.vreg_of(src_id)
                };
                if self.val_to_vreg[v.index()].is_none() {
                    self.val_to_vreg[v.index()] = Some(chosen);
                } else {
                    let dst = self.vreg_of(v);
                    if dst != chosen {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(chosen),
                        });
                    }
                }
                if rec.aux == 0
                    && dst_is_pair
                    && let Some(s_hi) = self.val_to_vreg_hi[src_id.index()]
                {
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
                        let a = self.vreg_of(ValueId(ops[0]));
                        if is_f32 {
                            out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(dst),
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
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(tmp),
                                imm: 1,
                                is_32: false,
                            });
                        }
                    }
                    FloatIntrinsic::CopySign => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        let b = self.vreg_of(ValueId(ops[1]));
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
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(mag),
                            rhs: Reg::Virt(sgn),
                            is_32: is_f32,
                        });
                    }
                    FloatIntrinsic::FloatToIntUnchecked => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        let (dst_bits, dst_signed) = self
                            .func
                            .scalar_int_info(self.func.ty(v))
                            .unwrap_or((64, true));
                        out.push(MInst::FloatCastXmm {
                            kind: CastKind::FloatToInt,
                            src_bits: if is_f32 { 32 } else { 64 },
                            src_signed: true,
                            dst_bits,
                            dst_signed,
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a),
                        });
                    }
                    FloatIntrinsic::Sqrt
                    | FloatIntrinsic::MinNum
                    | FloatIntrinsic::MaxNum
                    | FloatIntrinsic::Minimum
                    | FloatIntrinsic::Maximum => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        out.push(MInst::MovToXmm {
                            xmm: 0,
                            src: Reg::Virt(a),
                            is_f32,
                        });
                        if ops.len() >= 2 {
                            let b = self.vreg_of(ValueId(ops[1]));
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(b),
                                is_f32,
                            });
                        }
                        out.push(MInst::FloatUnaryXmm { op: fop, is_f32 });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32,
                        });
                    }
                    FloatIntrinsic::Floor
                    | FloatIntrinsic::Ceil
                    | FloatIntrinsic::Trunc
                    | FloatIntrinsic::Round
                    | FloatIntrinsic::RoundTiesEven
                    | FloatIntrinsic::Fma => {
                        self.has_calls = true;
                        for (idx, &raw) in ops.iter().enumerate() {
                            let av = self.vreg_of(ValueId(raw));
                            out.push(MInst::MovToXmm {
                                xmm: idx as u8,
                                src: Reg::Virt(av),
                                is_f32,
                            });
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
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg: false,
                        });
                        self.invalidate_xmm_cache();
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32,
                        });
                    }
                }
            }
            Opcode::SimdWide => {
                self.lower_simd_wide(v, out);
            }
            Opcode::Simd128 => {
                let sop = decode_simd128(rec.aux);
                let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
                let need_hi = !sop.is_bitmask();
                let xmm_only = self.xmm_only_vals.contains(&v);
                let a_id = ValueId(ops[0]);
                let b_id_opt = ops.get(1).map(|&r| ValueId(r));
                let any_in_xmm = self.val_to_xmm.contains_key(&a_id)
                    || b_id_opt.is_some_and(|b| self.val_to_xmm.contains_key(&b));
                let use_gpr_fast = !xmm_only
                    && !any_in_xmm
                    && matches!(
                        sop,
                        Simd128Op::BitAnd
                            | Simd128Op::BitOr
                            | Simd128Op::BitXor
                            | Simd128Op::Add64
                            | Simd128Op::Sub64
                            | Simd128Op::Splat64
                    );
                let get_hi = |this: &mut Self, val: ValueId, out: &mut Vec<MInst>| -> VReg {
                    if let Some(hi) = this.val_to_vreg_hi[val.index()] {
                        hi
                    } else {
                        let z = this.alloc_vreg();
                        this.remat_consts.insert(z, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(z),
                            imm: 0,
                        });
                        z
                    }
                };
                if sop == Simd128Op::Sha256Rnds2 && ops.len() >= 3 {
                    // `SHA256RNDS2 xmm3, xmm1, <XMM0>` (avoid `xmm2` which `MovHiToXmm` uses as scratch!):
                    // ops[0] = cdgh -> xmm3 (dst/in-out), ops[1] = abef -> xmm1 (src), ops[2] = wk -> xmm0!
                    let c_id = ValueId(ops[2]);
                    let b_id = ValueId(ops[1]);
                    self.invalidate_xmm_cache();
                    let load_to_xmm = |this: &mut Self, val: ValueId, xmm: u8, out: &mut Vec<MInst>| {
                        let lo = this.vreg_of(val);
                        out.push(MInst::MovToXmm {
                            xmm,
                            src: Reg::Virt(lo),
                            is_f32: false,
                        });
                        let hi = get_hi(this, val, out);
                        out.push(MInst::MovHiToXmm {
                            xmm,
                            src: Reg::Virt(hi),
                        });
                    };
                    load_to_xmm(self, a_id, 3, out);
                    load_to_xmm(self, b_id, 1, out);
                    load_to_xmm(self, c_id, 0, out);
                    out.push(MInst::Simd128Xmm {
                        op: Simd128Op::Sha256Rnds2,
                        dst: 3,
                        rhs: 1,
                        bitmask_dst: None,
                    });
                    let dst_lo = self.vreg_of(v);
                    let dst_hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                        existing
                    } else {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        hi
                    };
                    out.push(MInst::MovFromXmm {
                        dst: Reg::Virt(dst_lo),
                        xmm: 3,
                        is_f32: false,
                    });
                    out.push(MInst::MovHiFromXmm {
                        dst: Reg::Virt(dst_hi),
                        xmm: 3,
                    });
                } else if use_gpr_fast {
                    let dst_lo = self.vreg_of(v);
                    let dst_hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                        existing
                    } else {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        hi
                    };
                    if sop == Simd128Op::Splat64 {
                        let a_lo = self.vreg_of(a_id);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_lo),
                            src: Reg::Virt(a_lo),
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_lo),
                        });
                    } else {
                        let alu = match sop {
                            Simd128Op::BitAnd => AluOp::And,
                            Simd128Op::BitOr => AluOp::Or,
                            Simd128Op::BitXor => AluOp::Xor,
                            Simd128Op::Add64 => AluOp::Add,
                            _ => AluOp::Sub,
                        };
                        let a_lo = self.vreg_of(a_id);
                        let a_hi = get_hi(self, a_id, out);
                        let b_id = b_id_opt.unwrap();
                        let b_lo = self.vreg_of(b_id);
                        let b_hi = get_hi(self, b_id, out);
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst_lo),
                            lhs: Reg::Virt(a_lo),
                            rhs: Reg::Virt(b_lo),
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(a_hi),
                            rhs: Reg::Virt(b_hi),
                            is_32: false,
                        });
                    }
                } else if sop.splat_bits().is_some() && self.const_i32(a_id) == Some(0) {
                    // Zero-vector splat fast path: single 3B `pxor xmm, xmm` (0 latency, dependency break!).
                    let dst_x = self.alloc_xmm_reg(0, 0).unwrap_or(0);
                    out.push(MInst::Simd128Xmm {
                        op: Simd128Op::BitXor,
                        dst: dst_x,
                        rhs: dst_x,
                        bitmask_dst: None,
                    });
                    if dst_x >= 3 {
                        self.bind_xmm(v, dst_x);
                    }
                    if !xmm_only || dst_x < 3 {
                        let dst_lo = self.vreg_of(v);
                        let dst_hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                            existing
                        } else {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            hi
                        };
                        self.remat_consts.insert(dst_lo, 0);
                        self.remat_consts.insert(dst_hi, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst_lo),
                            imm: 0,
                        });
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst_hi),
                            imm: 0,
                        });
                    }
                } else {
                    let a_x = if sop.splat_bits().is_none()
                        && let Some(&rx) = self.val_to_xmm.get(&a_id)
                    {
                        rx
                    } else {
                        let a_lo = self.vreg_of(a_id);
                        out.push(MInst::MovToXmm {
                            xmm: 0,
                            src: Reg::Virt(a_lo),
                            is_f32: false,
                        });
                        if sop.splat_bits().is_none() {
                            let a_hi = get_hi(self, a_id, out);
                            out.push(MInst::MovHiToXmm {
                                xmm: 0,
                                src: Reg::Virt(a_hi),
                            });
                        }
                        0
                    };
                    let b_x = if let Some(b_id) = b_id_opt {
                        if sop.is_shift_i32() {
                            let b_lo = self.vreg_of(b_id);
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(b_lo),
                                is_f32: true,
                            });
                            1
                        } else if let Some(&rx) = self.val_to_xmm.get(&b_id) {
                            rx
                        } else {
                            let b_lo = self.vreg_of(b_id);
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(b_lo),
                                is_f32: false,
                            });
                            let b_hi = get_hi(self, b_id, out);
                            out.push(MInst::MovHiToXmm {
                                xmm: 1,
                                src: Reg::Virt(b_hi),
                            });
                            1
                        }
                    } else {
                        0
                    };
                    if sop.is_bitmask() {
                        let dst_lo = self.vreg_of(v);
                        out.push(MInst::Simd128Xmm {
                            op: sop,
                            dst: a_x,
                            rhs: 0,
                            bitmask_dst: Some(Reg::Virt(dst_lo)),
                        });
                    } else {
                        let is_comm = matches!(
                            sop,
                            Simd128Op::BitAnd
                                | Simd128Op::BitOr
                                | Simd128Op::BitXor
                                | Simd128Op::Add8
                                | Simd128Op::Add16
                                | Simd128Op::Add32
                                | Simd128Op::Add64
                                | Simd128Op::CmpEq8
                                | Simd128Op::CmpEq16
                                | Simd128Op::CmpEq32
                                | Simd128Op::CmpEq64
                                | Simd128Op::MinU8
                                | Simd128Op::MaxU8
                                | Simd128Op::MinS8
                                | Simd128Op::MaxS8
                        );
                        let (mut lhs_x, mut rhs_x) = (a_x, b_x);
                        let dst_x = if self.can_reuse_xmm_in_place(a_id, lhs_x, rhs_x) {
                            lhs_x
                        } else if is_comm
                            && let Some(b_id) = b_id_opt
                            && self.can_reuse_xmm_in_place(b_id, rhs_x, lhs_x)
                        {
                            std::mem::swap(&mut lhs_x, &mut rhs_x);
                            lhs_x
                        } else if let Some(rx) = self.alloc_xmm_reg(lhs_x, rhs_x) {
                            rx
                        } else {
                            0
                        };
                        if dst_x != lhs_x {
                            out.push(MInst::MovXmm {
                                dst: dst_x,
                                src: lhs_x,
                            });
                        }
                        out.push(MInst::Simd128Xmm {
                            op: sop,
                            dst: dst_x,
                            rhs: rhs_x,
                            bitmask_dst: None,
                        });
                        if dst_x >= 3 {
                            self.bind_xmm(v, dst_x);
                        }
                        if !xmm_only || dst_x < 3 {
                            let dst_lo = self.vreg_of(v);
                            let dst_hi = if need_hi {
                                if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                                    Some(existing)
                                } else {
                                    let hi = self.alloc_vreg();
                                    self.val_to_vreg_hi[v.index()] = Some(hi);
                                    Some(hi)
                                }
                            } else {
                                None
                            };
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst_lo),
                                xmm: dst_x,
                                is_f32: false,
                            });
                            if let Some(hi) = dst_hi {
                                out.push(MInst::MovHiFromXmm {
                                    dst: Reg::Virt(hi),
                                    xmm: dst_x,
                                });
                            }
                        }
                    }
                }
            }
            Opcode::Call => {
                let callee = self.func.callees[rec.aux as usize].clone();
                let raw_args = self.func.extra_slice(rec.a, rec.b).to_vec();
                if let Some(desc_str) = callee.symbol.strip_prefix(crate::asm::X86_ASM_PREFIX)
                    && let Some(desc) = crate::asm::parse(desc_str)
                {
                    if desc.stack {
                        self.has_calls = true;
                    }
                    let mut inputs: Vec<(PReg, Reg)> = Vec::new();
                    let mut sym_names: Vec<Option<String>> = vec![None; desc.args.len()];
                    for (ai, &arg_spec) in desc.args.iter().enumerate() {
                        let Some(&arg_raw) = raw_args.get(ai) else {
                            continue;
                        };
                        let arg_v = ValueId(arg_raw);
                        match arg_spec {
                            crate::asm::AsmArg::Gpr { reg, .. } => {
                                let vr = self.vreg_of(arg_v);
                                inputs.push((reg, Reg::Virt(vr)));
                            }
                            crate::asm::AsmArg::Sym => {
                                let mut cur = arg_v;
                                for _ in 0..8 {
                                    let arec = self.func.inst(cur);
                                    match arec.op {
                                        Opcode::SymbolAddr => {
                                            sym_names[ai] =
                                                Some(self.func.symbols[arec.aux as usize].clone());
                                            break;
                                        }
                                        Opcode::Const => {
                                            if let ConstData::SymbolAddress { symbol, .. } =
                                                self.func.consts[arec.aux as usize]
                                            {
                                                sym_names[ai] =
                                                    Some(self.func.symbols[symbol.index()].clone());
                                            }
                                            break;
                                        }
                                        Opcode::Copy | Opcode::Cast => {
                                            cur = ValueId(arec.a);
                                        }
                                        _ => break,
                                    }
                                }
                            }
                        }
                    }
                    let mut outputs: Vec<(Reg, PReg)> = Vec::new();
                    if let Some(r0) = desc.rets.first() {
                        let vr = self.vreg_of(v);
                        outputs.push((Reg::Virt(vr), r0.reg));
                    }
                    if let Some(r1) = desc.rets.get(1)
                        && let Some(hi) = self.val_to_vreg_hi[v.index()]
                    {
                        outputs.push((Reg::Virt(hi), r1.reg));
                    }
                    let mut relocs = Vec::with_capacity(desc.relocs.len());
                    for r in &desc.relocs {
                        if let Some(sym) = sym_names.get(r.arg).and_then(|s| s.clone()) {
                            relocs.push((r.offset, r.kind, sym, r.addend));
                        }
                    }
                    out.push(MInst::InlineAsm {
                        code: desc.code,
                        inputs,
                        outputs,
                        clobbers: desc.clobbers,
                        xmm_clobber_mask: desc.xmm_clobber_mask,
                        relocs,
                        align: desc.align,
                    });
                    return;
                }
                match callee.atomic_kind {
                    Some(kfrc_cfg_ir::ir::AtomicCallKind::Fence) => {
                        out.push(MInst::MFence);
                        return;
                    }
                    Some(kfrc_cfg_ir::ir::AtomicCallKind::Load { bytes, signed })
                        if raw_args.len() == 1 =>
                    {
                        // Native x86-64 TSO atomic load lowering: `MInst::AtomicLoad` emits
                        // an aligned `mov` load while acting as a hard memory barrier in
                        // post-RA peepholes (never forwarded, cached, or merged).
                        let dst = self.vreg_of(v);
                        let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                        out.push(MInst::AtomicLoad {
                            dst: Reg::Virt(dst),
                            mem,
                            bytes,
                        });
                        if signed && bytes < 8 {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                        return;
                    }
                    Some(kfrc_cfg_ir::ir::AtomicCallKind::Store { bytes, seq_cst })
                        if raw_args.len() == 2 =>
                    {
                        // Native x86-64 TSO atomic store lowering: Relaxed/Release emit a
                        // single aligned `mov` store (TSO guarantees release ordering);
                        // SeqCst appends `mfence`. Acts as a hard compiler memory barrier.
                        let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                        let src = self.vreg_of(ValueId(raw_args[1]));
                        out.push(MInst::AtomicStore {
                            mem,
                            src: Reg::Virt(src),
                            bytes,
                            seq_cst,
                        });
                        return;
                    }
                    _ => {}
                }
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let args = self.expand_call_args_abi(&raw_args, Some(&callee.abi), out);
                let has_wide_vec_arg = callee
                    .abi
                    .args
                    .iter()
                    .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
                let dst = self.vreg_of(v);
                match callee.abi.ret {
                    PassMode::Vector { bytes: 16 } => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: false,
                        });
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: 0,
                        });
                    }
                    PassMode::Cast(cast)
                        if cast.lanes[0].is_some_and(|l| l.is_float)
                            || cast.lanes[1].is_some_and(|l| l.is_float) =>
                    {
                        let hi_vreg = cast.lanes[1].map(|_| {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            hi
                        });
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if let Some(l0) = cast.lanes[0]
                            && !l0.is_float
                        {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if let Some(l1) = cast.lanes[1]
                            && !l1.is_float
                            && let Some(hi) = hi_vreg
                        {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                            has_wide_vec_arg,
                        });
                        let mut xmm_r = 0u8;
                        if let Some(l0) = cast.lanes[0]
                            && l0.is_float
                        {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: l0.bytes <= 4,
                            });
                            xmm_r += 1;
                        }
                        if let Some(l1) = cast.lanes[1]
                            && l1.is_float
                            && let Some(hi) = hi_vreg
                        {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: l1.bytes <= 4,
                            });
                        }
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: bits == 32,
                        });
                    }
                    PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if !p[0].is_float {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if !p[1].is_float {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                            has_wide_vec_arg,
                        });
                        let mut xmm_r = 0u8;
                        if p[0].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: p[0].bits == 32,
                            });
                            xmm_r += 1;
                        }
                        if p[1].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: p[1].bits == 32,
                            });
                        }
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        if !p[0].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                out,
                            );
                        }
                        if !p[1].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                out,
                            );
                        }
                    }
                    _ => {
                        self.reg_hints.insert(dst, PReg::Rax);
                        let is_pair_ret = matches!(
                            callee.abi.ret,
                            PassMode::Pair | PassMode::ScalarPair(_)
                        ) || matches!(callee.abi.ret, PassMode::Cast(c) if c.lanes[1].is_some())
                            || matches!(callee.calling_conv, CallingConv::DualChannelResult { .. })
                            || self
                                .func
                                .types
                                .size_align(self.func.ty(v))
                                .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                        let hi_opt = if is_pair_ret {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            self.reg_hints.insert(hi, PReg::Rdx);
                            Some(hi)
                        } else {
                            None
                        };
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: Some(Reg::Virt(dst)),
                            ret2: hi_opt.map(Reg::Virt),
                            has_wide_vec_arg,
                        });
                        match callee.abi.ret {
                            PassMode::ScalarPair(p) => {
                                let pair_tys =
                                    self.func.types.abi_pair(self.func.ty(v));
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    p[0],
                                    pair_tys.map(|pt| pt[0].ty),
                                    out,
                                );
                                if let Some(hi) = hi_opt {
                                    self.emit_canonicalize_scalar_abi_in_place(
                                        hi,
                                        p[1],
                                        pair_tys.map(|pt| pt[1].ty),
                                        out,
                                    );
                                }
                            }
                            PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    s,
                                    Some(self.func.ty(v)),
                                    out,
                                );
                            }
                            _ if !is_pair_ret => {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Opcode::CallIndirect => {
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let slice = self.func.extra_slice(rec.a, rec.b).to_vec();
                let abi = self.func.indirect_abis.get(rec.aux as usize).cloned();
                let target = Reg::Virt(self.vreg_of(ValueId(slice[0])));
                let args = self.expand_call_args_abi(&slice[1..], abi.as_ref(), out);
                let has_wide_vec_arg = abi.as_ref().is_some_and(|a| {
                    a.args
                        .iter()
                        .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16))
                });
                let dst = self.vreg_of(v);
                let ret_mode = abi.as_ref().map(|a| a.ret).unwrap_or(PassMode::Direct);
                match ret_mode {
                    PassMode::Vector { bytes: 16 } => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: false,
                        });
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: 0,
                        });
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: bits == 32,
                        });
                    }
                    PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if !p[0].is_float {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if !p[1].is_float {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                            has_wide_vec_arg,
                        });
                        let mut xmm_r = 0u8;
                        if p[0].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: p[0].bits == 32,
                            });
                            xmm_r += 1;
                        }
                        if p[1].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: p[1].bits == 32,
                            });
                        }
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        if !p[0].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                out,
                            );
                        }
                        if !p[1].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                out,
                            );
                        }
                    }
                    _ => {
                        self.reg_hints.insert(dst, PReg::Rax);
                        let is_pair_ret = matches!(ret_mode, PassMode::Pair | PassMode::ScalarPair(_))
                            || matches!(ret_mode, PassMode::Cast(c) if c.lanes[1].is_some())
                            || self
                                .func
                                .types
                                .size_align(self.func.ty(v))
                                .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                        let hi_opt = if is_pair_ret {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            self.reg_hints.insert(hi, PReg::Rdx);
                            Some(hi)
                        } else {
                            None
                        };
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: Some(Reg::Virt(dst)),
                            ret2: hi_opt.map(Reg::Virt),
                            has_wide_vec_arg,
                        });
                        match ret_mode {
                            PassMode::ScalarPair(p) => {
                                let pair_tys =
                                    self.func.types.abi_pair(self.func.ty(v));
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    p[0],
                                    pair_tys.map(|pt| pt[0].ty),
                                    out,
                                );
                                if let Some(hi) = hi_opt {
                                    self.emit_canonicalize_scalar_abi_in_place(
                                        hi,
                                        p[1],
                                        pair_tys.map(|pt| pt[1].ty),
                                        out,
                                    );
                                }
                            }
                            PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    s,
                                    Some(self.func.ty(v)),
                                    out,
                                );
                            }
                            _ if !is_pair_ret => {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Opcode::InlineAsm => {
                self.lower_inline_asm_inst(rec, out);
            }
            Opcode::MakeAggregate => {
                let slice = self.func.extra_slice(rec.a, rec.b).to_vec();
                let non_zst: Vec<ValueId> = slice
                    .iter()
                    .copied()
                    .map(ValueId)
                    .filter(|&fv| {
                        self.func
                            .types
                            .size_align(self.func.ty(fv))
                            .is_none_or(|sa| sa.size > 0)
                    })
                    .collect();
                if non_zst.len() == 1 {
                    let f0 = non_zst[0];
                    if let Some(&rx) = self.val_to_xmm.get(&f0) {
                        self.alias_xmm(v, rx);
                    }
                    let lo = self.vreg_of(f0);
                    self.val_to_vreg[v.index()] = Some(lo);
                    if let Some(hi) = self.val_to_vreg_hi[f0.index()] {
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                    }
                } else {
                    if let Some(&f0) = non_zst.first() {
                        let lo = self.vreg_of(f0);
                        self.val_to_vreg[v.index()] = Some(lo);
                    }
                    if let Some(&f1) = non_zst.get(1) {
                        let hi = self.vreg_of(f1);
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                    }
                }
            }
            Opcode::HeapAlloc => {
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let sz = Reg::Virt(self.vreg_of(ValueId(rec.a)));
                let al = Reg::Virt(self.vreg_of(ValueId(rec.b)));
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                out.push(MInst::CallDirect {
                    symbol: "__rust_alloc".to_owned(),
                    args: vec![sz, al],
                    ret: Some(Reg::Virt(dst)),
                    ret2: None,
                    has_wide_vec_arg: false,
                });
            }
            Opcode::HeapFree => {
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let ptr = Reg::Virt(self.vreg_of(ValueId(rec.a)));
                let sz = Reg::Virt(self.vreg_of(ValueId(rec.b)));
                out.push(MInst::CallDirect {
                    symbol: "__rust_dealloc".to_owned(),
                    args: vec![ptr, sz],
                    ret: None,
                    ret2: None,
                    has_wide_vec_arg: false,
                });
            }
            Opcode::Escape | Opcode::Assume => {}
            _ => {}
        }
    }

    pub(super) fn lower_copy_bytes(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let slice = self.func.extra_slice(rec.a, rec.b);
        if slice.len() < 3 {
            return;
        }
        let dst_id = ValueId(slice[0]);
        let src_id = ValueId(slice[1]);
        let cnt_id = ValueId(slice[2]);
        let elem_sz = rec.aux as u64;
        if elem_sz == 0 {
            return;
        }
        let dst = self.vreg_of(dst_id);
        let src = self.vreg_of(src_id);
        if let Some(cnt_c) = self.const_i32(cnt_id)
            && cnt_c >= 0
            && let Some(total) = (cnt_c as u64).checked_mul(elem_sz)
        {
            if total == 0 {
                return;
            }
            let inline_limit = if self.cur_block_is_cold { 16 } else { 64 };
            if total <= inline_limit {
                // Fast native YMM/ZMM vector copy (with zero-memory slot cache hit!) in functions
                // that already enable AVX2/AVX-512!
                if (total == 64 && self.uses_avx512)
                    || (total == 32 && (self.uses_avx2 || self.uses_avx512))
                {
                    self.lower_vec_wide_copy(dst_id, src_id, total == 64, out);
                    return;
                }
                if !self.vec_slots.is_empty() {
                    self.flush_all_vec_slots(out);
                }
                // Inline constant copies up to 64B in hot/normal blocks (covers `Vec`, `String`,
                // `&[T]`, `Result`, `__m256i`, `__m512i` without `call memcpy@plt` overhead and
                // caller-saved register clobbering!). Use 16B XMM `movdqu` for `>= 48B` or
                // non-slot `>= 32B` copies, and 8B GPR for `<= 32B` slot copies (zero STLF).
                let mut off = 0u64;
                let mut rem = total;
                let is_slot_copy = matches!(
                    self.func.inst(src_id).op,
                    Opcode::SlotAddr | Opcode::FieldAddr
                ) || matches!(
                    self.func.inst(dst_id).op,
                    Opcode::SlotAddr | Opcode::FieldAddr
                );
                if (total >= 32 && !is_slot_copy) || total >= 48 {
                    while rem >= 16 {
                        out.push(MInst::LoadXmm128 {
                            xmm: 2,
                            mem: self.select_mem_op(src_id, off as i32),
                        });
                        out.push(MInst::StoreXmm128 {
                            mem: self.select_mem_op(dst_id, off as i32),
                            xmm: 2,
                        });
                        off += 16;
                        rem -= 16;
                    }
                }
                while rem > 0 {
                    let chunk = if rem >= 8 {
                        8
                    } else if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let tmp = self.alloc_vreg();
                    out.push(MInst::Load {
                        dst: Reg::Virt(tmp),
                        mem: self.select_mem_op(src_id, off as i32),
                        bytes: chunk,
                    });
                    out.push(MInst::Store {
                        mem: self.select_mem_op(dst_id, off as i32),
                        src: Reg::Virt(tmp),
                        bytes: chunk,
                    });
                    off += u64::from(chunk);
                    rem -= u64::from(chunk);
                }
                return;
            }
        }
        self.flush_all_vec_slots(out);
        self.invalidate_xmm_cache();
        let cnt = self.vreg_of(cnt_id);
        let total_v = if elem_sz == 1 {
            cnt
        } else {
            let tv = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Imul,
                dst: Reg::Virt(tv),
                lhs: Reg::Virt(cnt),
                imm: elem_sz as i32,
                is_32: false,
            });
            tv
        };
        self.has_calls = true;
        out.push(MInst::CallDirect {
            symbol: "memcpy".to_owned(),
            args: vec![Reg::Virt(dst), Reg::Virt(src), Reg::Virt(total_v)],
            ret: None,
            ret2: None,
            has_wide_vec_arg: false,
        });
    }

    fn resolve_asm_slot_offset(&self, mut v: ValueId) -> i32 {
        loop {
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Copy => v = ValueId(rec.a),
                Opcode::SlotAddr => return self.slot_offsets[rec.aux as usize],
                other => panic!(
                    "kfrc-cfg-x64: expected SlotAddr for InlineAsm slot operand, got {other:?}"
                ),
            }
        }
    }

    fn lower_inline_asm_inst(&mut self, rec: kfrc_cfg_ir::ir::InstRec, out: &mut Vec<MInst>) {
        use crate::mir::{MAsmXmmIn, MAsmXmmOut, MInlineAsm};
        use kfrc_body::{AsmReg, AsmRegClass, AsmRegSpec, AsmTemplatePiece};
        use kfrc_cfg_ir::ir::IrAsmOperand;

        self.flush_all_vec_slots(out);
        self.invalidate_xmm_cache();
        self.has_calls = true;

        let asm = self.func.inline_asms[rec.aux as usize].clone();
        let slice = self.func.extra_slice(rec.a, rec.b).to_vec();

        #[derive(Clone, Copy)]
        enum AssignedReg {
            Gpr(PReg),
            Xmm(u8),
            None,
        }

        let mut assigned: Vec<AssignedReg> = vec![AssignedReg::None; asm.operands.len()];
        // Track occupied physical registers for inputs & outputs separately to honor early-clobber vs `lateout`.
        let mut in_gpr_mask: u16 = 0;
        let mut out_gpr_mask: u16 = 0;
        let mut in_xmm_mask: u32 = 0;
        let mut out_xmm_mask: u32 = 0;

        // Pass 1: pin all explicit register operands first.
        for (i, op) in asm.operands.iter().enumerate() {
            let (spec, is_in, is_out, is_late) = match op {
                IrAsmOperand::In { reg, .. } => (*reg, true, false, false),
                IrAsmOperand::Out { reg, late, .. } => (*reg, false, true, *late),
                IrAsmOperand::InOut { reg, late, .. } => (*reg, true, true, *late),
                IrAsmOperand::Const(_) | IrAsmOperand::SymFn(_) | IrAsmOperand::SymStatic(_) => {
                    continue;
                }
            };
            if let AsmRegSpec::Explicit(r) = spec {
                match r {
                    AsmReg::Gpr(n) => {
                        let preg = PReg::from_u8(n);
                        let bit = 1u16 << (preg as u8);
                        if is_in || (is_out && !is_late) {
                            in_gpr_mask |= bit;
                        }
                        if is_out {
                            out_gpr_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Gpr(preg);
                    }
                    AsmReg::Xmm(n) | AsmReg::Ymm(n) | AsmReg::Zmm(n) => {
                        let bit = 1u32 << (n & 31);
                        if is_in || (is_out && !is_late) {
                            in_xmm_mask |= bit;
                        }
                        if is_out {
                            out_xmm_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Xmm(n);
                    }
                    AsmReg::OtherClobber => {}
                }
            }
        }

        // Candidate GPRs for `reg` / `reg_byte`: exclude Rsp, Rbp, R11 (scratch), and Rbx
        // (LLVM reserves Rbx on x86-64; e.g. `core::arch::__cpuid_count` assumes `{0:r} != rbx`!).
        const REG_CANDS: &[PReg] = &[
            PReg::Rax,
            PReg::Rcx,
            PReg::Rdx,
            PReg::Rsi,
            PReg::Rdi,
            PReg::R8,
            PReg::R9,
            PReg::R10,
            PReg::R12,
            PReg::R13,
            PReg::R14,
            PReg::R15,
        ];
        const REG_ABCD_CANDS: &[PReg] = &[PReg::Rax, PReg::Rcx, PReg::Rdx, PReg::Rbx];

        // Pass 2: assign class-constrained operands (In/InOut & early-clobber Out first, then lateout).
        for pass_late in [false, true] {
            for (i, op) in asm.operands.iter().enumerate() {
                if !matches!(assigned[i], AssignedReg::None) {
                    continue;
                }
                let (spec, is_in, is_out, is_late) = match op {
                    IrAsmOperand::In { reg, .. } => (*reg, true, false, false),
                    IrAsmOperand::Out { reg, late, .. } => (*reg, false, true, *late),
                    IrAsmOperand::InOut { reg, late, .. } => (*reg, true, true, *late),
                    _ => continue,
                };
                if is_late != pass_late {
                    continue;
                }
                let AsmRegSpec::Class(cls) = spec else {
                    continue;
                };
                match cls {
                    AsmRegClass::Reg | AsmRegClass::RegByte | AsmRegClass::RegAbcd => {
                        let cands = if cls == AsmRegClass::RegAbcd {
                            REG_ABCD_CANDS
                        } else {
                            REG_CANDS
                        };
                        let busy = if is_late && !is_in {
                            // Prefer a completely free register; fall back to sharing an input reg.
                            let both = in_gpr_mask | out_gpr_mask;
                            if cands.iter().any(|&p| (both & (1 << (p as u8))) == 0) {
                                both
                            } else {
                                out_gpr_mask
                            }
                        } else if is_out {
                            in_gpr_mask | out_gpr_mask
                        } else {
                            // Input cannot collide with another input or any early-clobber output
                            // (early-clobber outputs already set their bit in `in_gpr_mask`).
                            in_gpr_mask
                        };
                        let chosen = cands
                            .iter()
                            .copied()
                            .find(|&p| (busy & (1 << (p as u8))) == 0)
                            .unwrap_or_else(|| {
                                panic!("kfrc-cfg-x64: ran out of GPRs for InlineAsm class {cls:?}")
                            });
                        let bit = 1u16 << (chosen as u8);
                        if is_in || (is_out && !is_late) {
                            in_gpr_mask |= bit;
                        }
                        if is_out {
                            out_gpr_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Gpr(chosen);
                    }
                    AsmRegClass::XmmReg | AsmRegClass::YmmReg | AsmRegClass::ZmmReg => {
                        let busy = if is_late && !is_in {
                            let both = in_xmm_mask | out_xmm_mask;
                            if (0u8..16).any(|x| (both & (1 << x)) == 0) {
                                both
                            } else {
                                out_xmm_mask
                            }
                        } else if is_out {
                            in_xmm_mask | out_xmm_mask
                        } else {
                            in_xmm_mask
                        };
                        let chosen = (0u8..16)
                            .find(|&x| (busy & (1 << x)) == 0)
                            .expect("kfrc-cfg-x64: ran out of XMM registers for InlineAsm");
                        let bit = 1u32 << chosen;
                        if is_in || (is_out && !is_late) {
                            in_xmm_mask |= bit;
                        }
                        if is_out {
                            out_xmm_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Xmm(chosen);
                    }
                }
            }
        }

        // Pass 3: collect concrete input/output moves & clobber mask.
        let mut in_gprs: Vec<(PReg, Reg)> = Vec::new();
        let mut in_xmms: Vec<MAsmXmmIn> = Vec::new();
        let mut out_gprs: Vec<(PReg, i32, u8)> = Vec::new();
        let mut out_xmms: Vec<MAsmXmmOut> = Vec::new();
        let mut clobber_mask: u16 = in_gpr_mask | out_gpr_mask;
        let mut xmm_clobber_mask: u16 = ((in_xmm_mask | out_xmm_mask) & 0xFFFF) as u16;
        if asm.options.clobber_abi_c {
            clobber_mask |= PReg::CALLER_SAVED_MASK;
            xmm_clobber_mask = 0xFFFF;
        }

        for (i, op) in asm.operands.iter().enumerate() {
            match op {
                IrAsmOperand::In {
                    extra_idx,
                    bytes,
                    is_slot,
                    ..
                } => {
                    let v_id = ValueId(slice[*extra_idx as usize]);
                    match assigned[i] {
                        AssignedReg::Gpr(preg) => {
                            let vr = self.vreg_of(v_id);
                            self.reg_hints.entry(vr).or_insert(preg);
                            in_gprs.push((preg, Reg::Virt(vr)));
                        }
                        AssignedReg::Xmm(xmm) => {
                            if *is_slot {
                                let off = self.resolve_asm_slot_offset(v_id);
                                in_xmms.push(MAsmXmmIn::FromSlot {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *bytes,
                                });
                            } else {
                                let vr = self.vreg_of(v_id);
                                in_xmms.push(MAsmXmmIn::FromGpr {
                                    xmm,
                                    src: Reg::Virt(vr),
                                    is_f32: *bytes == 4,
                                });
                            }
                        }
                        AssignedReg::None => {}
                    }
                }
                IrAsmOperand::Out {
                    extra_idx, bytes, ..
                } => {
                    if let Some(oi) = extra_idx {
                        let off = self.resolve_asm_slot_offset(ValueId(slice[*oi as usize]));
                        match assigned[i] {
                            AssignedReg::Gpr(preg) => {
                                out_gprs.push((preg, off, (*bytes).clamp(1, 8)));
                            }
                            AssignedReg::Xmm(xmm) => {
                                out_xmms.push(MAsmXmmOut {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *bytes,
                                    is_f32: *bytes == 4,
                                });
                            }
                            AssignedReg::None => {}
                        }
                    }
                }
                IrAsmOperand::InOut {
                    in_extra_idx,
                    in_bytes,
                    in_is_slot,
                    out_extra_idx,
                    out_bytes,
                    ..
                } => {
                    let in_v = ValueId(slice[*in_extra_idx as usize]);
                    match assigned[i] {
                        AssignedReg::Gpr(preg) => {
                            let vr = self.vreg_of(in_v);
                            self.reg_hints.entry(vr).or_insert(preg);
                            in_gprs.push((preg, Reg::Virt(vr)));
                            if let Some(oi) = out_extra_idx {
                                let off = self.resolve_asm_slot_offset(ValueId(slice[*oi as usize]));
                                out_gprs.push((preg, off, (*out_bytes).clamp(1, 8)));
                            }
                        }
                        AssignedReg::Xmm(xmm) => {
                            if *in_is_slot {
                                let off = self.resolve_asm_slot_offset(in_v);
                                in_xmms.push(MAsmXmmIn::FromSlot {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *in_bytes,
                                });
                            } else {
                                let vr = self.vreg_of(in_v);
                                in_xmms.push(MAsmXmmIn::FromGpr {
                                    xmm,
                                    src: Reg::Virt(vr),
                                    is_f32: *in_bytes == 4,
                                });
                            }
                            if let Some(oi) = out_extra_idx {
                                let off = self.resolve_asm_slot_offset(ValueId(slice[*oi as usize]));
                                out_xmms.push(MAsmXmmOut {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *out_bytes,
                                    is_f32: *out_bytes == 4,
                                });
                            }
                        }
                        AssignedReg::None => {}
                    }
                }
                IrAsmOperand::Const(_) | IrAsmOperand::SymFn(_) | IrAsmOperand::SymStatic(_) => {}
            }
        }

        // Pass 4: render template string with concrete physical registers & Rust modifiers.
        let att = asm.options.att_syntax;
        let mut rendered = String::new();
        for piece in &asm.template {
            match piece {
                AsmTemplatePiece::Str(s) => rendered.push_str(s),
                AsmTemplatePiece::Placeholder {
                    operand_idx,
                    modifier,
                } => {
                    let idx = *operand_idx as usize;
                    match &asm.operands[idx] {
                        IrAsmOperand::Const(s)
                        | IrAsmOperand::SymFn(s)
                        | IrAsmOperand::SymStatic(s) => {
                            rendered.push_str(s);
                        }
                        op => {
                            let default_bytes = match op {
                                IrAsmOperand::In { bytes, .. } => *bytes,
                                IrAsmOperand::Out { bytes, .. } => *bytes,
                                IrAsmOperand::InOut { in_bytes, .. } => *in_bytes,
                                _ => 8,
                            };
                            match assigned[idx] {
                                AssignedReg::Gpr(preg) => {
                                    rendered.push_str(&format_x86_gpr(
                                        preg,
                                        default_bytes,
                                        *modifier,
                                        att,
                                    ));
                                }
                                AssignedReg::Xmm(xmm) => {
                                    rendered.push_str(&format_x86_xmm(
                                        xmm,
                                        default_bytes,
                                        *modifier,
                                        att,
                                    ));
                                }
                                AssignedReg::None => {}
                            }
                        }
                    }
                }
            }
        }

        out.push(MInst::InlineAsmRendered(Box::new(MInlineAsm {
            rendered,
            att_syntax: att,
            preserves_flags: asm.options.preserves_flags,
            in_gprs,
            in_xmms,
            out_gprs,
            out_xmms,
            clobber_mask,
            xmm_clobber_mask,
        })));
    }
}

fn format_x86_gpr(preg: PReg, default_bytes: u8, modifier: Option<char>, att: bool) -> String {
    let idx = preg as usize;
    let m = modifier.unwrap_or(match default_bytes {
        1 => 'l',
        2 => 'x',
        4 => 'e',
        _ => 'r',
    });
    const R64: [&str; 16] = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15",
    ];
    const R32: [&str; 16] = [
        "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d",
        "r12d", "r13d", "r14d", "r15d",
    ];
    const R16: [&str; 16] = [
        "ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w",
        "r13w", "r14w", "r15w",
    ];
    const R8L: [&str; 16] = [
        "al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b", "r12b",
        "r13b", "r14b", "r15b",
    ];
    const R8H: [&str; 4] = ["ah", "ch", "dh", "bh"];
    let name = match m {
        'r' => R64[idx],
        'e' => R32[idx],
        'x' => R16[idx],
        'l' => R8L[idx],
        'h' if idx < 4 => R8H[idx],
        _ => R64[idx],
    };
    if att {
        format!("%{name}")
    } else {
        name.to_owned()
    }
}

fn format_x86_xmm(xmm: u8, default_bytes: u8, modifier: Option<char>, att: bool) -> String {
    let prefix = match modifier {
        Some('x') => "xmm",
        Some('y') => "ymm",
        Some('z') => "zmm",
        _ => match default_bytes {
            32 => "ymm",
            64 => "zmm",
            _ => "xmm",
        },
    };
    if att {
        format!("%{prefix}{xmm}")
    } else {
        format!("{prefix}{xmm}")
    }
}
