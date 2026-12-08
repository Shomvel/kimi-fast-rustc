//! Bridge between `kfrc-cfg-x64`'s `MFunc` and Forge's Wimmer live-range splitting
//! SSA register allocator (`wimmer::RegAllocator`).
//!
//! Pipeline:
//! 1. Normalize `MFunc` blocks (split multi-terminator blocks after `Jcc`, add explicit
//!    fallthrough `Jmp`, prune unreachable blocks, split critical edges).
//! 2. Lower compound fixed-register instructions (`CallDirect`, `CallIndirect`,
//!    `TailCallDirect`, `Div`, `MulHi`, `MulWide`, variable shifts, `RotateCl`, and
//!    entry/exit `Phys` `ParallelCopy`s) into explicit block-local `Phys` moves + ops.
//! 3. Construct strict SSA over `VReg`s (iterated dominance frontier + dominator-tree
//!    renaming for multi-def vregs & edge `ParallelCopy`s → `RaBlock::params`/`args`).
//! 4. Build `RaFunc` (including `Remat` for constants/symbols/stack slots and
//!    `RematBase` for `Lea`/`AddImm`), run `wimmer::RegAllocator` (attempting 0-frame
//!    `rbp_as_gpr` first when no local frame exists).
//! 5. Materialize `RaOutput` (`allocs`, `edits`, `dead_remat_defs`, spill slots) back into
//!    pure physical `MInst`s, then run post-RA peephole, dead-spill-store DCE, and CFG cleanup.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_cfg_ir::abi::SYSV_ARG_REGS;

use crate::isel::{AluOp, MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg, align_up};
use crate::mir::{MAsmXmmIn, XmmOperand, XmmReg};
use crate::regalloc::{
    RegAllocStats, eliminate_dead_spill_stores, peephole_phys_block, post_alloc_cfg_cleanup,
    shift_local_rbp_offsets,
};
use crate::wimmer::{
    Edit, INST_IS_MOVE, INST_REUSE_COMMUTES, INST_REUSE_HINT, Loc, NO_CLOBBER, Operand,
    OperandKind, PReg as WPReg, PRegSet, RaFunc, RaOutput, Reg as WReg, RegAllocator, RegClass,
    RegEnv, VReg as WVReg,
};

#[inline]
fn to_wpreg(p: PReg) -> WPReg {
    WPReg(p as u8)
}

#[inline]
fn from_wpreg(p: WPReg) -> PReg {
    PReg::from_u8(p.0)
}

#[inline]
fn to_wreg(r: Reg) -> WReg {
    match r {
        Reg::Phys(p) => WReg::preg(to_wpreg(p)),
        Reg::Virt(v) => WReg::vreg(WVReg(v.0)),
    }
}

#[inline]
fn to_wxmm(x: u8) -> WPReg {
    WPReg(16 + (x & 15))
}

#[inline]
fn from_wxmm(p: WPReg) -> u8 {
    debug_assert!(p.0 >= 16 && p.0 < 32, "expected Bank-1 WPReg, got {p:?}");
    p.0 - 16
}

fn caller_saved_set() -> PRegSet {
    let mut set = PRegSet::EMPTY
        .with(to_wpreg(PReg::Rax))
        .with(to_wpreg(PReg::Rcx))
        .with(to_wpreg(PReg::Rdx))
        .with(to_wpreg(PReg::Rsi))
        .with(to_wpreg(PReg::Rdi))
        .with(to_wpreg(PReg::R8))
        .with(to_wpreg(PReg::R9))
        .with(to_wpreg(PReg::R10));
    // All 16 XMM/YMM/ZMM registers are caller-saved under SysV AMD64 ABI.
    for x in 0..16u8 {
        set.insert(to_wxmm(x));
    }
    set
}

fn div_clobber_set() -> PRegSet {
    PRegSet::EMPTY
        .with(to_wpreg(PReg::Rax))
        .with(to_wpreg(PReg::Rdx))
}

fn make_reg_env(allow_rbp: bool) -> RegEnv {
    // Caller-saved low-8 first (0 REX byte), then caller-saved r8-r10, then callee-saved.
    let mut ints = vec![
        to_wpreg(PReg::Rax),
        to_wpreg(PReg::Rcx),
        to_wpreg(PReg::Rdx),
        to_wpreg(PReg::Rsi),
        to_wpreg(PReg::Rdi),
        to_wpreg(PReg::R8),
        to_wpreg(PReg::R9),
        to_wpreg(PReg::R10),
        to_wpreg(PReg::Rbx),
        to_wpreg(PReg::R12),
        to_wpreg(PReg::R13),
        to_wpreg(PReg::R14),
        to_wpreg(PReg::R15),
    ];
    let mut callee_saved = PRegSet::EMPTY
        .with(to_wpreg(PReg::Rbx))
        .with(to_wpreg(PReg::R12))
        .with(to_wpreg(PReg::R13))
        .with(to_wpreg(PReg::R14))
        .with(to_wpreg(PReg::R15));
    if allow_rbp {
        ints.push(to_wpreg(PReg::Rbp));
        callee_saved.insert(to_wpreg(PReg::Rbp));
    }
    let xmms: Vec<WPReg> = (0..16u8).map(to_wxmm).collect();
    RegEnv {
        allocatable: [ints, xmms],
        callee_saved,
        partially_saved: PRegSet::EMPTY,
    }
}

#[derive(Clone, Debug)]
enum RematKind {
    None,
    Imm(i64),
    Sym { symbol: String, addend: i64 },
    Slot(i32),
    /// 1-input `Lea(base, disp)` / `Add(base, imm)` rematerialization.
    AddBase(i32),
}

/// Normalize CFG so every block has a single terminator at the end, unreachable blocks
/// are dropped, and critical edges are split with dedicated edge blocks.
fn normalize_cfg(mfunc: &mut MFunc) {
    let mut next_label = mfunc
        .blocks
        .iter()
        .map(|b| b.label)
        .max()
        .map_or(0, |m| m + 1);

    // 1. Split any block that has a `Jcc` before its final instruction, and remove
    //    dead instructions after unconditional terminators (`Jmp`/`Ret`/`Trap`/`TailCallDirect`/`JumpTable`).
    let old_blocks = std::mem::take(&mut mfunc.blocks);
    let mut split_blocks: Vec<MBlock> = Vec::with_capacity(old_blocks.len() + 8);
    let n_old = old_blocks.len();
    for (oi, blk) in old_blocks.into_iter().enumerate() {
        let next_old_label = if oi + 1 < n_old {
            // Peek ahead via a dummy; we'll patch fallthroughs in pass 2.
            Some(oi + 1)
        } else {
            None
        };
        let _ = next_old_label;
        let mut cur_label = blk.label;
        let mut cur_insts: Vec<MInst> = Vec::with_capacity(blk.insts.len());
        let insts_len = blk.insts.len();
        for (ii, inst) in blk.insts.into_iter().enumerate() {
            let is_uncond_term = matches!(
                inst,
                MInst::Jmp { .. }
                    | MInst::JumpTable { .. }
                    | MInst::Ret { .. }
                    | MInst::Trap
                    | MInst::TailCallDirect { .. }
            );
            let is_jcc = matches!(inst, MInst::Jcc { .. });
            cur_insts.push(inst);
            if is_uncond_term {
                break;
            }
            if is_jcc && ii + 1 < insts_len {
                split_blocks.push(MBlock {
                    label: cur_label,
                    loop_depth: blk.loop_depth,
                    is_cold: blk.is_cold,
                    is_diverging: false,
                    insts: std::mem::take(&mut cur_insts),
                });
                cur_label = next_label;
                next_label += 1;
            }
        }
        split_blocks.push(MBlock {
            label: cur_label,
            loop_depth: blk.loop_depth,
            is_cold: blk.is_cold,
            is_diverging: blk.is_diverging,
            insts: cur_insts,
        });
    }

    // 2. Ensure every block that falls through has an explicit `Jmp` to the next block
    //    (unless it ends in `Jcc`, where fallthrough is its implicit 2nd successor `bi + 1`).
    let n_split = split_blocks.len();
    for bi in 0..n_split {
        let needs_jmp = match split_blocks[bi].insts.last() {
            Some(
                MInst::Jmp { .. }
                | MInst::Jcc { .. }
                | MInst::JumpTable { .. }
                | MInst::Ret { .. }
                | MInst::Trap
                | MInst::TailCallDirect { .. },
            ) => false,
            _ => true,
        };
        if needs_jmp {
            if bi + 1 < n_split {
                let target = split_blocks[bi + 1].label;
                split_blocks[bi].insts.push(MInst::Jmp { target });
            } else {
                split_blocks[bi].insts.push(MInst::Trap);
            }
        }
        // Collapse degenerate `Jcc { target }` where `target == fallthrough` into `Jmp`.
        if bi + 1 < n_split
            && let Some(&MInst::Jcc { target, .. }) = split_blocks[bi].insts.last()
            && target == split_blocks[bi + 1].label
        {
            *split_blocks[bi].insts.last_mut().unwrap() = MInst::Jmp { target };
        }
    }

    // 3. Prune blocks unreachable from entry block 0 (preserving relative order of live blocks).
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in split_blocks.iter().enumerate() {
        label_to_idx.insert(b.label, bi);
    }
    let mut reachable = vec![false; n_split];
    if n_split > 0 {
        let mut stack = vec![0usize];
        reachable[0] = true;
        while let Some(b) = stack.pop() {
            for s in block_succ_indices(&split_blocks, b, &label_to_idx) {
                if !reachable[s] {
                    reachable[s] = true;
                    stack.push(s);
                }
            }
        }
    }
    let mut live_blocks: Vec<MBlock> = Vec::with_capacity(n_split);
    for (bi, mut blk) in split_blocks.into_iter().enumerate() {
        if !reachable[bi] {
            continue;
        }
        // If this block ended in `Jcc` whose fallthrough block `bi + 1` was somehow unreachable
        // (impossible since `bi + 1` is a successor), keep order intact.
        // Note: if any dead block sat between `bi` (ending in `Jcc`) and `bi + 1`, `bi + 1` WAS
        // marked reachable so it will immediately follow `bi` in `live_blocks`!
        if matches!(blk.insts.last(), Some(MInst::Jcc { .. })) && bi + 1 >= n_split {
            let target = match blk.insts.last() {
                Some(MInst::Jcc { target, .. }) => *target,
                _ => unreachable!(),
            };
            *blk.insts.last_mut().unwrap() = MInst::Jmp { target };
        }
        live_blocks.push(blk);
    }

    // 4. Split critical edges: if `P` has >1 successor and successor `S` has >1 predecessor,
    //    insert an edge block `E: Jmp { target: S }`.
    //    Important: for `Jcc` whose fallthrough edge `P -> P+1` is critical, insert `E` right
    //    between `P` and `P+1` (or append `E` and replace `Jcc` fallthrough — inserting `E`
    //    immediately after `P` preserves `Jcc`'s implicit fallthrough to `P+1`!).
    label_to_idx.clear();
    for (bi, b) in live_blocks.iter().enumerate() {
        label_to_idx.insert(b.label, bi);
    }
    let n_live = live_blocks.len();
    let mut pred_count = vec![0usize; n_live];
    let mut succ_count = vec![0usize; n_live];
    for bi in 0..n_live {
        let succs = block_succ_indices(&live_blocks, bi, &label_to_idx);
        succ_count[bi] = succs.len();
        for s in succs {
            pred_count[s] += 1;
        }
    }

    let mut out_blocks: Vec<MBlock> = Vec::with_capacity(n_live + 8);
    let mut appended_edges: Vec<MBlock> = Vec::new();
    for bi in 0..n_live {
        let mut blk = live_blocks[bi].clone();
        if succ_count[bi] > 1 {
            let mut need_fallthrough_edge: Option<(u32, u16, bool)> = None;
            match blk.insts.last_mut() {
                Some(MInst::Jcc { target, .. }) => {
                    let t_idx = label_to_idx[target];
                    if pred_count[t_idx] > 1 {
                        let edge_lbl = next_label;
                        next_label += 1;
                        let orig_t = *target;
                        *target = edge_lbl;
                        appended_edges.push(MBlock {
                            label: edge_lbl,
                            loop_depth: live_blocks[t_idx].loop_depth.min(blk.loop_depth),
                            is_cold: live_blocks[t_idx].is_cold || blk.is_cold,
                            is_diverging: false,
                            insts: vec![MInst::Jmp { target: orig_t }],
                        });
                    }
                    let ft_idx = bi + 1;
                    if ft_idx < n_live && pred_count[ft_idx] > 1 {
                        let ft_lbl = live_blocks[ft_idx].label;
                        need_fallthrough_edge = Some((
                            ft_lbl,
                            live_blocks[ft_idx].loop_depth.min(blk.loop_depth),
                            live_blocks[ft_idx].is_cold || blk.is_cold,
                        ));
                    }
                }
                Some(MInst::JumpTable { targets, .. }) => {
                    let mut split_map: HashMap<u32, u32> = HashMap::default();
                    for t in targets.iter_mut() {
                        let t_idx = label_to_idx[t];
                        if pred_count[t_idx] > 1 {
                            let edge_lbl = *split_map.entry(*t).or_insert_with(|| {
                                let lbl = next_label;
                                next_label += 1;
                                appended_edges.push(MBlock {
                                    label: lbl,
                                    loop_depth: live_blocks[t_idx].loop_depth.min(blk.loop_depth),
                                    is_cold: live_blocks[t_idx].is_cold || blk.is_cold,
                                    is_diverging: false,
                                    insts: vec![MInst::Jmp { target: *t }],
                                });
                                lbl
                            });
                            *t = edge_lbl;
                        }
                    }
                }
                _ => {}
            }
            out_blocks.push(blk);
            if let Some((ft_lbl, ld, cold)) = need_fallthrough_edge {
                let edge_lbl = next_label;
                next_label += 1;
                out_blocks.push(MBlock {
                    label: edge_lbl,
                    loop_depth: ld,
                    is_cold: cold,
                    is_diverging: false,
                    insts: vec![MInst::Jmp { target: ft_lbl }],
                });
            }
        } else {
            out_blocks.push(blk);
        }
    }
    out_blocks.extend(appended_edges);

    // 5. Reorder blocks into loop-contiguous, hot-before-cold RPO so split critical edges
    //    never sit at the end of the function creating fake back-edges and stretched intervals
    //    in Wimmer's linear block-order loop detector & lifetime builder!
    let n_out = out_blocks.len();
    if n_out > 2 {
        label_to_idx.clear();
        for (bi, b) in out_blocks.iter().enumerate() {
            label_to_idx.insert(b.label, bi);
        }
        let mut ft_info: Vec<Option<(u32, u16, bool)>> = vec![None; n_out];
        let mut dfs_succs: Vec<Vec<usize>> = Vec::with_capacity(n_out);
        for bi in 0..n_out {
            let mut ss = block_succ_indices(&out_blocks, bi, &label_to_idx);
            let ft_idx = if matches!(out_blocks[bi].insts.last(), Some(MInst::Jcc { .. }))
                && bi + 1 < n_out
            {
                let nb = &out_blocks[bi + 1];
                ft_info[bi] = Some((nb.label, nb.loop_depth, nb.is_cold));
                Some(bi + 1)
            } else {
                None
            };
            // In postorder DFS, children visited LAST appear FIRST in RPO.
            // Sort ascending by desirability so cold & loop-exit targets are visited first
            // (placed last in RPO), and hot / same-or-deeper-loop / Jcc-fallthrough targets
            // are visited last (placed first in RPO, keeping loops contiguous!).
            let cur_ld = out_blocks[bi].loop_depth;
            ss.sort_by_key(|&s| {
                let cold_rank = u8::from(!out_blocks[s].is_cold); // 0=cold (visit first), 1=hot (visit last)
                let loop_rank = u8::from(out_blocks[s].loop_depth >= cur_ld); // 0=exit, 1=in-loop
                let ft_rank = u8::from(Some(s) == ft_idx); // 1=prefer fallthrough immediately after Jcc
                (cold_rank, loop_rank, ft_rank)
            });
            dfs_succs.push(ss);
        }

        // Iterative post-order DFS from block 0.
        // Because a stack pops the last pushed child first, push in reverse of desired visit order
        // so `dfs_succs[u][0]` (cold/exit) is visited first and `dfs_succs[u].last()` (hot/in-loop) last.
        let mut visited = vec![false; n_out];
        let mut postorder: Vec<usize> = Vec::with_capacity(n_out);
        let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
        visited[0] = true;
        while let Some((u, next_i)) = stack.last_mut() {
            let u = *u;
            if *next_i < dfs_succs[u].len() {
                let s = dfs_succs[u][*next_i];
                *next_i += 1;
                if !visited[s] {
                    visited[s] = true;
                    stack.push((s, 0));
                }
            } else {
                postorder.push(u);
                stack.pop();
            }
        }
        postorder.reverse();
        let rpo = postorder;

        let mut opt_blocks: Vec<Option<MBlock>> = out_blocks.into_iter().map(Some).collect();
        let mut reordered: Vec<MBlock> = Vec::with_capacity(rpo.len() + 8);
        for (pos, &bi) in rpo.iter().enumerate() {
            let mut blk = opt_blocks[bi].take().unwrap();
            let next_lbl = rpo
                .get(pos + 1)
                .and_then(|&nb| opt_blocks[nb].as_ref().map(|b| b.label));
            if let Some((ft_lbl, ft_ld, ft_cold)) = ft_info[bi] {
                let mut need_ft_tramp = false;
                if let Some(MInst::Jcc { cc, target }) = blk.insts.last_mut() {
                    if next_lbl == Some(ft_lbl) {
                        // Already falls through naturally!
                    } else if next_lbl == Some(*target) {
                        *cc = cc.invert();
                        *target = ft_lbl;
                    } else {
                        need_ft_tramp = true;
                    }
                }
                let blk_ld = blk.loop_depth;
                let blk_cold = blk.is_cold;
                reordered.push(blk);
                if need_ft_tramp {
                    let tramp_lbl = next_label;
                    next_label += 1;
                    reordered.push(MBlock {
                        label: tramp_lbl,
                        loop_depth: blk_ld.min(ft_ld),
                        is_cold: blk_cold || ft_cold,
                        is_diverging: false,
                        insts: vec![MInst::Jmp { target: ft_lbl }],
                    });
                }
            } else {
                reordered.push(blk);
            }
        }
        mfunc.blocks = reordered;
    } else {
        mfunc.blocks = out_blocks;
    }
}

