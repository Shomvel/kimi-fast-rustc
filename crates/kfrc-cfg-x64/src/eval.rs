//! Machine-level reference evaluator (`eval_machine`) for differential verification.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::BitCountKind;
use crate::isel::SYSV_ARG_REGS;

use crate::encode::phys;
use crate::mir::{AluOp, CondCode, MFunc, MInst, MemOp, PReg};

fn alu(op: AluOp, l: u64, r: u64, is_32: bool) -> u64 {
    let count = (r as u32) & if is_32 { 31 } else { 63 };
    let result = match op {
        AluOp::Add => l.wrapping_add(r),
        AluOp::Sub => l.wrapping_sub(r),
        AluOp::Imul => l.wrapping_mul(r),
        AluOp::And => l & r,
        AluOp::Or => l | r,
        AluOp::Xor => l ^ r,
        AluOp::Shl => l << count,
        AluOp::Shr if is_32 => u64::from((l as u32) >> count),
        AluOp::Shr => l >> count,
        AluOp::Sar if is_32 => ((l as i32) >> count) as u64,
        AluOp::Sar => ((l as i64) >> count) as u64,
    };
    if is_32 { u64::from(result as u32) } else { result }
}

fn div_rem(l: u64, r: u64, signed: bool, is_32: bool) -> Result<(u64, u64), String> {
    if r == 0 || (is_32 && r as u32 == 0) {
        return Err("division by zero".into());
    }
    Ok(match (is_32, signed) {
        (true, true) => {
            let (l, r) = (l as i32, r as i32);
            (u64::from(l.wrapping_div(r) as u32), u64::from(l.wrapping_rem(r) as u32))
        }
        (true, false) => {
            let (l, r) = (l as u32, r as u32);
            (u64::from(l / r), u64::from(l % r))
        }
        (false, true) => {
            let (l, r) = (l as i64, r as i64);
            (l.wrapping_div(r) as u64, l.wrapping_rem(r) as u64)
        }
        (false, false) => (l / r, l % r),
    })
}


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
                MInst::AluRR { op, dst, lhs, rhs, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let res = alu(*op, l, r, *is_32);
                    regs[phys(*dst) as usize] = res;
                    if matches!(op, AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor) {
                        last_cmp = (res, 0);
                    }
                }
                MInst::AluRI { op, dst, lhs, imm, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let res = alu(*op, l, *imm as i64 as u64, *is_32);
                    regs[phys(*dst) as usize] = res;
                    if *dst == *lhs
                        && matches!(op, AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor)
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
                MInst::Div { dst, lhs, rhs, signed, is_rem, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (q, rem) = div_rem(l, r, *signed, *is_32)?;
                    regs[phys(*dst) as usize] = if *is_rem { rem } else { q };
                }
                MInst::DivRem { dst_q, dst_r, lhs, rhs, signed, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (q, rem) = div_rem(l, r, *signed, *is_32)?;
                    regs[phys(*dst_q) as usize] = q;
                    regs[phys(*dst_r) as usize] = rem;
                }
                MInst::MulHi { dst: dst_hi, lhs, rhs, signed }
                | MInst::MulWide { dst_hi, lhs, rhs, signed, .. } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let product = if *signed {
                        (i128::from(l as i64) * i128::from(r as i64)) as u128
                    } else {
                        u128::from(l) * u128::from(r)
                    };
                    let hi = (product >> 64) as u64;
                    if let MInst::MulWide { dst_lo, .. } = inst {
                        if !signed {
                            last_cf = hi != 0;
                            last_cmp = (0, u64::from(last_cf));
                        }
                        regs[phys(*dst_lo) as usize] = product as u64;
                    }
                    regs[phys(*dst_hi) as usize] = hi;
                }
                MInst::RotateImm { dst, src, left, bits, .. }
                | MInst::RotateCl { dst, src, left, bits, .. } => {
                    let s = regs[phys(*src) as usize];
                    let amt = match inst {
                        MInst::RotateImm { imm, .. } => u32::from(*imm),
                        MInst::RotateCl { cnt, .. } => (regs[phys(*cnt) as usize] as u32) & (u32::from(*bits) - 1),
                        _ => unreachable!(),
                    };
                    let shift = if *left { amt } else { amt.wrapping_neg() };
                    regs[phys(*dst) as usize] = match *bits {
                        64 => s.rotate_left(shift),
                        32 => u64::from((s as u32).rotate_left(shift)),
                        16 => u64::from((s as u16).rotate_left(shift)),
                        _ => u64::from((s as u8).rotate_left(shift)),
                    };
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
                MInst::Simd128Xmm { op, dst, lhs, rhs, bitmask_dst, .. }
                | MInst::SimdWideXmm { op, dst, lhs, rhs, bitmask_dst, .. } => {
                    use kfrc_body::Simd128Op::*;
                    use kfrc_cfg_ir::eval::simd;
                    let (len, mem) = match inst {
                        MInst::SimdWideXmm { is_512, rhs_mem, .. } => {
                            (if *is_512 { 64 } else { 32 }, *rhs_mem)
                        }
                        _ => (16, None),
                    };
                    let a = &xmms[lhs.to_phys().0 as usize][..len];
                    let b = if let Some(m) = mem {
                        let addr = calc_addr(&regs, m) as usize;
                        stack.get(addr..addr + len)
                            .ok_or_else(|| format!("machine eval wide rhs_mem OOB at {addr}"))?
                    } else {
                        &xmms[rhs.to_phys().0 as usize][..len]
                    };
                    if *op == Bitmask8 {
                        if let Some(bd) = bitmask_dst {
                            regs[phys(*bd) as usize] = simd::bitmask(a, 1);
                        }
                    } else if len != 16 || supports_xmm_eval(*op) {
                        let mut out = [0; 64];
                        eval_vector(*op, a, b, &mut out[..len])?;
                        xmms[dst.to_phys().0 as usize] = out;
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
                MInst::AluMI { op, mem, bytes, .. } | MInst::AluMR { op, mem, bytes, .. } => {
                    let addr = calc_addr(&regs, *mem);
                    let cur = read_mem(&stack, addr, *bytes)?;
                    let r = match inst {
                        MInst::AluMI { imm, .. } => *imm as i64 as u64,
                        MInst::AluMR { src, .. } => regs[phys(*src) as usize],
                        _ => unreachable!(),
                    };
                    let res = match op {
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor => {
                            alu(*op, cur, r, *bytes == 4)
                        }
                        _ => cur,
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

// Preserve the machine evaluator's partial SSE coverage. Unmodelled
// 128-bit operations leave the old destination intact.
fn supports_xmm_eval(op: kfrc_body::Simd128Op) -> bool {
    use kfrc_body::Simd128Op::*;
    matches!(
        op,
        BitAnd
            | BitOr
            | BitXor
            | Add8
            | Add16
            | Add32
            | Add64
            | Sub8
            | Sub16
            | Sub32
            | Sub64
            | MulLo16
            | MulHiU16
            | SatSubU8
            | SatSubU16
            | SatSubS8
            | SatSubS16
            | CmpEq8
            | PsadBw
            | Splat8
            | Splat16
            | Splat32
            | Splat64
            | Pshufd(_)
            | Pslldq(_)
            | Psrldq(_)
            | UnpackLo8
            | UnpackLo16
            | UnpackHi8
            | UnpackHi16
            | PunpcklQdq
            | Shl16Imm(_)
            | Shl32Imm(_)
            | Shl64Imm(_)
            | PunpckhQdq
    )
}

fn eval_vector(op: kfrc_body::Simd128Op, a: &[u8], b: &[u8], out: &mut [u8]) -> Result<(), String> {
    use kfrc_body::Simd128Op::*;
    use kfrc_cfg_ir::eval::simd;
    let len = out.len();
    match op {
        ZeroExt128To256 => out[..16].copy_from_slice(&a[..16]),
        Broadcast128 => {
            for lane in out.chunks_exact_mut(16) {
                lane.copy_from_slice(&a[..16]);
            }
        }
        Extract128(imm) => {
            let start = (usize::from(imm) & (len / 16 - 1)) * 16;
            out[..16].copy_from_slice(&a[start..start + 16]);
        }
        Insert128(imm) => {
            out[..32].copy_from_slice(&a[..32]);
            let start = usize::from(imm & 1) * 16;
            out[start..start + 16].copy_from_slice(&b[..16]);
        }
        Pclmul00 | Pclmul01 | Pclmul10 | Pclmul11 => {
            let ax = if matches!(op, Pclmul01 | Pclmul11) {
                8
            } else {
                0
            };
            let bx = if matches!(op, Pclmul10 | Pclmul11) {
                8
            } else {
                0
            };
            for lane in (0..len).step_by(16) {
                let read = |src: &[u8], off: usize| {
                    let base = lane + off;
                    u64::from_le_bytes(src[base..base + 8].try_into().unwrap())
                };
                let x = u128::from(read(a, ax));
                let y = read(b, bx);
                let mut prod = 0u128;
                for bit in 0..64 {
                    if y & (1 << bit) != 0 {
                        prod ^= x << bit;
                    }
                }
                out[lane..lane + 16].copy_from_slice(&prod.to_le_bytes());
            }
        }
        Perm2x128(_) => {
            simd::apply(op, &a[..32], &b[..32], &mut out[..32]);
        }
        // The machine evaluator models these ops only on its narrow path
        // (or not at all), although the IR evaluator accepts them.
        CmpGtU16 | CmpGtU32 | CmpLtU16 | CmpLtU32 | PsadBw | Splat8 | Splat16 | Splat32
        | Splat64
            if len > 16 =>
        {
            return Err(format!("unsupported wide eval op {op:?}"));
        }
        _ if simd::apply(op, a, b, out) => {}
        _ => return Err(format!("unsupported wide eval op {op:?}")),
    }
    Ok(())
}
