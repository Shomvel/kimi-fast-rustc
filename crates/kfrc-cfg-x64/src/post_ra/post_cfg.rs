use super::*;

/// Inter-block backward liveness-driven Dead Spill Store Elimination.
///
/// Regalloc spill slots (`spill_offsets`, sorted `[rbp + disp]`) are purely compiler-generated
/// and never have their address taken. After `peephole_phys_block`'s `mem_cache` forwards
/// intra-block spill reloads to registers, many spill stores become completely dead (0 remaining
/// reads on any reachable path, or overwritten before any read). Removing them directly eliminates
/// Store-Queue saturation in high-pressure loops (e.g. `base64`, `semver`, `ryu`).
pub(crate) fn eliminate_dead_spill_stores(
    mfunc: &mut MFunc,
    frame_reg: PReg,
    spill_offsets: &[i32],
) {
    let n_blocks = mfunc.blocks.len();
    let n_spills = spill_offsets.len();
    if n_blocks == 0 || n_spills == 0 {
        return;
    }
    let words = n_spills.div_ceil(64);
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(b.label, bi);
    }

    // Build exact physical CFG successors for each block.
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        let mut falls_through = !b.is_diverging;
        for inst in &b.insts {
            match *inst {
                MInst::Jmp { target } => {
                    if let Some(&tbi) = lbl_to_bi.get(&target)
                        && !succs[bi].contains(&tbi)
                    {
                        succs[bi].push(tbi);
                    }
                    falls_through = false;
                }
                MInst::Jcc { target, .. } => {
                    if let Some(&tbi) = lbl_to_bi.get(&target)
                        && !succs[bi].contains(&tbi)
                    {
                        succs[bi].push(tbi);
                    }
                }
                MInst::JumpTable { ref targets, .. } => {
                    for &t in targets {
                        if let Some(&tbi) = lbl_to_bi.get(&t)
                            && !succs[bi].contains(&tbi)
                        {
                            succs[bi].push(tbi);
                        }
                    }
                    falls_through = false;
                }
                MInst::Ret { .. } | MInst::TailCallDirect { .. } | MInst::Trap => {
                    falls_through = false;
                }
                _ => {}
            }
        }
        if falls_through && bi + 1 < n_blocks && !succs[bi].contains(&(bi + 1)) {
            succs[bi].push(bi + 1);
        }
    }

    let spill_index = |disp: i32| -> Option<usize> { spill_offsets.binary_search(&disp).ok() };
    let mark_overlapping_reads = |mem: MemOp, access_bytes: i64, f: &mut dyn FnMut(usize)| {
        if mem.base != Reg::Phys(frame_reg) || mem.index.is_some() {
            return;
        }
        let lo = i64::from(mem.disp);
        let hi = lo + access_bytes;
        // Fast exact check (99.9% of cases: 8-byte aligned spill reload).
        if access_bytes == 8
            && let Some(si) = spill_index(mem.disp)
        {
            f(si);
            return;
        }
        // Conservative range check for any partial or wide `[rbp + disp]` access.
        let start = spill_offsets.partition_point(|&off| i64::from(off) + 8 <= lo);
        for (si, &off) in spill_offsets.iter().enumerate().skip(start) {
            if i64::from(off) >= hi {
                break;
            }
            f(si);
        }
    };

    let visit_inst_mem = |inst: &MInst, on_access: &mut dyn FnMut(usize, bool)| {
        match inst {
            MInst::Store { mem, bytes: 8, .. }
                if mem.base == Reg::Phys(frame_reg) && mem.index.is_none() =>
            {
                if let Some(si) = spill_index(mem.disp) {
                    on_access(si, true);
                }
            }
            MInst::Store { mem, bytes, .. }
            | MInst::AtomicStore { mem, bytes, .. }
            | MInst::StoreImm { mem, bytes, .. }
            | MInst::AluMI { mem, bytes, .. }
            | MInst::AluMR { mem, bytes, .. } => {
                // Partial non-8B store or RMW overlapping a spill slot: conservatively treat as read.
                mark_overlapping_reads(*mem, i64::from(*bytes), &mut |si| on_access(si, false));
            }
            MInst::Load { mem, bytes, .. } | MInst::AtomicLoad { mem, bytes, .. } => {
                mark_overlapping_reads(*mem, i64::from(*bytes), &mut |si| on_access(si, false));
            }
            MInst::LoadSx {
                mem, src_bytes, ..
            } => {
                mark_overlapping_reads(*mem, i64::from(*src_bytes), &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::CmpRM { mem, bytes, .. } | MInst::TestRM { mem, bytes, .. }
            | MInst::CmpMI { mem, bytes, .. } | MInst::TestMI { mem, bytes, .. }
            | MInst::AluRM { mem, bytes, .. } => {
                mark_overlapping_reads(*mem, i64::from(*bytes), &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::Lea { mem, .. } => {
                mark_overlapping_reads(*mem, 8, &mut |si| on_access(si, false));
            }
            MInst::LoadFloat { mem, is_f32, .. } | MInst::StoreFloat { mem, is_f32, .. } => {
                mark_overlapping_reads(*mem, if *is_f32 { 4 } else { 8 }, &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::LoadXmmInt { mem, kind, .. } => {
                mark_overlapping_reads(*mem, i64::from(kind.bytes()), &mut |si| on_access(si, false));
            }
            MInst::LoadXmm128 { mem, .. } | MInst::StoreXmm128 { mem, .. } => {
                mark_overlapping_reads(*mem, 16, &mut |si| on_access(si, false));
            }
            MInst::LoadVecWide { mem, is_512, .. } | MInst::StoreVecWide { mem, is_512, .. } => {
                mark_overlapping_reads(*mem, if *is_512 { 64 } else { 32 }, &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::SimdWideXmm {
                rhs_mem: Some(mem),
                is_512,
                ..
            } => {
                mark_overlapping_reads(*mem, if *is_512 { 64 } else { 32 }, &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::Vpternlogq512 {
                src3_mem: Some(mem),
                ..
            } => {
                mark_overlapping_reads(*mem, 64, &mut |si| on_access(si, false));
            }
            MInst::MovImm { .. }
            | MInst::Mov { .. }
            | MInst::Mov32 { .. }
            | MInst::Movsx { .. }
            | MInst::AluRR { .. }
            | MInst::AluRI { .. }
            | MInst::UnaryNeg { .. }
            | MInst::UnaryNot { .. }
            | MInst::Div { .. }
            | MInst::DivRem { .. }
            | MInst::MulHi { .. }
            | MInst::MulWide { .. }
            | MInst::BitOp { .. }
            | MInst::Bswap { .. }
            | MInst::ShrdImm { .. }
            | MInst::ShrdCl { .. }
            | MInst::RotateImm { .. }
            | MInst::RotateCl { .. }
            | MInst::AddCarry { .. }
            | MInst::AddCarryImm { .. }
            | MInst::AluOverflow { .. }
            | MInst::AdcRR { .. }
            | MInst::AdcRI { .. }
            | MInst::Bt { .. }
            | MInst::CmpRR { .. }
            | MInst::CmpRI { .. }
            | MInst::TestRI { .. }
            | MInst::SetCc { .. }
            | MInst::CMov { .. }
            | MInst::LeaSymbol { .. } | MInst::LeaTable { .. }
            | MInst::SlotAddr { .. }
            | MInst::CallDirect { .. }
            | MInst::TailCallDirect { .. }
            | MInst::CallIndirect { .. }
            | MInst::ParallelCopy(_)
            | MInst::Jmp { .. }
            | MInst::Jcc { .. }
            | MInst::JumpTable { .. }
            | MInst::Ret { .. }
            | MInst::MFence
            | MInst::VZeroUpper
            | MInst::ZeroXmm { .. }
            | MInst::MovToXmm { .. }
            | MInst::MovHiToXmm { .. }
            | MInst::MovFromXmm { .. }
            | MInst::MovHiFromXmm { .. }
            | MInst::MovXmm { .. }
            | MInst::FloatBinOpXmm { .. }
            | MInst::FloatCmpXmm { .. }
            | MInst::FloatToFloatXmm { .. }
            | MInst::IntToFloatXmm { .. }
            | MInst::FloatToIntXmm { .. }
            | MInst::FloatUnaryXmm { .. }
            | MInst::Simd128Xmm { .. }
            | MInst::ParallelCopyXmm(_)
            | MInst::ZeroVecWide { .. }
            | MInst::MovVecWide { .. }
            | MInst::BroadcastVecWide { .. }
            | MInst::SimdWideXmm { rhs_mem: None, .. }
            | MInst::Vpternlogq512 { src3_mem: None, .. }
            | MInst::Trap => {}
            MInst::InlineAsm { .. } | MInst::InlineAsmRendered(_) => {
                // Conservatively mark all spill slots read across inline asm memory effects.
                for si in 0..spill_offsets.len() {
                    on_access(si, false);
                }
            }
        }
    };

    // 1. Compute per-block `use_bits` (upward-exposed reads) and `def_bits` (kills).
    let mut use_bits = vec![0u64; n_blocks * words];
    let mut def_bits = vec![0u64; n_blocks * words];
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        let base = bi * words;
        let u = &mut use_bits[base..base + words];
        let d = &mut def_bits[base..base + words];
        for inst in &b.insts {
            visit_inst_mem(inst, &mut |si, is_kill| {
                let mask = 1u64 << (si & 63);
                if is_kill {
                    d[si >> 6] |= mask;
                } else if (d[si >> 6] & mask) == 0 {
                    u[si >> 6] |= mask;
                }
            });
        }
    }

    // 2. Standard backward liveness fixpoint.
    let mut live_in = vec![0u64; n_blocks * words];
    let mut live_out = vec![0u64; n_blocks * words];
    let mut converged = false;
    for _ in 0..512 {
        let mut changed = false;
        for bi in (0..n_blocks).rev() {
            let b_base = bi * words;
            for w in 0..words {
                let mut out_w = 0u64;
                for &s in &succs[bi] {
                    out_w |= live_in[s * words + w];
                }
                let in_w = use_bits[b_base + w] | (out_w & !def_bits[b_base + w]);
                if out_w != live_out[b_base + w] || in_w != live_in[b_base + w] {
                    live_out[b_base + w] = out_w;
                    live_in[b_base + w] = in_w;
                    changed = true;
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return;
    }

    // 3. Backward sweep per block: delete any spill store to a dead spill slot.
    let mut live = vec![0u64; words];
    for (bi, b) in mfunc.blocks.iter_mut().enumerate() {
        let b_base = bi * words;
        live.copy_from_slice(&live_out[b_base..b_base + words]);
        let mut keep = vec![true; b.insts.len()];
        let mut removed_any = false;
        for (ii, inst) in b.insts.iter().enumerate().rev() {
            let mut is_dead_store = false;
            visit_inst_mem(inst, &mut |si, is_kill| {
                let mask = 1u64 << (si & 63);
                if is_kill {
                    if (live[si >> 6] & mask) == 0 {
                        is_dead_store = true;
                    } else {
                        live[si >> 6] &= !mask;
                    }
                } else {
                    live[si >> 6] |= mask;
                }
            });
            if is_dead_store {
                keep[ii] = false;
                removed_any = true;
            }
        }
        if removed_any {
            let mut idx = 0usize;
            b.insts.retain(|_| {
                let k = keep[idx];
                idx += 1;
                k
            });
        }
    }
}

/// Post-regalloc physical CFG cleanup:
/// 1. For 0-epilogue leaf functions (`total_frame_bytes == 0 && used_callee_saved.is_empty() && !has_calls`),
///    replace `Jmp { target: ret_blk }` where `ret_blk` is `[Ret]` (1B) directly with `Ret`!
/// 2. Merge byte-identical physical tail blocks (`Trap`, `Ret`, `TailCallDirect`, `Jmp` up to 10 insts).
pub(crate) fn post_alloc_cfg_cleanup(mfunc: &mut MFunc) {
    let needs_ret_vzeroupper = mfunc.func_allows_avx
        && !mfunc.ret_is_wide_vec
        && (mfunc.vreg_classes.iter().any(|c| {
            matches!(
                c,
                kfrc_cfg_regalloc::RegClass::Vec256 | kfrc_cfg_regalloc::RegClass::Vec512
            )
        }) || mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| {
                matches!(
                    i,
                    MInst::ZeroVecWide { .. }
                        | MInst::LoadVecWide { .. }
                        | MInst::BroadcastVecWide { .. }
                        | MInst::StoreVecWide { .. }
                        | MInst::MovVecWide { .. }
                        | MInst::SimdWideXmm { .. }
                        | MInst::Vpternlogq512 { .. }
                )
            })
        }));
    let zero_epilogue = mfunc.total_frame_bytes == 0
        && mfunc.used_callee_saved.is_empty()
        && !mfunc.has_calls
        && !needs_ret_vzeroupper
        && mfunc.max_local_slot_align <= 16;

    if zero_epilogue && mfunc.blocks.len() >= 2 {
        let mut bare_rets: HashMap<u32, Vec<MInst>> = HashMap::default();
        for blk in &mfunc.blocks {
            if blk.insts.len() == 1 && matches!(blk.insts[0], MInst::Ret { .. }) {
                bare_rets.insert(blk.label, blk.insts.clone());
            }
        }
        if !bare_rets.is_empty() {
            for blk in &mut mfunc.blocks {
                if let Some(MInst::Jmp { target }) = blk.insts.last()
                    && let Some(ret_seq) = bare_rets.get(target)
                {
                    blk.insts.pop();
                    blk.insts.extend_from_slice(ret_seq);
                }
            }
        }
    }

    // Merge identical physical tail blocks across the function!
    if mfunc.blocks.len() < 2 {
        return;
    }
    let mut remap: HashMap<u32, u32> = HashMap::default();
    let mut seen: Vec<(u32, usize)> = Vec::new();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        // Never remove a block that the preceding block falls through into!
        let prev_falls_through = !mfunc.blocks[bi - 1].is_diverging
            && !matches!(
                mfunc.blocks[bi - 1].insts.last(),
                Some(MInst::Jmp { .. } | MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. })
            );
        if prev_falls_through {
            continue;
        }
        let is_tail = blk.is_diverging
            || matches!(
                blk.insts.last(),
                Some(MInst::Trap | MInst::Ret { .. } | MInst::TailCallDirect { .. } | MInst::Jmp { .. })
            );
        if !is_tail || blk.insts.is_empty() || blk.insts.len() > 10 {
            continue;
        }
        if let Some(&(canon, _)) = seen
            .iter()
            .find(|&&(_, prev_bi)| mfunc.blocks[prev_bi].insts == blk.insts)
        {
            if blk.label != canon {
                remap.insert(blk.label, canon);
            }
        } else {
            seen.push((blk.label, bi));
        }
    }
    if !remap.is_empty() {
        for blk in &mut mfunc.blocks {
            for inst in &mut blk.insts {
                match inst {
                    MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                        if let Some(&c) = remap.get(target) {
                            *target = c;
                        }
                    }
                    MInst::JumpTable { targets, .. } => {
                        for t in targets.iter_mut() {
                            if let Some(&c) = remap.get(t) {
                                *t = c;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        mfunc.blocks.retain(|b| !remap.contains_key(&b.label));
    }

    // Generalized Physical Tail-Suffix Merging (`MachineBranchFolding`):
    // Merge shared trailing straight-line instruction sequences across terminating/diverging
    // blocks (panic tails, `Err`/`None` returns, shared epilogues) into a single shared suffix!
    tail_merge_phys_blocks(mfunc);

    // Strip trampoline `[Jmp t]` redirects and redundant fallthrough `Jmp next_block` (`jmp +0`)!
    let mut tramp: HashMap<u32, u32> = HashMap::default();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi != 0 && blk.insts.len() == 1
            && let MInst::Jmp { target } = blk.insts[0]
            && target != blk.label
        {
            tramp.insert(blk.label, target);
        }
    }
    if !tramp.is_empty() {
        for blk in &mut mfunc.blocks {
            for inst in &mut blk.insts {
                match inst {
                    MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                        let mut cur = *target;
                        for _ in 0..8 {
                            if let Some(&next) = tramp.get(&cur) {
                                cur = next;
                            } else {
                                break;
                            }
                        }
                        *target = cur;
                    }
                    MInst::JumpTable { targets, .. } => {
                        for t in targets.iter_mut() {
                            let mut cur = *t;
                            for _ in 0..8 {
                                if let Some(&next) = tramp.get(&cur) {
                                    cur = next;
                                } else {
                                    break;
                                }
                            }
                            *t = cur;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Explicit edges now bypass trampolines, but a split critical edge
    // can also be reached by fallthrough. For Jcc cont; [Jmp exit]; cont:
    // make the continuation the preferred edge before pruning and placement.
    // Leave the trampoline itself intact for any other incoming edges.
    if !tramp.is_empty() && !kfrc_cfg_ir::PassEnv::get().is_disabled("split_fallthrough") {
        for i in 0..mfunc.blocks.len().saturating_sub(2) {
            let [MInst::Jmp { target: exit }] = mfunc.blocks[i + 1].insts[..] else {
                continue;
            };
            let cont = mfunc.blocks[i + 2].label;
            // A loop branching on the low word of a wide product can
            // have a rare retry path (e.g. rejection sampling). Preserve
            // its existing placement instead of favoring the retry.
            if mfunc.blocks[i].loop_depth != 0
                && let [.., MInst::MulWide { dst_lo, .. },
                    MInst::CmpRI { lhs, .. } | MInst::CmpRR { lhs, .. },
                    MInst::Jcc { .. }] = mfunc.blocks[i].insts.as_slice()
                && lhs == dst_lo
            {
                continue;
            }
            let b = &mut mfunc.blocks[i];
            if !b.is_diverging
                && let Some(MInst::Jcc { cc, target }) = b.insts.last_mut()
                && *target == cont && exit != cont
            {
                *cc = cc.invert();
                *target = exit;
                b.insts.push(MInst::Jmp { target: cont });
            }
        }
    }

    // Prune any completely unreachable blocks (e.g. a bare `ret` block whose jumps were all inlined!).
    let mut referenced = vec![false; mfunc.blocks.len()];
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(blk.label, bi);
    }
    let mut stack = vec![0usize];
    while let Some(bi) = stack.pop() {
        if referenced[bi] {
            continue;
        }
        referenced[bi] = true;
        let mut falls_through = !mfunc.blocks[bi].is_diverging;
        for inst in &mfunc.blocks[bi].insts {
            match inst {
                MInst::Jmp { target } => {
                    if let Some(&ti) = lbl_to_bi.get(target) {
                        stack.push(ti);
                    }
                    falls_through = false;
                }
                MInst::Jcc { target, .. } => {
                    if let Some(&ti) = lbl_to_bi.get(target) {
                        stack.push(ti);
                    }
                }
                MInst::JumpTable { targets, .. } => {
                    for t in targets {
                        if let Some(&ti) = lbl_to_bi.get(t) {
                            stack.push(ti);
                        }
                    }
                    falls_through = false;
                }
                MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. } => {
                    falls_through = false;
                }
                _ => {}
            }
        }
        if falls_through && bi + 1 < mfunc.blocks.len() {
            stack.push(bi + 1);
        }
    }
    if referenced.iter().any(|&r| !r) {
        let mut keep = Vec::with_capacity(mfunc.blocks.len());
        for (bi, blk) in mfunc.blocks.drain(..).enumerate() {
            if referenced[bi] {
                keep.push(blk);
            }
        }
        mfunc.blocks = keep;
    }

    // Wave 1B: Fuse single-predecessor edge/continuation blocks (`P` ends in `Jmp E` where `E`
    // has in-degree 1 and does not fall through into `E + 1`) directly into `P`, eliminating
    // residual split-critical-edge trampolines and 5B `jmp rel32` hops.
    for _ in 0..3 {
        let nb = mfunc.blocks.len();
        if nb < 2 {
            break;
        }
        let mut lbl_to_idx: HashMap<u32, usize> = HashMap::default();
        for (bi, blk) in mfunc.blocks.iter().enumerate() {
            lbl_to_idx.insert(blk.label, bi);
        }
        let mut pred_cnt = vec![0u32; nb];
        for (bi, blk) in mfunc.blocks.iter().enumerate() {
            let mut ft = !blk.is_diverging;
            for inst in &blk.insts {
                match inst {
                    MInst::Jmp { target } => {
                        if let Some(&ti) = lbl_to_idx.get(target) {
                            pred_cnt[ti] += 1;
                        }
                        ft = false;
                    }
                    MInst::Jcc { target, .. } => {
                        if let Some(&ti) = lbl_to_idx.get(target) {
                            pred_cnt[ti] += 1;
                        }
                    }
                    MInst::JumpTable { targets, .. } => {
                        for t in targets {
                            if let Some(&ti) = lbl_to_idx.get(t) {
                                pred_cnt[ti] += 1;
                            }
                        }
                        ft = false;
                    }
                    MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. } => {
                        ft = false;
                    }
                    _ => {}
                }
            }
            if ft && bi + 1 < nb {
                pred_cnt[bi + 1] += 1;
            }
        }
        let mut fused = vec![false; nb];
        let mut any_fused = false;
        for pi in 0..nb {
            if fused[pi] {
                continue;
            }
            let Some(&MInst::Jmp { target }) = mfunc.blocks[pi].insts.last() else {
                continue;
            };
            let Some(&ei) = lbl_to_idx.get(&target) else {
                continue;
            };
            if ei == 0 || ei == pi || fused[ei] || pred_cnt[ei] != 1 {
                continue;
            }
            let e_ends_cleanly = mfunc.blocks[ei].is_diverging
                || matches!(
                    mfunc.blocks[ei].insts.last(),
                    Some(
                        MInst::Jmp { .. }
                            | MInst::Ret { .. }
                            | MInst::Trap
                            | MInst::TailCallDirect { .. }
                            | MInst::JumpTable { .. }
                    )
                );
            if !e_ends_cleanly || mfunc.blocks[ei].insts.len() > 24 {
                continue;
            }
            let e_insts = std::mem::take(&mut mfunc.blocks[ei].insts);
            let e_div = mfunc.blocks[ei].is_diverging;
            mfunc.blocks[pi].insts.pop(); // remove `Jmp { target }`
            mfunc.blocks[pi].insts.extend(e_insts);
            mfunc.blocks[pi].is_diverging = e_div;
            fused[ei] = true;
            any_fused = true;
        }
        if !any_fused {
            break;
        }
        let mut keep = Vec::with_capacity(nb);
        for (bi, blk) in mfunc.blocks.drain(..).enumerate() {
            if !fused[bi] {
                keep.push(blk);
            }
        }
        mfunc.blocks = keep;
    }

    if !kfrc_cfg_ir::PassEnv::get().is_disabled("emit_layout") {
        super::layout::place(&mut mfunc.blocks);
    }

    // Invert `Jcc(cc, next_lbl); Jmp(other)` -> `Jcc(!cc, other)` (removes taken `Jmp` + shrinks `.text`!).
    for bi in 0..mfunc.blocks.len().saturating_sub(1) {
        let next_lbl = mfunc.blocks[bi + 1].label;
        let insts = &mut mfunc.blocks[bi].insts;
        if insts.len() >= 2
            && let MInst::Jmp { target: other } = insts[insts.len() - 1]
            && let MInst::Jcc { cc, target: jcc_t } = insts[insts.len() - 2]
            && jcc_t == next_lbl
            && other != next_lbl
        {
            insts.pop();
            *insts.last_mut().unwrap() = MInst::Jcc {
                cc: cc.invert(),
                target: other,
            };
        }
    }

    // A fallthrough branch can disappear. Its comparison must remain: a
    // tail-merged successor can consume the same flags in a setcc or cmov.
    for bi in 0..mfunc.blocks.len().saturating_sub(1) {
        let next = mfunc.blocks[bi + 1].label;
        let insts = &mut mfunc.blocks[bi].insts;
        while matches!(insts.last(), Some(MInst::Jmp { target } | MInst::Jcc { target, .. }) if *target == next) {
            insts.pop();
        }
    }
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("direct_latch") {
        super::layout::fold_split_latches(&mut mfunc.blocks);
    }
    // With a bare return, one alignment pop or leave;ret the inlined
    // epilogue is shorter than a single 64-bit register move.
    if !needs_ret_vzeroupper
        && mfunc.used_callee_saved.is_empty()
        && mfunc.max_local_slot_align <= 16
        && (mfunc.total_frame_bytes == 0 || !mfunc.rbp_as_gpr)
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("direct_ret")
    {
        bypass_return_copy(&mut mfunc.blocks);
    }
}

// A shared return block may undo the allocator's edge copy immediately.
// Only bypass the fallthrough edge: other incoming paths still need the
// move, and a 32-bit copy might intentionally clear the high half.
fn bypass_return_copy(blocks: &mut [MBlock]) {
    let rax = Reg::Phys(PReg::Rax);
    for i in 1..blocks.len() {
        let (before, tail) = blocks.split_at_mut(i);
        let prev = &mut before[i - 1];
        let [
            MInst::Mov { dst, src },
            ret @ MInst::Ret { ret_regs, ret_xmms },
        ] = tail[0].insts.as_slice()
        else {
            continue;
        };
        if *dst != rax
            || ret_regs.as_slice() != [PReg::Rax]
            || !ret_xmms.is_empty()
            || !matches!(
                src,
                Reg::Phys(
                    PReg::Rcx
                        | PReg::Rdx
                        | PReg::Rsi
                        | PReg::Rdi
                        | PReg::R8
                        | PReg::R9
                        | PReg::R10
                        | PReg::R11
                )
            )
            || prev.is_diverging
        {
            continue;
        }
        if let Some(last @ MInst::Mov { .. }) = prev.insts.last_mut()
            && *last
                == (MInst::Mov {
                    dst: *src,
                    src: rax,
                })
        {
            *last = ret.clone();
        }
    }
}

fn est_phys_inst_bytes(inst: &MInst, epilogue_bytes: usize) -> usize {
    match inst {
        MInst::Ret { .. } => epilogue_bytes,
        MInst::TailCallDirect { .. } => epilogue_bytes.saturating_sub(1) + 5,
        MInst::MFence | MInst::VZeroUpper => 3,
        MInst::Trap => 2,
        MInst::CallDirect { .. } => 5,
        MInst::CallIndirect { .. } => 3,
        MInst::LeaSymbol { .. } | MInst::LeaTable { .. } => 7,
        MInst::MovImm { imm, .. } => {
            if *imm == 0 {
                2
            } else if u32::try_from(*imm).is_ok() {
                5
            } else {
                10
            }
        }
        MInst::StoreImm { .. } | MInst::AluMI { .. } => 7,
        MInst::Load { .. }
        | MInst::LoadSx { .. }
        | MInst::AtomicLoad { .. }
        | MInst::LoadXmm128 { .. } | MInst::LoadXmmInt { .. }
        | MInst::LoadVecWide { .. }
        | MInst::Store { .. }
        | MInst::AtomicStore { .. }
        | MInst::AluMR { .. }
        | MInst::StoreXmm128 { .. }
        | MInst::StoreVecWide { .. }
        | MInst::Lea { .. }
        | MInst::CmpRM { .. } | MInst::TestRM { .. }
        | MInst::CmpMI { .. } | MInst::TestMI { .. }
        | MInst::AluRM { .. } => 4,
        MInst::Jmp { .. } | MInst::Mov32 { .. } => 2,
        _ => 3,
    }
}

fn is_non_branch_phys_inst(inst: &MInst) -> bool {
    !matches!(
        inst,
        MInst::Jmp { .. }
            | MInst::Jcc { .. }
            | MInst::JumpTable { .. }
            | MInst::Ret { .. }
            | MInst::Trap
            | MInst::TailCallDirect { .. }
    )
}

/// Generalized physical tail-suffix merging (`MachineBranchFolding`):
/// Identifies non-fallthrough blocks sharing a common trailing suffix of straight-line
/// physical instructions (panic calls, `Err`/`None` returns, shared epilogues), splits the
/// canonical block with zero fallthrough overhead, and replaces duplicate suffixes with `Jmp`.
pub(super) fn tail_merge_phys_blocks(mfunc: &mut MFunc) {
    if mfunc.blocks.len() < 2 {
        return;
    }
    let has_frame = mfunc.total_frame_bytes > 0 || mfunc.max_local_slot_align > 16;
    let needs_ret_vzeroupper = mfunc.func_allows_avx
        && !mfunc.ret_is_wide_vec
        && (mfunc.vreg_classes.iter().any(|c| {
            matches!(
                c,
                kfrc_cfg_regalloc::RegClass::Vec256 | kfrc_cfg_regalloc::RegClass::Vec512
            )
        }) || mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| {
                matches!(
                    i,
                    MInst::ZeroVecWide { .. }
                        | MInst::LoadVecWide { .. }
                        | MInst::BroadcastVecWide { .. }
                        | MInst::StoreVecWide { .. }
                        | MInst::MovVecWide { .. }
                        | MInst::SimdWideXmm { .. }
                        | MInst::Vpternlogq512 { .. }
                )
            })
        }));
    let epilogue_bytes = 1
        + mfunc.used_callee_saved.len() * 2
        + usize::from(needs_ret_vzeroupper) * 3
        + if has_frame {
            5
        } else if mfunc.has_calls && (mfunc.used_callee_saved.len() % 2 == 0) {
            1
        } else {
            0
        };

    for _round in 0..48 {
        let eligible: Vec<usize> = mfunc
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                !b.insts.is_empty()
                    && (b.is_diverging
                        || matches!(
                            b.insts.last(),
                            Some(
                                MInst::Ret { .. }
                                    | MInst::Trap
                                    | MInst::TailCallDirect { .. }
                                    | MInst::Jmp { .. }
                            )
                        ))
                    && !matches!(b.insts.last(), Some(MInst::Jcc { .. }))
            })
            .map(|(i, _)| i)
            .collect();
        if eligible.len() < 2 || eligible.len() > 1024 {
            break;
        }

        // Bucket eligible blocks by their trailing instruction discriminant so we never scan
        // unrelated pairs (`Ret` vs `Jmp` vs `CallDirect` vs `Trap`).
        let mut buckets: Vec<(std::mem::Discriminant<MInst>, Vec<usize>)> = Vec::new();
        for &bi in &eligible {
            let disc = std::mem::discriminant(mfunc.blocks[bi].insts.last().unwrap());
            if let Some((_, list)) = buckets.iter_mut().find(|(d, _)| *d == disc) {
                list.push(bi);
            } else {
                buckets.push((disc, vec![bi]));
            }
        }

        // Find the `(canon_bi, suffix_len, matching_other_bis)` with maximum estimated byte savings.
        let mut best: Option<(usize, usize, usize, Vec<usize>)> = None; // (savings, canon, k, others)

        for (_, bucket) in &buckets {
            if bucket.len() < 2 {
                continue;
            }
            for idx_a in 0..bucket.len() {
                let bi = bucket[idx_a];
                let a_insts = &mfunc.blocks[bi].insts;
                let a_last = a_insts.last().unwrap();
                let a_is_cold_or_div = mfunc.blocks[bi].is_cold || mfunc.blocks[bi].is_diverging;
                // Quick scan within the same trailing-instruction bucket.
                let mut max_k = 0usize;
                for &bj in &bucket[idx_a + 1..] {
                    let b_insts = &mfunc.blocks[bj].insts;
                    if b_insts.last() != Some(a_last) {
                        continue;
                    }
                    let mut k = 1usize;
                    let limit = a_insts.len().min(b_insts.len());
                    while k < limit {
                        let ai = &a_insts[a_insts.len() - 1 - k];
                        let bi_inst = &b_insts[b_insts.len() - 1 - k];
                        if ai == bi_inst && is_non_branch_phys_inst(ai) {
                            k += 1;
                        } else {
                            break;
                        }
                    }
                    if k > max_k {
                        max_k = k;
                    }
                }
                if max_k == 0 {
                    continue;
                }
                // Test longest match, 2-inst panic/return tail, and 1-inst `ret`/tailcall/diverging call.
                let tried_ks = [max_k, max_k.min(2), 1];
                for k in tried_ks {
                    if k == 0 || k > a_insts.len() {
                        continue;
                    }
                    if k == 1
                        && !matches!(
                            a_last,
                            MInst::Ret { .. } | MInst::TailCallDirect { .. }
                        )
                        && !(a_is_cold_or_div && matches!(a_last, MInst::CallDirect { .. }))
                    {
                        continue;
                    }
                    let suffix = &a_insts[a_insts.len() - k..];
                    let suffix_bytes: usize = suffix
                        .iter()
                        .map(|inst| est_phys_inst_bytes(inst, epilogue_bytes))
                        .sum();
                    let min_bytes = if a_is_cold_or_div { 5 } else { 6 };
                    if suffix_bytes < min_bytes {
                        continue;
                    }
                    let mut group = Vec::new();
                    for &bj in bucket {
                        if bj == bi {
                            continue;
                        }
                        let b_insts = &mfunc.blocks[bj].insts;
                        if b_insts.len() >= k && &b_insts[b_insts.len() - k..] == suffix {
                            group.push(bj);
                        }
                    }
                    if group.is_empty() || (suffix_bytes == 5 && group.len() < 2) {
                        continue;
                    }
                    let savings = group.len() * suffix_bytes.saturating_sub(3);
                    if savings == 0 {
                        continue;
                    }
                    if best.as_ref().is_none_or(|b| savings > b.0) {
                        best = Some((savings, bi, k, group));
                    }
                }
            }
        }

        let Some((_, canon_bi, k, others)) = best else {
            break;
        };

        // Check if any non-entry block in the group IS already the exact suffix!
        // Never reuse block 0 as a jump target (encode.rs prepends the prologue at block 0!).
        let existing_full = std::iter::once(canon_bi)
            .chain(others.iter().copied())
            .find(|&bi| bi != 0 && mfunc.blocks[bi].insts.len() == k);

        if let Some(target_bi) = existing_full {
            let target_lbl = mfunc.blocks[target_bi].label;
            for bi in std::iter::once(canon_bi).chain(others.into_iter()) {
                if bi == target_bi {
                    continue;
                }
                let new_len = mfunc.blocks[bi].insts.len() - k;
                mfunc.blocks[bi].insts.truncate(new_len);
                mfunc.blocks[bi].insts.push(MInst::Jmp { target: target_lbl });
                mfunc.blocks[bi].is_diverging = false;
            }
        } else {
            // Split `canon_bi` right before its last `k` instructions into a fresh fallthrough block!
            let max_label = mfunc.blocks.iter().map(|b| b.label).max().unwrap_or(0);
            let new_lbl = max_label + 1;
            let split_at = mfunc.blocks[canon_bi].insts.len() - k;
            let suffix = mfunc.blocks[canon_bi].insts.split_off(split_at);
            let new_blk = MBlock {
                label: new_lbl,
                loop_depth: mfunc.blocks[canon_bi].loop_depth,
                is_cold: mfunc.blocks[canon_bi].is_cold,
                is_diverging: mfunc.blocks[canon_bi].is_diverging,
                insts: suffix,
            };
            mfunc.blocks[canon_bi].is_diverging = false;
            for bi in others {
                let new_len = mfunc.blocks[bi].insts.len() - k;
                mfunc.blocks[bi].insts.truncate(new_len);
                mfunc.blocks[bi].insts.push(MInst::Jmp { target: new_lbl });
                mfunc.blocks[bi].is_diverging = false;
            }
            mfunc.blocks.insert(canon_bi + 1, new_blk);
        }
    }
}