fn block_succ_indices(
    blocks: &[MBlock],
    bi: usize,
    label_to_idx: &HashMap<u32, usize>,
) -> Vec<usize> {
    let mut out = Vec::new();
    match blocks[bi].insts.last() {
        Some(MInst::Jmp { target }) => {
            if let Some(&ti) = label_to_idx.get(target) {
                out.push(ti);
            }
        }
        Some(MInst::Jcc { target, .. }) => {
            if let Some(&ti) = label_to_idx.get(target) {
                out.push(ti);
            }
            if bi + 1 < blocks.len() && !out.contains(&(bi + 1)) {
                out.push(bi + 1);
            }
        }
        Some(MInst::JumpTable { targets, .. }) => {
            for t in targets {
                if let Some(&ti) = label_to_idx.get(t)
                    && !out.contains(&ti)
                {
                    out.push(ti);
                }
            }
        }
        Some(MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. }) => {}
        _ => {
            if bi + 1 < blocks.len() {
                out.push(bi + 1);
            }
        }
    }
    out
}

/// Fuse `AddCarry(lo, Some(c)) + Add(..., c)` into `AddCarry(lo, None) + AdcRI / AdcRR`
/// before Wimmer allocation (preserving hardware `addq` + `adcq` carry-chain codegen).
fn fuse_add_carry_adc(mfunc: &mut MFunc) {
    let nv = mfunc.vreg_count as usize;
    let mut read_count = vec![0u32; nv];
    for blk in &mfunc.blocks {
        for inst in &blk.insts {
            visit_inst_uses(inst, |r| {
                if let Reg::Virt(v) = r
                    && (v.0 as usize) < nv
                {
                    read_count[v.0 as usize] = read_count[v.0 as usize].saturating_add(1);
                }
            });
        }
    }
    for blk in &mut mfunc.blocks {
        let mut i = 0;
        let mut out = Vec::with_capacity(blk.insts.len());
        while i < blk.insts.len() {
            if let MInst::AddCarry {
                dst_lo,
                carry: Some(Reg::Virt(c_vr)),
                lhs,
                rhs,
            } = blk.insts[i]
                && (c_vr.0 as usize) < nv
                && read_count[c_vr.0 as usize] == 1
            {
                // Pattern 1 (`u128 + u64`): `AddCarry(lo, c)` + `AluRR Add(dst_hi, hi, c)`
                if i + 1 < blk.insts.len()
                    && let MInst::AluRR {
                        op: AluOp::Add,
                        dst: dst_hi,
                        lhs: h_lhs,
                        rhs: h_rhs,
                        is_32: false,
                    } = blk.insts[i + 1]
                {
                    let other_hi = if h_lhs == Reg::Virt(c_vr) && h_rhs != Reg::Virt(c_vr) {
                        Some(h_rhs)
                    } else if h_rhs == Reg::Virt(c_vr) && h_lhs != Reg::Virt(c_vr) {
                        Some(h_lhs)
                    } else {
                        None
                    };
                    if let Some(oh) = other_hi
                        && oh != dst_lo
                    {
                        out.push(MInst::AddCarry {
                            dst_lo,
                            carry: None,
                            lhs,
                            rhs,
                        });
                        out.push(MInst::AdcRI {
                            dst: dst_hi,
                            lhs: oh,
                            imm: 0,
                        });
                        i += 2;
                        continue;
                    }
                }
                // Pattern 2 (`u128 + u128`):
                // `AddCarry(lo, c)` + `AluRR Add(sum_hi, a_hi, b_hi)` + `AluRR Add(dst_hi, sum_hi, c)`
                if i + 2 < blk.insts.len()
                    && let MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(sum_hi_vr),
                        lhs: a_hi,
                        rhs: b_hi,
                        is_32: false,
                    } = blk.insts[i + 1]
                    && (sum_hi_vr.0 as usize) < nv
                    && read_count[sum_hi_vr.0 as usize] == 1
                    && a_hi != Reg::Virt(c_vr)
                    && b_hi != Reg::Virt(c_vr)
                    && a_hi != dst_lo
                    && b_hi != dst_lo
                    && let MInst::AluRR {
                        op: AluOp::Add,
                        dst: dst_hi,
                        lhs: h2_l,
                        rhs: h2_r,
                        is_32: false,
                    } = blk.insts[i + 2]
                    && ((h2_l == Reg::Virt(sum_hi_vr) && h2_r == Reg::Virt(c_vr))
                        || (h2_r == Reg::Virt(sum_hi_vr) && h2_l == Reg::Virt(c_vr)))
                {
                    out.push(MInst::AddCarry {
                        dst_lo,
                        carry: None,
                        lhs,
                        rhs,
                    });
                    out.push(MInst::AdcRR {
                        dst: dst_hi,
                        lhs: a_hi,
                        rhs: b_hi,
                    });
                    i += 3;
                    continue;
                }
            }
            out.push(std::mem::replace(&mut blk.insts[i], MInst::Trap));
            i += 1;
        }
        blk.insts = out;
    }
}

