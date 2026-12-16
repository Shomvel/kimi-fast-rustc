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
    /// Emit one quotient, one remainder or both with the same width and extension rules.
    /// Only dynamic divisors reach this function with two destinations.
    pub(super) fn lower_div(
        &mut self,
        v: ValueId,
        (a, b): (ValueId, ValueId),
        pair: Option<(ValueId, ValueId)>,
        out: &mut Vec<MInst>,
    ) {
        let rec = self.func.inst(v);
        let is_rem = decode_binop(rec.aux) == BinaryOp::Rem;
        let info = self.func.scalar_int_info(self.func.ty(a));
        let (bits, ty_signed) = info.unwrap_or((64, false));
        let signed = rec.is_signed() || ty_signed;
        let (lhs, rhs, dst, second) = if let Some((q, r)) = pair {
            (self.vreg_of(a), self.vreg_of(b), self.vreg_of(q), Some(self.vreg_of(r)))
        } else {
            let dst = self.vreg_of(v);
            let lhs = self.ensure_gpr_vreg(a, out);
            if let Some(d) = self.const_u64(b)
                && self.try_const_div(dst, lhs, self.func.fact(a), d, bits, signed, is_rem, out)
            {
                if bits < 32 {
                    self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                }
                return;
            }
            (lhs, self.vreg_of(b), dst, None)
        };

        let fits_u32 = |id| matches!(self.func.fact(id),
            ValueFact::Const(max) | ValueFact::UnsignedRange { max, .. } if max <= u32::MAX as u64);
        let is_32 = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_div32")
            && (bits <= 32 || (info == Some((64, false)) && !signed && fits_u32(a) && fits_u32(b)));
        let width = if is_32 { 32 } else { 64 };
        let [lhs, rhs] = [lhs, rhs].map(|r| {
            Reg::Virt(if bits < width { self.extend_int(r, bits, signed, out) } else { r })
        });
        out.push(match second {
            Some(rem) => MInst::DivRem {
                dst_q: Reg::Virt(dst), dst_r: Reg::Virt(rem), lhs, rhs, signed, is_32,
            },
            None => MInst::Div { dst: Reg::Virt(dst), lhs, rhs, signed, is_rem, is_32 },
        });
        let ty = self.func.ty(v);
        for reg in [Some(dst), second].into_iter().flatten() {
            if bits < 32 {
                self.emit_canonicalize_narrow_in_place(reg, ty, out);
            } else if bits == 32 && signed && is_32 {
                out.push(MInst::Movsx { dst: Reg::Virt(reg), src: Reg::Virt(reg), src_bits: 32 });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_const_div(
        &mut self,
        dst: VReg,
        lhs: VReg,
        fact: ValueFact,
        raw: u64,
        bits: u8,
        signed: bool,
        is_rem: bool,
        out: &mut Vec<MInst>,
    ) -> bool {
        if !signed {
            return self.try_lower_unsigned_const_div_rem(dst, lhs, raw, bits, is_rem, fact, out);
        }
        if !matches!(bits, 8 | 16 | 32 | 64)
            || kfrc_cfg_ir::PassEnv::get().is_disabled("x64_sdiv_const")
        {
            return false;
        }
        let d = kfrc_cfg_ir::eval::mask_or_sext(raw, bits, true) as i64;
        let max_signed = (1u64 << (bits - 1)) - 1;
        let nonnegative = match fact {
            ValueFact::Const(c) => kfrc_cfg_ir::eval::mask_or_sext(c, bits, false) <= max_signed,
            ValueFact::UnsignedRange { max, .. } => max <= max_signed,
            _ => false,
        };
        if d > 0 && nonnegative {
            return self.try_lower_unsigned_const_div_rem(dst, lhs, d as u64, bits, is_rem, fact, out);
        }
        self.try_lower_signed_const_div_rem(dst, lhs, d, bits, is_rem, out)
    }

    fn emit_rem_from_q(
        &mut self, dst: VReg, q: VReg, x: VReg, d: i64, is_32: bool, out: &mut Vec<MInst>,
    ) {
        let prod = self.alloc_vreg();
        if let Ok(imm) = i32::try_from(d) {
            out.push(MInst::alu_ri(AluOp::Imul, prod, q, imm, is_32));
        } else {
            let dv = self.alloc_vreg();
            out.push(MInst::mov_imm(dv, d));
            out.push(MInst::alu_rr(AluOp::Imul, prod, q, dv, is_32));
        }
        out.push(MInst::alu_rr(AluOp::Sub, dst, x, prod, is_32));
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
        out.push(MInst::alu_ri(AluOp::Shr, y, x, shift as i32, is_32));
        Some((y, shift))
    }

    /// Granlund-Montgomery exact constant unsigned division & remainder strength reduction
    /// for `u8`/`u16`/`u32`/`u64` (eliminates slow 30–90 cycle hardware `div` instructions,
    /// e.g., `adler2` `% 65521`, `itoa`/`ryu` `/ 10`, `fastrand`, `hashbrown`).
    #[allow(clippy::too_many_arguments)]
    fn try_lower_unsigned_const_div_rem(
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
                out.push(MInst::mov_imm(dst, 0));
            } else {
                out.push(MInst::mov(dst, x));
            }
            return true;
        }
        if !d.is_power_of_two()
            && let Some(&cached_q) = self.const_div_cache.get(&(lhs, d, bits, false))
        {
            if is_rem {
                let prod = self.alloc_vreg();
                if let Ok(d32) = i32::try_from(d) {
                    out.push(MInst::alu_ri(AluOp::Imul, prod, cached_q, d32, bits <= 32));
                } else {
                    let dv = self.alloc_vreg();
                    out.push(MInst::mov_imm(dv, d as i64));
                    out.push(MInst::alu64(AluOp::Imul, prod, cached_q, dv));
                }
                out.push(MInst::alu_rr(AluOp::Sub, dst, x, prod, bits <= 32));
            } else {
                out.push(MInst::mov(dst, cached_q));
            }
            return true;
        }
        if d.is_power_of_two() {
            if is_rem {
                let mask = d - 1;
                if let Ok(imm32) = i32::try_from(mask) {
                    out.push(MInst::alu_ri(AluOp::And, dst, x, imm32, bits <= 32));
                } else {
                    let mv = self.alloc_vreg();
                    out.push(MInst::mov_imm(mv, mask as i64));
                    out.push(MInst::alu64(AluOp::And, dst, x, mv));
                }
            } else {
                out.push(MInst::alu_ri(AluOp::Shr, dst, x, d.trailing_zeros() as i32, bits <= 32));
            }
            return true;
        }

        if bits <= 32 {
            let max_x = if bits == 32 {
                u64::from(u32::MAX)
            } else {
                (1u64 << bits) - 1
            };
            if d > max_x {
                if is_rem {
                    out.push(MInst::mov(dst, x));
                } else {
                    out.push(MInst::mov_imm(dst, 0));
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
                out.push(MInst::mov_imm(mv, m1 as u64 as i64));
                let prod = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Imul, prod, input, mv));
                out.push(MInst::alu_imm64(AluOp::Shr, q_reg, prod, (shift1 - pre) as i32));
            } else {
                let shift2 = 33 + l;
                let m2 = ((1u128 << shift2) + u128::from(d32 - 1)) / u128::from(d32);
                let m_lo = (m2 - (1u128 << 32)) as u64;
                let mv = self.alloc_vreg();
                out.push(MInst::mov_imm(mv, m_lo as i64));
                let prod = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Imul, prod, x, mv));
                let t = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Shr, t, prod, 32));
                let sum = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Add, sum, x, t));
                out.push(MInst::alu_imm64(AluOp::Shr, q_reg, sum, (l + 1) as i32));
            }
            self.const_div_cache.insert((lhs, d, bits, false), q_reg);
            if is_rem {
                self.emit_rem_from_q(dst, q_reg, x, d as i64, true, out);
            }
            return true;
        }

        // 64-bit unsigned constant division/remainder:
        if let Some((imm, shift)) = bounded_reciprocal(dividend, d)
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("bounded_div")
        {
            let prod = self.alloc_vreg();
            let q = if is_rem { self.alloc_vreg() } else { dst };
            out.push(MInst::alu_imm64(AluOp::Imul, prod, x, imm));
            out.push(MInst::alu_imm64(AluOp::Shr, q, prod, shift));
            self.const_div_cache.insert((lhs, d, bits, false), q);
            if is_rem {
                self.emit_rem_from_q(dst, q, x, d as i64, false, out);
            }
            return true;
        }
        let l = d.ilog2();
        if l >= 63 {
            let dv = self.alloc_vreg();
            out.push(MInst::mov_imm(dv, d as i64));
            if !is_rem {
                out.push(MInst::cmp64(x, dv));
                out.push(MInst::setcc(dst, CondCode::Ae));
            } else {
                let sub_v = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Sub, sub_v, x, dv));
                out.push(MInst::cmp64(x, dv));
                out.push(MInst::cmov64(dst, CondCode::Ae, sub_v, x));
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
            out.push(MInst::mov_imm(mv, m1 as u64 as i64));
            // Powers of two were handled above, so l > pre.
            let hi = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(input),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            out.push(MInst::alu_imm64(AluOp::Shr, q_reg, hi, (l - pre) as i32));
        } else {
            let shift2 = 65 + l;
            let m2 = ((1u128 << shift2) + u128::from(d - 1)) / u128::from(d);
            let m_lo = (m2 - (1u128 << 64)) as u64;
            let mv = self.alloc_vreg();
            out.push(MInst::mov_imm(mv, m_lo as i64));
            let t = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(t),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            let diff = self.alloc_vreg();
            out.push(MInst::alu64(AluOp::Sub, diff, x, t));
            let half = self.alloc_vreg();
            out.push(MInst::alu_imm64(AluOp::Shr, half, diff, 1));
            let sum = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::alu64(AluOp::Add, sum, t, half));
            if l > 0 {
                out.push(MInst::alu_imm64(AluOp::Shr, q_reg, sum, l as i32));
            }
        }
        self.const_div_cache.insert((lhs, d, bits, false), q_reg);
        if is_rem {
            self.emit_rem_from_q(dst, q_reg, x, d as i64, false, out);
        }
        true
    }

    /// Granlund–Montgomery exact constant signed division & remainder strength reduction
    /// for `i8`/`i16`/`i32`/`i64` (Hacker's Delight §10-3 / §10-4, eliminating hardware `idiv`
    /// in `humantime`, `ryu`, etc., and sharing quotient `q` with subsequent `SRem` via
    /// `const_div_cache`).
    #[allow(clippy::too_many_arguments)]
    fn try_lower_signed_const_div_rem(
        &mut self,
        dst: VReg,
        lhs: VReg,
        d: i64,
        bits: u8,
        is_rem: bool,
        out: &mut Vec<MInst>,
    ) -> bool {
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
                out.push(MInst::mov_imm(dst, 0));
            } else {
                out.push(MInst::mov(dst, sx));
            }
            return true;
        }

        if let Some(&cached_q) = self.const_div_cache.get(&(lhs, d as u64, bits, true)) {
            if is_rem {
                self.emit_rem_from_q(dst, cached_q, sx, d, false, out);
            } else {
                out.push(MInst::mov(dst, cached_q));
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
                out.push(MInst::alu_imm64(AluOp::Shr, t, sx, 63));
                let sum = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Add, sum, sx, t));
                out.push(MInst::alu_imm64(AluOp::Sar, q_pos, sum, 1));
            } else {
                let sign = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Sar, sign, sx, 63));
                let bias = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Shr, bias, sign, 64 - k));
                let sum = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Add, sum, sx, bias));
                out.push(MInst::alu_imm64(AluOp::Sar, q_pos, sum, k));
            }
            if is_rem {
                let shifted = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Shl, shifted, q_pos, k));
                out.push(MInst::alu64(AluOp::Sub, dst, sx, shifted));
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
            out.push(MInst::alu_imm64(AluOp::Imul, prod, sx, m as i32));
            let shifted = if (d > 0 && m < 0) || (d < 0 && m > 0) {
                let hi = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Sar, hi, prod, 32));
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
                    out.push(MInst::alu_imm64(AluOp::Sar, sh, adj, s as i32));
                    sh
                } else {
                    adj
                }
            } else {
                let sh = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Sar, sh, prod, (32 + s) as i32));
                sh
            };
            let sign = self.alloc_vreg();
            out.push(MInst::alu_imm64(AluOp::Shr, sign, shifted, 63));
            out.push(MInst::alu64(AluOp::Add, q_reg, shifted, sign));
        } else {
            let (m, s) = signed_magic_u64(d, 64);
            let mv = self.alloc_vreg();
            out.push(MInst::mov_imm(mv, m));
            let hi = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(sx),
                rhs: Reg::Virt(mv),
                signed: true,
            });
            let adj = if d > 0 && m < 0 {
                let a = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Add, a, hi, sx));
                a
            } else if d < 0 && m > 0 {
                let a = self.alloc_vreg();
                out.push(MInst::alu64(AluOp::Sub, a, hi, sx));
                a
            } else {
                hi
            };
            let shifted = if s > 0 {
                let sh = self.alloc_vreg();
                out.push(MInst::alu_imm64(AluOp::Sar, sh, adj, s as i32));
                sh
            } else {
                adj
            };
            let sign = self.alloc_vreg();
            out.push(MInst::alu_imm64(AluOp::Shr, sign, shifted, 63));
            out.push(MInst::alu64(AluOp::Add, q_reg, shifted, sign));
        }
        self.const_div_cache.insert((lhs, d as u64, bits, true), q_reg);
        if is_rem {
            self.emit_rem_from_q(dst, q_reg, sx, d, false, out);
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
