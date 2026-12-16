//! Pass 1: Adjacent physical-register instruction combining, redundant mov/ALU/cmp elision,
//! and scratch-register folding.

use super::super::*;

// Rematerializations assigned the same physical register can overwrite
// one another. Restrict both sides to full, flag-preserving definitions.
fn pure_dst(inst: &MInst) -> Option<Reg> {
    match *inst {
        MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::MovImm { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::LeaSymbol {
            dst, is_tls: false, ..
        } => Some(dst),
        _ => None,
    }
}

pub(super) fn run_combine_pass(
    insts: &mut Vec<MInst>,
    r10_is_scratch: bool,
    frame_reg: Option<PReg>,
    flags_after: &[crate::mir::FlagDemand],
) {
    let is_scratch = |r: Reg| -> bool {
        r == Reg::Phys(PReg::R11) || (r10_is_scratch && r == Reg::Phys(PReg::R10))
    };
    let mut out = Vec::with_capacity(insts.len());
    for (i, inst) in insts.drain(..).enumerate() {
        let flags_dead = flags_after[i] == crate::mir::FlagDemand::Dead;
        if let Some(dst) = pure_dst(&inst)
            && dst != Reg::Phys(PReg::Rsp)
            && out.last().and_then(pure_dst) == Some(dst)
        {
            let mut reads_old = false;
            inst.for_each_use_reg(|r| reads_old |= r == dst);
            if !reads_old {
                out.pop();
            }
        }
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
                // The two halves of a variable u128 shift use the same CL.
                // SHRD preserves the count unless it defines RCX or its source.
                if dst == Reg::Phys(PReg::Rcx)
                    && src != Reg::Phys(PReg::R11)
                    && let [
                        ..,
                        MInst::Mov { dst: d, src: s },
                        MInst::ShrdCl {
                            dst: result, cnt, ..
                        },
                    ] = out.as_slice()
                    && *d == dst
                    && *s == src
                    && *cnt == dst
                    && *result != dst
                    && *result != src
                    && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_keep_shift_count")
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
                    && (flags_dead || op == AluOp::Imul)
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
            // Both halves overwrite their input registers. Compute the first
            // factor in RAX and use the original source of the other factor
            // as MUL's explicit operand, even when the XOR reads old RAX.
            MInst::MulWide {
                dst_lo,
                dst_hi,
                lhs,
                rhs,
                signed,
            } if dst_lo == Reg::Phys(PReg::Rax)
                && dst_hi == Reg::Phys(PReg::Rdx)
                && lhs == dst_lo
                && rhs == dst_hi =>
            {
                let mut factor = rhs;
                if let [
                    ..,
                    MInst::AluRR {
                        op: AluOp::Xor,
                        dst,
                        lhs: a,
                        rhs: b,
                        is_32: false,
                    },
                    MInst::Mov { dst: copy, src },
                ] = out.as_mut_slice()
                    && *dst == dst_hi
                    && *copy == dst_lo
                    && *src != dst_lo
                    && *src != dst_hi
                    && (*a == dst_lo || *b == dst_lo || (*a != dst_hi && *b != dst_hi))
                    && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_wide_mul_copy")
                {
                    *dst = dst_lo;
                    factor = *src;
                    out.pop();
                }
                out.push(MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs: factor,
                    signed,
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
                    && flags_dead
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
                    && flags_dead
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
                | MInst::Vpternlogq512 { .. }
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
    *insts = out;
}
