use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_binop_128(
        &mut self,
        v: ValueId,
        op: BinaryOp,
        signed: bool,
        lhs_id: ValueId,
        rhs_id: ValueId,
        out: &mut Vec<MInst>,
    ) {
        let dst = self.vreg_of(v);
        let a_lo = self.vreg_of(lhs_id);
        let a_hi = self.vreg_hi_or_zero(lhs_id, out);
        let b_lo = self.vreg_of(rhs_id);

        if op.is_comparison() {
            let b_hi = self.vreg_hi_or_zero(rhs_id, out);
            match op {
                BinaryOp::Eq | BinaryOp::Ne => {
                    let x0 = self.alloc_vreg();
                    let x1 = self.alloc_vreg();
                    let orv = self.alloc_vreg();
                    out.push(MInst::alu64(AluOp::Xor, x0, a_lo, b_lo));
                    out.push(MInst::alu64(AluOp::Xor, x1, a_hi, b_hi));
                    out.push(MInst::alu64(AluOp::Or, orv, x0, x1));
                    out.push(MInst::cmp_imm64(orv, 0));
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc: if op == BinaryOp::Eq { CondCode::E } else { CondCode::Ne },
                    });
                }
                BinaryOp::Cmp => {
                    let hi_gt = self.alloc_vreg();
                    let hi_lt = self.alloc_vreg();
                    let lo_gt = self.alloc_vreg();
                    let lo_lt = self.alloc_vreg();
                    out.push(MInst::cmp64(a_hi, b_hi));
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_gt),
                        cc: if signed { CondCode::G } else { CondCode::A },
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_lt),
                        cc: if signed { CondCode::L } else { CondCode::B },
                    });
                    let hi_ord = self.alloc_vreg();
                    out.push(MInst::alu32(AluOp::Sub, hi_ord, hi_gt, hi_lt));
                    out.push(MInst::cmp64(a_lo, b_lo));
                    out.push(MInst::setcc(lo_gt, CondCode::A));
                    out.push(MInst::setcc(lo_lt, CondCode::B));
                    let lo_ord = self.alloc_vreg();
                    out.push(MInst::alu32(AluOp::Sub, lo_ord, lo_gt, lo_lt));
                    out.push(MInst::cmp64(a_hi, b_hi));
                    let sel = self.alloc_vreg();
                    out.push(MInst::cmov32(sel, CondCode::E, lo_ord, hi_ord));
                    out.push(MInst::alu_imm32(AluOp::And, dst, sel, 0xff));
                }
                _ => {
                    // Exact 128-bit ordered compare in 3 instructions (`cmp lo; mov hi, tmp; sbb hi, tmp`):
                    // - `a < b`  => `Cmp128(a, b)` + `B` (unsigned) / `L` (signed)
                    // - `a >= b` => `Cmp128(a, b)` + `Ae` (unsigned) / `Ge` (signed)
                    // - `a > b`  => `Cmp128(b, a)` + `B` (unsigned) / `L` (signed)
                    // - `a <= b` => `Cmp128(b, a)` + `Ae` (unsigned) / `Ge` (signed)
                    let (lhs_lo, lhs_hi, rhs_lo, rhs_hi, cc) = match (op, signed) {
                        (BinaryOp::Lt, false) => (a_lo, a_hi, b_lo, b_hi, CondCode::B),
                        (BinaryOp::Lt, true) => (a_lo, a_hi, b_lo, b_hi, CondCode::L),
                        (BinaryOp::Ge, false) => (a_lo, a_hi, b_lo, b_hi, CondCode::Ae),
                        (BinaryOp::Ge, true) => (a_lo, a_hi, b_lo, b_hi, CondCode::Ge),
                        (BinaryOp::Gt, false) => (b_lo, b_hi, a_lo, a_hi, CondCode::B),
                        (BinaryOp::Gt, true) => (b_lo, b_hi, a_lo, a_hi, CondCode::L),
                        (BinaryOp::Le, false) => (b_lo, b_hi, a_lo, a_hi, CondCode::Ae),
                        _ => (b_lo, b_hi, a_lo, a_hi, CondCode::Ge),
                    };
                    let tmp = self.alloc_vreg();
                    out.push(MInst::Cmp128 {
                        a_lo: Reg::Virt(lhs_lo),
                        a_hi: Reg::Virt(lhs_hi),
                        b_lo: Reg::Virt(rhs_lo),
                        b_hi: Reg::Virt(rhs_hi),
                        tmp: Reg::Virt(tmp),
                    });
                    out.push(MInst::setcc(dst, cc));
                }
            }
            return;
        }

        let hi_dead = self.u128_hi_dead.contains(&v)
            && matches!(op, BinaryOp::Shr | BinaryOp::ShrUnchecked | BinaryOp::Shl | BinaryOp::ShlUnchecked);
        let dst_hi = if hi_dead {
            VReg(0)
        } else {
            self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                let h = self.alloc_vreg();
                self.val_to_vreg_hi[v.index()] = Some(h);
                h
            })
        };

        match op {
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::BitXor => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let alu = match op {
                    BinaryOp::BitAnd => AluOp::And,
                    BinaryOp::BitXor => AluOp::Xor,
                    _ => AluOp::Or,
                };
                out.push(MInst::alu64(alu, dst, a_lo, b_lo));
                out.push(MInst::alu64(alu, dst_hi, a_hi, b_hi));
            }
            BinaryOp::Add | BinaryOp::AddUnchecked => {
                let a_hi_zero = self.remat_consts.get(&a_hi) == Some(&0);
                let b_hi_opt = self.val_to_vreg_hi[rhs_id.index()];
                let b_hi_zero = b_hi_opt.is_none() || b_hi_opt.is_some_and(|h| self.remat_consts.get(&h) == Some(&0));
                let carry = self.alloc_vreg();
                out.push(MInst::AddCarry {
                    dst_lo: Reg::Virt(dst),
                    carry: Some(Reg::Virt(carry)),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                });
                if a_hi_zero && b_hi_zero {
                    out.push(MInst::mov(dst_hi, carry));
                } else if b_hi_zero {
                    out.push(MInst::alu64(AluOp::Add, dst_hi, a_hi, carry));
                } else if a_hi_zero {
                    let b_hi = b_hi_opt.unwrap();
                    out.push(MInst::alu64(AluOp::Add, dst_hi, b_hi, carry));
                } else {
                    let b_hi = b_hi_opt.unwrap();
                    let sum_hi = self.alloc_vreg();
                    out.push(MInst::alu64(AluOp::Add, sum_hi, a_hi, b_hi));
                    out.push(MInst::alu64(AluOp::Add, dst_hi, sum_hi, carry));
                }
            }
            BinaryOp::Sub | BinaryOp::SubUnchecked => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let borrow = self.alloc_vreg();
                out.push(MInst::cmp64(a_lo, b_lo));
                out.push(MInst::setcc(borrow, CondCode::B));
                out.push(MInst::alu64(AluOp::Sub, dst, a_lo, b_lo));
                let diff_hi = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Sub, diff_hi, a_hi, b_hi));
                out.push(MInst::alu64(AluOp::Sub, dst_hi, diff_hi, borrow));
            }
            BinaryOp::Mul | BinaryOp::MulUnchecked => {
                let ir_hi_zero = |vid: ValueId| -> bool {
                    let Some(r) = self.func.get_inst(vid) else { return false; };
                    match r.op {
                        Opcode::Const => matches!(
                            self.func.consts.get(r.aux as usize),
                            Some(&ConstData::Scalar(c)) if (c >> 64) == 0
                        ),
                        Opcode::PackWords => kfrc_cfg_ir::pointer::scalar_const_u64(self.func, ValueId(r.b)) == Some(0),
                        Opcode::Cast if decode_cast(r.aux) == CastKind::IntToInt => self
                            .func
                            .scalar_int_info(self.func.ty(ValueId(r.a)))
                            .is_some_and(|(bits, signed)| !signed && bits <= 64),
                        _ => false,
                    }
                };
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let a_hi_zero = self.remat_consts.get(&a_hi) == Some(&0) || ir_hi_zero(lhs_id);
                let b_hi_zero = self.remat_consts.get(&b_hi) == Some(&0) || ir_hi_zero(rhs_id);
                if a_hi_zero && b_hi_zero {
                    // Exact 64×64→128 widening multiply in ONE hardware `mul` (`rax` + `rdx`)!
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        signed: false,
                    });
                } else {
                    let mut acc = self.alloc_vreg();
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(acc),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        signed: false,
                    });
                    if !b_hi_zero {
                        let p1 = self.alloc_vreg();
                        out.push(MInst::alu64(AluOp::Imul, p1, a_lo, b_hi));
                        let next = if a_hi_zero { dst_hi } else { self.alloc_vreg() };
                        out.push(MInst::alu64(AluOp::Add, next, acc, p1));
                        acc = next;
                    }
                    if !a_hi_zero {
                        let p2 = self.alloc_vreg();
                        out.push(MInst::alu64(AluOp::Imul, p2, a_hi, b_lo));
                        out.push(MInst::alu64(AluOp::Add, dst_hi, acc, p2));
                    }
                }
            }
            BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                self.has_calls = true;
                let sym = match (signed, op == BinaryOp::Rem) {
                    (false, false) => "__udivti3",
                    (false, true) => "__umodti3",
                    (true, false) => "__divti3",
                    (true, true) => "__modti3",
                };
                self.reg_hints.insert(dst, PReg::Rax);
                self.reg_hints.insert(dst_hi, PReg::Rdx);
                out.push(MInst::CallDirect {
                    symbol: sym.to_owned(),
                    args: vec![Reg::Virt(a_lo), Reg::Virt(a_hi), Reg::Virt(b_lo), Reg::Virt(b_hi)],
                    stack_args: Vec::new(),
                    ret: Some(Reg::Virt(dst)),
                    ret2: Some(Reg::Virt(dst_hi)),
                    xmm_args: Vec::new(),
                    xmm_rets: Vec::new(),
                    has_wide_vec_arg: false,
                    varargs_al: None,
                    preserve_most: false,
                    extra_rets: Vec::new(),
                });
            }
            BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                if let Some(imm) = self.const_i32(rhs_id) {
                    let k = imm & 127;
                    if k == 0 {
                        out.push(MInst::mov(dst, a_lo));
                        out.push(MInst::mov(dst_hi, a_hi));
                    } else if k >= 64 {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::mov_imm(dst, 0));
                        if k == 64 {
                            out.push(MInst::mov(dst_hi, a_lo));
                        } else {
                            out.push(MInst::alu_imm64(AluOp::Shl, dst_hi, a_lo, k - 64));
                        }
                    } else {
                        out.push(MInst::alu_imm64(AluOp::Shl, dst, a_lo, k));
                        // `(a_hi << k) | (a_lo >> (64 - k))` in ONE `shrdq $(64-k), a_hi, a_lo`!
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst_hi),
                            lo: Reg::Virt(a_lo),
                            hi: Reg::Virt(a_hi),
                            imm: (64 - k) as u8,
                        });
                    }
                    return;
                }
                if hi_dead {
                    // Upper 64 bits are dead: `dst = (b_lo & 64 != 0) ? 0 : (a_lo << (b_lo & 63))`.
                    let lo_sm = self.alloc_vreg();
                    out.push(MInst::alu64(AluOp::Shl, lo_sm, a_lo, b_lo));
                    let zero = self.constant_reg(0, out);
                    out.push(MInst::TestRI { lhs: Reg::Virt(b_lo), imm: 64, is_32: true });
                    out.push(MInst::cmov64(dst, CondCode::Ne, zero, lo_sm));
                    return;
                }
                if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_u128_shrd") {
                    // Hardware `shldq %cl, a_lo, hi_sm` masks `%cl` by 63 and handles `s == 0`
                    // directly; `shl %cl` masks `%cl` by 63; bit 6 (`test $64`) selects `>= 64`.
                    // Emit `ShrdCl` immediately before `AluRR(Shl)` so `combine.rs` shares `%cl`.
                    // When `lhs == 1u128`, `(1 << s)` has zero carry into `hi_sm` (5 instructions).
                    let is_one_u128 = matches!(
                        self.func.get_inst(lhs_id).and_then(|r| {
                            (r.op == Opcode::Const).then(|| self.func.consts.get(r.aux as usize)).flatten()
                        }),
                        Some(&ConstData::Scalar(1))
                    );
                    let hi_sm_opt = if is_one_u128 {
                        None
                    } else {
                        let hs = self.alloc_vreg();
                        out.push(MInst::ShrdCl {
                            dst: Reg::Virt(hs),
                            lo: Reg::Virt(a_hi),
                            hi: Reg::Virt(a_lo),
                            cnt: Reg::Virt(b_lo),
                            is_left: true,
                        });
                        Some(hs)
                    };
                    let lo_sm = self.alloc_vreg();
                    out.push(MInst::alu64(AluOp::Shl, lo_sm, a_lo, b_lo));
                    let zero = self.constant_reg(0, out);
                    let hi_sm = hi_sm_opt.unwrap_or(zero);
                    out.push(MInst::TestRI { lhs: Reg::Virt(b_lo), imm: 64, is_32: true });
                    out.push(MInst::cmov64(dst, CondCode::Ne, zero, lo_sm));
                    out.push(MInst::TestRI { lhs: Reg::Virt(b_lo), imm: 64, is_32: true });
                    out.push(MInst::cmov64(dst_hi, CondCode::Ne, lo_sm, hi_sm));
                    return;
                }
                self.shift_pair(out, [dst, dst_hi], [a_lo, a_hi], b_lo, AluOp::Shl);
            }
            BinaryOp::Shr | BinaryOp::ShrUnchecked => {
                let r_op = if signed { AluOp::Sar } else { AluOp::Shr };
                if let Some(imm) = self.const_i32(rhs_id) {
                    let k = imm & 127;
                    if k == 0 {
                        out.push(MInst::mov(dst, a_lo));
                        if !hi_dead {
                            out.push(MInst::mov(dst_hi, a_hi));
                        }
                    } else if k >= 64 {
                        if k == 64 {
                            out.push(MInst::mov(dst, a_hi));
                        } else {
                            out.push(MInst::alu_imm64(r_op, dst, a_hi, k - 64));
                        }
                        if !hi_dead {
                            if signed {
                                out.push(MInst::alu_imm64(AluOp::Sar, dst_hi, a_hi, 63));
                            } else {
                                self.remat_consts.insert(dst_hi, 0);
                                out.push(MInst::mov_imm(dst_hi, 0));
                            }
                        }
                    } else {
                        // `(a_lo >> k) | (a_hi << (64 - k))` in ONE `shrdq $k, a_hi, a_lo`!
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(a_lo),
                            hi: Reg::Virt(a_hi),
                            imm: k as u8,
                        });
                        if !hi_dead {
                            out.push(MInst::alu_imm64(r_op, dst_hi, a_hi, k));
                        }
                    }
                    return;
                }
                if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_u128_shrd") {
                    // Hardware `shrdq %cl, a_hi, lo_sm` masks `%cl` by 63 and handles `s == 0`
                    // directly; `shr/sar %cl` masks `%cl` by 63; bit 6 (`test $64`) selects `>= 64`.
                    let lo_sm = self.alloc_vreg();
                    out.push(MInst::ShrdCl {
                        dst: Reg::Virt(lo_sm),
                        lo: Reg::Virt(a_lo),
                        hi: Reg::Virt(a_hi),
                        cnt: Reg::Virt(b_lo),
                        is_left: false,
                    });
                    let hi_sm = self.alloc_vreg();
                    out.push(MInst::alu64(r_op, hi_sm, a_hi, b_lo));
                    out.push(MInst::TestRI { lhs: Reg::Virt(b_lo), imm: 64, is_32: true });
                    out.push(MInst::cmov64(dst, CondCode::Ne, hi_sm, lo_sm));
                    if !hi_dead {
                        let hi_lg = if signed {
                            let sg = self.alloc_vreg();
                            out.push(MInst::alu_imm64(AluOp::Sar, sg, a_hi, 63));
                            sg
                        } else {
                            self.constant_reg(0, out)
                        };
                        out.push(MInst::TestRI { lhs: Reg::Virt(b_lo), imm: 64, is_32: true });
                        out.push(MInst::cmov64(dst_hi, CondCode::Ne, hi_lg, hi_sm));
                    }
                    return;
                }
                self.shift_pair(out, [dst, dst_hi], [a_lo, a_hi], b_lo, r_op);
            }
            _ => {}
        }
    }

    // With a variable shift count, the low six bits shift within a word
    // and bit 6 selects which word receives the shifted value. The carry
    // always uses a logical shift, even for an arithmetic right shift.
    fn shift_pair(
        &mut self,
        out: &mut Vec<MInst>,
        [dst, dst_hi]: [VReg; 2],
        [lo, hi]: [VReg; 2],
        count: VReg,
        op: AluOp,
    ) {
        let left = op == AluOp::Shl;
        let (first, second, logical, inverse) =
            if left { (lo, hi, AluOp::Shl, AluOp::Shr) } else { (hi, lo, AluOp::Shr, AluOp::Shl) };
        let amt = self.alloc_vreg();
        out.push(MInst::alu_imm32(AluOp::And, amt, count, 127));
        let s = self.alloc_vreg();
        out.push(MInst::alu_imm32(AluOp::And, s, amt, 63));
        let shifted = self.alloc_vreg();
        out.push(MInst::alu64(op, shifted, first, s));
        let part = self.alloc_vreg();
        out.push(MInst::alu64(logical, part, second, s));
        let c64 = self.constant_reg(64, out);
        let complement = self.alloc_vreg();
        out.push(MInst::alu32(AluOp::Sub, complement, c64, s));
        let raw = self.alloc_vreg();
        out.push(MInst::alu64(inverse, raw, first, complement));
        let zero = self.constant_reg(0, out);
        let carry = self.alloc_vreg();
        // x86 masks a shift by 64 to zero. Suppress that spurious carry.
        out.push(MInst::CmpRI { lhs: s.into(), imm: 0, is_32: true });
        out.push(MInst::cmov64(carry, CondCode::E, zero, raw));
        let merged = self.alloc_vreg();
        out.push(MInst::alu64(AluOp::Or, merged, part, carry));
        let fill = if op == AluOp::Sar {
            let sign = self.alloc_vreg();
            out.push(MInst::alu_imm64(AluOp::Sar, sign, hi, 63));
            sign
        } else {
            zero
        };
        let (small, large) =
            if left { ([shifted, merged], [fill, shifted]) } else { ([merged, shifted], [shifted, fill]) };
        for (i, dst) in [dst, dst_hi].into_iter().enumerate() {
            out.push(MInst::TestRI { lhs: amt.into(), imm: 64, is_32: true });
            out.push(MInst::cmov64(dst, CondCode::Ne, large[i], small[i]));
        }
    }

    pub(super) fn lower_checked_binop(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let op = decode_binop(rec.aux);
        let lhs_id = ValueId(rec.a);
        let rhs_id = ValueId(rec.b);
        let (bits, signed) = self.func.scalar_int_info(self.func.ty(lhs_id)).unwrap_or((64, rec.is_signed()));
        let lhs = self.vreg_of(lhs_id);
        let rhs = self.vreg_of(rhs_id);
        let dst = self.vreg_of(v);
        let ovf = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
            let h = self.alloc_vreg();
            self.val_to_vreg_hi[v.index()] = Some(h);
            h
        });
        let a = self.extend_int(lhs, bits, signed, out);
        let b = self.extend_int(rhs, bits, signed, out);
        match op {
            BinaryOp::AddWithOverflow | BinaryOp::Add | BinaryOp::SubWithOverflow | BinaryOp::Sub => {
                let is_sub = matches!(op, BinaryOp::SubWithOverflow | BinaryOp::Sub);
                if !is_sub && !signed && bits == 64 {
                    // ADD r64, imm32 sign-extends. Keep shared large constants
                    // in registers rather than duplicating four literal bytes.
                    let immediate =
                        |v| self.const_i32(v).filter(|&n| i8::try_from(n).is_ok() || self.func.inst(v).uses <= 1);
                    if let Some((lhs, imm)) =
                        immediate(rhs_id).map(|k| (a, k)).or_else(|| immediate(lhs_id).map(|k| (b, k)))
                        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_carry_imm")
                    {
                        out.push(MInst::AddCarryImm { dst: Reg::Virt(dst), lhs: Reg::Virt(lhs), imm });
                    } else {
                        out.push(MInst::AddCarry {
                            dst_lo: Reg::Virt(dst),
                            carry: None,
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(b),
                        });
                    }
                    out.push(MInst::setcc(ovf, CondCode::B));
                } else if matches!(bits, 32 | 64) {
                    // Use the hardware overflow/carry flag. A signed dword
                    // needs sign extension after its zero-extending write.
                    let extend = signed && bits == 32;
                    let raw = if extend { self.alloc_vreg() } else { dst };
                    out.push(MInst::AluOverflow {
                        is_sub,
                        signed,
                        is_32: bits == 32,
                        dst: Reg::Virt(raw),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                    if extend {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::mov(dst, res));
                    }
                } else {
                    let raw = self.alloc_vreg();
                    let alu = if is_sub { AluOp::Sub } else { AluOp::Add };
                    out.push(MInst::alu64(alu, raw, a, b));
                    let res = self.extend_int(raw, bits, signed, out);
                    out.push(MInst::mov(dst, res));
                    let (lhs, rhs, cc) = if signed {
                        (res, raw, CondCode::Ne)
                    } else if is_sub {
                        (a, b, CondCode::B)
                    } else {
                        (res, a, CondCode::B)
                    };
                    out.push(MInst::cmp64(lhs, rhs));
                    out.push(MInst::setcc(ovf, cc));
                }
            }
            _ => {
                // MulWithOverflow
                if bits < 64 {
                    let raw = self.alloc_vreg();
                    out.push(MInst::alu64(AluOp::Imul, raw, a, b));
                    let res = self.extend_int(raw, bits, signed, out);
                    out.push(MInst::mov(dst, res));
                    out.push(MInst::cmp64(res, raw));
                    out.push(MInst::setcc(ovf, CondCode::Ne));
                } else {
                    // Single hardware `mul`/`imul` producing both `dst` (`rax`) and `hi` (`rdx`)!
                    let hi = self.alloc_vreg();
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(hi),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        signed,
                    });
                    if signed {
                        let sign_ext = self.alloc_vreg();
                        out.push(MInst::alu_imm64(AluOp::Sar, sign_ext, dst, 63));
                        out.push(MInst::cmp64(hi, sign_ext));
                        out.push(MInst::setcc(ovf, CondCode::Ne));
                    } else {
                        // Unsigned MUL sets CF iff its high word is nonzero.
                        out.push(MInst::setcc(ovf, CondCode::B));
                    }
                }
            }
        }
    }

    pub(super) fn lower_int_intrinsic(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let intr = self.func.intrinsics[rec.aux as usize].clone();
        let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
        let dst = self.vreg_of(v);
        let op0 = ValueId(ops[0]);
        let op0_ty = self.func.ty(op0);
        let is_128 = self.is_128_int(op0_ty).is_some();
        let (bits, signed) = self.func.scalar_int_info(op0_ty).unwrap_or((if is_128 { 128 } else { 64 }, false));

        match intr {
            IntegerIntrinsic::BitCount { kind, zero_poison } => {
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    // Count the most significant word first for leading zeros,
                    // the least significant word first for trailing zeros.
                    let (first, second) = match kind {
                        BitCountKind::LeadingZeros => (hi, lo),
                        BitCountKind::TrailingZeros | BitCountKind::Ones => (lo, hi),
                    };
                    let x = self.alloc_vreg();
                    let y = self.alloc_vreg();
                    for (count, word) in [(x, first), (y, second)] {
                        out.push(MInst::BitOp {
                            kind,
                            bits: 64,
                            dst: Reg::Virt(count),
                            src: Reg::Virt(word),
                            nonzero: false,
                        });
                    }
                    if kind == BitCountKind::Ones {
                        out.push(MInst::alu32(AluOp::Add, dst, x, y));
                    } else {
                        let combined = self.alloc_vreg();
                        out.push(MInst::alu_imm32(AluOp::Add, combined, y, 64));
                        out.push(MInst::cmp_imm64(first, 0));
                        out.push(MInst::cmov32(dst, CondCode::E, combined, x));
                    }
                } else {
                    let s = self.vreg_of(op0);
                    let is_nz = zero_poison
                        || match self.func.fact(op0) {
                            ValueFact::NonNull => true,
                            ValueFact::Const(c) => c != 0,
                            ValueFact::UnsignedRange { min, .. } => min >= 1,
                            _ => false,
                        };
                    out.push(MInst::BitOp { kind, bits, dst: Reg::Virt(dst), src: Reg::Virt(s), nonzero: is_nz });
                }
            }
            IntegerIntrinsic::ByteSwap => {
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    out.push(MInst::Bswap { bits: 64, dst: Reg::Virt(dst), src: Reg::Virt(hi) });
                    out.push(MInst::Bswap { bits: 64, dst: Reg::Virt(d_hi), src: Reg::Virt(lo) });
                } else {
                    let s = self.vreg_of(op0);
                    out.push(MInst::Bswap { bits, dst: Reg::Virt(dst), src: Reg::Virt(s) });
                }
            }
            IntegerIntrinsic::BitReverse => {
                // Reverse bits via bswap + 3 SWAR nibble/2-bit/1-bit swaps.
                let rev64 = |this: &mut Self, x: VReg, w: u8, out: &mut Vec<MInst>| -> VReg {
                    let bsw = this.alloc_vreg();
                    out.push(MInst::Bswap { bits: w, dst: Reg::Virt(bsw), src: Reg::Virt(x) });
                    let mut cur = bsw;
                    for (shift, mask) in [
                        (4i32, 0x0F0F_0F0F_0F0F_0F0Fu64 as i64),
                        (2, 0x3333_3333_3333_3333u64 as i64),
                        (1, 0x5555_5555_5555_5555u64 as i64),
                    ] {
                        let m = this.constant_reg(mask, out);
                        let p1 = this.alloc_vreg();
                        let p1s = this.alloc_vreg();
                        let p2 = this.alloc_vreg();
                        let p2s = this.alloc_vreg();
                        let nxt = this.alloc_vreg();
                        out.push(MInst::alu64(AluOp::And, p1, cur, m));
                        out.push(MInst::alu_imm64(AluOp::Shl, p1s, p1, shift));
                        out.push(MInst::alu_imm64(AluOp::Shr, p2s, cur, shift));
                        out.push(MInst::alu64(AluOp::And, p2, p2s, m));
                        out.push(MInst::alu64(AluOp::Or, nxt, p1s, p2));
                        cur = nxt;
                    }
                    this.emit_mask_bits(cur, w, out)
                };
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    let r_hi = rev64(self, hi, 64, out);
                    let r_lo = rev64(self, lo, 64, out);
                    out.push(MInst::mov(dst, r_hi));
                    out.push(MInst::mov(d_hi, r_lo));
                } else {
                    let s = self.vreg_of(op0);
                    let r = rev64(self, s, bits, out);
                    out.push(MInst::mov(dst, r));
                }
            }
            IntegerIntrinsic::FunnelShift { direction, .. } => {
                // Idiom #17: Single-instruction hardware `rol`/`ror` for 8/16/32/64-bit rotations
                // (`FunnelShift(x, x, amt)` — 10x smaller & faster than 11-inst fallback!).
                let op1 = ValueId(ops[1]);
                let a_raw = self.vreg_of(op0);
                let b_raw = self.vreg_of(op1);
                if op0 == op1 && matches!(bits, 8 | 16 | 32 | 64) {
                    let left = matches!(direction, FunnelDirection::Left);
                    if let Some(amt_c) = self.const_i32(ValueId(ops[2])) {
                        let s = ((amt_c as u32) & (u32::from(bits) - 1)) as u8;
                        if s == 0 {
                            let res = self.emit_mask_bits(a_raw, bits, out);
                            out.push(MInst::mov(dst, res));
                        } else {
                            out.push(MInst::RotateImm {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(a_raw),
                                imm: s,
                                left,
                                bits,
                            });
                        }
                    } else {
                        let cnt = self.vreg_of(ValueId(ops[2]));
                        out.push(MInst::RotateCl {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_raw),
                            cnt: Reg::Virt(cnt),
                            left,
                            bits,
                        });
                    }
                    return;
                }
                // FunnelShift(hi_a, lo_b, amt): Left => (a << s) | (b >> (w - s)); Right => (b >> s) | (a << (w - s))
                if bits == 64
                    && let Some(amt_c) = self.const_i32(ValueId(ops[2]))
                {
                    let s = (amt_c & 63) as u8;
                    if s == 0 {
                        let src = match direction {
                            FunnelDirection::Left => a_raw,
                            FunnelDirection::Right => b_raw,
                        };
                        out.push(MInst::mov(dst, src));
                    } else {
                        let imm = match direction {
                            FunnelDirection::Right => s,
                            FunnelDirection::Left => 64 - s,
                        };
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(b_raw),
                            hi: Reg::Virt(a_raw),
                            imm,
                        });
                    }
                    return;
                }
                let a = self.emit_mask_bits(a_raw, bits, out);
                let b = self.emit_mask_bits(b_raw, bits, out);
                let raw_amt = self.vreg_of(ValueId(ops[2]));
                let s = self.alloc_vreg();
                out.push(MInst::alu_imm32(AluOp::And, s, raw_amt, (bits as i32) - 1));
                let cw = self.constant_reg(bits as i64, out);
                let inv_s = self.alloc_vreg();
                out.push(MInst::alu32(AluOp::Sub, inv_s, cw, s));
                let (p1, p2, zero_case) = match direction {
                    FunnelDirection::Left => {
                        let l = self.alloc_vreg();
                        out.push(MInst::alu64(AluOp::Shl, l, a, s));
                        let r = self.alloc_vreg();
                        out.push(MInst::alu64(AluOp::Shr, r, b, inv_s));
                        (l, r, a)
                    }
                    FunnelDirection::Right => {
                        let r = self.alloc_vreg();
                        out.push(MInst::alu64(AluOp::Shr, r, b, s));
                        let l = self.alloc_vreg();
                        out.push(MInst::alu64(AluOp::Shl, l, a, inv_s));
                        (l, r, b)
                    }
                };
                let combined = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Or, combined, p1, p2));
                let masked = self.emit_mask_bits(combined, bits, out);
                out.push(MInst::CmpRI { lhs: Reg::Virt(s), imm: 0, is_32: true });
                out.push(MInst::cmov64(dst, CondCode::E, zero_case, masked));
            }
            IntegerIntrinsic::SaturatingAdd | IntegerIntrinsic::SaturatingSub => {
                let is_add = matches!(intr, IntegerIntrinsic::SaturatingAdd);
                let a_raw = self.vreg_of(op0);
                let b_raw = self.vreg_of(ValueId(ops[1]));
                let a = if signed && bits < 64 {
                    self.emit_sext_from_bits(a_raw, bits, out)
                } else {
                    self.emit_mask_bits(a_raw, bits, out)
                };
                let b = if signed && bits < 64 {
                    self.emit_sext_from_bits(b_raw, bits, out)
                } else {
                    self.emit_mask_bits(b_raw, bits, out)
                };
                let raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: if is_add { AluOp::Add } else { AluOp::Sub },
                    dst: Reg::Virt(raw),
                    lhs: Reg::Virt(a),
                    rhs: Reg::Virt(b),
                    is_32: false,
                });
                if !signed {
                    let res = self.emit_mask_bits(raw, bits, out);
                    let sat_val = self.alloc_vreg();
                    let sat_imm: i64 =
                        if is_add { if bits >= 64 { -1i64 } else { ((1u64 << bits) - 1) as i64 } } else { 0 };
                    self.remat_consts.insert(sat_val, sat_imm);
                    out.push(MInst::mov_imm(sat_val, sat_imm));
                    if is_add {
                        out.push(MInst::cmp64(res, a));
                    } else {
                        out.push(MInst::cmp64(a, b));
                    }
                    out.push(MInst::cmov64(dst, CondCode::B, sat_val, res));
                } else {
                    let smin: i64 = -1i64 << (bits - 1);
                    let smax: i64 = ((1u64 << (bits - 1)) - 1) as i64;
                    let vmin = self.alloc_vreg();
                    let vmax = self.alloc_vreg();
                    self.remat_consts.insert(vmin, smin);
                    self.remat_consts.insert(vmax, smax);
                    out.push(MInst::mov_imm(vmin, smin));
                    out.push(MInst::mov_imm(vmax, smax));
                    let sat_target = self.alloc_vreg();
                    out.push(MInst::cmp_imm64(a, 0));
                    out.push(MInst::cmov64(sat_target, CondCode::L, vmin, vmax));
                    if bits < 64 {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::cmp64(res, raw));
                        out.push(MInst::cmov64(dst, CondCode::Ne, sat_target, res));
                    } else {
                        let x1 = self.alloc_vreg();
                        let x2 = self.alloc_vreg();
                        let ov = self.alloc_vreg();
                        if is_add {
                            out.push(MInst::alu64(AluOp::Xor, x1, a, raw));
                            out.push(MInst::alu64(AluOp::Xor, x2, b, raw));
                        } else {
                            out.push(MInst::alu64(AluOp::Xor, x1, a, b));
                            out.push(MInst::alu64(AluOp::Xor, x2, a, raw));
                        }
                        out.push(MInst::alu64(AluOp::And, ov, x1, x2));
                        out.push(MInst::cmp_imm64(ov, 0));
                        out.push(MInst::cmov64(dst, CondCode::L, sat_target, raw));
                    }
                }
            }
        }
    }
}