/// Expand compound ABI / fixed-register operations into explicit block-local `Phys` moves
/// and fixed-register ops so Wimmer models every register constraint & hint accurately.
fn expand_fixed_ops(mfunc: &mut MFunc) {
    let mut next_vreg = mfunc.vreg_count;
    let mut alloc_v = || -> VReg {
        let v = VReg(next_vreg);
        next_vreg += 1;
        v
    };
    let use_dynamic_realign = mfunc.max_local_slot_align > 16;
    let mut max_outgoing_bytes = 0u32;

    for blk in &mut mfunc.blocks {
        let old = std::mem::take(&mut blk.insts);
        let mut out = Vec::with_capacity(old.len() + 8);
        for inst in old {
            match inst {
                MInst::AluRM { op, dst, mem, is_32 } => {
                    let tmp = Reg::Virt(alloc_v());
                    out.push(MInst::Load {
                        dst: tmp,
                        mem,
                        bytes: if is_32 { 4 } else { 8 },
                    });
                    out.push(MInst::AluRR {
                        op,
                        dst,
                        lhs: dst,
                        rhs: tmp,
                        is_32,
                    });
                }
                MInst::CallDirect {
                    symbol,
                    args,
                    ret,
                    ret2,
                    has_wide_vec_arg,
                } => {
                    let n_stack_args = args.len().saturating_sub(SYSV_ARG_REGS.len());
                    let stack_alloc = ((n_stack_args * 8 + 15) & !15) as i32;
                    if stack_alloc > 0 {
                        if use_dynamic_realign {
                            // Invariant 2: static outgoing stack-arg reservation at [rsp + 0 ..],
                            // never adjust rsp dynamically mid-function!
                            max_outgoing_bytes = max_outgoing_bytes.max(stack_alloc as u32);
                        } else {
                            out.push(MInst::AluRI {
                                op: AluOp::Sub,
                                dst: Reg::Phys(PReg::Rsp),
                                lhs: Reg::Phys(PReg::Rsp),
                                imm: stack_alloc,
                                is_32: false,
                            });
                        }
                        for (si, &a) in args[SYSV_ARG_REGS.len()..].iter().enumerate() {
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(PReg::Rsp), (si * 8) as i32),
                                src: a,
                                bytes: 8,
                            });
                        }
                    }
                    let mut phys_args = Vec::with_capacity(args.len().min(SYSV_ARG_REGS.len()));
                    for (i, &a) in args.iter().take(SYSV_ARG_REGS.len()).enumerate() {
                        let pr = PReg::from_u8(SYSV_ARG_REGS[i]);
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src: a,
                        });
                        phys_args.push(Reg::Phys(pr));
                    }
                    out.push(MInst::CallDirect {
                        symbol,
                        args: phys_args,
                        ret: ret.map(|_| Reg::Phys(PReg::Rax)),
                        ret2: ret2.map(|_| Reg::Phys(PReg::Rdx)),
                        has_wide_vec_arg,
                    });
                    if stack_alloc > 0 && !use_dynamic_realign {
                        out.push(MInst::AluRI {
                            op: AluOp::Add,
                            dst: Reg::Phys(PReg::Rsp),
                            lhs: Reg::Phys(PReg::Rsp),
                            imm: stack_alloc,
                            is_32: false,
                        });
                    }
                    if let Some(r) = ret {
                        if r != Reg::Phys(PReg::Rax) {
                            out.push(MInst::Mov {
                                dst: r,
                                src: Reg::Phys(PReg::Rax),
                            });
                        }
                    }
                    if let Some(r2) = ret2 {
                        if r2 != Reg::Phys(PReg::Rdx) {
                            out.push(MInst::Mov {
                                dst: r2,
                                src: Reg::Phys(PReg::Rdx),
                            });
                        }
                    }
                }
                MInst::CallIndirect {
                    target,
                    args,
                    ret,
                    ret2,
                    has_wide_vec_arg,
                } => {
                    let n_stack_args = args.len().saturating_sub(SYSV_ARG_REGS.len());
                    let stack_alloc = ((n_stack_args * 8 + 15) & !15) as i32;
                    if stack_alloc > 0 {
                        if use_dynamic_realign {
                            max_outgoing_bytes = max_outgoing_bytes.max(stack_alloc as u32);
                        } else {
                            out.push(MInst::AluRI {
                                op: AluOp::Sub,
                                dst: Reg::Phys(PReg::Rsp),
                                lhs: Reg::Phys(PReg::Rsp),
                                imm: stack_alloc,
                                is_32: false,
                            });
                        }
                        for (si, &a) in args[SYSV_ARG_REGS.len()..].iter().enumerate() {
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(PReg::Rsp), (si * 8) as i32),
                                src: a,
                                bytes: 8,
                            });
                        }
                    }
                    let mut phys_args = Vec::with_capacity(args.len().min(SYSV_ARG_REGS.len()));
                    for (i, &a) in args.iter().take(SYSV_ARG_REGS.len()).enumerate() {
                        let pr = PReg::from_u8(SYSV_ARG_REGS[i]);
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src: a,
                        });
                        phys_args.push(Reg::Phys(pr));
                    }
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::R10),
                        src: target,
                    });
                    out.push(MInst::CallIndirect {
                        target: Reg::Phys(PReg::R10),
                        args: phys_args,
                        ret: ret.map(|_| Reg::Phys(PReg::Rax)),
                        ret2: ret2.map(|_| Reg::Phys(PReg::Rdx)),
                        has_wide_vec_arg,
                    });
                    if stack_alloc > 0 && !use_dynamic_realign {
                        out.push(MInst::AluRI {
                            op: AluOp::Add,
                            dst: Reg::Phys(PReg::Rsp),
                            lhs: Reg::Phys(PReg::Rsp),
                            imm: stack_alloc,
                            is_32: false,
                        });
                    }
                    if let Some(r) = ret {
                        if r != Reg::Phys(PReg::Rax) {
                            out.push(MInst::Mov {
                                dst: r,
                                src: Reg::Phys(PReg::Rax),
                            });
                        }
                    }
                    if let Some(r2) = ret2 {
                        if r2 != Reg::Phys(PReg::Rdx) {
                            out.push(MInst::Mov {
                                dst: r2,
                                src: Reg::Phys(PReg::Rdx),
                            });
                        }
                    }
                }
                MInst::TailCallDirect {
                    symbol,
                    args,
                    has_wide_vec_arg,
                } => {
                    let mut phys_args = Vec::with_capacity(args.len().min(SYSV_ARG_REGS.len()));
                    for (i, &a) in args.iter().take(SYSV_ARG_REGS.len()).enumerate() {
                        let pr = PReg::from_u8(SYSV_ARG_REGS[i]);
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src: a,
                        });
                        phys_args.push(Reg::Phys(pr));
                    }
                    out.push(MInst::TailCallDirect {
                        symbol,
                        args: phys_args,
                        has_wide_vec_arg,
                    });
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                } => {
                    let res_pr = if is_rem { PReg::Rdx } else { PReg::Rax };
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rax),
                        src: lhs,
                    });
                    out.push(MInst::Div {
                        dst: Reg::Phys(res_pr),
                        lhs: Reg::Phys(PReg::Rax),
                        rhs,
                        signed,
                        is_rem,
                    });
                    if dst != Reg::Phys(res_pr) {
                        out.push(MInst::Mov {
                            dst,
                            src: Reg::Phys(res_pr),
                        });
                    }
                }
                MInst::MulHi {
                    dst,
                    lhs,
                    rhs,
                    signed,
                } => {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rax),
                        src: lhs,
                    });
                    out.push(MInst::MulHi {
                        dst: Reg::Phys(PReg::Rdx),
                        lhs: Reg::Phys(PReg::Rax),
                        rhs,
                        signed,
                    });
                    if dst != Reg::Phys(PReg::Rdx) {
                        out.push(MInst::Mov {
                            dst,
                            src: Reg::Phys(PReg::Rdx),
                        });
                    }
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs,
                    signed,
                } => {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rax),
                        src: lhs,
                    });
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Phys(PReg::Rax),
                        dst_hi: Reg::Phys(PReg::Rdx),
                        lhs: Reg::Phys(PReg::Rax),
                        rhs,
                        signed,
                    });
                    if dst_lo != Reg::Phys(PReg::Rax) {
                        out.push(MInst::Mov {
                            dst: dst_lo,
                            src: Reg::Phys(PReg::Rax),
                        });
                    }
                    if dst_hi != Reg::Phys(PReg::Rdx) {
                        out.push(MInst::Mov {
                            dst: dst_hi,
                            src: Reg::Phys(PReg::Rdx),
                        });
                    }
                }
                MInst::AluRR {
                    op: op @ (AluOp::Shl | AluOp::Shr | AluOp::Sar),
                    dst,
                    lhs,
                    rhs,
                    is_32,
                } => {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rcx),
                        src: rhs,
                    });
                    out.push(MInst::AluRR {
                        op,
                        dst,
                        lhs,
                        rhs: Reg::Phys(PReg::Rcx),
                        is_32,
                    });
                }
                MInst::RotateCl {
                    dst,
                    src,
                    cnt,
                    left,
                    bits,
                } => {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rcx),
                        src: cnt,
                    });
                    out.push(MInst::RotateCl {
                        dst,
                        src,
                        cnt: Reg::Phys(PReg::Rcx),
                        left,
                        bits,
                    });
                }
                MInst::InlineAsm {
                    code,
                    inputs,
                    outputs,
                    clobbers,
                    xmm_clobber_mask,
                    relocs,
                    align,
                } => {
                    let mut phys_inputs = Vec::with_capacity(inputs.len());
                    for (pr, src) in inputs {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src,
                        });
                        phys_inputs.push((pr, Reg::Phys(pr)));
                    }
                    let phys_outputs: Vec<(Reg, PReg)> =
                        outputs.iter().map(|&(_, pr)| (Reg::Phys(pr), pr)).collect();
                    out.push(MInst::InlineAsm {
                        code,
                        inputs: phys_inputs,
                        outputs: phys_outputs,
                        clobbers,
                        xmm_clobber_mask,
                        relocs,
                        align,
                    });
                    for (dst, pr) in outputs {
                        if dst != Reg::Phys(pr) {
                            out.push(MInst::Mov {
                                dst,
                                src: Reg::Phys(pr),
                            });
                        }
                    }
                }
                MInst::InlineAsmRendered(mut asm) => {
                    // 1. Load XMM/YMM inputs BEFORE GPR moves (so `FromGpr` reads live GPRs untouched).
                    let in_xmms = std::mem::take(&mut asm.in_xmms);
                    for xmm_in in in_xmms {
                        match xmm_in {
                            MAsmXmmIn::FromGpr { xmm, src, is_f32 } => {
                                out.push(MInst::MovToXmm { xmm, src, is_f32 });
                            }
                            MAsmXmmIn::FromSlot {
                                xmm,
                                slot_offset,
                                bytes,
                            } => {
                                let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset);
                                if bytes <= 8 {
                                    out.push(MInst::LoadFloat {
                                        dst: XmmOperand::Phys(XmmReg(xmm)),
                                        mem,
                                        is_f32: bytes == 4,
                                    });
                                } else if bytes <= 16 {
                                    out.push(MInst::LoadXmm128 { xmm, mem });
                                } else {
                                    out.push(MInst::LoadVecWide {
                                        reg: xmm,
                                        mem,
                                        is_512: bytes >= 64,
                                    });
                                }
                            }
                        }
                    }
                    // 2. Move GPR inputs into their fixed physical registers.
                    let in_gprs = std::mem::take(&mut asm.in_gprs);
                    let mut phys_in_gprs = Vec::with_capacity(in_gprs.len());
                    for (pr, src) in in_gprs {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src,
                        });
                        phys_in_gprs.push((pr, Reg::Phys(pr)));
                    }
                    asm.in_gprs = phys_in_gprs;
                    let out_gprs = std::mem::take(&mut asm.out_gprs);
                    let out_xmms = std::mem::take(&mut asm.out_xmms);
                    for &(preg, _, _) in &out_gprs {
                        asm.clobber_mask |= 1u16 << (preg as u8);
                    }
                    for xmm_out in &out_xmms {
                        asm.xmm_clobber_mask |= 1u16 << (xmm_out.xmm & 15);
                    }
                    out.push(MInst::InlineAsmRendered(asm));
                    // 4. Store physical GPR and XMM/YMM outputs into their local `[rbp + slot_offset]` slots.
                    for (preg, slot_offset, bytes) in out_gprs {
                        out.push(MInst::Store {
                            mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset),
                            src: Reg::Phys(preg),
                            bytes: bytes.clamp(1, 8),
                        });
                    }
                    for xmm_out in out_xmms {
                        let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), xmm_out.slot_offset);
                        if xmm_out.bytes <= 8 {
                            out.push(MInst::StoreFloat {
                                src: XmmOperand::Phys(XmmReg(xmm_out.xmm)),
                                mem,
                                is_f32: xmm_out.is_f32,
                            });
                        } else if xmm_out.bytes <= 16 {
                            out.push(MInst::StoreXmm128 {
                                mem,
                                xmm: xmm_out.xmm,
                            });
                        } else {
                            out.push(MInst::StoreVecWide {
                                mem,
                                reg: xmm_out.xmm,
                                is_512: xmm_out.bytes >= 64,
                            });
                        }
                    }
                }
                other => out.push(other),
            }
        }
        blk.insts = out;
    }
    mfunc.vreg_count = next_vreg;
    mfunc.dynamic_realign_outgoing_bytes = if use_dynamic_realign {
        align_up(max_outgoing_bytes, 16)
    } else {
        0
    };
}

