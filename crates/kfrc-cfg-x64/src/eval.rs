//! Machine-level reference evaluator (`eval_machine`) for differential verification.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::BitCountKind;
use kfrc_cfg_ir::eval::{madd_ub_sw, madd_wd, sad_bw};
use crate::isel::SYSV_ARG_REGS;

use crate::encode::phys;
use crate::mir::{AluOp, CondCode, MFunc, MInst, MemOp, PReg};

/// Machine-level reference evaluator for register-allocated `MFunc` (differential testing!).
/// Executes the exact physical x86-64 register/memory semantics including flags, SIB addressing,
/// spills, and calls, returning `(rax, executed_inst_count)`.
pub fn eval_machine(mfunc: &MFunc, args: &[u64]) -> Result<(u64, u64), String> {
    let mut regs = [0u64; 16];
    let mut xmms = [[0u8; 64]; 16];
    let xmm_u64 = |xmms: &[[u8; 64]; 16], idx: usize| -> u64 {
        u64::from_le_bytes(xmms[idx][..8].try_into().unwrap())
    };
    let xmm_u128 = |xmms: &[[u8; 64]; 16], idx: usize| -> u128 {
        u128::from_le_bytes(xmms[idx][..16].try_into().unwrap())
    };
    let set_xmm_u64 = |xmms: &mut [[u8; 64]; 16], idx: usize, v: u64| {
        xmms[idx] = [0u8; 64];
        xmms[idx][..8].copy_from_slice(&v.to_le_bytes());
    };
    let set_xmm_u128 = |xmms: &mut [[u8; 64]; 16], idx: usize, v: u128| {
        xmms[idx] = [0u8; 64];
        xmms[idx][..16].copy_from_slice(&v.to_le_bytes());
    };
    let mut stack = vec![0u8; 65536];
    let rbp_base = 32768u64;
    regs[PReg::Rbp as usize] = rbp_base;
    regs[PReg::Rsp as usize] = rbp_base - u64::from(mfunc.total_frame_bytes);

    for (i, &val) in args.iter().enumerate() {
        if let Some(&pr) = SYSV_ARG_REGS.get(i) {
            regs[pr as usize] = val;
        }
    }

    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (i, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, i);
    }

    let mut cur_bi = 0usize;
    let mut last_cmp: (u64, u64) = (0, 0);
    let mut last_cf = false;
    let mut executed = 0u64;

    let read_mem = |stack: &[u8], addr: u64, w: u8| -> Result<u64, String> {
        let a = addr as usize;
        let len = w as usize;
        if a + len > stack.len() {
            return Err(format!("machine eval read OOB at {addr}"));
        }
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(&stack[a..a + len]);
        Ok(u64::from_le_bytes(buf))
    };

    let write_mem = |stack: &mut [u8], addr: u64, val: u64, w: u8| -> Result<(), String> {
        let a = addr as usize;
        let len = w as usize;
        if a + len > stack.len() {
            return Err(format!("machine eval write OOB at {addr}"));
        }
        let raw = val.to_le_bytes();
        stack[a..a + len].copy_from_slice(&raw[..len]);
        Ok(())
    };

    let calc_addr = |regs: &[u64; 16], m: MemOp| -> u64 {
        let base = regs[phys(m.base) as usize];
        let idx = m
            .index
            .map_or(0, |(ir, sc)| regs[phys(ir) as usize].wrapping_mul(u64::from(sc)));
        base.wrapping_add(idx).wrapping_add(m.disp as i64 as u64)
    };

    let cmp_operand = |v:u64, bytes:u8| { let shift = 64 - bytes * 8; (((v << shift) as i64) >> shift) as u64 };
    let mut table_bases: HashMap<usize,u64> = HashMap::default();
    let eval_cc = |cc: CondCode, (l, r): (u64, u64)| -> bool {
        match cc {
            CondCode::E => l == r,
            CondCode::Ne => l != r,
            CondCode::L => (l as i64) < (r as i64),
            CondCode::Le => (l as i64) <= (r as i64),
            CondCode::G => (l as i64) > (r as i64),
            CondCode::Ge => (l as i64) >= (r as i64),
            CondCode::B => l < r,
            CondCode::Be => l <= r,
            CondCode::A => l > r,
            CondCode::Ae => l >= r,
        }
    };

    loop {
        if cur_bi >= mfunc.blocks.len() {
            return Err("fell off end of MFunc".into());
        }
        let mut jumped = false;
        for inst in &mfunc.blocks[cur_bi].insts {
            executed += 1;
            if executed > 2_000_000 {
                return Err("machine eval step limit exceeded".into());
            }
            match inst {
                MInst::LeaTable { dst, align, data } => {
                    let base = *table_bases.entry(data.as_ptr() as usize).or_insert_with(|| {
                        let off = stack.len().next_multiple_of(usize::from(*align));
                        stack.resize(off, 0);
                        stack.extend_from_slice(data);
                        off as u64
                    });
                    regs[phys(*dst) as usize] = base;
                }
                MInst::MovImm { dst, imm } => regs[phys(*dst) as usize] = *imm as u64,
                MInst::Mov { dst, src } => regs[phys(*dst) as usize] = regs[phys(*src) as usize],
                MInst::Mov32 { dst, src } => {
                    regs[phys(*dst) as usize] = u64::from(regs[phys(*src) as usize] as u32);
                }
                MInst::Movsx { dst, src, src_bits } => {
                    let sv = regs[phys(*src) as usize];
                    regs[phys(*dst) as usize] = match *src_bits {
                        8 => (sv as i8 as i64) as u64,
                        16 => (sv as i16 as i64) as u64,
                        _ => (sv as i32 as i64) as u64,
                    };
                }
                MInst::AluRR {
                    op,
                    dst,
                    lhs,
                    rhs,
                    is_32,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let res = if *is_32 {
                        let l32 = l as u32;
                        let r32 = r as u32;
                        let res32 = match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::Imul => l32.wrapping_mul(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            AluOp::Shl => l32.wrapping_shl(r32),
                            AluOp::Shr => l32.wrapping_shr(r32),
                            AluOp::Sar => (l32 as i32).wrapping_shr(r32) as u32,
                        };
                        u64::from(res32)
                    } else {
                        match op {
                            AluOp::Add => l.wrapping_add(r),
                            AluOp::Sub => l.wrapping_sub(r),
                            AluOp::Imul => l.wrapping_mul(r),
                            AluOp::And => l & r,
                            AluOp::Or => l | r,
                            AluOp::Xor => l ^ r,
                            AluOp::Shl => l.wrapping_shl(r as u32),
                            AluOp::Shr => l.wrapping_shr(r as u32),
                            AluOp::Sar => (l as i64).wrapping_shr(r as u32) as u64,
                        }
                    };
                    regs[phys(*dst) as usize] = res;
                    if matches!(op, AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor) {
                        last_cmp = (res, 0);
                    }
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs,
                    imm,
                    is_32,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let res = if *is_32 {
                        let l32 = l as u32;
                        let r32 = *imm as u32;
                        let res32 = match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::Imul => l32.wrapping_mul(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            AluOp::Shl => l32.wrapping_shl(r32),
                            AluOp::Shr => l32.wrapping_shr(r32),
                            AluOp::Sar => (l32 as i32).wrapping_shr(r32) as u32,
                        };
                        u64::from(res32)
                    } else {
                        let r = *imm as i64 as u64;
                        match op {
                            AluOp::Add => l.wrapping_add(r),
                            AluOp::Sub => l.wrapping_sub(r),
                            AluOp::Imul => l.wrapping_mul(r),
                            AluOp::And => l & r,
                            AluOp::Or => l | r,
                            AluOp::Xor => l ^ r,
                            AluOp::Shl => l.wrapping_shl(*imm as u32),
                            AluOp::Shr => l.wrapping_shr(*imm as u32),
                            AluOp::Sar => (l as i64).wrapping_shr(*imm as u32) as u64,
                        }
                    };
                    regs[phys(*dst) as usize] = res;
                    if *dst == *lhs
                        && matches!(
                            op,
                            AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                        )
                    {
                        last_cmp = (res, 0);
                    }
                }
                MInst::UnaryNeg { dst, src, is_32 } => {
                    let v = regs[phys(*src) as usize];
                    regs[phys(*dst) as usize] = if *is_32 {
                        u64::from((v as u32).wrapping_neg())
                    } else {
                        (v as i64).wrapping_neg() as u64
                    };
                }
                MInst::UnaryNot { dst, src, is_32 } => {
                    let v = regs[phys(*src) as usize];
                    regs[phys(*dst) as usize] = if *is_32 {
                        u64::from(!(v as u32))
                    } else {
                        !v
                    };
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                    is_32,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    if *is_32 {
                        let l32 = l as u32;
                        let r32 = r as u32;
                        if r32 == 0 {
                            return Err("division by zero".into());
                        }
                        regs[phys(*dst) as usize] = match (*signed, *is_rem) {
                            (true, false) => u64::from((l32 as i32).wrapping_div(r32 as i32) as u32),
                            (true, true) => u64::from((l32 as i32).wrapping_rem(r32 as i32) as u32),
                            (false, false) => u64::from(l32 / r32),
                            (false, true) => u64::from(l32 % r32),
                        };
                    } else {
                        if r == 0 {
                            return Err("division by zero".into());
                        }
                        regs[phys(*dst) as usize] = match (*signed, *is_rem) {
                            (true, false) => (l as i64).wrapping_div(r as i64) as u64,
                            (true, true) => (l as i64).wrapping_rem(r as i64) as u64,
                            (false, false) => l / r,
                            (false, true) => l % r,
                        };
                    }
                }
                MInst::DivRem {
                    dst_q,
                    dst_r,
                    lhs,
                    rhs,
                    signed,
                    is_32,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    if *is_32 {
                        let l32 = l as u32;
                        let r32 = r as u32;
                        if r32 == 0 {
                            return Err("division by zero".into());
                        }
                        let (q, rem) = if *signed {
                            (
                                u64::from((l32 as i32).wrapping_div(r32 as i32) as u32),
                                u64::from((l32 as i32).wrapping_rem(r32 as i32) as u32),
                            )
                        } else {
                            (u64::from(l32 / r32), u64::from(l32 % r32))
                        };
                        regs[phys(*dst_q) as usize] = q;
                        regs[phys(*dst_r) as usize] = rem;
                    } else {
                        if r == 0 {
                            return Err("division by zero".into());
                        }
                        let (q, rem) = if *signed {
                            (
                                (l as i64).wrapping_div(r as i64) as u64,
                                (l as i64).wrapping_rem(r as i64) as u64,
                            )
                        } else {
                            (l / r, l % r)
                        };
                        regs[phys(*dst_q) as usize] = q;
                        regs[phys(*dst_r) as usize] = rem;
                    }
                }
                MInst::MulHi {
                    dst,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let hi = if *signed {
                        ((i128::from(l as i64) * i128::from(r as i64)) >> 64) as u64
                    } else {
                        ((u128::from(l) * u128::from(r)) >> 64) as u64
                    };
                    regs[phys(*dst) as usize] = hi;
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (lo, hi) = if *signed {
                        let p = i128::from(l as i64) * i128::from(r as i64);
                        (p as u64, (p >> 64) as u64)
                    } else {
                        let p = u128::from(l) * u128::from(r);
                        (p as u64, (p >> 64) as u64)
                    };
                    if !signed {
                        last_cf = hi != 0;
                        last_cmp = (0, u64::from(last_cf));
                    }
                    regs[phys(*dst_lo) as usize] = lo;
                    regs[phys(*dst_hi) as usize] = hi;
                }
                MInst::RotateImm {
                    dst,
                    src,
                    imm,
                    left,
                    bits,
                } => {
                    let s = regs[phys(*src) as usize];
                    let amt = u32::from(*imm);
                    let res = match (*bits, *left) {
                        (64, true) => s.rotate_left(amt),
                        (64, false) => s.rotate_right(amt),
                        (32, true) => u64::from((s as u32).rotate_left(amt)),
                        (32, false) => u64::from((s as u32).rotate_right(amt)),
                        (16, true) => u64::from((s as u16).rotate_left(amt)),
                        (16, false) => u64::from((s as u16).rotate_right(amt)),
                        (_, true) => u64::from((s as u8).rotate_left(amt)),
                        (_, false) => u64::from((s as u8).rotate_right(amt)),
                    };
                    regs[phys(*dst) as usize] = res;
                }
                MInst::RotateCl {
                    dst,
                    src,
                    cnt,
                    left,
                    bits,
                } => {
                    let s = regs[phys(*src) as usize];
                    let amt = (regs[phys(*cnt) as usize] as u32) & (u32::from(*bits) - 1);
                    let res = match (*bits, *left) {
                        (64, true) => s.rotate_left(amt),
                        (64, false) => s.rotate_right(amt),
                        (32, true) => u64::from((s as u32).rotate_left(amt)),
                        (32, false) => u64::from((s as u32).rotate_right(amt)),
                        (16, true) => u64::from((s as u16).rotate_left(amt)),
                        (16, false) => u64::from((s as u16).rotate_right(amt)),
                        (_, true) => u64::from((s as u8).rotate_left(amt)),
                        (_, false) => u64::from((s as u8).rotate_right(amt)),
                    };
                    regs[phys(*dst) as usize] = res;
                }
                MInst::AluOverflow {
                    is_sub,
                    signed,
                    is_32,
                    dst,
                    ovf,
                    lhs,
                    rhs,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (res, of) = match (*is_32, *is_sub, *signed) {
                        (false, false, false) => l.overflowing_add(r),
                        (false, true, false) => l.overflowing_sub(r),
                        (false, false, true) => {
                            let (v, o) = (l as i64).overflowing_add(r as i64);
                            (v as u64, o)
                        }
                        (false, true, true) => {
                            let (v, o) = (l as i64).overflowing_sub(r as i64);
                            (v as u64, o)
                        }
                        (true, false, false) => {
                            let (v, o) = (l as u32).overflowing_add(r as u32);
                            (u64::from(v), o)
                        }
                        (true, true, false) => {
                            let (v, o) = (l as u32).overflowing_sub(r as u32);
                            (u64::from(v), o)
                        }
                        (true, false, true) => {
                            let (v, o) = (l as i32).overflowing_add(r as i32);
                            (u64::from(v as u32), o)
                        }
                        (true, true, true) => {
                            let (v, o) = (l as i32).overflowing_sub(r as i32);
                            (u64::from(v as u32), o)
                        }
                    };
                    regs[phys(*dst) as usize] = res;
                    regs[phys(*ovf) as usize] = u64::from(of);
                }
                MInst::ShrdImm { dst, lo, hi, imm } => {
                    let l = regs[phys(*lo) as usize];
                    let h = regs[phys(*hi) as usize];
                    regs[phys(*dst) as usize] = (l >> *imm) | (h << (64 - *imm));
                }
                MInst::ShrdCl { dst, lo, hi, cnt } => {
                    let l = regs[phys(*lo) as usize];
                    let h = regs[phys(*hi) as usize];
                    let s = (regs[phys(*cnt) as usize] & 63) as u32;
                    regs[phys(*dst) as usize] = if s == 0 {
                        l
                    } else {
                        (l >> s) | (h << (64 - s))
                    };
                }
                MInst::AddCarry {
                    dst_lo,
                    carry,
                    lhs,
                    rhs,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (sum, cf) = l.overflowing_add(r);
                    last_cf = cf;
                    last_cmp = (0, u64::from(cf)); // CF consumed by B/Ae after checked add.
                    regs[phys(*dst_lo) as usize] = sum;
                    if let Some(c) = carry {
                        regs[phys(*c) as usize] = u64::from(cf);
                    }
                }
                MInst::AddCarryImm { dst, lhs, imm } => {
                    let (sum, cf) = regs[phys(*lhs) as usize].overflowing_add(*imm as i64 as u64);
                    last_cf = cf;
                    last_cmp = (0, u64::from(cf));
                    regs[phys(*dst) as usize] = sum;
                }
                MInst::AdcRR { dst, lhs, rhs } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (s1, c1) = l.overflowing_add(r);
                    let (s2, c2) = s1.overflowing_add(u64::from(last_cf));
                    last_cf = c1 || c2;
                    regs[phys(*dst) as usize] = s2;
                }
                MInst::AdcRI { dst, lhs, imm } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = *imm as i64 as u64;
                    let (s1, c1) = l.overflowing_add(r);
                    let (s2, c2) = s1.overflowing_add(u64::from(last_cf));
                    last_cf = c1 || c2;
                    regs[phys(*dst) as usize] = s2;
                }
                MInst::BitOp {
                    kind,
                    bits,
                    dst,
                    src,
                    ..
                } => {
                    let raw = regs[phys(*src) as usize];
                    let masked = if *bits >= 64 {
                        raw
                    } else {
                        raw & ((1u64 << *bits) - 1)
                    };
                    regs[phys(*dst) as usize] = match kind {
                        BitCountKind::Ones => u64::from(masked.count_ones()),
                        BitCountKind::TrailingZeros => {
                            if masked == 0 {
                                u64::from(*bits)
                            } else {
                                u64::from(masked.trailing_zeros())
                            }
                        }
                        BitCountKind::LeadingZeros => {
                            if masked == 0 {
                                u64::from(*bits)
                            } else {
                                u64::from(masked.leading_zeros() - (64 - u32::from(*bits)))
                            }
                        }
                    };
                }
                MInst::ZeroXmm { dst } => {
                    xmms[dst.to_phys().0 as usize] = [0u8; 64];
                }
                MInst::ZeroVecWide { dst, .. } => {
                    xmms[dst.to_phys().0 as usize] = [0u8; 64];
                }
                MInst::MovToXmm { xmm, src, is_f32 } => {
                    let v = regs[phys(*src) as usize];
                    set_xmm_u64(
                        &mut xmms,
                        xmm.to_phys().0 as usize,
                        if *is_f32 { u64::from(v as u32) } else { v },
                    );
                }
                MInst::MovHiToXmm { dst, lo, src, .. } => {
                    let hi = regs[phys(*src) as usize];
                    let base = xmm_u128(&xmms, lo.to_phys().0 as usize) & u128::from(u64::MAX);
                    set_xmm_u128(&mut xmms, dst.to_phys().0 as usize, base | (u128::from(hi) << 64));
                }
                MInst::MovFromXmm { dst, xmm, is_f32 } => {
                    let v = xmm_u64(&xmms, xmm.to_phys().0 as usize);
                    regs[phys(*dst) as usize] = if *is_f32 { u64::from(v as u32) } else { v };
                }
                MInst::MovHiFromXmm { dst, xmm, .. } => {
                    regs[phys(*dst) as usize] = (xmm_u128(&xmms, xmm.to_phys().0 as usize) >> 64) as u64;
                }
                MInst::MovXmm { dst, src } => {
                    let v = xmm_u128(&xmms, src.to_phys().0 as usize);
                    set_xmm_u128(&mut xmms, dst.to_phys().0 as usize, v);
                }
                MInst::MovVecWide { dst, src, is_512 } => {
                    let d = dst.to_phys().0 as usize;
                    let s = src.to_phys().0 as usize;
                    let len = if *is_512 { 64 } else { 32 };
                    let mut out = [0u8; 64];
                    out[..len].copy_from_slice(&xmms[s][..len]);
                    xmms[d] = out;
                }
                MInst::BroadcastVecWide {
                    dst,
                    src,
                    elem_bytes,
                    is_512,
                } => {
                    let d = dst.to_phys().0 as usize;
                    let v = regs[phys(*src) as usize].to_le_bytes();
                    let eb = usize::from(*elem_bytes);
                    let len = if *is_512 { 64 } else { 32 };
                    let mut out = [0u8; 64];
                    for off in (0..len).step_by(eb) {
                        out[off..off + eb].copy_from_slice(&v[..eb]);
                    }
                    xmms[d] = out;
                }
                MInst::LoadFloat { dst, mem, is_f32 } => {
                    let x = match *dst {
                        crate::mir::XmmOperand::Phys(r) => r.0,
                        crate::mir::XmmOperand::Virt(v) => {
                            return Err(format!("unallocated virtual XMM {v:?}"));
                        }
                    };
                    let addr = calc_addr(&regs, *mem);
                    let val = read_mem(&stack, addr, if *is_f32 { 4 } else { 8 })?;
                    set_xmm_u64(&mut xmms, x as usize, val);
                }
                MInst::StoreFloat { src, mem, is_f32 } => {
                    let x = match *src {
                        crate::mir::XmmOperand::Phys(r) => r.0,
                        crate::mir::XmmOperand::Virt(v) => {
                            return Err(format!("unallocated virtual XMM {v:?}"));
                        }
                    };
                    let addr = calc_addr(&regs, *mem);
                    write_mem(
                        &mut stack,
                        addr,
                        xmm_u64(&xmms, x as usize),
                        if *is_f32 { 4 } else { 8 },
                    )?;
                }
                MInst::LoadXmmInt { xmm, mem, kind } => {
                    let value = read_mem(&stack, calc_addr(&regs, *mem), kind.bytes())?;
                    let packed = if *kind == crate::mir::XmmIntLoad::BytesToDwords {
                        (0..4).fold(0, |n, i| n | (u128::from((value >> (8 * i)) & 255) << (32 * i)))
                    } else {
                        u128::from(value)
                    };
                    set_xmm_u128(&mut xmms, xmm.to_phys().0 as usize, packed);
                }
                MInst::LoadXmm128 { xmm, mem } => {
                    let addr = calc_addr(&regs, *mem);
                    let lo = read_mem(&stack, addr, 8)?;
                    let hi = read_mem(&stack, addr.wrapping_add(8), 8)?;
                    set_xmm_u128(&mut xmms, xmm.to_phys().0 as usize, u128::from(lo) | (u128::from(hi) << 64));
                }
                MInst::StoreXmm128 { mem, xmm } => {
                    let addr = calc_addr(&regs, *mem);
                    let v = xmm_u128(&xmms, xmm.to_phys().0 as usize);
                    write_mem(&mut stack, addr, v as u64, 8)?;
                    write_mem(&mut stack, addr.wrapping_add(8), (v >> 64) as u64, 8)?;
                }
                MInst::LoadVecWide { reg, mem, is_512 } => {
                    let addr = calc_addr(&regs, *mem) as usize;
                    let len = if *is_512 { 64 } else { 32 };
                    if addr + len > stack.len() {
                        return Err(format!("machine eval wide read OOB at {addr}"));
                    }
                    let mut out = [0u8; 64];
                    out[..len].copy_from_slice(&stack[addr..addr + len]);
                    xmms[reg.to_phys().0 as usize] = out;
                }
                MInst::StoreVecWide { mem, reg, is_512 } => {
                    let addr = calc_addr(&regs, *mem) as usize;
                    let len = if *is_512 { 64 } else { 32 };
                    if addr + len > stack.len() {
                        return Err(format!("machine eval wide write OOB at {addr}"));
                    }
                    let s = reg.to_phys().0 as usize;
                    stack[addr..addr + len].copy_from_slice(&xmms[s][..len]);
                }
                MInst::FloatBinOpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    let d = dst.to_phys().0 as usize;
                    let lv = xmm_u64(&xmms, lhs.to_phys().0 as usize);
                    let rv = xmm_u64(&xmms, rhs.to_phys().0 as usize);
                    let bits = if *is_f32 {
                        let a = f32::from_bits(lv as u32);
                        let b = f32::from_bits(rv as u32);
                        let r = match op {
                            kfrc_body::BinaryOp::Add => a + b,
                            kfrc_body::BinaryOp::Sub => a - b,
                            kfrc_body::BinaryOp::Mul => a * b,
                            kfrc_body::BinaryOp::Div => a / b,
                            _ => a,
                        };
                        u64::from(r.to_bits())
                    } else {
                        let a = f64::from_bits(lv);
                        let b = f64::from_bits(rv);
                        let r = match op {
                            kfrc_body::BinaryOp::Add => a + b,
                            kfrc_body::BinaryOp::Sub => a - b,
                            kfrc_body::BinaryOp::Mul => a * b,
                            kfrc_body::BinaryOp::Div => a / b,
                            _ => a,
                        };
                        r.to_bits()
                    };
                    set_xmm_u64(&mut xmms, d, bits);
                }
                MInst::FloatCmpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    let lv = xmm_u64(&xmms, lhs.to_phys().0 as usize);
                    let rv = xmm_u64(&xmms, rhs.to_phys().0 as usize);
                    let b = if *is_f32 {
                        let a = f32::from_bits(lv as u32);
                        let c = f32::from_bits(rv as u32);
                        match op {
                            kfrc_body::BinaryOp::Eq => a == c,
                            kfrc_body::BinaryOp::Ne => a != c,
                            kfrc_body::BinaryOp::Lt => a < c,
                            kfrc_body::BinaryOp::Le => a <= c,
                            kfrc_body::BinaryOp::Gt => a > c,
                            kfrc_body::BinaryOp::Ge => a >= c,
                            _ => false,
                        }
                    } else {
                        let a = f64::from_bits(lv);
                        let c = f64::from_bits(rv);
                        match op {
                            kfrc_body::BinaryOp::Eq => a == c,
                            kfrc_body::BinaryOp::Ne => a != c,
                            kfrc_body::BinaryOp::Lt => a < c,
                            kfrc_body::BinaryOp::Le => a <= c,
                            kfrc_body::BinaryOp::Gt => a > c,
                            kfrc_body::BinaryOp::Ge => a >= c,
                            _ => false,
                        }
                    };
                    regs[phys(*dst) as usize] = u64::from(b);
                }
                MInst::FloatToFloatXmm {
                    src_is_f32,
                    dst_is_f32,
                    dst,
                    src,
                } => {
                    let sv = xmm_u64(&xmms, src.to_phys().0 as usize);
                    let res = match (*src_is_f32, *dst_is_f32) {
                        (true, false) => (f32::from_bits(sv as u32) as f64).to_bits(),
                        (false, true) => u64::from((f64::from_bits(sv) as f32).to_bits()),
                        _ => sv,
                    };
                    set_xmm_u64(&mut xmms, dst.to_phys().0 as usize, res);
                }
                MInst::IntToFloatXmm {
                    src_bits,
                    src_signed,
                    dst_is_f32,
                    dst,
                    src,
                    ..
                } => {
                    let raw = regs[phys(*src) as usize];
                    let res = if *src_signed {
                        let s = if *src_bits < 64 {
                            let sh = 64 - *src_bits;
                            ((raw as i64) << sh) >> sh
                        } else {
                            raw as i64
                        };
                        if *dst_is_f32 {
                            u64::from((s as f32).to_bits())
                        } else {
                            (s as f64).to_bits()
                        }
                    } else {
                        let u = if *src_bits < 64 {
                            raw & ((1u64 << *src_bits) - 1)
                        } else {
                            raw
                        };
                        if *dst_is_f32 {
                            u64::from((u as f32).to_bits())
                        } else {
                            (u as f64).to_bits()
                        }
                    };
                    set_xmm_u64(&mut xmms, dst.to_phys().0 as usize, res);
                }
                MInst::FloatToIntXmm {
                    src_is_f32,
                    dst_signed,
                    dst,
                    src,
                    ..
                } => {
                    let sv = xmm_u64(&xmms, src.to_phys().0 as usize);
                    let v = if *src_is_f32 {
                        let f = f32::from_bits(sv as u32);
                        if *dst_signed { (f as i64) as u64 } else { f as u64 }
                    } else {
                        let f = f64::from_bits(sv);
                        if *dst_signed { (f as i64) as u64 } else { f as u64 }
                    };
                    regs[phys(*dst) as usize] = v;
                }
                MInst::FloatUnaryXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    let lv = xmm_u64(&xmms, lhs.to_phys().0 as usize);
                    let rv = rhs.map_or(0, |r| xmm_u64(&xmms, r.to_phys().0 as usize));
                    let d = dst.to_phys().0 as usize;
                    let bits = if *is_f32 {
                        let a = f32::from_bits(lv as u32);
                        let b = f32::from_bits(rv as u32);
                        let r = match op {
                            kfrc_body::FloatIntrinsic::Sqrt => a.sqrt(),
                            kfrc_body::FloatIntrinsic::MinNum => a.min(b),
                            kfrc_body::FloatIntrinsic::MaxNum => a.max(b),
                            kfrc_body::FloatIntrinsic::Minimum => {
                                if a.is_nan() || b.is_nan() {
                                    f32::NAN
                                } else {
                                    a.min(b)
                                }
                            }
                            kfrc_body::FloatIntrinsic::Maximum => {
                                if a.is_nan() || b.is_nan() {
                                    f32::NAN
                                } else {
                                    a.max(b)
                                }
                            }
                            _ => a,
                        };
                        u64::from(r.to_bits())
                    } else {
                        let a = f64::from_bits(lv);
                        let b = f64::from_bits(rv);
                        let r = match op {
                            kfrc_body::FloatIntrinsic::Sqrt => a.sqrt(),
                            kfrc_body::FloatIntrinsic::MinNum => a.min(b),
                            kfrc_body::FloatIntrinsic::MaxNum => a.max(b),
                            kfrc_body::FloatIntrinsic::Minimum => {
                                if a.is_nan() || b.is_nan() {
                                    f64::NAN
                                } else {
                                    a.min(b)
                                }
                            }
                            kfrc_body::FloatIntrinsic::Maximum => {
                                if a.is_nan() || b.is_nan() {
                                    f64::NAN
                                } else {
                                    a.max(b)
                                }
                            }
                            _ => a,
                        };
                        r.to_bits()
                    };
                    set_xmm_u64(&mut xmms, d, bits);
                }
                MInst::Simd128Xmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    bitmask_dst,
                    ..
                } => {
                    let dx = dst.to_phys().0 as usize;
                    let a128 = xmm_u128(&xmms, lhs.to_phys().0 as usize);
                    let b128 = xmm_u128(&xmms, rhs.to_phys().0 as usize);
                    let lane_op = |w: usize, f: fn(u64, u64) -> u64| -> u128 {
                        let ab = a128.to_le_bytes();
                        let bb = b128.to_le_bytes();
                        let mut out = [0u8; 16];
                        for off in (0..16).step_by(w) {
                            let mut la = [0u8; 8];
                            let mut lb = [0u8; 8];
                            la[..w].copy_from_slice(&ab[off..off + w]);
                            lb[..w].copy_from_slice(&bb[off..off + w]);
                            let r = f(u64::from_le_bytes(la), u64::from_le_bytes(lb)).to_le_bytes();
                            out[off..off + w].copy_from_slice(&r[..w]);
                        }
                        u128::from_le_bytes(out)
                    };
                    match op {
                        kfrc_body::Simd128Op::BitAnd => set_xmm_u128(&mut xmms, dx, a128 & b128),
                        kfrc_body::Simd128Op::BitOr => set_xmm_u128(&mut xmms, dx, a128 | b128),
                        kfrc_body::Simd128Op::BitXor => set_xmm_u128(&mut xmms, dx, a128 ^ b128),
                        kfrc_body::Simd128Op::Add8 => set_xmm_u128(&mut xmms, dx, lane_op(1, u64::wrapping_add)),
                        kfrc_body::Simd128Op::Add16 => set_xmm_u128(&mut xmms, dx, lane_op(2, u64::wrapping_add)),
                        kfrc_body::Simd128Op::Add32 => set_xmm_u128(&mut xmms, dx, lane_op(4, u64::wrapping_add)),
                        kfrc_body::Simd128Op::Add64 => set_xmm_u128(&mut xmms, dx, lane_op(8, u64::wrapping_add)),
                        kfrc_body::Simd128Op::Sub8 => set_xmm_u128(&mut xmms, dx, lane_op(1, u64::wrapping_sub)),
                        kfrc_body::Simd128Op::Sub16 => set_xmm_u128(&mut xmms, dx, lane_op(2, u64::wrapping_sub)),
                        kfrc_body::Simd128Op::Sub32 => set_xmm_u128(&mut xmms, dx, lane_op(4, u64::wrapping_sub)),
                        kfrc_body::Simd128Op::Sub64 => set_xmm_u128(&mut xmms, dx, lane_op(8, u64::wrapping_sub)),
                        kfrc_body::Simd128Op::MulLo16 => set_xmm_u128(&mut xmms, dx, lane_op(2, u64::wrapping_mul)),
                        kfrc_body::Simd128Op::MulHiU16 => set_xmm_u128(&mut xmms, dx, lane_op(2, |x, y| (x * y) >> 16)),
                        kfrc_body::Simd128Op::PmaddUbSw => set_xmm_u128(&mut xmms, dx, lane_op(2, madd_ub_sw)),
                        kfrc_body::Simd128Op::PmaddWd => set_xmm_u128(&mut xmms, dx, lane_op(4, madd_wd)),
                        kfrc_body::Simd128Op::SatSubU8 => set_xmm_u128(&mut xmms, dx, lane_op(1, u64::saturating_sub)),
                        kfrc_body::Simd128Op::SatSubU16 => set_xmm_u128(&mut xmms, dx, lane_op(2, u64::saturating_sub)),
                        kfrc_body::Simd128Op::SatSubS8 => set_xmm_u128(&mut xmms, dx, lane_op(1, |x, y| (x as i8).saturating_sub(y as i8) as u64)),
                        kfrc_body::Simd128Op::SatSubS16 => set_xmm_u128(&mut xmms, dx, lane_op(2, |x, y| (x as i16).saturating_sub(y as i16) as u64)),
                        kfrc_body::Simd128Op::CmpEq8 => {
                            set_xmm_u128(&mut xmms, dx, lane_op(1, |x, y| if x == y { 0xff } else { 0 }));
                        }
                        kfrc_body::Simd128Op::Bitmask8 => {
                            if let Some(bd) = bitmask_dst {
                                let ab = a128.to_le_bytes();
                                let mut mask = 0u64;
                                for (i, &byte) in ab.iter().enumerate() {
                                    if (byte & 0x80) != 0 {
                                        mask |= 1u64 << i;
                                    }
                                }
                                regs[phys(*bd) as usize] = mask;
                            }
                        }
                        kfrc_body::Simd128Op::PsadBw => set_xmm_u128(&mut xmms, dx, lane_op(8, sad_bw)),
                        kfrc_body::Simd128Op::Splat8 => {
                            let byte = (a128 as u8) as u64;
                            let w = byte * 0x0101_0101_0101_0101u64;
                            set_xmm_u128(&mut xmms, dx, u128::from(w) | (u128::from(w) << 64));
                        }
                        kfrc_body::Simd128Op::Splat16 => {
                            let h = (a128 as u16) as u64;
                            let w = h | (h << 16) | (h << 32) | (h << 48);
                            set_xmm_u128(&mut xmms, dx, u128::from(w) | (u128::from(w) << 64));
                        }
                        kfrc_body::Simd128Op::Splat32 => {
                            let d = (a128 as u32) as u64;
                            let w = d | (d << 32);
                            set_xmm_u128(&mut xmms, dx, u128::from(w) | (u128::from(w) << 64));
                        }
                        kfrc_body::Simd128Op::Splat64 => {
                            let w = a128 as u64;
                            set_xmm_u128(&mut xmms, dx, u128::from(w) | (u128::from(w) << 64));
                        }
                        kfrc_body::Simd128Op::Pshufd(imm) => {
                            let ab = a128.to_le_bytes();
                            let mut out = [0u8; 16];
                            for dst_dw in 0..4usize {
                                let src_dw = usize::from((imm >> (dst_dw * 2)) & 3);
                                let d = dst_dw * 4;
                                let s = src_dw * 4;
                                out[d..d + 4].copy_from_slice(&ab[s..s + 4]);
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::Pslldq(imm) => {
                            let ab = a128.to_le_bytes();
                            let mut out = [0u8; 16];
                            let sh = usize::from(*imm).min(16);
                            for i in sh..16 {
                                out[i] = ab[i - sh];
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::Psrldq(imm) => {
                            let ab = a128.to_le_bytes();
                            let mut out = [0u8; 16];
                            let sh = usize::from(*imm).min(16);
                            for i in 0..(16 - sh) {
                                out[i] = ab[i + sh];
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::UnpackLo8 | kfrc_body::Simd128Op::UnpackLo16 | kfrc_body::Simd128Op::UnpackHi8 | kfrc_body::Simd128Op::UnpackHi16 => {
                            use kfrc_body::Simd128Op::*;
                            let width = if matches!(op, UnpackLo8 | UnpackHi8) { 1 } else { 2 };
                            let offset = if matches!(op, UnpackHi8 | UnpackHi16) { 8 } else { 0 };
                            let (a,b) = (a128.to_le_bytes(),b128.to_le_bytes());
                            let mut out = [0u8;16];
                            for i in (0..8).step_by(width) {
                                out[2*i..2*i+width].copy_from_slice(&a[offset+i..offset+i+width]);
                                out[2*i+width..2*i+2*width].copy_from_slice(&b[offset+i..offset+i+width]);
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::PunpcklQdq => {
                            let lo = a128 as u64;
                            let hi = b128 as u64;
                            set_xmm_u128(&mut xmms, dx, u128::from(lo) | (u128::from(hi) << 64));
                        }
                        kfrc_body::Simd128Op::Shl16Imm(imm) => {
                            let ab = a128.to_le_bytes();
                            let mut out = [0u8; 16];
                            for i in (0..16).step_by(2) {
                                let v = u16::from_le_bytes([ab[i], ab[i+1]]);
                                out[i..i+2].copy_from_slice(&v.checked_shl(u32::from(*imm)).unwrap_or(0).to_le_bytes());
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::Shl32Imm(imm) => {
                            let ab = a128.to_le_bytes();
                            let mut out = [0u8; 16];
                            for off in (0..16).step_by(4) {
                                let v = u32::from_le_bytes(ab[off..off + 4].try_into().unwrap());
                                let r = if *imm >= 32 { 0 } else { v << *imm };
                                out[off..off + 4].copy_from_slice(&r.to_le_bytes());
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::Shl64Imm(imm) => {
                            let ab = a128.to_le_bytes();
                            let mut out = [0u8; 16];
                            for off in (0..16).step_by(8) {
                                let v = u64::from_le_bytes(ab[off..off + 8].try_into().unwrap());
                                let r = if *imm >= 64 { 0 } else { v << *imm };
                                out[off..off + 8].copy_from_slice(&r.to_le_bytes());
                            }
                            set_xmm_u128(&mut xmms, dx, u128::from_le_bytes(out));
                        }
                        kfrc_body::Simd128Op::PunpckhQdq => {
                            let lo = (a128 >> 64) as u64;
                            let hi = (b128 >> 64) as u64;
                            set_xmm_u128(&mut xmms, dx, u128::from(lo) | (u128::from(hi) << 64));
                        }
                        _ => {}
                    }
                }
                MInst::Vpternlogq512 {
                    dst,
                    src1,
                    src2,
                    src3,
                    src3_mem,
                    imm8,
                } => {
                    let a = xmms[src1.to_phys().0 as usize];
                    let b = xmms[src2.to_phys().0 as usize];
                    let c = if let Some(mem) = src3_mem {
                        let addr = calc_addr(&regs, *mem) as usize;
                        if addr + 64 > stack.len() {
                            return Err(format!("machine eval vpternlogq512 mem OOB at {addr}"));
                        }
                        let mut buf = [0u8; 64];
                        buf.copy_from_slice(&stack[addr..addr + 64]);
                        buf
                    } else {
                        xmms[src3.to_phys().0 as usize]
                    };
                    let dx = dst.to_phys().0 as usize;
                    let mut out = [0u8; 64];
                    for i in 0..64 {
                        let mut byte = 0u8;
                        for bit in 0..8 {
                            let idx = (((a[i] >> bit) & 1) << 2)
                                | (((b[i] >> bit) & 1) << 1)
                                | ((c[i] >> bit) & 1);
                            if (imm8 >> idx) & 1 != 0 {
                                byte |= 1u8 << bit;
                            }
                        }
                        out[i] = byte;
                    }
                    xmms[dx] = out;
                }
                MInst::SimdWideXmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    rhs_mem,
                    is_512,
                    bitmask_dst,
                    ..
                } => {
                    let len = if *is_512 { 64usize } else { 32usize };
                    let ab = xmms[lhs.to_phys().0 as usize];
                    let bb = if let Some(mem) = rhs_mem {
                        let addr = calc_addr(&regs, *mem) as usize;
                        if addr + len > stack.len() {
                            return Err(format!("machine eval wide rhs_mem OOB at {addr}"));
                        }
                        let mut buf = [0u8; 64];
                        buf[..len].copy_from_slice(&stack[addr..addr + len]);
                        buf
                    } else {
                        xmms[rhs.to_phys().0 as usize]
                    };
                    if let kfrc_body::Simd128Op::Bitmask8 = op {
                        if let Some(bd) = bitmask_dst {
                            let mut mask = 0u64;
                            for (i, &byte) in ab[..len].iter().enumerate() {
                                if (byte & 0x80) != 0 {
                                    mask |= 1u64 << i;
                                }
                            }
                            regs[phys(*bd) as usize] = mask;
                        }
                    } else {
                        let dx = dst.to_phys().0 as usize;
                        let mut out = [0u8; 64];
                        let lane_op = |w: usize, f: fn(u64, u64) -> u64, out: &mut [u8; 64]| {
                            for off in (0..len).step_by(w) {
                                let mut la = [0u8; 8];
                                let mut lb = [0u8; 8];
                                la[..w].copy_from_slice(&ab[off..off + w]);
                                lb[..w].copy_from_slice(&bb[off..off + w]);
                                let r = f(u64::from_le_bytes(la), u64::from_le_bytes(lb)).to_le_bytes();
                                out[off..off + w].copy_from_slice(&r[..w]);
                            }
                        };
                        match *op {
                            kfrc_body::Simd128Op::BitAnd => {
                                for i in 0..len { out[i] = ab[i] & bb[i]; }
                            }
                            kfrc_body::Simd128Op::BitOr => {
                                for i in 0..len { out[i] = ab[i] | bb[i]; }
                            }
                            kfrc_body::Simd128Op::BitXor => {
                                for i in 0..len { out[i] = ab[i] ^ bb[i]; }
                            }
                            kfrc_body::Simd128Op::Add8 => lane_op(1, u64::wrapping_add, &mut out),
                            kfrc_body::Simd128Op::Add16 => lane_op(2, u64::wrapping_add, &mut out),
                            kfrc_body::Simd128Op::Add32 => lane_op(4, u64::wrapping_add, &mut out),
                            kfrc_body::Simd128Op::Add64 => lane_op(8, u64::wrapping_add, &mut out),
                            kfrc_body::Simd128Op::Sub8 => lane_op(1, u64::wrapping_sub, &mut out),
                            kfrc_body::Simd128Op::Sub16 => lane_op(2, u64::wrapping_sub, &mut out),
                            kfrc_body::Simd128Op::Sub32 => lane_op(4, u64::wrapping_sub, &mut out),
                            kfrc_body::Simd128Op::Sub64 => lane_op(8, u64::wrapping_sub, &mut out),
                            kfrc_body::Simd128Op::MulLo16 => lane_op(2, u64::wrapping_mul, &mut out),
                            kfrc_body::Simd128Op::MulHiU16 => lane_op(2, |x, y| (x * y) >> 16, &mut out),
                            kfrc_body::Simd128Op::PmaddUbSw => lane_op(2, madd_ub_sw, &mut out),
                            kfrc_body::Simd128Op::PsadBw => lane_op(8, sad_bw, &mut out),
                            kfrc_body::Simd128Op::PmaddWd => lane_op(4, madd_wd, &mut out),
                            kfrc_body::Simd128Op::SatSubU8 => lane_op(1, u64::saturating_sub, &mut out),
                            kfrc_body::Simd128Op::SatSubU16 => lane_op(2, u64::saturating_sub, &mut out),
                            kfrc_body::Simd128Op::SatSubS8 => lane_op(1, |x, y| (x as i8).saturating_sub(y as i8) as u64, &mut out),
                            kfrc_body::Simd128Op::SatSubS16 => lane_op(2, |x, y| (x as i16).saturating_sub(y as i16) as u64, &mut out),
                            kfrc_body::Simd128Op::CmpEq8 => lane_op(1, |x, y| if x == y { 0xff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpEq16 => lane_op(2, |x, y| if x == y { 0xffff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpEq32 => lane_op(4, |x, y| if x == y { 0xffff_ffff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpEq64 => lane_op(8, |x, y| if x == y { u64::MAX } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpGtS8 => lane_op(1, |x, y| if (x as i8) > (y as i8) { 0xff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpGtS16 => lane_op(2, |x, y| if (x as i16) > (y as i16) { 0xffff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpGtS32 => lane_op(4, |x, y| if (x as i32) > (y as i32) { 0xffff_ffff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpLtS8 => lane_op(1, |x, y| if (x as i8) < (y as i8) { 0xff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpLtS16 => lane_op(2, |x, y| if (x as i16) < (y as i16) { 0xffff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpLtS32 => lane_op(4, |x, y| if (x as i32) < (y as i32) { 0xffff_ffff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpGtU8 => lane_op(1, |x, y| if (x as u8) > (y as u8) { 0xff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::CmpLtU8 => lane_op(1, |x, y| if (x as u8) < (y as u8) { 0xff } else { 0 }, &mut out),
                            kfrc_body::Simd128Op::MinU8 => lane_op(1, |x, y| u64::from((x as u8).min(y as u8)), &mut out),
                            kfrc_body::Simd128Op::MaxU8 => lane_op(1, |x, y| u64::from((x as u8).max(y as u8)), &mut out),
                            kfrc_body::Simd128Op::MinS8 => lane_op(1, |x, y| u64::from((x as i8).min(y as i8) as u8), &mut out),
                            kfrc_body::Simd128Op::MaxS8 => lane_op(1, |x, y| u64::from((x as i8).max(y as i8) as u8), &mut out),
                            kfrc_body::Simd128Op::Pshufb => {
                                for lane in (0..len).step_by(16) {
                                    for i in 0..16 {
                                        let ctrl = bb[lane + i];
                                        out[lane + i] = if (ctrl & 0x80) != 0 {
                                            0
                                        } else {
                                            ab[lane + usize::from(ctrl & 0x0f)]
                                        };
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::Palignr(imm) => {
                                let shift = usize::from(imm);
                                for lane in (0..len).step_by(16) {
                                    let mut concat = [0u8; 32];
                                    concat[..16].copy_from_slice(&bb[lane..lane + 16]);
                                    concat[16..32].copy_from_slice(&ab[lane..lane + 16]);
                                    for i in 0..16 {
                                        out[lane + i] = concat.get(shift + i).copied().unwrap_or(0);
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::PermD if len == 32 => {
                                for off in (0..len).step_by(4) {
                                    let src = usize::from(ab[off] & 7) * 4;
                                    out[off..off + 4].copy_from_slice(&bb[src..src + 4]);
                                }
                            }
                            kfrc_body::Simd128Op::Perm2x128(imm) => {
                                for (dst_lane, sel) in [(0usize, imm & 0x0f), (16usize, (imm >> 4) & 0x0f)] {
                                    if (sel & 0x08) != 0 {
                                        out[dst_lane..dst_lane + 16].fill(0);
                                    } else {
                                        let src = match sel & 3 {
                                            0 => &ab[0..16],
                                            1 => &ab[16..32],
                                            2 => &bb[0..16],
                                            _ => &bb[16..32],
                                        };
                                        out[dst_lane..dst_lane + 16].copy_from_slice(src);
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::ShrU16Imm(imm) => {
                                for off in (0..len).step_by(2) {
                                    let v = u16::from_le_bytes([ab[off], ab[off + 1]]);
                                    let r = if imm >= 16 { 0 } else { v >> imm };
                                    out[off..off + 2].copy_from_slice(&r.to_le_bytes());
                                }
                            }
                            kfrc_body::Simd128Op::Shl16Imm(imm) => {
                                for off in (0..len).step_by(2) {
                                    let v = u16::from_le_bytes([ab[off], ab[off + 1]]);
                                    let r = if imm >= 16 { 0 } else { v << imm };
                                    out[off..off + 2].copy_from_slice(&r.to_le_bytes());
                                }
                            }
                            kfrc_body::Simd128Op::ShrU32Imm(imm) => {
                                for off in (0..len).step_by(4) {
                                    let v = u32::from_le_bytes(ab[off..off + 4].try_into().unwrap());
                                    let r = if imm >= 32 { 0 } else { v >> imm };
                                    out[off..off + 4].copy_from_slice(&r.to_le_bytes());
                                }
                            }
                            kfrc_body::Simd128Op::ShrU64Imm(imm) => {
                                for off in (0..len).step_by(8) {
                                    let v = u64::from_le_bytes(ab[off..off + 8].try_into().unwrap());
                                    let r = if imm >= 64 { 0 } else { v >> imm };
                                    out[off..off + 8].copy_from_slice(&r.to_le_bytes());
                                }
                            }
                            kfrc_body::Simd128Op::Shl32Imm(imm) => {
                                for off in (0..len).step_by(4) {
                                    let v = u32::from_le_bytes(ab[off..off + 4].try_into().unwrap());
                                    let r = if imm >= 32 { 0 } else { v << imm };
                                    out[off..off + 4].copy_from_slice(&r.to_le_bytes());
                                }
                            }
                            kfrc_body::Simd128Op::Shl64Imm(imm) => {
                                for off in (0..len).step_by(8) {
                                    let v = u64::from_le_bytes(ab[off..off + 8].try_into().unwrap());
                                    let r = if imm >= 64 { 0 } else { v << imm };
                                    out[off..off + 8].copy_from_slice(&r.to_le_bytes());
                                }
                            }
                            kfrc_body::Simd128Op::ZeroExt128To256 => {
                                out[0..16].copy_from_slice(&ab[0..16]);
                                out[16..len].fill(0);
                            }
                            kfrc_body::Simd128Op::Broadcast128 => {
                                for off in (0..len).step_by(16) {
                                    out[off..off + 16].copy_from_slice(&ab[0..16]);
                                }
                            }
                            kfrc_body::Simd128Op::Extract128(imm) => {
                                let mask = if *is_512 { 3 } else { 1 };
                                let base = usize::from(imm & mask) * 16;
                                out[0..16].copy_from_slice(&ab[base..base + 16]);
                                out[16..len].fill(0);
                            }
                            kfrc_body::Simd128Op::Insert128(imm) => {
                                out[0..32].copy_from_slice(&ab[0..32]);
                                let base = if (imm & 1) == 0 { 0 } else { 16 };
                                out[base..base + 16].copy_from_slice(&bb[0..16]);
                            }
                            kfrc_body::Simd128Op::Pshufd(imm) => {
                                for lane in (0..len).step_by(16) {
                                    for dst_dw in 0..4usize {
                                        let src_dw = usize::from((imm >> (dst_dw * 2)) & 3);
                                        let d = lane + dst_dw * 4;
                                        let s = lane + src_dw * 4;
                                        out[d..d + 4].copy_from_slice(&ab[s..s + 4]);
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::Pslldq(imm) => {
                                let sh = usize::from(imm).min(16);
                                for lane in (0..len).step_by(16) {
                                    for i in sh..16 {
                                        out[lane + i] = ab[lane + i - sh];
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::Psrldq(imm) => {
                                let sh = usize::from(imm).min(16);
                                for lane in (0..len).step_by(16) {
                                    for i in 0..(16 - sh) {
                                        out[lane + i] = ab[lane + i + sh];
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::UnpackLo8 | kfrc_body::Simd128Op::UnpackLo16 | kfrc_body::Simd128Op::UnpackHi8 | kfrc_body::Simd128Op::UnpackHi16 => {
                                use kfrc_body::Simd128Op::*;
                                let width = if matches!(op, UnpackLo8 | UnpackHi8) { 1 } else { 2 };
                                let offset = if matches!(op, UnpackHi8 | UnpackHi16) { 8 } else { 0 };
                                for lane in (0..len).step_by(16) {
                                    for i in (0..8).step_by(width) {
                                        let (d,s) = (lane+2*i,lane+offset+i);
                                        out[d..d+width].copy_from_slice(&ab[s..s+width]);
                                        out[d+width..d+2*width].copy_from_slice(&bb[s..s+width]);
                                    }
                                }
                            }
                            kfrc_body::Simd128Op::PunpcklQdq => {
                                for lane in (0..len).step_by(16) {
                                    out[lane..lane + 8].copy_from_slice(&ab[lane..lane + 8]);
                                    out[lane + 8..lane + 16].copy_from_slice(&bb[lane..lane + 8]);
                                }
                            }
                            kfrc_body::Simd128Op::PunpckhQdq => {
                                for lane in (0..len).step_by(16) {
                                    out[lane..lane + 8].copy_from_slice(&ab[lane + 8..lane + 16]);
                                    out[lane + 8..lane + 16]
                                        .copy_from_slice(&bb[lane + 8..lane + 16]);
                                }
                            }
                            kfrc_body::Simd128Op::Pclmul00
                            | kfrc_body::Simd128Op::Pclmul01
                            | kfrc_body::Simd128Op::Pclmul10
                            | kfrc_body::Simd128Op::Pclmul11 => {
                                let (a_hi, b_hi) = match op {
                                    kfrc_body::Simd128Op::Pclmul00 => (false, false),
                                    kfrc_body::Simd128Op::Pclmul01 => (true, false),
                                    kfrc_body::Simd128Op::Pclmul10 => (false, true),
                                    _ => (true, true),
                                };
                                for lane in (0..len).step_by(16) {
                                    let ao = lane + if a_hi { 8 } else { 0 };
                                    let bo = lane + if b_hi { 8 } else { 0 };
                                    let a = u64::from_le_bytes(ab[ao..ao + 8].try_into().unwrap());
                                    let b = u64::from_le_bytes(bb[bo..bo + 8].try_into().unwrap());
                                    let mut prod = 0u128;
                                    for bit in 0..64 {
                                        if ((b >> bit) & 1) != 0 {
                                            prod ^= u128::from(a) << bit;
                                        }
                                    }
                                    out[lane..lane + 16].copy_from_slice(&prod.to_le_bytes());
                                }
                            }
                            other => return Err(format!("unsupported wide eval op {other:?}")),
                        }
                        xmms[dx] = out;
                    }
                }
                MInst::Bt { lhs, rhs, is_32 } => {
                    let mask = if *is_32 { 31 } else { 63 };
                    let bit = (regs[phys(*lhs) as usize] >> (regs[phys(*rhs) as usize] & mask)) & 1;
                    // Only CF is consumed by Bt's users (B / Ae).
                    last_cmp = (0, bit);
                }
                MInst::CmpRR { lhs, rhs, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    last_cmp = if *is_32 {
                        (l as u32 as i32 as i64 as u64, r as u32 as i32 as i64 as u64)
                    } else {
                        (l, r)
                    };
                }
                MInst::CmpRI { lhs, imm, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    last_cmp = if *is_32 {
                        (l as u32 as i32 as i64 as u64, *imm as i64 as u64)
                    } else {
                        (l, *imm as i64 as u64)
                    };
                }
                MInst::TestRI { lhs, imm, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let masked = if *is_32 {
                        u64::from((l as u32) & (*imm as u32))
                    } else {
                        l & (*imm as i64 as u64)
                    };
                    last_cmp = (masked, 0);
                }
                MInst::CmpRM { reg, mem, mem_is_lhs, bytes } => {
                    let m = read_mem(&stack, calc_addr(&regs,*mem), *bytes)?;
                    let r = regs[phys(*reg) as usize];
                    let (m,r) = (cmp_operand(m,*bytes),cmp_operand(r,*bytes));
                    last_cmp = if *mem_is_lhs { (m,r) } else { (r,m) };
                }
                MInst::TestRM { reg, mem, bytes } => {
                    let m = read_mem(&stack,calc_addr(&regs,*mem),*bytes)?;
                    last_cmp = (cmp_operand(m & regs[phys(*reg) as usize],*bytes),0);
                }
                MInst::TestMI { mem, imm, bytes } => {
                    let m = read_mem(&stack,calc_addr(&regs,*mem),*bytes)?;
                    last_cmp = (cmp_operand(m & (*imm as i64 as u64),*bytes),0);
                }
                MInst::CmpMI { mem, imm, bytes } => {
                    let m = read_mem(&stack, calc_addr(&regs,*mem), *bytes)?;
                    last_cmp = (cmp_operand(m,*bytes),cmp_operand(*imm as i64 as u64,*bytes));
                }
                MInst::AluRM { op, dst, lhs, mem, bytes } => {
                    let r = read_mem(&stack,calc_addr(&regs,*mem),*bytes)?;
                    let l = regs[phys(*lhs) as usize];
                    let val = match op {
                        AluOp::Add => l.wrapping_add(r),
                        AluOp::Sub => l.wrapping_sub(r),
                        AluOp::And => l & r,
                        AluOp::Or => l | r,
                        AluOp::Xor => l ^ r,
                        _ => unreachable!(),
                    };
                    regs[phys(*dst) as usize] = match bytes {
                        1 => (l & !0xff) | (val & 0xff),
                        2 => (l & !0xffff) | (val & 0xffff),
                        4 => u64::from(val as u32),
                        8 => val,
                        _ => unreachable!(),
                    }
                }
                MInst::AluMI {
                    op,
                    mem,
                    imm,
                    bytes,
                } => {
                    let addr = calc_addr(&regs, *mem);
                    let cur = read_mem(&stack, addr, *bytes)?;
                    let imm_u = *imm as i64 as u64;
                    let res = if *bytes == 4 {
                        let l32 = cur as u32;
                        let r32 = imm_u as u32;
                        u64::from(match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            _ => l32,
                        })
                    } else {
                        match op {
                            AluOp::Add => cur.wrapping_add(imm_u),
                            AluOp::Sub => cur.wrapping_sub(imm_u),
                            AluOp::And => cur & imm_u,
                            AluOp::Or => cur | imm_u,
                            AluOp::Xor => cur ^ imm_u,
                            _ => cur,
                        }
                    };
                    write_mem(&mut stack, addr, res, *bytes)?;
                }
                MInst::AluMR {
                    op,
                    mem,
                    src,
                    bytes,
                } => {
                    let addr = calc_addr(&regs, *mem);
                    let cur = read_mem(&stack, addr, *bytes)?;
                    let r = regs[phys(*src) as usize];
                    let res = if *bytes == 4 {
                        let l32 = cur as u32;
                        let r32 = r as u32;
                        u64::from(match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            _ => l32,
                        })
                    } else {
                        match op {
                            AluOp::Add => cur.wrapping_add(r),
                            AluOp::Sub => cur.wrapping_sub(r),
                            AluOp::And => cur & r,
                            AluOp::Or => cur | r,
                            AluOp::Xor => cur ^ r,
                            _ => cur,
                        }
                    };
                    write_mem(&mut stack, addr, res, *bytes)?;
                }
                MInst::SetCc { dst, cc } => {
                    regs[phys(*dst) as usize] = u64::from(eval_cc(*cc, last_cmp));
                }
                MInst::CMov {
                    dst,
                    cc,
                    src,
                    fallback,
                    is_32,
                } => {
                    let val = if eval_cc(*cc, last_cmp) {
                        regs[phys(*src) as usize]
                    } else {
                        regs[phys(*fallback) as usize]
                    };
                    regs[phys(*dst) as usize] = if *is_32 { u64::from(val as u32) } else { val };
                }
                MInst::Load { dst, mem, bytes } | MInst::AtomicLoad { dst, mem, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    regs[phys(*dst) as usize] = read_mem(&stack, addr, *bytes)?;
                }
                MInst::LoadSx {
                    dst,
                    mem,
                    src_bytes,
                } => {
                    let addr = calc_addr(&regs, *mem);
                    let raw = read_mem(&stack, addr, *src_bytes)?;
                    regs[phys(*dst) as usize] = match *src_bytes {
                        1 => (raw as u8 as i8 as i64) as u64,
                        2 => (raw as u16 as i16 as i64) as u64,
                        _ => (raw as u32 as i32 as i64) as u64,
                    };
                }
                MInst::Store { mem, src, bytes } | MInst::AtomicStore { mem, src, bytes, .. } => {
                    let addr = calc_addr(&regs, *mem);
                    write_mem(&mut stack, addr, regs[phys(*src) as usize], *bytes)?;
                }
                MInst::StoreImm { mem, imm, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    write_mem(&mut stack, addr, *imm as i64 as u64, *bytes)?;
                }
                MInst::Lea { dst, mem } => {
                    regs[phys(*dst) as usize] = calc_addr(&regs, *mem);
                }
                MInst::Jmp { target } => {
                    cur_bi = *label_to_idx
                        .get(target)
                        .ok_or_else(|| format!("unknown label {target}"))?;
                    jumped = true;
                    break;
                }
                MInst::Jcc { cc, target } => {
                    if eval_cc(*cc, last_cmp) {
                        cur_bi = *label_to_idx
                            .get(target)
                            .ok_or_else(|| format!("unknown label {target}"))?;
                        jumped = true;
                        break;
                    }
                }
                MInst::JumpTable { idx, targets, .. } => {
                    let i = regs[phys(*idx) as usize] as usize;
                    let target = *targets
                        .get(i)
                        .ok_or_else(|| format!("jump table index {i} OOB (len={})", targets.len()))?;
                    cur_bi = *label_to_idx
                        .get(&target)
                        .ok_or_else(|| format!("unknown jump table label {target}"))?;
                    jumped = true;
                    break;
                }
                MInst::Ret { .. } => {
                    return Ok((regs[PReg::Rax as usize], executed));
                }
                MInst::MFence | MInst::VZeroUpper => {}
                MInst::Trap => return Err("trap executed".into()),
                other => return Err(format!("unsupported machine eval inst {other:?}")),
            }
        }
        if !jumped {
            cur_bi += 1;
        }
    }
}
