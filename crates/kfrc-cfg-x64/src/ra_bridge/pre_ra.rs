use super::*;
use super::operands::visit_inst_uses;

/// are dropped, and critical edges are split with dedicated edge blocks.
pub(super) fn normalize_cfg(mfunc: &mut MFunc) {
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
        // ISel omits the trap after a proven non-returning call. Adding
        // a jump here invents a predecessor and can make unrelated values
        // live across the call, all the way back to the function entry.
        if needs_jmp && !split_blocks[bi].is_diverging {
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

pub(super) fn block_succ_indices(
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
        _ if blocks[bi].is_diverging => {}
        _ => {
            if bi + 1 < blocks.len() {
                out.push(bi + 1);
            }
        }
    }
    out
}

/// A folded memory operand can keep the old pointer live past its
/// increment. Schedule the flag-neutral increment after the access so
/// allocation can coalesce the old and new loop-carried pointers.
/// Runs in strict SSA: a virtual base cannot be redefined in the window.
pub(super) fn sink_pointer_updates(insts: &mut [MInst]) {
    for i in (0..insts.len()).rev() {
        let MInst::Lea {
            dst: dst @ Reg::Virt(_),
            mem: MemOp { base: base @ Reg::Virt(_), index: None, disp },
        } = insts[i] else {
            continue;
        };
        if disp == 0 {
            continue;
        }
        let mut last = i;
        for (j, inst) in insts.iter().enumerate().skip(i + 1).take(12) {
            if !matches!(inst,
                MInst::Load { .. } | MInst::LoadSx { .. } | MInst::Store { .. }
                | MInst::StoreImm { .. } | MInst::LoadFloat { .. } | MInst::StoreFloat { .. }
                | MInst::LoadXmm128 { .. } | MInst::StoreXmm128 { .. }
                | MInst::LoadVecWide { .. } | MInst::StoreVecWide { .. }
                | MInst::SimdWideXmm { .. } | MInst::Vpternlogq512 { .. }
                | MInst::AluRR { .. } | MInst::AluRI { .. } | MInst::AluRM { .. }
                | MInst::Mov { .. } | MInst::MovImm { .. }
            ) {
                break;
            }
            let mut consumes_result = false;
            inst.for_each_use_reg(|reg| consumes_result |= reg == dst);
            if consumes_result {
                break;
            }
            inst.for_each_mem_op(|m| {
                if m.base == base {
                    last = j;
                }
            });
        }
        if last > i {
            insts[i..=last].rotate_left(1);
        }
    }
}

/// Fold the second LEA of a compound stride into its sole memory use.
/// Only virtual inputs: slot/stack operands require later frame fixups.
fn fold_indexed_access(insts: &mut [MInst], reads: &[u32]) -> bool {
    let [MInst::Lea { dst: Reg::Virt(addr), mem: expr }, next, ..] = insts else {
        return false;
    };
    if !matches!(expr.base, Reg::Virt(_))
        || !matches!(expr.index, Some((Reg::Virt(_), 1 | 2 | 4 | 8)))
        || reads.get(addr.0 as usize) != Some(&1)
    {
        return false;
    }
    let mem = match next {
        MInst::CmpRM { mem, .. } | MInst::CmpMI { mem, .. }
        | MInst::Load { mem, .. } | MInst::LoadSx { mem, .. } => mem,
        _ => return false,
    };
    if mem.base != Reg::Virt(*addr) || mem.index.is_some() {
        return false;
    }
    let Some(disp) = expr.disp.checked_add(mem.disp) else { return false };
    *mem = MemOp {disp, ..*expr};
    true
}

/// Fuse `AddCarry(lo, Some(c)) + Add(..., c)` into `AddCarry(lo, None) + AdcRI / AdcRR`
/// before Wimmer allocation (preserving hardware `addq` + `adcq` carry-chain codegen).
pub(super) fn fuse_add_carry_adc(mfunc: &mut MFunc) {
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
    let fold_index = !kfrc_cfg_ir::PassEnv::get().is_disabled("indexed_access");
    for blk in &mut mfunc.blocks {
        let mut i = 0;
        let mut out = Vec::with_capacity(blk.insts.len());
        while i < blk.insts.len() {
            if fold_index && matches!(blk.insts[i], MInst::Lea {..})
                && fold_indexed_access(&mut blk.insts[i..], &read_count)
            {
                i += 1;
                continue;
            }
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
pub(crate) fn expand_fixed_ops(mfunc: &mut MFunc) {
    let mut next_vreg = mfunc.vreg_count;
    let mut alloc_v = || -> VReg {
        let v = VReg(next_vreg);
        next_vreg += 1;
        v
    };
    let frame_stack_align = mfunc.max_local_slot_align.max(16);
    let mut max_outgoing_bytes = 0u32;
    let vreg_classes = &mfunc.vreg_classes;
    let emit_xmm_ret_move = |dst_x: XmmOperand, px: XmmOperand, out: &mut Vec<MInst>| {
        if dst_x == px {
            return;
        }
        let cls = match dst_x {
            XmmOperand::Virt(v) => vreg_classes
                .get(v.0 as usize)
                .copied()
                .unwrap_or(RegClass::Vec128),
            XmmOperand::Phys(_) => RegClass::Vec128,
        };
        match cls {
            RegClass::Vec256 => out.push(MInst::MovVecWide {
                dst: dst_x,
                src: px,
                is_512: false,
            }),
            RegClass::Vec512 => out.push(MInst::MovVecWide {
                dst: dst_x,
                src: px,
                is_512: true,
            }),
            _ => out.push(MInst::MovXmm {
                dst: dst_x,
                src: px,
            }),
        }
    };
    let emit_stack_args = |args: &[Reg],
                           stack_args: Vec<CallStackArg>,
                           alloc_v: &mut dyn FnMut() -> VReg,
                           max_outgoing_bytes: &mut u32,
                           out: &mut Vec<MInst>| {
        let mut end_off: u32 = 0;
        for sa in &stack_args {
            let item_end = match *sa {
                CallStackArg::Gpr { offset, .. } => offset + 8,
                CallStackArg::Vec { offset, bytes, .. } => offset + u32::from(bytes),
                CallStackArg::ByVal { offset, bytes, .. } => offset + bytes,
            };
            end_off = end_off.max(item_end);
        }
        let mut all_stack = stack_args;
        if args.len() > SYSV_ARG_REGS.len() {
            let mut off = align_up(end_off, 8);
            for &a in &args[SYSV_ARG_REGS.len()..] {
                all_stack.push(CallStackArg::Gpr {
                    val: a,
                    offset: off,
                });
                off += 8;
            }
            end_off = end_off.max(off);
        }
        if end_off != 0 {
            *max_outgoing_bytes = (*max_outgoing_bytes).max(end_off);
            for sa in all_stack {
                match sa {
                    CallStackArg::Gpr { val, offset } => {
                        out.push(MInst::Store {
                            mem: MemOp::base_disp(Reg::Phys(PReg::Rsp), offset as i32),
                            src: val,
                            bytes: 8,
                        });
                    }
                    CallStackArg::Vec { val, offset, bytes } => {
                        let mem = MemOp::base_disp(Reg::Phys(PReg::Rsp), offset as i32);
                        if bytes <= 16 {
                            out.push(MInst::StoreXmm128 { mem, xmm: val });
                        } else {
                            out.push(MInst::StoreVecWide {
                                mem,
                                reg: val,
                                is_512: bytes >= 64,
                            });
                        }
                    }
                    CallStackArg::ByVal {
                        src_ptr,
                        offset,
                        bytes,
                    } => {
                        let mut copied = 0u32;
                        while copied < bytes {
                            let rem = bytes - copied;
                            let step = if rem >= 8 {
                                8u32
                            } else if rem >= 4 {
                                4
                            } else if rem >= 2 {
                                2
                            } else {
                                1
                            };
                            let tmp = Reg::Virt(alloc_v());
                            out.push(MInst::Load {
                                dst: tmp,
                                mem: MemOp::base_disp(src_ptr, copied as i32),
                                bytes: step as u8,
                            });
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(
                                    Reg::Phys(PReg::Rsp),
                                    (offset + copied) as i32,
                                ),
                                src: tmp,
                                bytes: step as u8,
                            });
                            copied += step;
                        }
                    }
                }
            }
        }
    };

    for blk in &mut mfunc.blocks {
        let old = std::mem::take(&mut blk.insts);
        let mut out = Vec::with_capacity(old.len() + 8);
        for inst in old {
            match inst {
                MInst::CallDirect {
                    symbol,
                    args,
                    stack_args,
                    ret,
                    ret2,
                    xmm_args,
                    xmm_rets,
                    has_wide_vec_arg,
                    varargs_al,
                    preserve_most,
                    extra_rets,
                } => {
                    emit_stack_args(
                        &args,
                        stack_args,
                        &mut alloc_v,
                        &mut max_outgoing_bytes,
                        &mut out,
                    );
                    let mut phys_args = Vec::with_capacity(args.len().min(SYSV_ARG_REGS.len()));
                    for (i, &a) in args.iter().take(SYSV_ARG_REGS.len()).enumerate() {
                        let pr = PReg::from_u8(SYSV_ARG_REGS[i]);
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src: a,
                        });
                        phys_args.push(Reg::Phys(pr));
                    }
                    let mut phys_xmm_args = Vec::with_capacity(xmm_args.len());
                    if !xmm_args.is_empty() {
                        let mut xmm_pairs = Vec::with_capacity(xmm_args.len());
                        for (x_idx, x_src) in xmm_args {
                            let px = XmmOperand::Phys(XmmReg(x_idx));
                            xmm_pairs.push((px, x_src));
                            phys_xmm_args.push((x_idx, px));
                        }
                        out.push(MInst::ParallelCopyXmm(xmm_pairs));
                    }
                    let phys_xmm_rets: Vec<(u8, XmmOperand)> = xmm_rets
                        .iter()
                        .map(|&(x_idx, _)| (x_idx, XmmOperand::Phys(XmmReg(x_idx))))
                        .collect();
                    let phys_extra_rets: Vec<(PReg, Reg)> = extra_rets
                        .iter()
                        .map(|&(pr, _)| (pr, Reg::Phys(pr)))
                        .collect();
                    if let Some(al) = varargs_al {
                        out.push(MInst::MovImm {
                            dst: Reg::Phys(PReg::Rax),
                            imm: al as i64,
                        });
                    }
                    out.push(MInst::CallDirect {
                        symbol,
                        args: phys_args,
                        stack_args: Vec::new(),
                        ret: ret.map(|_| Reg::Phys(PReg::Rax)),
                        ret2: ret2.map(|_| Reg::Phys(PReg::Rdx)),
                        xmm_args: phys_xmm_args,
                        xmm_rets: phys_xmm_rets,
                        has_wide_vec_arg,
                        varargs_al,
                        preserve_most,
                        extra_rets: phys_extra_rets,
                    });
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
                    for (pr, dst) in extra_rets {
                        if dst != Reg::Phys(pr) {
                            out.push(MInst::Mov {
                                dst,
                                src: Reg::Phys(pr),
                            });
                        }
                    }
                    for (x_idx, dst_x) in xmm_rets {
                        emit_xmm_ret_move(dst_x, XmmOperand::Phys(XmmReg(x_idx)), &mut out);
                    }
                }
                MInst::CallIndirect {
                    target,
                    args,
                    stack_args,
                    ret,
                    ret2,
                    xmm_args,
                    xmm_rets,
                    has_wide_vec_arg,
                    varargs_al,
                } => {
                    emit_stack_args(
                        &args,
                        stack_args,
                        &mut alloc_v,
                        &mut max_outgoing_bytes,
                        &mut out,
                    );
                    let mut phys_args = Vec::with_capacity(args.len().min(SYSV_ARG_REGS.len()));
                    for (i, &a) in args.iter().take(SYSV_ARG_REGS.len()).enumerate() {
                        let pr = PReg::from_u8(SYSV_ARG_REGS[i]);
                        out.push(MInst::Mov {
                            dst: Reg::Phys(pr),
                            src: a,
                        });
                        phys_args.push(Reg::Phys(pr));
                    }
                    let mut phys_xmm_args = Vec::with_capacity(xmm_args.len());
                    if !xmm_args.is_empty() {
                        let mut xmm_pairs = Vec::with_capacity(xmm_args.len());
                        for (x_idx, x_src) in xmm_args {
                            let px = XmmOperand::Phys(XmmReg(x_idx));
                            xmm_pairs.push((px, x_src));
                            phys_xmm_args.push((x_idx, px));
                        }
                        out.push(MInst::ParallelCopyXmm(xmm_pairs));
                    }
                    let phys_xmm_rets: Vec<(u8, XmmOperand)> = xmm_rets
                        .iter()
                        .map(|&(x_idx, _)| (x_idx, XmmOperand::Phys(XmmReg(x_idx))))
                        .collect();
                    // Move indirect target to `R10` BEFORE setting `%al` in `Rax` so a target
                    // residing in `Rax` is never clobbered by the SysV varargs `%al` write!
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::R10),
                        src: target,
                    });
                    if let Some(al) = varargs_al {
                        out.push(MInst::MovImm {
                            dst: Reg::Phys(PReg::Rax),
                            imm: al as i64,
                        });
                    }
                    out.push(MInst::CallIndirect {
                        target: Reg::Phys(PReg::R10),
                        args: phys_args,
                        stack_args: Vec::new(),
                        ret: ret.map(|_| Reg::Phys(PReg::Rax)),
                        ret2: ret2.map(|_| Reg::Phys(PReg::Rdx)),
                        xmm_args: phys_xmm_args,
                        xmm_rets: phys_xmm_rets,
                        has_wide_vec_arg,
                        varargs_al,
                    });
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
                    for (x_idx, dst_x) in xmm_rets {
                        emit_xmm_ret_move(dst_x, XmmOperand::Phys(XmmReg(x_idx)), &mut out);
                    }
                }
                MInst::TailCallDirect {
                    symbol,
                    args,
                    xmm_args,
                    has_wide_vec_arg,
                    varargs_al,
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
                    let mut phys_xmm_args = Vec::with_capacity(xmm_args.len());
                    if !xmm_args.is_empty() {
                        let mut xmm_pairs = Vec::with_capacity(xmm_args.len());
                        for (x_idx, x_src) in xmm_args {
                            let px = XmmOperand::Phys(XmmReg(x_idx));
                            xmm_pairs.push((px, x_src));
                            phys_xmm_args.push((x_idx, px));
                        }
                        out.push(MInst::ParallelCopyXmm(xmm_pairs));
                    }
                    if let Some(al) = varargs_al {
                        out.push(MInst::MovImm {
                            dst: Reg::Phys(PReg::Rax),
                            imm: al as i64,
                        });
                    }
                    out.push(MInst::TailCallDirect {
                        symbol,
                        args: phys_args,
                        xmm_args: phys_xmm_args,
                        has_wide_vec_arg,
                        varargs_al,
                    });
                }
                MInst::Simd128Xmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    bitmask_dst,
                    tmp1,
                    tmp2,
                    aux_xmm0: Some(wk),
                } => {
                    // `Sha256Rnds2` reads its 3rd input (`wk`) implicitly from hardware `xmm0`.
                    let px0 = XmmOperand::Phys(XmmReg(0));
                    if wk != px0 {
                        out.push(MInst::MovXmm { dst: px0, src: wk });
                    }
                    out.push(MInst::Simd128Xmm {
                        op,
                        dst,
                        lhs,
                        rhs,
                        bitmask_dst,
                        tmp1,
                        tmp2,
                        aux_xmm0: Some(px0),
                    });
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                    is_32,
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
                        is_32,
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
                MInst::DivRem {
                    dst_q,
                    dst_r,
                    lhs,
                    rhs,
                    signed,
                    is_32,
                } => {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rax),
                        src: lhs,
                    });
                    out.push(MInst::DivRem {
                        dst_q: Reg::Phys(PReg::Rax),
                        dst_r: Reg::Phys(PReg::Rdx),
                        lhs: Reg::Phys(PReg::Rax),
                        rhs,
                        signed,
                        is_32,
                    });
                    if dst_q != Reg::Phys(PReg::Rax) {
                        out.push(MInst::Mov {
                            dst: dst_q,
                            src: Reg::Phys(PReg::Rax),
                        });
                    }
                    if dst_r != Reg::Phys(PReg::Rdx) {
                        out.push(MInst::Mov {
                            dst: dst_r,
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
                MInst::ShrdCl { dst, lo, hi, cnt } => {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(PReg::Rcx),
                        src: cnt,
                    });
                    out.push(MInst::ShrdCl {
                        dst,
                        lo,
                        hi,
                        cnt: Reg::Phys(PReg::Rcx),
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
                                out.push(MInst::MovToXmm {
                                    xmm: XmmOperand::Phys(XmmReg(xmm)),
                                    src,
                                    is_f32,
                                });
                            }
                            MAsmXmmIn::FromXmm { xmm, src, bytes } => {
                                let dst = XmmOperand::Phys(XmmReg(xmm));
                                if src != dst {
                                    if bytes >= 32 {
                                        out.push(MInst::MovVecWide {
                                            dst,
                                            src,
                                            is_512: bytes >= 64,
                                        });
                                    } else {
                                        out.push(MInst::MovXmm { dst, src });
                                    }
                                }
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
                                    out.push(MInst::LoadXmm128 {
                                        xmm: XmmOperand::Phys(XmmReg(xmm)),
                                        mem,
                                    });
                                } else {
                                    out.push(MInst::LoadVecWide {
                                        reg: XmmOperand::Phys(XmmReg(xmm)),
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
                                xmm: XmmOperand::Phys(XmmReg(xmm_out.xmm)),
                            });
                        } else {
                            out.push(MInst::StoreVecWide {
                                mem,
                                reg: XmmOperand::Phys(XmmReg(xmm_out.xmm)),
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
    if mfunc.vreg_classes.len() < next_vreg as usize {
        mfunc.vreg_classes.resize(next_vreg as usize, RegClass::Int);
    }
    mfunc.outgoing_stack_bytes = align_up(max_outgoing_bytes, frame_stack_align);
}

#[test]
fn pointer_update_can_cross_an_old_base_load_but_not_a_new_index_use() {
    let [base, next, tmp, dst] = [0, 1, 2, 3].map(|n| Reg::Virt(VReg(n)));
    let advance = MInst::Lea { dst: next, mem: MemOp::base_disp(base, 64) };
    let load = MInst::Load { dst, mem: MemOp::base_disp(base, 56), bytes: 8 };
    let mut code = [advance.clone(), load.clone()];
    sink_pointer_updates(&mut code);
    assert_eq!(code, [load.clone(), advance.clone()]);

    let indexed = MInst::Load {
        dst: tmp,
        mem: MemOp { base, index: Some((next, 1)), disp: 0 },
        bytes: 8,
    };
    for barrier in [indexed, MInst::Jmp { target: 1 }] {
        let mut code = [advance.clone(), barrier, load.clone()];
        let original = code.clone();
        sink_pointer_updates(&mut code);
        assert_eq!(code, original);
    }
}

#[test]
fn indexed_operand_requires_a_single_use_and_encodable_displacement() {
    let [base, idx, addr, key] = [0, 1, 2, 3].map(|i| Reg::Virt(VReg(i)));
    for (uses, displacement, index, allowed) in [
        (1, -9, None, true),
        (2, -9, None, false),
        (1, i32::MAX, None, false),
        (1, 0, Some((idx, 2)), false),
    ] {
        let mut code = [
            MInst::Lea {
                dst: addr,
                mem: MemOp {
                    base,
                    index: Some((idx, 4)),
                    disp: 8,
                },
            },
            MInst::CmpRM {
                reg: key,
                mem: MemOp {
                    base: addr,
                    index,
                    disp: displacement,
                },
                mem_is_lhs: true,
                bytes: 4,
            },
        ];
        let original = code.clone();
        assert_eq!(fold_indexed_access(&mut code, &[1, 1, uses, 1]), allowed);
        if allowed {
            assert_eq!(
                code[1],
                MInst::CmpRM {
                    reg: key,
                    mem: MemOp {
                        base,
                        index: Some((idx, 4)),
                        disp: -1
                    },
                    mem_is_lhs: true,
                    bytes: 4
                }
            );
        } else {
            assert_eq!(code, original);
        }
    }
}