/// Convert `MFunc` (which may have multi-def `VReg`s and `ParallelCopy` instructions)
/// into strict SSA form with explicit per-block parameters and edge arguments.
///
/// Returns `(block_params, block_args)` indexed by block index.
fn construct_strict_ssa(mfunc: &mut MFunc) -> (Vec<Vec<VReg>>, Vec<Vec<VReg>>) {
    let n_blocks = mfunc.blocks.len();
    if n_blocks == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, bi);
    }
    let succs: Vec<Vec<usize>> = (0..n_blocks)
        .map(|bi| block_succ_indices(&mfunc.blocks, bi, &label_to_idx))
        .collect();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, ss) in succs.iter().enumerate() {
        for &s in ss {
            preds[s].push(bi);
        }
    }

    // 1. Identify all virtual registers and compute per-block liveness & multi-def set.
    let n_orig = mfunc.vreg_count as usize;
    let mut def_count = vec![0u32; n_orig];
    let mut def_blocks: Vec<Vec<usize>> = vec![Vec::new(); n_orig];
    let mut pc_defined = vec![false; n_orig];

    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for inst in &blk.insts {
            if let MInst::ParallelCopy(pairs) = inst {
                for &(d, _) in pairs {
                    if let Reg::Virt(v) = d {
                        let vi = v.0 as usize;
                        def_count[vi] += 1;
                        pc_defined[vi] = true;
                        if def_blocks[vi].last() != Some(&bi) {
                            def_blocks[vi].push(bi);
                        }
                    }
                }
            } else {
                visit_inst_defs(inst, |r| {
                    if let Reg::Virt(v) = r {
                        let vi = v.0 as usize;
                        def_count[vi] += 1;
                        if def_blocks[vi].last() != Some(&bi) {
                            def_blocks[vi].push(bi);
                        }
                    }
                });
            }
        }
    }

    // Any vreg defined more than once, or written by a ParallelCopy (which we eliminate),
    // participates in SSA renaming + phi placement.
    let mut ssa_vars: Vec<usize> = Vec::new();
    let mut is_ssa_var = vec![false; n_orig];
    let mut var_to_idx = vec![usize::MAX; n_orig];
    for vi in 0..n_orig {
        if def_count[vi] > 1 || pc_defined[vi] {
            var_to_idx[vi] = ssa_vars.len();
            ssa_vars.push(vi);
            is_ssa_var[vi] = true;
        }
    }

    // Also check if any single-def vreg is used in a block not dominated by its def
    // (or used without any def at all) — if so, add it to `ssa_vars` so SSA construction
    // materializes a clean zero def on missing paths!
    let idom = compute_idom(n_blocks, &preds, &succs);
    let dominates = |a: usize, mut b: usize| -> bool {
        if a == b {
            return true;
        }
        while b != 0 && b != usize::MAX {
            b = idom[b];
            if b == a {
                return true;
            }
        }
        a == 0
    };
    let mut def_pos_single = vec![(usize::MAX, usize::MAX); n_orig];
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for (ii, inst) in blk.insts.iter().enumerate() {
            if !matches!(inst, MInst::ParallelCopy(_)) {
                visit_inst_defs(inst, |r| {
                    if let Reg::Virt(v) = r
                        && !is_ssa_var[v.0 as usize]
                    {
                        def_pos_single[v.0 as usize] = (bi, ii);
                    }
                });
            }
        }
    }
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for (ii, inst) in blk.insts.iter().enumerate() {
            visit_inst_uses(inst, |r| {
                if let Reg::Virt(v) = r {
                    let vi = v.0 as usize;
                    if !is_ssa_var[vi] {
                        let (db, di) = def_pos_single[vi];
                        let bad = db == usize::MAX || !dominates(db, bi) || (db == bi && di >= ii);
                        if bad {
                            var_to_idx[vi] = ssa_vars.len();
                            ssa_vars.push(vi);
                            is_ssa_var[vi] = true;
                        }
                    }
                }
            });
        }
    }

    let n_vars = ssa_vars.len();
    if n_vars == 0 {
        // Still strip any empty or Phys-only ParallelCopy instructions.
        for blk in &mut mfunc.blocks {
            let old = std::mem::take(&mut blk.insts);
            let mut out = Vec::with_capacity(old.len());
            for inst in old {
                if let MInst::ParallelCopy(pairs) = inst {
                    emit_phys_parallel_copy(&pairs, &mut out);
                } else {
                    out.push(inst);
                }
            }
            blk.insts = out;
        }
        return (vec![Vec::new(); n_blocks], vec![Vec::new(); n_blocks]);
    }

    // 2. Compute liveness (live_in) ONLY for `ssa_vars` so we place pruned block params.
    let words = n_vars.div_ceil(64);
    let mut blk_use = vec![vec![0u64; words]; n_blocks];
    let mut blk_def = vec![vec![0u64; words]; n_blocks];
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for inst in &blk.insts {
            visit_inst_uses(inst, |r| {
                if let Reg::Virt(v) = r {
                    let idx = var_to_idx[v.0 as usize];
                    if idx != usize::MAX {
                        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
                        if blk_def[bi][w] & bit == 0 {
                            blk_use[bi][w] |= bit;
                        }
                    }
                }
            });
            visit_inst_defs(inst, |r| {
                if let Reg::Virt(v) = r {
                    let idx = var_to_idx[v.0 as usize];
                    if idx != usize::MAX {
                        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
                        blk_def[bi][w] |= bit;
                    }
                }
            });
        }
    }
    let mut live_in = vec![vec![0u64; words]; n_blocks];
    let mut live_out = vec![vec![0u64; words]; n_blocks];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..n_blocks).rev() {
            for w in 0..words {
                let mut out_w = 0u64;
                for &s in &succs[bi] {
                    out_w |= live_in[s][w];
                }
                let in_w = blk_use[bi][w] | (out_w & !blk_def[bi][w]);
                if out_w != live_out[bi][w] || in_w != live_in[bi][w] {
                    live_out[bi][w] = out_w;
                    live_in[bi][w] = in_w;
                    changed = true;
                }
            }
        }
    }

    // 3. Dominance frontiers + iterated dominance frontier for each `ssa_var`.
    let mut dom_children: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for b in 1..n_blocks {
        if idom[b] != usize::MAX {
            dom_children[idom[b]].push(b);
        }
    }
    let mut df: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for b in 0..n_blocks {
        if preds[b].len() >= 2 {
            for &p in &preds[b] {
                let mut runner = p;
                while runner != idom[b] && runner != usize::MAX {
                    if !df[runner].contains(&b) {
                        df[runner].push(b);
                    }
                    if runner == 0 {
                        break;
                    }
                    runner = idom[runner];
                }
            }
        }
    }

    // `phi_vars[b]` lists `(var_idx, fresh_param_vreg)` for block `b`.
    let mut next_vreg = mfunc.vreg_count;
    let mut alloc_v = || -> VReg {
        let v = VReg(next_vreg);
        next_vreg += 1;
        v
    };
    let mut phi_vars: Vec<Vec<(usize, VReg)>> = vec![Vec::new(); n_blocks];
    let mut has_phi = vec![usize::MAX; n_blocks];
    let mut worklist: Vec<usize> = Vec::new();
    for (idx, &vi) in ssa_vars.iter().enumerate() {
        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
        worklist.clear();
        for &db in &def_blocks[vi] {
            worklist.push(db);
        }
        while let Some(b) = worklist.pop() {
            for &y in &df[b] {
                if has_phi[y] != idx && (live_in[y][w] & bit != 0) {
                    has_phi[y] = idx;
                    let pv = alloc_v();
                    phi_vars[y].push((idx, pv));
                    worklist.push(y);
                }
            }
        }
    }

    // 4. Dominator-tree SSA renaming.
    let mut stacks: Vec<Vec<VReg>> = vec![Vec::new(); n_vars];
    let mut block_args: Vec<Vec<VReg>> = vec![Vec::new(); n_blocks];
    let mut entry_undef_inits: Vec<(Option<PReg>, VReg)> = Vec::new();
    let mut undef_vreg_for_var: Vec<Option<VReg>> = vec![None; n_vars];
    let mut shared_zero_undef: Option<VReg> = None;

    fn get_or_undef(
        idx: usize,
        ssa_vars: &[usize],
        reg_hints: &HashMap<VReg, PReg>,
        stacks: &[Vec<VReg>],
        undef_vreg_for_var: &mut [Option<VReg>],
        shared_zero_undef: &mut Option<VReg>,
        entry_undef_inits: &mut Vec<(Option<PReg>, VReg)>,
        alloc_v: &mut impl FnMut() -> VReg,
    ) -> VReg {
        if let Some(&v) = stacks[idx].last() {
            v
        } else {
            let orig_v = VReg(ssa_vars[idx] as u32);
            if let Some(&pr) = reg_hints.get(&orig_v) {
                *undef_vreg_for_var[idx].get_or_insert_with(|| {
                    let u = alloc_v();
                    entry_undef_inits.push((Some(pr), u));
                    u
                })
            } else {
                *shared_zero_undef.get_or_insert_with(|| {
                    let u = alloc_v();
                    entry_undef_inits.push((None, u));
                    u
                })
            }
        }
    }

    struct RenameCtx<'a> {
        blocks: &'a mut [MBlock],
        succs: &'a [Vec<usize>],
        dom_children: &'a [Vec<usize>],
        ssa_vars: &'a [usize],
        reg_hints: &'a HashMap<VReg, PReg>,
        var_to_idx: &'a [usize],
        phi_vars: &'a [Vec<(usize, VReg)>],
        block_args: &'a mut [Vec<VReg>],
        stacks: &'a mut [Vec<VReg>],
        undef_vreg_for_var: &'a mut [Option<VReg>],
        shared_zero_undef: &'a mut Option<VReg>,
        entry_undef_inits: &'a mut Vec<(Option<PReg>, VReg)>,
        next_vreg: &'a mut u32,
    }

    impl RenameCtx<'_> {
        fn alloc_v(&mut self) -> VReg {
            let v = VReg(*self.next_vreg);
            *self.next_vreg += 1;
            v
        }

        fn read_reg(&mut self, r: Reg) -> Reg {
            match r {
                Reg::Phys(p) => Reg::Phys(p),
                Reg::Virt(v) => {
                    let idx = self.var_to_idx[v.0 as usize];
                    if idx == usize::MAX {
                        Reg::Virt(v)
                    } else {
                        let nv = get_or_undef(
                            idx,
                            self.ssa_vars,
                            self.reg_hints,
                            self.stacks,
                            self.undef_vreg_for_var,
                            self.shared_zero_undef,
                            self.entry_undef_inits,
                            &mut || {
                                let v = VReg(*self.next_vreg);
                                *self.next_vreg += 1;
                                v
                            },
                        );
                        Reg::Virt(nv)
                    }
                }
            }
        }

        fn rename_block(&mut self, b: usize) {
            let mut pushed: Vec<usize> = Vec::new();
            for &(idx, pv) in &self.phi_vars[b] {
                self.stacks[idx].push(pv);
                pushed.push(idx);
            }

            let old = std::mem::take(&mut self.blocks[b].insts);
            let mut out = Vec::with_capacity(old.len());
            for mut inst in old {
                if let MInst::ParallelCopy(pairs) = inst {
                    // Snapshot all sources simultaneously BEFORE binding any destinations!
                    let resolved: Vec<(Reg, Reg)> = pairs
                        .into_iter()
                        .map(|(d, s)| (d, self.read_reg(s)))
                        .collect();
                    let mut phys_moves: Vec<(Reg, Reg)> = Vec::new();
                    for (d, s) in resolved {
                        match (d, s) {
                            (Reg::Virt(dv), Reg::Virt(sv)) => {
                                let idx = self.var_to_idx[dv.0 as usize];
                                debug_assert!(idx != usize::MAX);
                                self.stacks[idx].push(sv);
                                pushed.push(idx);
                            }
                            (Reg::Virt(dv), Reg::Phys(sp)) => {
                                let idx = self.var_to_idx[dv.0 as usize];
                                let fresh = self.alloc_v();
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(fresh),
                                    src: Reg::Phys(sp),
                                });
                                if idx != usize::MAX {
                                    self.stacks[idx].push(fresh);
                                    pushed.push(idx);
                                }
                            }
                            (Reg::Phys(dp), s_reg) => {
                                phys_moves.push((Reg::Phys(dp), s_reg));
                            }
                        }
                    }
                    if !phys_moves.is_empty() {
                        emit_phys_parallel_copy(&phys_moves, &mut out);
                    }
                    continue;
                }

                // Rewrite uses first.
                rewrite_inst_uses(&mut inst, |r| *r = self.read_reg(*r));
                // Rewrite defs to fresh SSA vregs for any `ssa_var`.
                rewrite_inst_defs(&mut inst, |r| {
                    if let Reg::Virt(v) = *r {
                        let idx = self.var_to_idx[v.0 as usize];
                        if idx != usize::MAX {
                            let fresh = self.alloc_v();
                            self.stacks[idx].push(fresh);
                            pushed.push(idx);
                            *r = Reg::Virt(fresh);
                        }
                    }
                });
                out.push(inst);
            }
            self.blocks[b].insts = out;

            // Populate `block_args[b]` if `b` has a single successor with block params.
            // (Since critical edges are split, any successor with params MUST only be
            // entered from single-successor blocks!)
            if self.succs[b].len() == 1 {
                let s = self.succs[b][0];
                if !self.phi_vars[s].is_empty() {
                    let mut args = Vec::with_capacity(self.phi_vars[s].len());
                    for &(idx, _) in &self.phi_vars[s] {
                        let v = get_or_undef(
                            idx,
                            self.ssa_vars,
                            self.reg_hints,
                            self.stacks,
                            self.undef_vreg_for_var,
                            self.shared_zero_undef,
                            self.entry_undef_inits,
                            &mut || {
                                let v = VReg(*self.next_vreg);
                                *self.next_vreg += 1;
                                v
                            },
                        );
                        args.push(v);
                    }
                    self.block_args[b] = args;
                }
            }

            let children = self.dom_children[b].clone();
            for c in children {
                self.rename_block(c);
            }
            for idx in pushed.into_iter().rev() {
                self.stacks[idx].pop();
            }
        }
    }

    let mut ctx = RenameCtx {
        blocks: &mut mfunc.blocks,
        succs: &succs,
        dom_children: &dom_children,
        ssa_vars: &ssa_vars,
        reg_hints: &mfunc.reg_hints,
        var_to_idx: &var_to_idx,
        phi_vars: &phi_vars,
        block_args: &mut block_args,
        stacks: &mut stacks,
        undef_vreg_for_var: &mut undef_vreg_for_var,
        shared_zero_undef: &mut shared_zero_undef,
        entry_undef_inits: &mut entry_undef_inits,
        next_vreg: &mut next_vreg,
    };
    ctx.rename_block(0);

    // Prepend entry initializations for any undefined vregs in entry block 0.
    // If the original vreg carries an ABI register hint (e.g. an unoptimized function
    // lowered without `recompute_uses()`), bind it from its ABI physical register.
    if !entry_undef_inits.is_empty() {
        let mut prefix: Vec<MInst> = entry_undef_inits
            .into_iter()
            .map(|(hint, v)| {
                if let Some(pr) = hint {
                    MInst::Mov {
                        dst: Reg::Virt(v),
                        src: Reg::Phys(pr),
                    }
                } else {
                    MInst::MovImm {
                        dst: Reg::Virt(v),
                        imm: 0,
                    }
                }
            })
            .collect();
        prefix.append(&mut mfunc.blocks[0].insts);
        mfunc.blocks[0].insts = prefix;
    }

    mfunc.vreg_count = next_vreg;
    let block_params: Vec<Vec<VReg>> = phi_vars
        .into_iter()
        .map(|ps| ps.into_iter().map(|(_, pv)| pv).collect())
        .collect();
    (block_params, block_args)
}

