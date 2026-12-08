use super::*;

/// Fast local physical-register peephole after allocation:
/// removes redundant `mov a, a`, `mov a, b; mov b, a`, duplicate `mov`, and folds
/// `mov_imm/lea_sym/load %tmp; mov %tmp, %dst` when `%tmp` is a scratch or dead right before `Call`.
pub(crate) fn peephole_phys_block(
    insts: &mut Vec<MInst>,
    r10_is_scratch: bool,
    frame_reg: Option<PReg>,
    spill_range: (i32, i32),
) {
    let is_scratch = |r: Reg| -> bool {
        r == Reg::Phys(PReg::R11) || (r10_is_scratch && r == Reg::Phys(PReg::R10))
    };
    let mut out = Vec::with_capacity(insts.len());
    for inst in insts.drain(..) {
        match inst {
            MInst::Mov { dst, src } => {
                if dst == src {
                    continue;
                }
                if let Some(&MInst::Mov {
                    dst: prev_d,
                    src: prev_s,
                }) = out.last()
                    && ((prev_d == src && prev_s == dst) || (prev_d == dst && prev_s == src))
                {
                    continue;
                }
                // Fold `MovImm/LeaSymbol/Load/Mov -> scratch; Mov dst, scratch` directly into `dst`!
                if is_scratch(src) {
                    match out.last_mut() {
                        Some(MInst::MovImm { dst: pd, .. }) if *pd == src => {
                            *pd = dst;
                            continue;
                        }
                        Some(MInst::LeaSymbol { dst: pd, .. }) if *pd == src => {
                            *pd = dst;
                            continue;
                        }
                        Some(MInst::Load { dst: pd, .. }) if *pd == src => {
                            *pd = dst;
                            continue;
                        }
                        Some(MInst::Mov { dst: pd, src: ps }) if *pd == src => {
                            if dst == *ps {
                                out.pop();
                            } else {
                                *pd = dst;
                            }
                            continue;
                        }
                        _ => {}
                    }
                }
                // Dead pure overwrite: `Mov/MovImm/Lea/LeaSymbol d, _; Mov d, s` (with `s != d`)
                if matches!(
                    out.last(),
                    Some(
                        MInst::Mov { dst: pd, .. }
                            | MInst::MovImm { dst: pd, .. }
                            | MInst::Lea { dst: pd, .. }
                            | MInst::LeaSymbol { dst: pd, .. }
                    ) if *pd == dst
                ) {
                    out.pop();
                }
                out.push(MInst::Mov { dst, src });
            }
            // Fuse `Mov d, s; AluRI(Add|Sub|Imul|Shl1, d, d, imm)` -> 3-operand `AluRI(op, d, s, imm)`
            // so `encode.rs` emits 1 compact `lea d, [s + imm]` / `imul d, s, imm` (3-4B vs 7-10B)!
            MInst::AluRI {
                op,
                dst,
                lhs,
                imm,
                is_32,
            } => {
                if dst == lhs
                    && (matches!(
                        op,
                        crate::isel::AluOp::Add
                            | crate::isel::AluOp::Sub
                            | crate::isel::AluOp::Imul
                    ) || (op == crate::isel::AluOp::Shl && imm == 1))
                    && let Some(&MInst::Mov { dst: md, src: ms }) = out.last()
                    && md == dst
                    && ms != dst
                {
                    out.pop();
                    out.push(MInst::AluRI {
                        op,
                        dst,
                        lhs: ms,
                        imm,
                        is_32,
                    });
                    continue;
                }
                // Peephole: eliminate duplicate `and $M, r; and $M, r` AND dead `shl 56/48; sar 56/48`
                // immediately overwritten by `and $0xff/$0xffff`!
                if dst == lhs && op == crate::isel::AluOp::And {
                    if let Some(&MInst::AluRI {
                        op: crate::isel::AluOp::And,
                        dst: pd,
                        lhs: pl,
                        imm: pimm,
                        is_32: p32,
                    }) = out.last()
                        && pd == dst
                        && pl == dst
                        && pimm == imm
                        && p32 == is_32
                    {
                        continue;
                    }
                    let dead_sext_sh = match imm {
                        0xff => Some(56),
                        0xffff => Some(48),
                        _ => None,
                    };
                    if let Some(sh) = dead_sext_sh
                        && out.len() >= 2
                        && matches!(
                            (&out[out.len() - 2], &out[out.len() - 1]),
                            (
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Shl,
                                    dst: d1,
                                    lhs: l1,
                                    imm: s1,
                                    is_32: false,
                                },
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Sar,
                                    dst: d2,
                                    lhs: l2,
                                    imm: s2,
                                    is_32: false,
                                },
                            ) if *d1 == dst && *l1 == dst && *d2 == dst && *l2 == dst && *s1 == sh && *s2 == sh
                        )
                    {
                        out.pop();
                        out.pop();
                    }
                }
                // Peephole: eliminate duplicate `shl $K; sar $K; shl $K; sar $K` and dead `and $0xff/$0xffff`
                // immediately before `shl 56/48; sar 56/48`!
                if dst == lhs
                    && !is_32
                    && op == crate::isel::AluOp::Sar
                    && matches!(imm, 32 | 48 | 56)
                    && let Some(&MInst::AluRI {
                        op: crate::isel::AluOp::Shl,
                        dst: d1,
                        lhs: l1,
                        imm: s1,
                        is_32: false,
                    }) = out.last()
                    && d1 == dst
                    && l1 == dst
                    && s1 == imm
                {
                    if out.len() >= 3
                        && matches!(
                            (&out[out.len() - 3], &out[out.len() - 2]),
                            (
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Shl,
                                    dst: p1,
                                    lhs: pl1,
                                    imm: ps1,
                                    is_32: false,
                                },
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Sar,
                                    dst: p2,
                                    lhs: pl2,
                                    imm: ps2,
                                    is_32: false,
                                },
                            ) if *p1 == dst && *pl1 == dst && *p2 == dst && *pl2 == dst && *ps1 == imm && *ps2 == imm
                        )
                    {
                        out.pop();
                        continue;
                    }
                    let dead_mask = match imm {
                        56 => Some(0xff),
                        48 => Some(0xffff),
                        _ => None,
                    };
                    if let Some(dm) = dead_mask
                        && out.len() >= 2
                        && matches!(
                            out[out.len() - 2],
                            MInst::AluRI {
                                op: crate::isel::AluOp::And,
                                dst: ad,
                                lhs: al,
                                imm: am,
                                ..
                            } if ad == dst && al == dst && am == dm
                        )
                    {
                        out.remove(out.len() - 2);
                    }
                }
                out.push(MInst::AluRI {
                    op,
                    dst,
                    lhs,
                    imm,
                    is_32,
                });
            }
            // Fuse `Mov d, s; AluRR(Add, d, d, r)` -> 3-operand `lea d, [s + r]`!
            MInst::AluRR {
                op,
                dst,
                lhs,
                rhs,
                is_32,
            } => {
                if op == crate::isel::AluOp::Add
                    && dst == lhs
                    && rhs != dst
                    && let Some(&MInst::Mov { dst: md, src: ms }) = out.last()
                    && md == dst
                    && ms != dst
                {
                    out.pop();
                    out.push(MInst::AluRR {
                        op,
                        dst,
                        lhs: ms,
                        rhs,
                        is_32,
                    });
                    continue;
                }
                out.push(MInst::AluRR {
                    op,
                    dst,
                    lhs,
                    rhs,
                    is_32,
                });
            }
            MInst::Mov32 { dst, src } => {
                // Eliminate dead 32->64 sign-extension (`shl $32, r; sar $32, r`) right before
                // `mov r32, r32` (which only reads low 32 bits and zero-extends, e.g. `vpmovmskb`).
                if dst == src
                    && out.len() >= 2
                    && matches!(
                        out[out.len() - 1],
                        MInst::AluRI {
                            op: AluOp::Sar,
                            dst: d2,
                            lhs: l2,
                            imm: 32,
                            is_32: false,
                        } if d2 == src && l2 == src
                    )
                    && matches!(
                        out[out.len() - 2],
                        MInst::AluRI {
                            op: AluOp::Shl,
                            dst: d1,
                            lhs: l1,
                            imm: 32,
                            is_32: false,
                        } if d1 == src && l1 == src
                    )
                {
                    out.pop();
                    out.pop();
                }
                out.push(MInst::Mov32 { dst, src });
            }
            // Fold `MovImm scratch, imm32; Store [mem], scratch` -> direct `StoreImm [mem], imm32`!
            MInst::Store { mem, src, bytes } => {
                if is_scratch(src)
                    && mem.base != src
                    && mem.index.is_none_or(|(ir, _)| ir != src)
                    && let Some(&MInst::MovImm { dst: pd, imm }) = out.last()
                    && pd == src
                    && let Ok(i32v) = i32::try_from(imm)
                {
                    out.pop();
                    out.push(MInst::StoreImm {
                        mem,
                        imm: i32v,
                        bytes,
                    });
                    continue;
                }
                out.push(MInst::Store { mem, src, bytes });
            }
            // Fold `MovImm scratch, imm32; CmpRR lhs, scratch` -> `CmpRI lhs, imm32`!
            MInst::CmpRR { lhs, rhs, is_32 } => {
                if is_scratch(rhs)
                    && lhs != rhs
                    && let Some(&MInst::MovImm { dst: pd, imm }) = out.last()
                    && pd == rhs
                    && let Ok(i32v) = i32::try_from(imm)
                {
                    out.pop();
                    out.push(MInst::CmpRI {
                        lhs,
                        imm: i32v,
                        is_32,
                    });
                    continue;
                }
                out.push(MInst::CmpRR { lhs, rhs, is_32 });
            }
            // Note: Store->Load and Load->Load forwarding is handled by Pass 1.5's
            // `mem_cache` below, which properly emits `Mov32` for 4-byte zero-extension.
            MInst::Load { dst, mem, bytes } => {
                out.push(MInst::Load { dst, mem, bytes });
            }
            other => out.push(other),
        }
    }
    // Wave F6b: Eliminate repeated identical `[rbp+disp]` reloads into scratch `R11` separated
    // strictly by `R11`-preserving vector ops (e.g. 8 consecutive `mov -0x60(%rbp), %r11; vmovdqu`
    // loads of `self.masks` in `SlimAVX2<4>::find` and `self` in `packedpair::Finder::find_impl`!).
    if frame_reg.is_some() && out.len() >= 3 {
        let mut r11_spill: Option<(i32, u8)> = None;
        let mut kept = Vec::with_capacity(out.len());
        for inst in out {
            match inst {
                MInst::Load {
                    dst: Reg::Phys(PReg::R11),
                    mem,
                    bytes,
                } if frame_reg.is_some_and(|fr| mem.base == Reg::Phys(fr))
                    && mem.index.is_none()
                    && (bytes == 8 || bytes == 4) =>
                {
                    if r11_spill == Some((mem.disp, bytes)) {
                        continue;
                    }
                    r11_spill = Some((mem.disp, bytes));
                    kept.push(inst);
                }
                MInst::ZeroVecWide { .. }
                | MInst::LoadVecWide { .. }
                | MInst::MovVecWide { .. }
                | MInst::SimdWideXmm {
                    bitmask_dst: None, ..
                }
                | MInst::BroadcastVecWide { .. } => {
                    kept.push(inst);
                }
                _ => {
                    r11_spill = None;
                    kept.push(inst);
                }
            }
        }
        out = kept;
    }

    // Pass 1.5: Intra-block physical register constant & memory-load forwarding cache!
    // Eliminates repeated `[rbp-off]` spill reloads, `Store [rbp-off], r; ...; Load d, [rbp-off]`,
    // and duplicate `MovImm` separated by non-clobbering instructions (`cmp`/`lea`/`sub`/`mov`).
    let mut mem_cache: Vec<(MemOp, u8, PReg, bool)> = Vec::new(); // (mem, bytes, reg, from_store)
    let mut reg_imm: [Option<i64>; 16] = [None; 16];
    let mut cached_out = Vec::with_capacity(out.len());

    let inval_reg = |p: PReg,
                     mc: &mut Vec<(MemOp, u8, PReg, bool)>,
                     ri: &mut [Option<i64>; 16]| {
        ri[p as usize] = None;
        mc.retain(|&(m, _, r, _)| {
            r != p
                && m.base != Reg::Phys(p)
                && m.index.is_none_or(|(ir, _)| ir != Reg::Phys(p))
        });
    };
    let inval_mem_write =
        |wmem: MemOp, wbytes: u8, mc: &mut Vec<(MemOp, u8, PReg, bool)>| {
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
            } else {
                mc.clear();
            }
        };

    for inst in out {
        match inst {
            MInst::AtomicLoad {
                dst: Reg::Phys(d),
                mem,
                bytes,
            } => {
                // Hard acquire/compiler memory barrier: clear ALL cached loads and never
                // cache or forward the atomic load itself!
                mem_cache.clear();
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
                if let Some(&(_, _, cached_reg, from_store)) =
                    mem_cache.iter().find(|&&(m, b, _, _)| m == mem && b == bytes)
                {
                    if from_store && bytes == 4 {
                        // A 4-byte Store only wrote low 32 bits; 4-byte Load must zero-extend!
                        inval_reg(d, &mut mem_cache, &mut reg_imm);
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
                        inval_reg(d, &mut mem_cache, &mut reg_imm);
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
                inval_reg(d, &mut mem_cache, &mut reg_imm);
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
            MInst::StoreFloat { src, mem, is_f32 } => {
                inval_mem_write(mem, if is_f32 { 4 } else { 8 }, &mut mem_cache);
                cached_out.push(MInst::StoreFloat { src, mem, is_f32 });
            }
            MInst::StoreXmm128 { mem, xmm } => {
                inval_mem_write(mem, 16, &mut mem_cache);
                cached_out.push(MInst::StoreXmm128 { mem, xmm });
            }
            MInst::StoreVecWide { mem, reg, is_512 } => {
                inval_mem_write(mem, if is_512 { 64 } else { 32 }, &mut mem_cache);
                cached_out.push(MInst::StoreVecWide { mem, reg, is_512 });
            }
            MInst::Store {
                mem,
                src: Reg::Phys(s),
                bytes,
            } => {
                inval_mem_write(mem, bytes, &mut mem_cache);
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
                inval_mem_write(mem, bytes, &mut mem_cache);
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
                inval_reg(d, &mut mem_cache, &mut reg_imm);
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
                inval_reg(d, &mut mem_cache, &mut reg_imm);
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
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                reg_imm[d as usize] = s_imm;
                cached_out.push(MInst::Mov32 {
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
            }
            MInst::MFence => {
                mem_cache.clear();
                cached_out.push(MInst::MFence);
            }
            MInst::InlineAsm {
                ref outputs,
                ref clobbers,
                ..
            } => {
                mem_cache.clear();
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
                reg_imm.fill(None);
                cached_out.push(inst);
            }
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                mem_cache.clear();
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
                inval_reg(PReg::Rax, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::Rdx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::MulWide {
                dst_lo: Reg::Phys(dl),
                dst_hi: Reg::Phys(dh),
                ..
            } => {
                inval_reg(PReg::Rax, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::Rdx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(dl, &mut mem_cache, &mut reg_imm);
                inval_reg(dh, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::AddCarry {
                dst_lo: Reg::Phys(dl),
                carry,
                ..
            } => {
                inval_reg(dl, &mut mem_cache, &mut reg_imm);
                if let Some(Reg::Phys(c)) = carry {
                    inval_reg(c, &mut mem_cache, &mut reg_imm);
                }
                cached_out.push(inst);
            }
            MInst::AluOverflow {
                dst: Reg::Phys(d),
                ovf: Reg::Phys(o),
                ..
            } => {
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                inval_reg(o, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::RotateCl {
                dst: Reg::Phys(d),
                ..
            } => {
                inval_reg(PReg::Rcx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::AluRR {
                op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                dst: Reg::Phys(d),
                ..
            } => {
                inval_reg(PReg::Rcx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            other => {
                if let Some(Reg::Phys(d)) = match &other {
                    MInst::AluRR { dst, .. }
                    | MInst::AluRI { dst, .. }
                    | MInst::AluRM { dst, .. }
                    | MInst::UnaryNeg { dst, .. }
                    | MInst::UnaryNot { dst, .. }
                    | MInst::SetCc { dst, .. }
                    | MInst::CMov { dst, .. }
                    | MInst::Lea { dst, .. }
                    | MInst::LeaSymbol { dst, .. }
                    | MInst::SlotAddr { dst, .. }
                    | MInst::Load { dst, .. }
                    | MInst::AtomicLoad { dst, .. }
                    | MInst::Mov { dst, .. }
                    | MInst::Mov32 { dst, .. }
                    | MInst::MovImm { dst, .. }
                    | MInst::Div { dst, .. }
                    | MInst::MulHi { dst, .. }
                    | MInst::BitOp { dst, .. }
                    | MInst::Bswap { dst, .. }
                    | MInst::RotateImm { dst, .. }
                    | MInst::ShrdImm { dst, .. }
                    | MInst::AdcRR { dst, .. }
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
                    inval_reg(d, &mut mem_cache, &mut reg_imm);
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
                    inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                }
                cached_out.push(other);
            }
        }
    }
    let out = cached_out;

    // Pass 2: Provable zero-extended 32-bit register narrowing (`movq` -> 2B `movl`,
    // `testq`/`cmpq` -> 2B `testl`/`cmpl`, `cmovq` -> 3B `cmovl`) + redundant `test reg, reg`
    // elision right after flag-setting `sub`/`and`/`or`/`xor`/`add`/`dec`/`inc`!
    let mut zext32: u16 = 0;
    let reg_bit = |r: Reg| -> Option<u16> {
        match r {
            Reg::Phys(p) => Some(1u16 << (p as u8)),
            Reg::Virt(_) => None,
        }
    };
    let is_z = |mask: u16, r: Reg| -> bool { reg_bit(r).is_some_and(|b| (mask & b) != 0) };
    let set_z = |mask: &mut u16, r: Reg, val: bool| {
        if let Some(b) = reg_bit(r) {
            if val {
                *mask |= b;
            } else {
                *mask &= !b;
            }
        }
    };
    let caller_saved_mask: u16 = PReg::CALLER_SAVED_MASK;

    let mut narrowed = Vec::with_capacity(out.len());
    let mut iter = out.into_iter().peekable();
    while let Some(mut cur) = iter.next() {
        let next_cc = iter.peek().and_then(|ni| match *ni {
            MInst::Jcc { cc, .. } | MInst::SetCc { cc, .. } | MInst::CMov { cc, .. } => Some(cc),
            _ => None,
        });
        let next_is_eq_or_unsigned = next_cc.is_some_and(|cc| {
            matches!(
                cc,
                crate::isel::CondCode::E
                    | crate::isel::CondCode::Ne
                    | crate::isel::CondCode::B
                    | crate::isel::CondCode::Be
                    | crate::isel::CondCode::A
                    | crate::isel::CondCode::Ae
            )
        });
        let next_is_eq_only = next_cc.is_some_and(|cc| {
            matches!(
                cc,
                crate::isel::CondCode::E | crate::isel::CondCode::Ne
            )
        });
        // Elide redundant `CmpRI { lhs, imm: 0, is_32 }` right after a flag-setting ALU op on `lhs`
        // when the immediately following instruction ONLY tests ZF (`E`/`Ne`)!
        if let MInst::CmpRI { lhs, imm: 0, is_32 } = cur
            && next_is_eq_only
            && let Some(prev) = narrowed.last()
        {
            let flags_already_set = match *prev {
                MInst::AluRR {
                    op,
                    dst,
                    is_32: a32,
                    ..
                } => {
                    dst == lhs
                        && a32 == is_32
                        && matches!(
                            op,
                            crate::isel::AluOp::Sub
                                | crate::isel::AluOp::And
                                | crate::isel::AluOp::Or
                                | crate::isel::AluOp::Xor
                        )
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs: alhs,
                    imm,
                    is_32: a32,
                } => {
                    let eff_32 = a32 || (op == crate::isel::AluOp::And && imm >= 0);
                    dst == lhs
                        && dst == alhs
                        && eff_32 == is_32
                        && matches!(
                            op,
                            crate::isel::AluOp::Add
                                | crate::isel::AluOp::Sub
                                | crate::isel::AluOp::And
                                | crate::isel::AluOp::Or
                                | crate::isel::AluOp::Xor
                        )
                }
                _ => false,
            };
            if flags_already_set {
                continue;
            }
        }

        match &mut cur {
            MInst::Mov { dst, src } => {
                if is_z(zext32, *src) {
                    let (d, s) = (*dst, *src);
                    set_z(&mut zext32, d, true);
                    narrowed.push(MInst::Mov32 { dst: d, src: s });
                    continue;
                }
                set_z(&mut zext32, *dst, false);
            }
            MInst::Mov32 { dst, src } => {
                if dst == src && is_z(zext32, *src) {
                    continue;
                }
                set_z(&mut zext32, *dst, true);
            }
            MInst::MovImm { dst, imm } => {
                let z = *imm >= 0 && *imm <= u32::MAX as i64;
                set_z(&mut zext32, *dst, z);
            }
            MInst::Load { dst, bytes, .. } | MInst::AtomicLoad { dst, bytes, .. } => {
                set_z(&mut zext32, *dst, *bytes <= 4);
            }
            MInst::SetCc { dst, .. } => {
                set_z(&mut zext32, *dst, true);
            }
            MInst::AluRR {
                op,
                dst,
                lhs,
                rhs,
                is_32,
            } => {
                if !*is_32
                    && matches!(
                        op,
                        crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    )
                    && is_z(zext32, *lhs)
                    && is_z(zext32, *rhs)
                {
                    *is_32 = true;
                }
                if matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar) {
                    set_z(&mut zext32, Reg::Phys(PReg::Rcx), false);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::AluRI {
                op,
                dst,
                lhs,
                imm,
                is_32,
            } => {
                if !*is_32
                    && *imm >= 0
                    && matches!(
                        op,
                        crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    )
                    && is_z(zext32, *lhs)
                {
                    *is_32 = true;
                }
                let eff_z = *is_32 || (*op == crate::isel::AluOp::And && *imm >= 0);
                set_z(&mut zext32, *dst, eff_z);
            }
            MInst::AluRM { dst, is_32, .. }
            | MInst::UnaryNeg { dst, is_32, .. }
            | MInst::UnaryNot { dst, is_32, .. } => {
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::CMov {
                dst,
                src,
                fallback,
                is_32,
                ..
            } => {
                if !*is_32 && is_z(zext32, *src) && is_z(zext32, *fallback) {
                    *is_32 = true;
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::CmpRR { lhs, rhs, is_32 } => {
                if !*is_32 && next_is_eq_or_unsigned && is_z(zext32, *lhs) && is_z(zext32, *rhs) {
                    *is_32 = true;
                }
            }
            MInst::CmpRI { lhs, imm, is_32 } => {
                if !*is_32 && *imm >= 0 && next_is_eq_or_unsigned && is_z(zext32, *lhs) {
                    *is_32 = true;
                }
            }
            MInst::Lea { dst, .. }
            | MInst::LeaSymbol { dst, .. }
            | MInst::SlotAddr { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::Div { dst, .. } | MInst::MulHi { dst, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, false);
            }
            MInst::MulWide { dst_lo, dst_hi, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst_lo, false);
                set_z(&mut zext32, *dst_hi, false);
            }
            MInst::BitOp { dst, .. } => {
                set_z(&mut zext32, *dst, true);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::Bswap { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::RotateImm { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
            }
            MInst::RotateCl { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
                set_z(&mut zext32, Reg::Phys(PReg::Rcx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::AluOverflow {
                dst,
                ovf,
                is_32,
                ..
            } => {
                set_z(&mut zext32, *dst, *is_32);
                set_z(&mut zext32, *ovf, true);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::ShrdImm { dst, .. } => {
                set_z(&mut zext32, *dst, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::AddCarry { dst_lo, carry, .. } => {
                set_z(&mut zext32, *dst_lo, false);
                if let Some(c) = carry {
                    set_z(&mut zext32, *c, true);
                }
            }
            MInst::AdcRR { dst, .. } | MInst::AdcRI { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::InlineAsm {
                outputs, clobbers, ..
            } => {
                for &mut (dst, pr) in outputs {
                    set_z(&mut zext32, dst, false);
                    set_z(&mut zext32, Reg::Phys(pr), false);
                }
                for &mut pr in clobbers {
                    set_z(&mut zext32, Reg::Phys(pr), false);
                }
            }
            MInst::InlineAsmRendered(_) => {
                zext32 = 0;
            }
            MInst::JumpTable { tmp, .. } => {
                set_z(&mut zext32, *tmp, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                zext32 &= !caller_saved_mask;
            }
            MInst::MovFromXmm { dst, is_f32, .. } => {
                set_z(&mut zext32, *dst, *is_f32);
            }
            MInst::MovHiFromXmm { dst, .. } | MInst::FloatToIntXmm { dst, .. } => {
                set_z(&mut zext32, *dst, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::IntToFloatXmm { tmp_gpr, .. } => {
                if let Some(t) = tmp_gpr {
                    set_z(&mut zext32, *t, false);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::FloatCmpXmm { dst, .. } => {
                set_z(&mut zext32, *dst, true);
            }
            MInst::Simd128Xmm { bitmask_dst, .. }
            | MInst::SimdWideXmm { bitmask_dst, .. } => {
                if let Some(dst) = bitmask_dst {
                    set_z(&mut zext32, *dst, true);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            _ => {}
        }
        narrowed.push(cur);
    }
    *insts = narrowed;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::{MBlock, MFunc, MemOp};

    #[test]
    fn peephole_store4_load4_preserves_zero_extension() {
        // Store low 32 bits of `rdi` (whose upper 32 bits are non-zero!) to `[rbp - 8]`,
        // then load 4 bytes into `rax` (or back into `rdi`) — MUST zero-extend via `Mov32`!
        let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), -8);
        let mut insts = vec![
            MInst::Store {
                mem,
                src: Reg::Phys(PReg::Rdi),
                bytes: 4,
            },
            MInst::Load {
                dst: Reg::Phys(PReg::Rax),
                mem,
                bytes: 4,
            },
            MInst::Ret {
                ret_regs: vec![PReg::Rax],
                ret_xmms: Vec::new(),
            },
        ];
        peephole_phys_block(&mut insts, false, Some(PReg::Rbp), (0, 0));
        let mfunc = MFunc {
            symbol: "store4_load4_zext".into(),
            blocks: vec![MBlock {
                label: 0,
                loop_depth: 0,
                is_cold: false,
                is_diverging: false,
                insts,
            }],
            vreg_count: 0,
            remat_consts: Default::default(),
            reg_hints: Default::default(),
            entry_bindings: Default::default(),
            entry_bindings_xmm: Default::default(),
            local_frame_bytes: 16,
            used_callee_saved: Vec::new(),
            total_frame_bytes: 16,
            has_calls: false,
            rbp_as_gpr: false,
            vreg_classes: Vec::new(),
            target_features: kfrc_cfg_ir::TargetFeatureSet::baseline(),
            func_allows_avx: false,
            ret_is_wide_vec: false,
            max_local_slot_align: 0,
            dynamic_realign_outgoing_bytes: 0,
        };
        let (ret, _) = crate::eval::eval_machine(&mfunc, &[0xFFFF_FFFF_0000_002Au64]).unwrap();
        assert_eq!(ret, 0x2A, "4B Store->Load forwarding must zero-extend upper 32 bits");
    }
}

