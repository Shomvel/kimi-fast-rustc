//! Pass 1.5: Intra-block physical register constant & memory-load forwarding cache.

use super::super::*;
use crate::mir::{XmmOperand, XmmReg};

pub(super) fn run_mem_cache_pass(
    insts: &mut Vec<MInst>,
    frame_reg: Option<PReg>,
    spill_range: (i32, i32),
) {
    // Pass 1.5: Intra-block physical register constant & memory-load forwarding cache!
    // Eliminates repeated `[rbp-off]` spill reloads, `Store [rbp-off], r; ...; Load d, [rbp-off]`,
    // and duplicate `MovImm` separated by non-clobbering instructions (`cmp`/`lea`/`sub`/`mov`).
    let mut mem_cache: Vec<(MemOp, u8, PReg, bool)> = Vec::new(); // (mem, bytes, reg, from_store)
    let mut xmm_cache: Vec<(MemOp, u8, u8)> = Vec::new(); // (mem, bytes: 16|32|64, phys_xmm)
    let mut reg_imm: [Option<i64>; 16] = [None; 16];
    let mut cached_out = Vec::with_capacity(insts.len());

    let inval_xmm = |x: u8, xc: &mut Vec<(MemOp, u8, u8)>| {
        xc.retain(|&(_, _, px)| px != x);
    };
    let inval_reg = |p: PReg,
                     mc: &mut Vec<(MemOp, u8, PReg, bool)>,
                     xc: &mut Vec<(MemOp, u8, u8)>,
                     ri: &mut [Option<i64>; 16]| {
        ri[p as usize] = None;
        mc.retain(|&(m, _, r, _)| {
            r != p
                && m.base != Reg::Phys(p)
                && m.index.is_none_or(|(ir, _)| ir != Reg::Phys(p))
        });
        xc.retain(|&(m, _, _)| {
            m.base != Reg::Phys(p) && m.index.is_none_or(|(ir, _)| ir != Reg::Phys(p))
        });
    };
    let inval_mem_write = |wmem: MemOp,
                           wbytes: u8,
                           mc: &mut Vec<(MemOp, u8, PReg, bool)>,
                           xc: &mut Vec<(MemOp, u8, u8)>| {
        if let Some(fr) = frame_reg
            && wmem.base == Reg::Phys(fr)
            && wmem.index.is_none()
        {
            let w_lo = wmem.disp as i64;
            let w_hi = w_lo + wbytes as i64;
            mc.retain(|&(m, b, _, _)| {
                if m.base != Reg::Phys(fr) || m.index.is_some() {
                    return false;
                }
                let m_lo = m.disp as i64;
                let m_hi = m_lo + b as i64;
                !(w_lo < m_hi && m_lo < w_hi)
            });
            xc.retain(|&(m, b, _)| {
                if m.base != Reg::Phys(fr) || m.index.is_some() {
                    return false;
                }
                let m_lo = m.disp as i64;
                let m_hi = m_lo + b as i64;
                !(w_lo < m_hi && m_lo < w_hi)
            });
        } else if let Some(fr) = frame_reg
            && spill_range.0 < spill_range.1
        {
            // Regalloc spill slots never escape and never alias non-frame heap/sret stores!
            mc.retain(|&(m, _, _, _)| {
                m.base == Reg::Phys(fr)
                    && m.index.is_none()
                    && m.disp >= spill_range.0
                    && m.disp < spill_range.1
            });
            xc.retain(|&(m, _, _)| {
                m.base == Reg::Phys(fr)
                    && m.index.is_none()
                    && m.disp >= spill_range.0
                    && m.disp < spill_range.1
            });
        } else {
            mc.clear();
            xc.clear();
        }
    };

    for inst in insts.drain(..) {
        match inst {
            MInst::AtomicLoad {
                dst: Reg::Phys(d),
                mem,
                bytes,
            } => {
                // Hard acquire/compiler memory barrier: clear ALL cached loads and never
                // cache or forward the atomic load itself!
                mem_cache.clear();
                xmm_cache.clear();
                reg_imm[d as usize] = None;
                cached_out.push(MInst::AtomicLoad {
                    dst: Reg::Phys(d),
                    mem,
                    bytes,
                });
            }
            MInst::AtomicStore {
                mem,
                src,
                bytes,
                seq_cst,
            } => {
                // Hard release/seq_cst compiler memory barrier: clear ALL cached loads
                // and never elide, forward, or merge the atomic store!
                mem_cache.clear();
                xmm_cache.clear();
                cached_out.push(MInst::AtomicStore {
                    mem,
                    src,
                    bytes,
                    seq_cst,
                });
            }
            MInst::Load {
                dst: Reg::Phys(d),
                mem,
                bytes,
            } => {
                if let Some(&(_, cached_bytes, cached_reg, from_store)) = mem_cache
                    .iter()
                    .find(|&&(m, b, _, _)| m == mem && b == bytes)
                    .or_else(|| {
                        if bytes == 4 {
                            mem_cache.iter().find(|&&(m, b, _, _)| m == mem && b == 8)
                        } else {
                            None
                        }
                    })
                {
                    if (from_store || cached_bytes > bytes) && bytes == 4 {
                        // A 4-byte Store only wrote low 32 bits, and an 8-byte entry may have
                        // non-zero upper 32 bits; 4-byte Load must zero-extend into 64-bit dst!
                        inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                        cached_out.push(MInst::Mov32 {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(cached_reg),
                        });
                        if d != PReg::R11
                            && mem.base != Reg::Phys(d)
                            && mem.index.is_none_or(|(ir, _)| ir != Reg::Phys(d))
                        {
                            mem_cache.push((mem, bytes, d, false));
                        }
                    } else if d == cached_reg {
                        // Exact value already in `d`!
                    } else {
                        let cached_imm = reg_imm[cached_reg as usize];
                        inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                        if d != PReg::R11 {
                            reg_imm[d as usize] = cached_imm;
                        }
                        cached_out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(cached_reg),
                        });
                        if d != PReg::R11
                            && mem.base != Reg::Phys(d)
                            && mem.index.is_none_or(|(ir, _)| ir != Reg::Phys(d))
                        {
                            mem_cache.push((mem, bytes, d, false));
                        }
                    }
                    continue;
                }
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                if d != PReg::R11
                    && mem.base != Reg::Phys(d)
                    && mem.index.is_none_or(|(ir, _)| ir != Reg::Phys(d))
                {
                    mem_cache.push((mem, bytes, d, false));
                }
                cached_out.push(MInst::Load {
                    dst: Reg::Phys(d),
                    mem,
                    bytes,
                });
            }
            MInst::LoadSx {
                dst: Reg::Phys(d),
                mem,
                src_bytes,
            } => {
                // Forward Store/Load -> LoadSx from any cached entry at the same address with
                // width >= src_bytes (little-endian x86-64: low `src_bytes` bytes match).
                // Eliminates redundant reloads AND prevents AMD Zen 4 mismatched-width STLF
                // stalls (e.g. 8-byte `mov [rsp+off], r8` followed by 4-byte `movslq`).
                if matches!(src_bytes, 1 | 2 | 4)
                    && let Some(&(_, _, cached_reg, _)) =
                        mem_cache.iter().find(|&&(m, b, _, _)| m == mem && b >= src_bytes)
                {
                    inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                    cached_out.push(MInst::Movsx {
                        dst: Reg::Phys(d),
                        src: Reg::Phys(cached_reg),
                        src_bits: src_bytes * 8,
                    });
                    continue;
                }
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                cached_out.push(MInst::LoadSx {
                    dst: Reg::Phys(d),
                    mem,
                    src_bytes,
                });
            }
            MInst::LoadXmm128 {
                xmm: XmmOperand::Phys(dx),
                mem,
            } => {
                if let Some(&(_, _, sx)) = xmm_cache.iter().find(|&&(m, b, _)| m == mem && b == 16)
                {
                    if dx.0 == sx {
                        continue;
                    }
                    inval_xmm(dx.0, &mut xmm_cache);
                    cached_out.push(MInst::MovXmm {
                        dst: XmmOperand::Phys(dx),
                        src: XmmOperand::Phys(XmmReg(sx)),
                    });
                    xmm_cache.push((mem, 16, dx.0));
                    continue;
                }
                inval_xmm(dx.0, &mut xmm_cache);
                xmm_cache.push((mem, 16, dx.0));
                cached_out.push(MInst::LoadXmm128 {
                    xmm: XmmOperand::Phys(dx),
                    mem,
                });
            }
            MInst::LoadVecWide {
                reg: XmmOperand::Phys(dx),
                mem,
                is_512,
            } => {
                let w = if is_512 { 64 } else { 32 };
                if let Some(&(_, _, sx)) = xmm_cache.iter().find(|&&(m, b, _)| m == mem && b == w) {
                    if dx.0 == sx {
                        continue;
                    }
                    inval_xmm(dx.0, &mut xmm_cache);
                    cached_out.push(MInst::MovVecWide {
                        dst: XmmOperand::Phys(dx),
                        src: XmmOperand::Phys(XmmReg(sx)),
                        is_512,
                    });
                    xmm_cache.push((mem, w, dx.0));
                    continue;
                }
                inval_xmm(dx.0, &mut xmm_cache);
                xmm_cache.push((mem, w, dx.0));
                cached_out.push(MInst::LoadVecWide {
                    reg: XmmOperand::Phys(dx),
                    mem,
                    is_512,
                });
            }
            MInst::StoreFloat { src, mem, is_f32 } => {
                inval_mem_write(mem, if is_f32 { 4 } else { 8 }, &mut mem_cache, &mut xmm_cache);
                cached_out.push(MInst::StoreFloat { src, mem, is_f32 });
            }
            MInst::StoreXmm128 { mem, xmm } => {
                inval_mem_write(mem, 16, &mut mem_cache, &mut xmm_cache);
                if let XmmOperand::Phys(sx) = xmm {
                    xmm_cache.push((mem, 16, sx.0));
                }
                cached_out.push(MInst::StoreXmm128 { mem, xmm });
            }
            MInst::StoreVecWide { mem, reg, is_512 } => {
                let w = if is_512 { 64 } else { 32 };
                inval_mem_write(mem, w, &mut mem_cache, &mut xmm_cache);
                if let XmmOperand::Phys(sx) = reg {
                    xmm_cache.push((mem, w, sx.0));
                }
                cached_out.push(MInst::StoreVecWide { mem, reg, is_512 });
            }
            MInst::Store {
                mem,
                src: Reg::Phys(s),
                bytes,
            } => {
                inval_mem_write(mem, bytes, &mut mem_cache, &mut xmm_cache);
                if s != PReg::R11 && (bytes == 8 || bytes == 4) {
                    mem_cache.push((mem, bytes, s, true));
                }
                cached_out.push(MInst::Store {
                    mem,
                    src: Reg::Phys(s),
                    bytes,
                });
            }
            MInst::StoreImm { mem, imm, bytes } => {
                inval_mem_write(mem, bytes, &mut mem_cache, &mut xmm_cache);
                let reuse_reg = if bytes >= 4 {
                    (0u8..16)
                        .map(PReg::from_u8)
                        .find(|&p| {
                            p != PReg::Rsp
                                && p != PReg::Rbp
                                && reg_imm[p as usize].is_some_and(|v| {
                                    if bytes == 8 {
                                        v == i64::from(imm)
                                    } else {
                                        v as i32 == imm
                                    }
                                })
                        })
                } else {
                    None
                };
                if let Some(s) = reuse_reg {
                    if s != PReg::R11 && (bytes == 8 || bytes == 4) {
                        mem_cache.push((mem, bytes, s, true));
                    }
                    cached_out.push(MInst::Store {
                        mem,
                        src: Reg::Phys(s),
                        bytes,
                    });
                } else {
                    cached_out.push(MInst::StoreImm { mem, imm, bytes });
                }
            }
            inst @ (MInst::AluMI { mem, bytes, .. } | MInst::AluMR { mem, bytes, .. }) => {
                inval_mem_write(mem, bytes, &mut mem_cache, &mut xmm_cache);
                cached_out.push(inst);
            }
            MInst::MovImm {
                dst: Reg::Phys(d),
                imm,
            } => {
                if reg_imm[d as usize] == Some(imm) {
                    continue;
                }
                let reuse_reg = if imm != 0 && imm != -1 {
                    (0u8..16)
                        .map(PReg::from_u8)
                        .find(|&p| {
                            p != d
                                && p != PReg::Rsp
                                && p != PReg::Rbp
                                && reg_imm[p as usize] == Some(imm)
                        })
                } else {
                    None
                };
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                reg_imm[d as usize] = Some(imm);
                if let Some(s) = reuse_reg {
                    if imm >= 0 && imm <= i64::from(u32::MAX) {
                        cached_out.push(MInst::Mov32 {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(s),
                        });
                    } else {
                        cached_out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(s),
                        });
                    }
                } else {
                    cached_out.push(MInst::MovImm {
                        dst: Reg::Phys(d),
                        imm,
                    });
                }
            }
            MInst::Mov {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            } => {
                if d == s {
                    continue;
                }
                let s_imm = reg_imm[s as usize];
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                reg_imm[d as usize] = s_imm;
                cached_out.push(MInst::Mov {
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
            }
            MInst::Mov32 {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            } => {
                let s_imm = reg_imm[s as usize].map(|v| (v as u32) as i64);
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                reg_imm[d as usize] = s_imm;
                cached_out.push(MInst::Mov32 {
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
            }
            MInst::MFence => {
                mem_cache.clear();
                xmm_cache.clear();
                cached_out.push(MInst::MFence);
            }
            MInst::VZeroUpper => {
                // The low 128 bits survive, wider register snapshots do not.
                xmm_cache.retain(|&(_, bytes, _)| bytes <= 16);
                cached_out.push(MInst::VZeroUpper);
            }
            MInst::InlineAsm {
                ref outputs,
                ref clobbers,
                ..
            } => {
                mem_cache.clear();
                xmm_cache.clear();
                for &(dst, pr) in outputs {
                    if let Reg::Phys(dp) = dst {
                        reg_imm[dp as usize] = None;
                    }
                    reg_imm[pr as usize] = None;
                }
                for &pr in clobbers {
                    reg_imm[pr as usize] = None;
                }
                cached_out.push(inst);
            }
            MInst::InlineAsmRendered(_) => {
                mem_cache.clear();
                xmm_cache.clear();
                reg_imm.fill(None);
                cached_out.push(inst);
            }
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                mem_cache.clear();
                xmm_cache.clear();
                for p in [
                    PReg::Rax,
                    PReg::Rcx,
                    PReg::Rdx,
                    PReg::Rsi,
                    PReg::Rdi,
                    PReg::R8,
                    PReg::R9,
                    PReg::R10,
                    PReg::R11,
                ] {
                    reg_imm[p as usize] = None;
                }
                cached_out.push(inst);
            }
            MInst::Div {
                dst: Reg::Phys(d), ..
            }
            | MInst::MulHi {
                dst: Reg::Phys(d), ..
            } => {
                inval_reg(PReg::Rax, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::Rdx, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::DivRem {
                dst_q: Reg::Phys(dl),
                dst_r: Reg::Phys(dh),
                ..
            }
            | MInst::MulWide {
                dst_lo: Reg::Phys(dl),
                dst_hi: Reg::Phys(dh),
                ..
            } => {
                inval_reg(PReg::Rax, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::Rdx, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(dl, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(dh, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::AddCarry {
                dst_lo: Reg::Phys(dl),
                carry,
                ..
            } => {
                inval_reg(dl, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                if let Some(Reg::Phys(c)) = carry {
                    inval_reg(c, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                }
                cached_out.push(inst);
            }
            MInst::AluOverflow {
                dst: Reg::Phys(d),
                ovf: Reg::Phys(o),
                ..
            } => {
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(o, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::RotateCl {
                dst: Reg::Phys(d),
                ..
            }
            | MInst::ShrdCl {
                dst: Reg::Phys(d),
                ..
            } => {
                inval_reg(PReg::Rcx, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::AluRR {
                op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                dst: Reg::Phys(d),
                ..
            } => {
                inval_reg(PReg::Rcx, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            other => {
                other.for_each_def_xmm(|x| {
                    if let XmmOperand::Phys(px) = x {
                        inval_xmm(px.0, &mut xmm_cache);
                    }
                });
                if let Some(Reg::Phys(d)) = match &other {
                    MInst::AluRR { dst, .. }
                    | MInst::AluRI { dst, .. }
                    | MInst::AluRM { dst, .. }
                    | MInst::UnaryNeg { dst, .. }
                    | MInst::UnaryNot { dst, .. }
                    | MInst::SetCc { dst, .. }
                    | MInst::CMov { dst, .. }
                    | MInst::Lea { dst, .. }
                    | MInst::LeaSymbol { dst, .. } | MInst::LeaTable { dst, .. }
                    | MInst::SlotAddr { dst, .. }
                    | MInst::Load { dst, .. }
                    | MInst::LoadSx { dst, .. }
                    | MInst::AtomicLoad { dst, .. }
                    | MInst::Mov { dst, .. }
                    | MInst::Mov32 { dst, .. }
                    | MInst::Movsx { dst, .. }
                    | MInst::MovImm { dst, .. }
                    | MInst::Div { dst, .. }
                    | MInst::MulHi { dst, .. }
                    | MInst::BitOp { dst, .. }
                    | MInst::Bswap { dst, .. }
                    | MInst::RotateImm { dst, .. }
                    | MInst::ShrdImm { dst, .. }
                    | MInst::AdcRR { dst, .. }
                    | MInst::AddCarryImm { dst, .. }
                    | MInst::AdcRI { dst, .. }
                    | MInst::MovFromXmm { dst, .. }
                    | MInst::MovHiFromXmm { dst, .. }
                    | MInst::FloatCmpXmm { dst, .. }
                    | MInst::FloatToIntXmm { dst, .. } => Some(*dst),
                    MInst::IntToFloatXmm { tmp_gpr: Some(tmp), .. } => Some(*tmp),
                    MInst::Simd128Xmm {
                        bitmask_dst: Some(dst),
                        ..
                    }
                    | MInst::SimdWideXmm {
                        bitmask_dst: Some(dst),
                        ..
                    } => Some(*dst),
                    MInst::JumpTable { tmp, .. } => Some(*tmp),
                    _ => None,
                } {
                    inval_reg(d, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                }
                if matches!(
                    other,
                    MInst::AluRR { .. }
                        | MInst::CMov { .. }
                        | MInst::FloatCmpXmm { .. }
                        | MInst::IntToFloatXmm { .. }
                        | MInst::FloatToIntXmm { .. }
                        | MInst::Simd128Xmm { .. }
                        | MInst::BitOp { .. }
                        | MInst::Bswap { .. }
                        | MInst::ShrdImm { .. }
                        | MInst::JumpTable { .. }
                ) {
                    inval_reg(PReg::R11, &mut mem_cache, &mut xmm_cache, &mut reg_imm);
                }
                cached_out.push(other);
            }
        }
    }
    *insts = cached_out;
}