fn emit_phys_parallel_copy(pairs: &[(Reg, Reg)], out: &mut Vec<MInst>) {
    // Emit `(Phys <- Virt/Phys)` moves cleanly: Virt sources can be emitted directly via `Mov`,
    // and Phys-to-Phys cycles are broken via `R11`.
    let mut phys_to_phys: Vec<(PReg, PReg)> = Vec::new();
    let mut virt_to_phys: Vec<(PReg, VReg)> = Vec::new();
    for &(d, s) in pairs {
        match (d, s) {
            (Reg::Phys(dp), Reg::Phys(sp)) if dp != sp => phys_to_phys.push((dp, sp)),
            (Reg::Phys(dp), Reg::Virt(sv)) => virt_to_phys.push((dp, sv)),
            _ => {}
        }
    }
    // Emit phys->phys first (before overwriting phys with virt), breaking cycles with R11.
    while !phys_to_phys.is_empty() {
        if let Some(pos) = phys_to_phys
            .iter()
            .position(|&(d, _)| !phys_to_phys.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = phys_to_phys.swap_remove(pos);
            out.push(MInst::Mov {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            });
        } else {
            let (d, _) = phys_to_phys[0];
            out.push(MInst::Mov {
                dst: Reg::Phys(PReg::R11),
                src: Reg::Phys(d),
            });
            for (_, s) in &mut phys_to_phys {
                if *s == d {
                    *s = PReg::R11;
                }
            }
        }
    }
    for (dp, sv) in virt_to_phys {
        out.push(MInst::Mov {
            dst: Reg::Phys(dp),
            src: Reg::Virt(sv),
        });
    }
}

/// Cooper-Harvey-Kennedy iterative dominator tree computation.
fn compute_idom(n_blocks: usize, preds: &[Vec<usize>], succs: &[Vec<usize>]) -> Vec<usize> {
    let mut visited = vec![false; n_blocks];
    let mut postorder = Vec::with_capacity(n_blocks);
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    visited[0] = true;
    while let Some((b, idx)) = stack.last_mut() {
        let cur = *b;
        if *idx < succs[cur].len() {
            let s = succs[cur][*idx];
            *idx += 1;
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        } else {
            postorder.push(cur);
            stack.pop();
        }
    }
    let mut rpo_num = vec![usize::MAX; n_blocks];
    for (ri, &b) in postorder.iter().rev().enumerate() {
        rpo_num[b] = ri;
    }
    let mut idom = vec![usize::MAX; n_blocks];
    idom[0] = 0;
    let intersect = |mut a: usize, mut b: usize, idom: &[usize]| -> usize {
        while a != b {
            while rpo_num[a] > rpo_num[b] {
                a = idom[a];
            }
            while rpo_num[b] > rpo_num[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in postorder.iter().rev() {
            if b == 0 {
                continue;
            }
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        intersect(p, new_idom, &idom)
                    };
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }
    idom
}

/// Main entry point: allocate registers on `mfunc` using Forge's Wimmer live-range
/// splitting allocator. Returns `Ok(RegAllocStats)` on success, or `Err(reason)` if
/// an invariant check fails (caller can fall back to legacy).
pub fn allocate_registers_wimmer(mfunc: &mut MFunc) -> Result<RegAllocStats, String> {
    if mfunc.blocks.is_empty() {
        return Ok(RegAllocStats::default());
    }

    // 1. Normalize CFG & split critical edges.
    normalize_cfg(mfunc);
    // 2. Fuse `AddCarry(lo, Some(c)) + Add(..., c)` into `AddCarry(lo, None) + AdcRI/AdcRR`.
    fuse_add_carry_adc(mfunc);
    // 3. Expand compound fixed-reg instructions.
    expand_fixed_ops(mfunc);
    // 4. Construct strict SSA over all VRegs (eliminating all ParallelCopys).
    let (block_params, block_args) = construct_strict_ssa(mfunc);

    let nv = mfunc.vreg_count as usize;
    let n_blocks = mfunc.blocks.len();
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, bi);
    }

    let use_dynamic_realign = mfunc.max_local_slot_align > 16;

    // Wave 2: Detect whether this function is eligible for fixed-frame RSP addressing
    // (freeing `%rbp` as a 14th allocatable callee-saved GPR and omitting `push rbp; mov rsp, rbp`!).
    // Eligible whenever there is NO dynamic realignment (`max_local_slot_align <= 16`),
    // NO incoming stack arguments (`[rbp + disp]` with `disp >= 0`),
    // NO index-reg `%rbp` memory refs, and NO mid-function `%rsp` adjustments (`>6`-arg outgoing calls).
    let mut uses_pos_rbp_mem = false;
    let mut has_rsp_adjust = false;
    let mut rbp_mem_refs = 0usize;
    for b in &mfunc.blocks {
        for inst in &b.insts {
            match inst {
                MInst::InlineAsm { .. } | MInst::InlineAsmRendered(_) => {
                    has_rsp_adjust = true;
                }
                MInst::AluRI {
                    dst: Reg::Phys(PReg::Rsp),
                    ..
                } => {
                    has_rsp_adjust = true;
                }
                MInst::Load { mem, .. }
                | MInst::AtomicLoad { mem, .. }
                | MInst::LoadFloat { mem, .. }
                | MInst::LoadXmm128 { mem, .. }
                | MInst::LoadVecWide { mem, .. }
                | MInst::Store { mem, .. }
                | MInst::AtomicStore { mem, .. }
                | MInst::StoreFloat { mem, .. }
                | MInst::StoreXmm128 { mem, .. }
                | MInst::StoreVecWide { mem, .. }
                | MInst::StoreImm { mem, .. }
                | MInst::Lea { mem, .. }
                | MInst::CmpRM { mem, .. }
                | MInst::CmpMI { mem, .. }
                | MInst::AluRM { mem, .. } => {
                    if mem.base == Reg::Phys(PReg::Rsp)
                        || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rsp))
                    {
                        has_rsp_adjust = true;
                    }
                    if mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp)) {
                        uses_pos_rbp_mem = true;
                    }
                    if mem.base == Reg::Phys(PReg::Rbp) {
                        rbp_mem_refs += 1;
                        if mem.disp >= 0 {
                            uses_pos_rbp_mem = true;
                        }
                    }
                }
                MInst::SimdWideXmm {
                    rhs_mem: Some(mem), ..
                } => {
                    if mem.base == Reg::Phys(PReg::Rsp)
                        || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rsp))
                    {
                        has_rsp_adjust = true;
                    }
                    if mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp)) {
                        uses_pos_rbp_mem = true;
                    }
                    if mem.base == Reg::Phys(PReg::Rbp) {
                        rbp_mem_refs += 1;
                        if mem.disp >= 0 {
                            uses_pos_rbp_mem = true;
                        }
                    }
                }
                MInst::SlotAddr { slot_offset, .. } => {
                    rbp_mem_refs += 1;
                    if *slot_offset >= 0 {
                        uses_pos_rbp_mem = true;
                    }
                }
                other => {
                    visit_inst_defs(other, |r| {
                        if matches!(r, Reg::Phys(PReg::Rsp | PReg::Rbp)) {
                            has_rsp_adjust = true;
                        }
                    });
                    visit_inst_uses(other, |r| {
                        if matches!(r, Reg::Phys(PReg::Rsp | PReg::Rbp)) {
                            has_rsp_adjust = true;
                        }
                    });
                }
            }
        }
    }
    let can_use_rsp_frame = !use_dynamic_realign && !uses_pos_rbp_mem && !has_rsp_adjust;

    // 4. Build `RaFunc` + collect remat metadata.
    let mut ra = RaFunc::default();
    ra.vreg_class.resize(nv, RegClass::Int);
    for (i, &cls) in mfunc.vreg_classes.iter().enumerate() {
        if i < nv {
            ra.vreg_class[i] = cls;
        }
    }
    ra.remat.resize(nv, false);
    ra.remat_base.resize(nv, WVReg(u32::MAX));
    ra.block_cold.resize(n_blocks, false);

    let mut remat_info: Vec<RematKind> = vec![RematKind::None; nv];
    let mut inst_op_starts: Vec<u32> = Vec::new();

    let call_clobber_id = ra.add_clobber_set(caller_saved_set());
    let div_clobber_id = ra.add_clobber_set(div_clobber_set());

    for bi in 0..n_blocks {
        ra.block_cold[bi] = mfunc.blocks[bi].is_cold;
        ra.begin_block();
        for &pv in &block_params[bi] {
            ra.add_param(WVReg(pv.0));
        }
        let block_inst_len = mfunc.blocks[bi].insts.len();
        let is_div_blk = mfunc.blocks[bi].is_diverging;
        let ends_with_trap = matches!(mfunc.blocks[bi].insts.last(), Some(MInst::Trap));

        for (ii, inst) in mfunc.blocks[bi].insts.iter().enumerate() {
            let op_start = ra.operands.len() as u32;
            inst_op_starts.push(op_start);

            // Record remat / remat_base info on defining instructions.
            match inst {
                MInst::MovImm {
                    dst: Reg::Virt(v),
                    imm,
                } => {
                    ra.remat[v.0 as usize] = true;
                    remat_info[v.0 as usize] = RematKind::Imm(*imm);
                }
                MInst::LeaSymbol {
                    dst: Reg::Virt(v),
                    symbol,
                    addend,
                    is_tls: false,
                } => {
                    ra.remat[v.0 as usize] = true;
                    remat_info[v.0 as usize] = RematKind::Sym {
                        symbol: symbol.clone(),
                        addend: *addend,
                    };
                }
                MInst::SlotAddr {
                    dst: Reg::Virt(v),
                    slot_offset,
                } => {
                    ra.remat[v.0 as usize] = true;
                    remat_info[v.0 as usize] = RematKind::Slot(*slot_offset);
                }
                MInst::Lea {
                    dst: Reg::Virt(v),
                    mem:
                        MemOp {
                            base: Reg::Virt(b),
                            index: None,
                            disp,
                        },
                } if *b != *v => {
                    ra.remat_base[v.0 as usize] = WVReg(b.0);
                    remat_info[v.0 as usize] = RematKind::AddBase(*disp);
                }
                MInst::AluRI {
                    op: AluOp::Add,
                    dst: Reg::Virt(v),
                    lhs: Reg::Virt(b),
                    imm,
                    is_32: false,
                } if *b != *v => {
                    ra.remat_base[v.0 as usize] = WVReg(b.0);
                    remat_info[v.0 as usize] = RematKind::AddBase(*imm);
                }
                _ => {}
            }

            let is_final_diverging_call = (is_div_blk && ii + 1 == block_inst_len)
                || (ii + 2 == block_inst_len && ends_with_trap);

            let (flags, clobber) = push_inst_operands(
                inst,
                &mut ra,
                call_clobber_id,
                div_clobber_id,
                is_final_diverging_call,
                can_use_rsp_frame,
            );
            ra.add_inst(op_start, flags, clobber);
        }

        for s in block_succ_indices(&mfunc.blocks, bi, &label_to_idx) {
            ra.add_succ(s as u32);
        }
        for &av in &block_args[bi] {
            ra.add_arg(WVReg(av.0));
        }
    }

    // 5. Run Wimmer allocator (try `rbp_as_gpr` first if zero-frame candidate).
    if kfrc_cfg_ir::PassEnv::get().dump_wimmer {
        eprintln!("=== PRE-WIMMER {} ===", mfunc.symbol);
        for (bi, b) in mfunc.blocks.iter().enumerate() {
            eprintln!("  bb{bi} (lbl={}, params={:?}, args={:?}):", b.label, block_params[bi], block_args[bi]);
            for inst in &b.insts {
                eprintln!("    {inst:?}");
            }
        }
    }
    let mut allocator = RegAllocator::default();
    let mut ra_out = RaOutput::default();
    let env_used = if can_use_rsp_frame {
        // Wave 2: Single-pass Wimmer run with `%rbp` available as the 14th GPR (last in alloc order).
        // If Wimmer uses `%rbp` (high pressure) OR local frame refs are tiny (`<= 4`), we emit a
        // compact RSP-relative fixed frame; otherwise we keep an RBP frame to avoid SIB bytes!
        let env_rbp = make_reg_env(true);
        allocator.run(&ra, &env_rbp, &mut ra_out)?;
        env_rbp
    } else {
        let env_no_rbp = make_reg_env(false);
        allocator.run(&ra, &env_no_rbp, &mut ra_out)?;
        env_no_rbp
    };

    // 6. Compute frame layout, callee-saved registers, and spill slot offsets.
    let mut used_callee: Vec<PReg> = env_used
        .callee_saved
        .intersect(ra_out.used)
        .iter()
        .map(from_wpreg)
        .collect();
    // Explicitly merge any callee-saved GPRs touched or clobbered by InlineAsm / InlineAsmRendered
    // (Wimmer's `ra_out.used` tracks allocated defs/uses, not fixed clobber masks).
    let mut merge_callee = |pr: PReg| {
        if matches!(
            pr,
            PReg::Rbx | PReg::R12 | PReg::R13 | PReg::R14 | PReg::R15
        ) && !used_callee.contains(&pr)
        {
            used_callee.push(pr);
        }
    };
    for b in &mfunc.blocks {
        for inst in &b.insts {
            match inst {
                MInst::InlineAsm {
                    clobbers, outputs, ..
                } => {
                    for &c in clobbers {
                        merge_callee(c);
                    }
                    for &(_, pr) in outputs {
                        merge_callee(pr);
                    }
                }
                MInst::InlineAsmRendered(asm) => {
                    for &(pr, _) in &asm.in_gprs {
                        merge_callee(pr);
                    }
                    for bit in 0..16u8 {
                        if (asm.clobber_mask & (1u16 << bit)) != 0 {
                            merge_callee(PReg::from_u8(bit));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    used_callee.sort_by_key(|r| *r as u8);

    // Check if any gap needs an emergency spill slot for `Stack -> Stack` while `R11` holds `Loc::Scratch`.
    let needs_emergency_slot = needs_stack_to_stack_scratch(&ra_out.edits);
    let total_spill_slots = ra_out.num_spill_slots + u32::from(needs_emergency_slot);
    let rbp_used_as_gpr = ra_out.used.contains(to_wpreg(PReg::Rbp));
    let has_any_frame =
        total_spill_slots > 0 || mfunc.local_frame_bytes > 0 || mfunc.dynamic_realign_outgoing_bytes > 0;
    // Choose RSP fixed-frame whenever `%rbp` is needed as a GPR, OR when there is a frame
    // eligible for RSP addressing with few `[rbp - off]` refs (saves `push rbp; mov rsp, rbp; leave`).
    let use_rsp_frame = can_use_rsp_frame
        && (rbp_used_as_gpr || (has_any_frame && rbp_mem_refs <= 4 && total_spill_slots <= 2));
    let rbp_as_gpr = !use_dynamic_realign && (rbp_used_as_gpr || use_rsp_frame);

    let frame_reg = if use_rsp_frame || use_dynamic_realign {
        PReg::Rsp
    } else {
        PReg::Rbp
    };
    let mut rsp_local_top: i32 = 0;
    let mut local_shift: i32 = 0;
    let spill_first =
        !use_rsp_frame && !use_dynamic_realign && total_spill_slots > 0 && mfunc.local_frame_bytes > 0;
    let spill_base: u32;

    if use_dynamic_realign {
        // Dynamic frame realignment for `max_local_slot_align > 16`:
        //   [rsp + 0 .. outgoing_bytes)                   : static outgoing stack args
        //   [rsp + spill_base .. spill_base + spills*8)   : Wimmer spill slots (16B aligned base)
        //   [rsp + local_base .. rsp + top)               : local slots (max_align aligned top)
        // Incoming stack args stay at `[rbp + 16 + ...]` (untouched positive RBP offsets).
        let max_align = mfunc.max_local_slot_align.max(16);
        spill_base = align_up(mfunc.dynamic_realign_outgoing_bytes, 16);
        let local_base = align_up(spill_base + total_spill_slots * 8, max_align);
        let top = align_up(local_base + mfunc.local_frame_bytes, max_align);
        rsp_local_top = top as i32;
        for rk in &mut remat_info {
            if let RematKind::Slot(off) = rk
                && *off < 0
            {
                *off = rsp_local_top + *off;
            }
        }
        mfunc.total_frame_bytes = top;
    } else if use_rsp_frame {
        let local_base = align_up(total_spill_slots * 8, 16);
        let top = if has_any_frame {
            align_up(local_base + mfunc.local_frame_bytes, 16)
        } else {
            0
        };
        rsp_local_top = top as i32;
        spill_base = 0;
        for rk in &mut remat_info {
            if let RematKind::Slot(off) = rk
                && *off < 0
            {
                *off = rsp_local_top + *off;
            }
        }
        mfunc.total_frame_bytes = top;
    } else {
        if spill_first {
            local_shift = align_up(total_spill_slots * 8, 16) as i32;
            for rk in &mut remat_info {
                if let RematKind::Slot(off) = rk
                    && *off < 0
                {
                    *off -= local_shift;
                }
            }
            spill_base = 0;
        } else {
            spill_base = align_up(mfunc.local_frame_bytes, 16);
        }
        mfunc.total_frame_bytes = if !has_any_frame {
            0
        } else if spill_first {
            align_up(local_shift as u32 + mfunc.local_frame_bytes, 16)
        } else {
            align_up(spill_base + total_spill_slots * 8, 16)
        };
    }

    let spill_disp = |slot: u32, class: RegClass| -> i32 {
        if use_rsp_frame || use_dynamic_realign {
            (spill_base + slot * 8) as i32
        } else {
            -((spill_base + (slot + class.slot_units()) * 8) as i32)
        }
    };
    let emergency_disp = spill_disp(ra_out.num_spill_slots, RegClass::Int);

    mfunc.rbp_as_gpr = rbp_as_gpr;
    mfunc.used_callee_saved = used_callee;

    // Build dead-remat-def lookup set.
    let dead_insts: HashSet<u32> = ra_out
        .dead_remat_defs
        .iter()
        .map(|&(_, inst_idx)| inst_idx)
        .collect();

    // 7. Emit allocated instructions + allocator `Edits` per block.
    let mut edit_cursor = 0usize;
    let edits = &ra_out.edits;
    let allocs = &ra_out.allocs;
    let mut global_i = 0u32;
    let frame_opt = if use_rsp_frame || use_dynamic_realign || !mfunc.rbp_as_gpr {
        Some(frame_reg)
    } else {
        None
    };
    let spill_range = if frame_opt.is_some() && total_spill_slots > 0 {
        if use_rsp_frame || use_dynamic_realign {
            (
                spill_base as i32,
                (spill_base + total_spill_slots * 8) as i32,
            )
        } else if spill_first {
            (-local_shift, 0)
        } else {
            (
                spill_disp(total_spill_slots - 1, RegClass::Int),
                -(spill_base as i32),
            )
        }
    } else {
        (0, 0)
    };

    let mut new_blocks = Vec::with_capacity(n_blocks);
    for mut blk in std::mem::take(&mut mfunc.blocks) {
        let mut out: Vec<MInst> = Vec::with_capacity(blk.insts.len() + 8);
        for mut inst in blk.insts.drain(..) {
            // Emit all edits scheduled for gap `global_i` (immediately before this instruction).
            if edit_cursor < edits.len() && edits[edit_cursor].gap == global_i {
                let start = edit_cursor;
                while edit_cursor < edits.len() && edits[edit_cursor].gap == global_i {
                    edit_cursor += 1;
                }
                emit_gap_edits(
                    &edits[start..edit_cursor],
                    &remat_info,
                    frame_reg,
                    &spill_disp,
                    emergency_disp,
                    &mut out,
                );
            }

            let op_start = inst_op_starts[global_i as usize] as usize;
            let skip = dead_insts.contains(&global_i);
            global_i += 1;
            if skip {
                continue;
            }

            apply_inst_allocs(&mut inst, allocs, op_start);
            // Finalize local frame-pointer operands AFTER `apply_inst_allocs`:
            // - When `use_dynamic_realign`: rewrite ONLY negative `[rbp - off]` locals to
            //   `[rsp + rsp_local_top + off]`, leaving positive `[rbp + 16 + ...]` incoming args untouched.
            // - When `can_use_rsp_frame`: pre-RA local `[rbp - off]` operands were handed to Wimmer
            //   as `PReg::Rsp`, so they arrive here as `mem.base == PReg::Rsp && disp < 0`.
            if use_dynamic_realign {
                rewrite_neg_rbp_to_rsp(&mut inst, rsp_local_top);
            } else if can_use_rsp_frame {
                if use_rsp_frame {
                    finalize_local_rsp_frame(&mut inst, rsp_local_top);
                } else {
                    restore_local_rsp_to_rbp(&mut inst, local_shift);
                }
            } else if local_shift > 0 {
                shift_local_rbp_offsets(&mut inst, local_shift);
            }
            // Lower `SlotAddr` to `Lea [frame_reg + off]` (matches `eval_machine` & `peephole_phys_block`).
            if let MInst::SlotAddr { dst, slot_offset } = inst {
                let base_reg = if use_dynamic_realign && slot_offset >= 0 {
                    // Positive SlotAddr (if ever produced) refers to incoming RBP-relative stack args.
                    PReg::Rbp
                } else {
                    frame_reg
                };
                inst = MInst::Lea {
                    dst,
                    mem: MemOp::base_disp(Reg::Phys(base_reg), slot_offset),
                };
            }
            // Elide trivial no-op `Mov { dst == src }`.
            if let MInst::Mov { dst, src } = inst
                && dst == src
            {
                continue;
            }
            out.push(inst);
        }
        peephole_phys_block(&mut out, false, frame_opt, spill_range);
        new_blocks.push(MBlock {
            label: blk.label,
            loop_depth: blk.loop_depth,
            is_cold: blk.is_cold,
            is_diverging: blk.is_diverging,
            insts: out,
        });
    }
    mfunc.blocks = new_blocks;

    // 8. Post-RA dead spill-store elimination + CFG/tail-merge cleanup.
    if frame_opt.is_some() && total_spill_slots > 0 {
        let mut spill_offsets: Vec<i32> = (0..total_spill_slots)
            .map(|s| spill_disp(s, RegClass::Int))
            .collect();
        spill_offsets.sort_unstable();
        eliminate_dead_spill_stores(mfunc, frame_reg, &spill_offsets);
    }
    post_alloc_cfg_cleanup(mfunc);
    if kfrc_cfg_ir::PassEnv::get().dump_wimmer {
        eprintln!("=== POST-WIMMER {} ===", mfunc.symbol);
        for (bi, b) in mfunc.blocks.iter().enumerate() {
            eprintln!("  bb{bi} (lbl={}):", b.label);
            for inst in &b.insts {
                eprintln!("    {inst:?}");
            }
        }
    }

    let stats = RegAllocStats {
        vregs_total: nv as u32,
        vregs_in_regs: (nv as u32).saturating_sub(ra_out.num_spill_slots),
        vregs_rematerialized: ra_out.dead_remat_defs.len() as u32,
        vregs_spilled: ra_out.num_spill_slots,
        callee_saved_used: mfunc.used_callee_saved.len() as u32,
    };
    Ok(stats)
}

fn needs_stack_to_stack_scratch(edits: &[Edit]) -> bool {
    let mut i = 0;
    while i < edits.len() {
        let gap = edits[i].gap;
        let mut r11_live = false;
        while i < edits.len() && edits[i].gap == gap {
            let e = edits[i];
            if r11_live
                && matches!(e.to, Loc::Stack(_))
                && matches!(e.from, Loc::Stack(_) | Loc::Remat(_) | Loc::RematBase(_, _))
            {
                return true;
            }
            if e.to == Loc::Scratch {
                r11_live = true;
            } else if e.from.uses_scratch() {
                // Keep conservative until end of gap unless no later edit in gap reads scratch.
                let still_read = edits[i + 1..]
                    .iter()
                    .take_while(|x| x.gap == gap)
                    .any(|x| x.from.uses_scratch());
                if !still_read {
                    r11_live = false;
                }
            }
            i += 1;
        }
    }
    false
}

fn rewrite_neg_rbp_to_rsp(inst: &mut MInst, local_top: i32) {
    let rw_mem = |mem: &mut MemOp| {
        if mem.base == Reg::Phys(PReg::Rbp) && mem.disp < 0 {
            mem.base = Reg::Phys(PReg::Rsp);
            mem.disp += local_top;
        }
    };
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset += local_top,
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::Store { mem, .. }
        | MInst::AtomicStore { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::StoreVecWide { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::CmpRM { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::AluRM { mem, .. } => rw_mem(mem),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        } => rw_mem(mem),
        _ => {}
    }
}

fn finalize_local_rsp_frame(inst: &mut MInst, local_top: i32) {
    let rw_mem = |mem: &mut MemOp| {
        if mem.base == Reg::Phys(PReg::Rsp) && mem.disp < 0 {
            mem.disp += local_top;
        }
    };
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset += local_top,
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::Store { mem, .. }
        | MInst::AtomicStore { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::StoreVecWide { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::CmpRM { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::AluRM { mem, .. } => rw_mem(mem),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        } => rw_mem(mem),
        _ => {}
    }
}

fn restore_local_rsp_to_rbp(inst: &mut MInst, local_shift: i32) {
    let rw_mem = |mem: &mut MemOp| {
        if mem.base == Reg::Phys(PReg::Rsp) && mem.disp < 0 {
            mem.base = Reg::Phys(PReg::Rbp);
            mem.disp -= local_shift;
        }
    };
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset -= local_shift,
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::Store { mem, .. }
        | MInst::AtomicStore { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::StoreVecWide { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::CmpRM { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::AluRM { mem, .. } => rw_mem(mem),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        } => rw_mem(mem),
        _ => {}
    }
}

fn emit_gap_edits(
    gap_edits: &[Edit],
    remat_info: &[RematKind],
    frame_reg: PReg,
    spill_disp: &impl Fn(u32, RegClass) -> i32,
    emergency_disp: i32,
    out: &mut Vec<MInst>,
) {
    let mut r11_live = false;
    for (ei, e) in gap_edits.iter().enumerate() {
        let class = e.class;
        if class.is_bank1() {
            match (e.from, e.to) {
                (Loc::Reg(s), Loc::Reg(d)) => {
                    let (sx, dx) = (from_wxmm(s), from_wxmm(d));
                    if sx != dx {
                        match class {
                            RegClass::Float | RegClass::Vec128 => {
                                out.push(MInst::MovXmm { dst: dx, src: sx });
                            }
                            RegClass::Vec256 => {
                                out.push(MInst::MovVecWide {
                                    dst: dx,
                                    src: sx,
                                    is_512: false,
                                });
                            }
                            RegClass::Vec512 => {
                                out.push(MInst::MovVecWide {
                                    dst: dx,
                                    src: sx,
                                    is_512: true,
                                });
                            }
                            RegClass::Int => unreachable!(),
                        }
                    }
                }
                (Loc::Stack(s), Loc::Reg(d)) => {
                    let dx = from_wxmm(d);
                    let mem = MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(s, class));
                    match class {
                        RegClass::Float => out.push(MInst::LoadFloat {
                            dst: XmmOperand::Phys(XmmReg(dx)),
                            mem,
                            is_f32: false,
                        }),
                        RegClass::Vec128 => out.push(MInst::LoadXmm128 { xmm: dx, mem }),
                        RegClass::Vec256 => out.push(MInst::LoadVecWide {
                            reg: dx,
                            mem,
                            is_512: false,
                        }),
                        RegClass::Vec512 => out.push(MInst::LoadVecWide {
                            reg: dx,
                            mem,
                            is_512: true,
                        }),
                        RegClass::Int => unreachable!(),
                    }
                }
                (Loc::Reg(s), Loc::Stack(d)) => {
                    let sx = from_wxmm(s);
                    let mem = MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, class));
                    match class {
                        RegClass::Float => out.push(MInst::StoreFloat {
                            src: XmmOperand::Phys(XmmReg(sx)),
                            mem,
                            is_f32: false,
                        }),
                        RegClass::Vec128 => out.push(MInst::StoreXmm128 { xmm: sx, mem }),
                        RegClass::Vec256 => out.push(MInst::StoreVecWide {
                            reg: sx,
                            mem,
                            is_512: false,
                        }),
                        RegClass::Vec512 => out.push(MInst::StoreVecWide {
                            reg: sx,
                            mem,
                            is_512: true,
                        }),
                        RegClass::Int => unreachable!(),
                    }
                }
                (Loc::Stack(s), Loc::Stack(d)) => {
                    if s != d {
                        let units = class.slot_units();
                        let s_base = spill_disp(s, class);
                        let d_base = spill_disp(d, class);
                        if r11_live {
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                                src: Reg::Phys(PReg::R11),
                                bytes: 8,
                            });
                        }
                        for u in 0..units {
                            let off = (u * 8) as i32;
                            out.push(MInst::Load {
                                dst: Reg::Phys(PReg::R11),
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), s_base + off),
                                bytes: 8,
                            });
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), d_base + off),
                                src: Reg::Phys(PReg::R11),
                                bytes: 8,
                            });
                        }
                        if r11_live {
                            out.push(MInst::Load {
                                dst: Reg::Phys(PReg::R11),
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                                bytes: 8,
                            });
                        }
                    }
                }
                _ => unreachable!("unexpected Bank-1 edit: {e:?}"),
            }
            continue;
        }

        let dst_phys = |loc: Loc| -> Option<PReg> {
            match loc {
                Loc::Reg(p) => Some(from_wpreg(p)),
                Loc::Scratch => Some(PReg::R11),
                _ => None,
            }
        };
        let emit_remat_to = |dst: PReg, from: Loc, out: &mut Vec<MInst>| match from {
            Loc::Remat(v) => match &remat_info[v as usize] {
                RematKind::Imm(imm) => out.push(MInst::MovImm {
                    dst: Reg::Phys(dst),
                    imm: *imm,
                }),
                RematKind::Sym { symbol, addend } => out.push(MInst::LeaSymbol {
                    dst: Reg::Phys(dst),
                    symbol: symbol.clone(),
                    addend: *addend,
                    is_tls: false,
                }),
                RematKind::Slot(off) => out.push(MInst::Lea {
                    dst: Reg::Phys(dst),
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), *off),
                }),
                _ => unreachable!("invalid RematKind for Remat({v})"),
            },
            Loc::RematBase(v, base_opt) => {
                let base = base_opt.map_or(PReg::R11, from_wpreg);
                let disp = match remat_info[v as usize] {
                    RematKind::AddBase(d) => d,
                    _ => unreachable!("invalid RematKind for RematBase({v})"),
                };
                out.push(MInst::Lea {
                    dst: Reg::Phys(dst),
                    mem: MemOp::base_disp(Reg::Phys(base), disp),
                });
            }
            _ => unreachable!(),
        };

        match (e.from, e.to) {
            (Loc::Reg(s), Loc::Reg(d)) => {
                let (sp, dp) = (from_wpreg(s), from_wpreg(d));
                if sp != dp {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(dp),
                        src: Reg::Phys(sp),
                    });
                }
            }
            (Loc::Reg(s), Loc::Scratch) => {
                out.push(MInst::Mov {
                    dst: Reg::Phys(PReg::R11),
                    src: Reg::Phys(from_wpreg(s)),
                });
            }
            (Loc::Scratch, Loc::Reg(d)) => {
                out.push(MInst::Mov {
                    dst: Reg::Phys(from_wpreg(d)),
                    src: Reg::Phys(PReg::R11),
                });
            }
            (Loc::Stack(s), to) if dst_phys(to).is_some() => {
                out.push(MInst::Load {
                    dst: Reg::Phys(dst_phys(to).unwrap()),
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(s, RegClass::Int)),
                    bytes: 8,
                });
            }
            (from, Loc::Stack(d)) if dst_phys(from).is_some() => {
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, RegClass::Int)),
                    src: Reg::Phys(dst_phys(from).unwrap()),
                    bytes: 8,
                });
            }
            (from @ (Loc::Remat(_) | Loc::RematBase(_, _)), to) if dst_phys(to).is_some() => {
                emit_remat_to(dst_phys(to).unwrap(), from, out);
            }
            (Loc::Stack(s), Loc::Stack(d)) => {
                if s != d {
                    if r11_live {
                        out.push(MInst::Store {
                            mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                            src: Reg::Phys(PReg::R11),
                            bytes: 8,
                        });
                    }
                    out.push(MInst::Load {
                        dst: Reg::Phys(PReg::R11),
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(s, RegClass::Int)),
                        bytes: 8,
                    });
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, RegClass::Int)),
                        src: Reg::Phys(PReg::R11),
                        bytes: 8,
                    });
                    if r11_live {
                        out.push(MInst::Load {
                            dst: Reg::Phys(PReg::R11),
                            mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                            bytes: 8,
                        });
                    }
                }
            }
            (from @ (Loc::Remat(_) | Loc::RematBase(_, _)), Loc::Stack(d)) => {
                let scratch_read_later = gap_edits[ei + 1..].iter().any(|x| x.from.uses_scratch());
                let save = r11_live && (!from.uses_scratch() || scratch_read_later);
                if save {
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                        src: Reg::Phys(PReg::R11),
                        bytes: 8,
                    });
                }
                emit_remat_to(PReg::R11, from, out);
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, RegClass::Int)),
                    src: Reg::Phys(PReg::R11),
                    bytes: 8,
                });
                if save {
                    out.push(MInst::Load {
                        dst: Reg::Phys(PReg::R11),
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                        bytes: 8,
                    });
                }
            }
            (Loc::Scratch, Loc::Scratch) => {}
            _ => unreachable!("unexpected edit: {e:?}"),
        }

        if e.to == Loc::Scratch {
            r11_live = true;
        } else if e.from.uses_scratch() {
            let still_read = gap_edits[ei + 1..].iter().any(|x| x.from.uses_scratch());
            if !still_read {
                r11_live = false;
            }
        }
    }
}

/// Push operands of `inst` to `ra.operands` in the EXACT order that `apply_inst_allocs` reads.
/// Returns `(flags, clobber_id)`.
fn push_inst_operands(
    inst: &MInst,
    ra: &mut RaFunc,
    call_clobber_id: u16,
    div_clobber_id: u16,
    is_final_diverging_call: bool,
    rsp_frame_candidate: bool,
) -> (u8, u16) {
    macro_rules! def {
        ($r:expr) => {
            ra.operands.push(Operand::new(to_wreg($r), OperandKind::Def))
        };
    }
    macro_rules! early_def {
        ($r:expr) => {
            ra.operands
                .push(Operand::new(to_wreg($r), OperandKind::EarlyDef))
        };
    }
    macro_rules! use_r {
        ($r:expr) => {
            ra.operands.push(Operand::new(to_wreg($r), OperandKind::Use))
        };
    }
    macro_rules! use_mem {
        ($mem:expr) => {{
            let base_reg = if rsp_frame_candidate
                && $mem.base == Reg::Phys(PReg::Rbp)
                && $mem.disp < 0
            {
                Reg::Phys(PReg::Rsp)
            } else {
                $mem.base
            };
            use_r!(base_reg);
            if let Some((idx, _)) = $mem.index {
                use_r!(idx);
            }
        }};
    }

    match inst {
        MInst::Mov { dst, src } => {
            def!(*dst);
            use_r!(*src);
            (INST_IS_MOVE, NO_CLOBBER)
        }
        MInst::Mov32 { dst, src }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. }
        | MInst::FloatCastXmm { dst, src, .. } => {
            def!(*dst);
            use_r!(*src);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::RotateCl { dst, src, cnt, .. } => {
            def!(*dst);
            use_r!(*src);
            use_r!(*cnt);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::AluRR {
            op, dst, lhs, rhs, ..
        } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            let comm = matches!(
                op,
                AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor | AluOp::Imul
            );
            let flags = if comm {
                INST_REUSE_HINT | INST_REUSE_COMMUTES
            } else {
                INST_REUSE_HINT
            };
            (flags, NO_CLOBBER)
        }
        MInst::AluRI { dst, lhs, .. } | MInst::AdcRI { dst, lhs, .. } => {
            def!(*dst);
            use_r!(*lhs);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::AdcRR { dst, lhs, rhs } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
        }
        MInst::ShrdImm { dst, lo, hi, .. } => {
            def!(*dst);
            use_r!(*lo);
            use_r!(*hi);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::AddCarry {
            dst_lo,
            carry,
            lhs,
            rhs,
        } => {
            def!(*dst_lo);
            use_r!(*lhs);
            use_r!(*rhs);
            if let Some(c) = carry {
                def!(*c);
            }
            (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
        }
        MInst::AluOverflow {
            is_sub,
            dst,
            ovf,
            lhs,
            rhs,
            ..
        } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            def!(*ovf);
            let flags = if *is_sub {
                INST_REUSE_HINT
            } else {
                INST_REUSE_HINT | INST_REUSE_COMMUTES
            };
            (flags, NO_CLOBBER)
        }
        MInst::CMov {
            dst,
            src,
            fallback,
            ..
        } => {
            def!(*dst);
            use_r!(*fallback);
            use_r!(*src);
            (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
        }
        MInst::Div { dst, lhs, rhs, .. } | MInst::MulHi { dst, lhs, rhs, .. } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            (0, div_clobber_id)
        }
        MInst::MulWide {
            dst_lo,
            dst_hi,
            lhs,
            rhs,
            ..
        } => {
            def!(*dst_lo);
            def!(*dst_hi);
            use_r!(*lhs);
            use_r!(*rhs);
            (0, div_clobber_id)
        }
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. } => {
            def!(*dst);
            (0, NO_CLOBBER)
        }
        MInst::Load { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            def!(*dst);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            use_mem!(mem);
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => {
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::CmpRR { lhs, rhs, .. } => {
            use_r!(*lhs);
            use_r!(*rhs);
            (0, NO_CLOBBER)
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            use_r!(*lhs);
            (0, NO_CLOBBER)
        }
        MInst::CmpRM { reg, mem, .. } => {
            use_r!(*reg);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => {
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::Simd128Xmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                def!(*d);
            }
            (0, NO_CLOBBER)
        }
        MInst::SimdWideXmm {
            rhs_mem,
            bitmask_dst,
            ..
        } => {
            if let Some(d) = bitmask_dst {
                def!(*d);
            }
            if let Some(mem) = rhs_mem {
                use_mem!(mem);
            }
            (0, NO_CLOBBER)
        }
        MInst::JumpTable { idx, tmp, .. } => {
            early_def!(*tmp);
            use_r!(*idx);
            (0, NO_CLOBBER)
        }
        MInst::CallDirect {
            args, ret, ret2, ..
        } => {
            for &a in args {
                use_r!(a);
            }
            if let Some(r) = ret {
                def!(*r);
            }
            if let Some(r2) = ret2 {
                def!(*r2);
            }
            (
                0,
                if is_final_diverging_call {
                    NO_CLOBBER
                } else {
                    call_clobber_id
                },
            )
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
            ..
        } => {
            use_r!(*target);
            for &a in args {
                use_r!(a);
            }
            if let Some(r) = ret {
                def!(*r);
            }
            if let Some(r2) = ret2 {
                def!(*r2);
            }
            (
                0,
                if is_final_diverging_call {
                    NO_CLOBBER
                } else {
                    call_clobber_id
                },
            )
        }
        MInst::TailCallDirect { args, .. } => {
            for &a in args {
                use_r!(a);
            }
            (0, NO_CLOBBER)
        }
        MInst::InlineAsm {
            inputs,
            outputs,
            clobbers,
            xmm_clobber_mask,
            ..
        } => {
            for &(_, r) in inputs {
                use_r!(r);
            }
            for &(r, _) in outputs {
                def!(r);
            }
            let mut set = PRegSet::EMPTY;
            for &c in clobbers {
                set.insert(to_wpreg(c));
            }
            for x in 0..16u8 {
                if (*xmm_clobber_mask & (1u16 << x)) != 0 {
                    set.insert(to_wxmm(x));
                }
            }
            let cid = if set.is_empty() {
                NO_CLOBBER
            } else {
                ra.add_clobber_set(set)
            };
            (0, cid)
        }
        MInst::InlineAsmRendered(asm) => {
            for &(_, r) in &asm.in_gprs {
                use_r!(r);
            }
            let mut set = PRegSet::EMPTY;
            for bit in 0..16u8 {
                if (asm.clobber_mask & (1u16 << bit)) != 0 {
                    let pr = PReg::from_u8(bit);
                    if !matches!(pr, PReg::Rsp | PReg::R11)
                        && (rsp_frame_candidate || pr != PReg::Rbp)
                    {
                        set.insert(to_wpreg(pr));
                    }
                }
                if (asm.xmm_clobber_mask & (1u16 << bit)) != 0 {
                    set.insert(to_wxmm(bit));
                }
            }
            let cid = if set.is_empty() {
                NO_CLOBBER
            } else {
                ra.add_clobber_set(set)
            };
            (0, cid)
        }
        MInst::Ret { ret_regs } => {
            for &pr in ret_regs {
                use_r!(Reg::Phys(pr));
            }
            (0, NO_CLOBBER)
        }
        MInst::AluRM { .. } | MInst::ParallelCopy(_) => {
            unreachable!("AluRM/ParallelCopy must be eliminated before Wimmer")
        }
        MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::MFence
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::MovVecWide { .. }
        | MInst::Trap => (0, NO_CLOBBER),
    }
}

/// Apply `ra_out.allocs[op_start..]` back to `inst` in the exact order of `push_inst_operands`.
fn apply_inst_allocs(inst: &mut MInst, allocs: &[WPReg], mut k: usize) {
    macro_rules! take {
        ($r:expr) => {{
            let pr = from_wpreg(allocs[k]);
            k += 1;
            *$r = Reg::Phys(pr);
        }};
    }
    macro_rules! take_mem {
        ($mem:expr) => {{
            take!(&mut $mem.base);
            if let Some((ref mut idx, _)) = $mem.index {
                take!(idx);
            }
        }};
    }

    match inst {
        MInst::Mov { dst, src }
        | MInst::Mov32 { dst, src }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. }
        | MInst::FloatCastXmm { dst, src, .. } => {
            take!(dst);
            take!(src);
        }
        MInst::RotateCl { dst, src, cnt, .. } => {
            take!(dst);
            take!(src);
            take!(cnt);
        }
        MInst::AluRR { dst, lhs, rhs, .. }
        | MInst::AdcRR { dst, lhs, rhs }
        | MInst::Div { dst, lhs, rhs, .. }
        | MInst::MulHi { dst, lhs, rhs, .. } => {
            take!(dst);
            take!(lhs);
            take!(rhs);
        }
        MInst::AluRI { dst, lhs, .. } | MInst::AdcRI { dst, lhs, .. } => {
            take!(dst);
            take!(lhs);
        }
        MInst::ShrdImm { dst, lo, hi, .. } => {
            take!(dst);
            take!(lo);
            take!(hi);
        }
        MInst::AddCarry {
            dst_lo,
            carry,
            lhs,
            rhs,
        } => {
            take!(dst_lo);
            take!(lhs);
            take!(rhs);
            if let Some(c) = carry {
                take!(c);
            }
        }
        MInst::AluOverflow {
            dst, ovf, lhs, rhs, ..
        } => {
            take!(dst);
            take!(lhs);
            take!(rhs);
            take!(ovf);
        }
        MInst::CMov {
            dst,
            src,
            fallback,
            ..
        } => {
            take!(dst);
            take!(fallback);
            take!(src);
        }
        MInst::MulWide {
            dst_lo,
            dst_hi,
            lhs,
            rhs,
            ..
        } => {
            take!(dst_lo);
            take!(dst_hi);
            take!(lhs);
            take!(rhs);
        }
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. } => {
            take!(dst);
        }
        MInst::Load { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            take!(dst);
            take_mem!(mem);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            take_mem!(mem);
            take!(src);
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => {
            take_mem!(mem);
        }
        MInst::CmpRR { lhs, rhs, .. } => {
            take!(lhs);
            take!(rhs);
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            take!(lhs);
        }
        MInst::CmpRM { reg, mem, .. } => {
            take!(reg);
            take_mem!(mem);
        }
        MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => {
            take!(src);
        }
        MInst::Simd128Xmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                take!(d);
            }
        }
        MInst::SimdWideXmm {
            rhs_mem,
            bitmask_dst,
            ..
        } => {
            if let Some(d) = bitmask_dst {
                take!(d);
            }
            if let Some(mem) = rhs_mem {
                take_mem!(mem);
            }
        }
        MInst::JumpTable { idx, tmp, .. } => {
            take!(tmp);
            take!(idx);
        }
        MInst::CallDirect {
            args, ret, ret2, ..
        } => {
            for a in args {
                take!(a);
            }
            if let Some(r) = ret {
                take!(r);
            }
            if let Some(r2) = ret2 {
                take!(r2);
            }
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
            ..
        } => {
            take!(target);
            for a in args {
                take!(a);
            }
            if let Some(r) = ret {
                take!(r);
            }
            if let Some(r2) = ret2 {
                take!(r2);
            }
        }
        MInst::TailCallDirect { args, .. } => {
            for a in args {
                take!(a);
            }
        }
        MInst::InlineAsm {
            inputs, outputs, ..
        } => {
            for (_, r) in inputs {
                take!(r);
            }
            for (r, _) in outputs {
                take!(r);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for (_, r) in &mut asm.in_gprs {
                take!(r);
            }
        }
        MInst::Ret { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::MFence
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::MovVecWide { .. }
        | MInst::Trap => {}
        MInst::AluRM { .. } | MInst::ParallelCopy(_) => unreachable!(),
    }
    let _ = k;
}

fn visit_inst_uses(inst: &MInst, mut f: impl FnMut(Reg)) {
    macro_rules! mem_f {
        ($mem:expr) => {{
            f($mem.base);
            if let Some((idx, _)) = $mem.index {
                f(idx);
            }
        }};
    }
    match inst {
        MInst::Mov { src, .. }
        | MInst::Mov32 { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. }
        | MInst::RotateImm { src, .. }
        | MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::FloatCastXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => f(*src),
        MInst::RotateCl { src, cnt, .. } => {
            f(*src);
            f(*cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } => {
            f(*lhs);
            f(*rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            f(*lo);
            f(*hi);
        }
        MInst::AluRI { lhs, .. }
        | MInst::AdcRI { lhs, .. }
        | MInst::CmpRI { lhs, .. }
        | MInst::TestRI { lhs, .. } => f(*lhs),
        MInst::CMov { src, fallback, .. } => {
            f(*src);
            f(*fallback);
        }
        MInst::JumpTable { idx, .. } => f(*idx),
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => mem_f!(mem),
        MInst::CmpRM { reg, mem, .. } => {
            f(*reg);
            mem_f!(mem);
        }
        MInst::AluRM { dst, mem, .. } => {
            f(*dst);
            mem_f!(mem);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            mem_f!(mem);
            f(*src);
        }
        MInst::SimdWideXmm { rhs_mem, .. } => {
            if let Some(mem) = rhs_mem {
                mem_f!(mem);
            }
        }
        MInst::CallDirect { args, .. } | MInst::TailCallDirect { args, .. } => {
            for &a in args {
                f(a);
            }
        }
        MInst::CallIndirect { target, args, .. } => {
            f(*target);
            for &a in args {
                f(a);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(_, s) in pairs {
                f(s);
            }
        }
        MInst::InlineAsm { inputs, .. } => {
            for &(_, r) in inputs {
                f(r);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for &(_, r) in &asm.in_gprs {
                f(r);
            }
            for x in &asm.in_xmms {
                if let MAsmXmmIn::FromGpr { src, .. } = x {
                    f(*src);
                }
            }
        }
        MInst::MovImm { .. }
        | MInst::SetCc { .. }
        | MInst::LeaSymbol { .. }
        | MInst::SlotAddr { .. }
        | MInst::MovFromXmm { .. }
        | MInst::MovHiFromXmm { .. }
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatCmpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::Simd128Xmm { .. }
        | MInst::MovVecWide { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::MFence
        | MInst::Trap => {}
    }
}

fn visit_inst_defs(inst: &MInst, mut f: impl FnMut(Reg)) {
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRM { dst, .. }
        | MInst::Div { dst, .. }
        | MInst::MulHi { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatCastXmm { dst, .. } => f(*dst),
        MInst::JumpTable { tmp, .. } => f(*tmp),
        MInst::MulWide { dst_lo, dst_hi, .. } => {
            f(*dst_lo);
            f(*dst_hi);
        }
        MInst::AddCarry { dst_lo, carry, .. } => {
            f(*dst_lo);
            if let Some(c) = carry {
                f(*c);
            }
        }
        MInst::AluOverflow { dst, ovf, .. } => {
            f(*dst);
            f(*ovf);
        }
        MInst::Simd128Xmm { bitmask_dst, .. } | MInst::SimdWideXmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                f(*d);
            }
        }
        MInst::CallDirect { ret, ret2, .. } | MInst::CallIndirect { ret, ret2, .. } => {
            if let Some(r) = ret {
                f(*r);
            }
            if let Some(r2) = ret2 {
                f(*r2);
            }
        }
        MInst::InlineAsm { outputs, .. } => {
            for &(r, _) in outputs {
                f(r);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(d, _) in pairs {
                f(d);
            }
        }
        _ => {}
    }
}

fn rewrite_inst_uses(inst: &mut MInst, mut f: impl FnMut(&mut Reg)) {
    macro_rules! mem_f {
        ($mem:expr) => {{
            f(&mut $mem.base);
            if let Some((ref mut idx, _)) = $mem.index {
                f(idx);
            }
        }};
    }
    match inst {
        MInst::Mov { src, .. }
        | MInst::Mov32 { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. }
        | MInst::RotateImm { src, .. }
        | MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::FloatCastXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => f(src),
        MInst::RotateCl { src, cnt, .. } => {
            f(src);
            f(cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            f(lo);
            f(hi);
        }
        MInst::AluRI { lhs, .. }
        | MInst::AdcRI { lhs, .. }
        | MInst::CmpRI { lhs, .. }
        | MInst::TestRI { lhs, .. } => f(lhs),
        MInst::CMov { src, fallback, .. } => {
            f(src);
            f(fallback);
        }
        MInst::JumpTable { idx, .. } => f(idx),
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => mem_f!(mem),
        MInst::CmpRM { reg, mem, .. } => {
            f(reg);
            mem_f!(mem);
        }
        MInst::AluRM { dst, mem, .. } => {
            f(dst);
            mem_f!(mem);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            mem_f!(mem);
            f(src);
        }
        MInst::SimdWideXmm { rhs_mem, .. } => {
            if let Some(mem) = rhs_mem {
                mem_f!(mem);
            }
        }
        MInst::CallDirect { args, .. } | MInst::TailCallDirect { args, .. } => {
            for a in args {
                f(a);
            }
        }
        MInst::CallIndirect { target, args, .. } => {
            f(target);
            for a in args {
                f(a);
            }
        }
        MInst::InlineAsm { inputs, .. } => {
            for (_, r) in inputs {
                f(r);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for (_, r) in &mut asm.in_gprs {
                f(r);
            }
            for x in &mut asm.in_xmms {
                if let MAsmXmmIn::FromGpr { src, .. } = x {
                    f(src);
                }
            }
        }
        MInst::ParallelCopy(pairs) => {
            for (_, s) in pairs {
                f(s);
            }
        }
        _ => {}
    }
}

fn rewrite_inst_defs(inst: &mut MInst, mut f: impl FnMut(&mut Reg)) {
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRM { dst, .. }
        | MInst::Div { dst, .. }
        | MInst::MulHi { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatCastXmm { dst, .. } => f(dst),
        MInst::JumpTable { tmp, .. } => f(tmp),
        MInst::MulWide { dst_lo, dst_hi, .. } => {
            f(dst_lo);
            f(dst_hi);
        }
        MInst::AddCarry { dst_lo, carry, .. } => {
            f(dst_lo);
            if let Some(c) = carry {
                f(c);
            }
        }
        MInst::AluOverflow { dst, ovf, .. } => {
            f(dst);
            f(ovf);
        }
        MInst::Simd128Xmm { bitmask_dst, .. } | MInst::SimdWideXmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                f(d);
            }
        }
        MInst::CallDirect { ret, ret2, .. } | MInst::CallIndirect { ret, ret2, .. } => {
            if let Some(r) = ret {
                f(r);
            }
            if let Some(r2) = ret2 {
                f(r2);
            }
        }
        MInst::InlineAsm { outputs, .. } => {
            for (r, _) in outputs {
                f(r);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for (d, _) in pairs {
                f(d);
            }
        }
        _ => {}
    }
}
