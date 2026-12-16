use super::*;

#[cfg(test)]
mod late_read;

/// Multiword buffers often feed word-at-a-time scans. Align their
/// first byte so a scan need not peel a scalar prefix. Leave any
/// leading gap reusable by smaller locals. Both placement passes
/// must agree on the byte interval and on the base alignment.
fn slot_layout(slot: &kfrc_cfg_ir::ir::StackSlotDecl, compact: bool) -> (u32, u32) {
    let min = if compact { 1 } else { 8 };
    let size = align_up(slot.size.max(min), slot.align.max(min));
    let align = slot.align.max(if size >= 16 { 8 } else { min });
    (align, size)
}

/// Color non-overlapping local `StackSlot` lifetimes into shared `[rbp - off]` frame intervals!
/// Shrinks multi-temporary frames (e.g. sequential `?` error slots in parsers) by 4x-8x,
/// turning 4-byte `disp32` `[rbp-0x1b0]` accesses into 1-byte `disp8` `[rbp-0x18]`.
pub(super) fn assign_colored_slot_offsets(
    func: &Function,
    rpo: &[BlockId],
    dead_addrs: &HashSet<ValueId>,
    slot_offsets: &mut Vec<i32>,
    local_frame_bytes: &mut u32,
    mut narrow: Option<&mut HashSet<usize>>,
) -> (u32, bool) {
    let n_slots = func.slots.len();
    slot_offsets.resize(n_slots, 0);
    if n_slots == 0 {
        return (8, false);
    }

    // Track which slot(s) each SSA value derives from via `SlotAddr`/`Copy`/`PtrToPtr`/`FieldAddr`.
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.num_insts()];
    let mut slot_min = vec![usize::MAX; n_slots];
    let mut slot_max = vec![0usize; n_slots];
    let mut slot_addr_escaped = vec![false; n_slots];
    let mut slot_has_addr = vec![false; n_slots];
    let mut access_count = vec![0u64; n_slots];
    let n_rpo = rpo.len();
    let skip_forwarded = !dead_addrs.is_empty()
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("wide_dead_slots");

    for (ri, &bb) in rpo.iter().enumerate() {
        let block = &func.blocks[bb.index()];
        let weight = if block.is_cold { 1 } else { 8 << block.loop_depth.min(6) };
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    // The wide-call plan proved that the entire address tree
                    // is unused after forwarding. A second live SlotAddr for
                    // the same storage still reserves the slot normally.
                    if skip_forwarded && !rec.is_pinned() && dead_addrs.contains(&v) {
                        continue;
                    }
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some((si, 0));
                        slot_has_addr[si] = true;
                    }
                }
                Opcode::Copy => {
                    if let Some(so) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(so);
                    }
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if let Some(so) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(so);
                    }
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, off.saturating_add(rec.aux)));
                    }
                }
                Opcode::IndexAddr => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, u32::MAX));
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                        slot_addr_escaped[si] = true;
                    }
                }
                Opcode::Load => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        access_count[si] += weight;
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                }
                Opcode::Store => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        // Reuse the same slot provenance walk for the 16B
                        // store-to-load forwarding guard.
                        if let Some(slots) = narrow.as_deref_mut()
                            && (1..16).contains(&func.types.size_align(func.ty(ValueId(rec.b))).map_or(8, |sa| sa.size))
                        {
                            slots.insert(si);
                        }
                        access_count[si] += weight;
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                    if let Some((si, _)) = val_slot[rec.b as usize] {
                        slot_addr_escaped[si] = true;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for (idx, &raw) in args.iter().enumerate() {
                        if (raw as usize) < val_slot.len()
                            && let Some((si, _)) = val_slot[raw as usize]
                        {
                            slot_min[si] = slot_min[si].min(ri);
                            slot_max[si] = slot_max[si].max(ri);
                            if idx >= 2 {
                                slot_addr_escaped[si] = true;
                            }
                        }
                    }
                }
                Opcode::Call | Opcode::CallIndirect | Opcode::InlineAsm => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some((si, _)) = val_slot[op.index()]
                        {
                            slot_addr_escaped[si] = true;
                        }
                    });
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some((si, _)) = val_slot[op.index()]
                        {
                            slot_addr_escaped[si] = true;
                        }
                    });
                }
            }
        }
        // Any slot passed across a terminator edge or returned is conservatively function-wide.
        if let Terminator::Return(Some(rv)) = block.term
            && let Some((si, _)) = val_slot[rv.index()]
        {
            slot_addr_escaped[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some((si, _)) = val_slot[arg.index()] {
                    slot_addr_escaped[si] = true;
                }
            }
        });
    }

    // Identify single-block unescaped temp slots where every read inside the sole block
    // is strictly preceded by a write to those same bytes in that block (provably dead at block
    // exit even when the block is inside a loop).
    let mut slot_written_before_read = vec![false; n_slots];
    let write_chunk_mask = |off: u32, len: u32| -> Option<u64> {
        if off % 4 != 0 || len == 0 || len % 4 != 0 {
            return None;
        }
        let end = off.checked_add(len)?;
        if end > 256 {
            return None;
        }
        let lo = off / 4;
        let hi = end / 4;
        let bits = hi - lo;
        let m = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << lo
        };
        Some(m)
    };
    let read_chunk_mask = |off: u32, len: u32| -> Option<u64> {
        if len == 0 {
            return Some(0);
        }
        let end = off.checked_add(len)?;
        let lo = off / 4;
        let hi = end.div_ceil(4);
        if hi > 64 {
            return None;
        }
        let bits = hi - lo;
        let m = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << lo
        };
        Some(m)
    };
    for si in 0..n_slots {
        if slot_addr_escaped[si]
            || func.slots[si].is_indirect_ret
            || func.slots[si].size == 0
            || slot_min[si] == usize::MAX
            || slot_min[si] != slot_max[si]
        {
            continue;
        }
        let bb = rpo[slot_min[si]];
        let slot_sz = func.slots[si].size;
        let mut written: u64 = 0;
        let mut any_write = false;
        let mut ok = slot_sz <= 256;
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => continue,
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    continue;
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_s = val_slot[args[0] as usize];
                        let src_s = val_slot[args[1] as usize];
                        let touched = dst_s.is_some_and(|(s, _)| s == si)
                            || src_s.is_some_and(|(s, _)| s == si);
                        if !touched {
                            continue;
                        }
                        let cnt_v = ValueId(args[2]);
                        let const_cnt = match func.fact(cnt_v) {
                            kfrc_cfg_ir::ir::ValueFact::Const(c) => Some(c),
                            _ => {
                                let cr = func.inst(cnt_v);
                                if cr.op == Opcode::Const
                                    && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                                {
                                    Some(c as u64)
                                } else {
                                    None
                                }
                            }
                        };
                        let tot_u64 = const_cnt.and_then(|c| c.checked_mul(u64::from(rec.aux)));
                        if !ok {
                            break;
                        }
                        let Some(tot) = tot_u64.and_then(|t| u32::try_from(t).ok()) else {
                            ok = false;
                            break;
                        };
                        if let Some((s, off)) = src_s
                            && s == si
                            && read_chunk_mask(off, tot).is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = dst_s
                            && s == si
                        {
                            if let Some(m) = write_chunk_mask(off, tot) {
                                written |= m;
                                any_write = true;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                Opcode::Load => {
                    if let Some((s, off)) = val_slot[rec.a as usize]
                        && s == si
                    {
                        let lbytes = func
                            .types
                            .size_align(func.ty(v))
                            .and_then(|sa| u32::try_from(sa.size).ok());
                        let eff_off = off.checked_add(rec.aux);
                        if !ok
                            || eff_off
                                .zip(lbytes)
                                .and_then(|(eo, lb)| read_chunk_mask(eo, lb))
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                    }
                }
                Opcode::Store => {
                    if let Some((s, off)) = val_slot[rec.a as usize]
                        && s == si
                    {
                        let sbytes = func
                            .types
                            .size_align(func.ty(ValueId(rec.b)))
                            .and_then(|sa| u32::try_from(sa.size).ok());
                        if !ok {
                            break;
                        }
                        if let Some(m) = off
                            .checked_add(rec.aux)
                            .zip(sbytes)
                            .and_then(|(eo, sb)| write_chunk_mask(eo, sb))
                        {
                            written |= m;
                            any_write = true;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                _ => {
                    let mut touched = false;
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && val_slot[op.index()].is_some_and(|(s, _)| s == si)
                        {
                            touched = true;
                        }
                    });
                    if touched {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok && any_write {
            slot_written_before_read[si] = true;
        }
    }

    // Precise loop-aware stack slot coloring.
    let mut rpo_pos = vec![usize::MAX; func.blocks.len()];
    for (ri, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb.index()] = ri;
    }
    let mut back_spans: Vec<(usize, usize)> = Vec::new();
    for (ri, &bb) in rpo.iter().enumerate() {
        func.blocks[bb.index()].term.for_each_target(|t| {
            let ti = rpo_pos[t.block.index()];
            if ti <= ri {
                back_spans.push((ti, ri));
            }
        });
    }
    let slot_escaped = slot_addr_escaped;
    if !back_spans.is_empty() {
        for si in 0..n_slots {
            if slot_escaped[si] || slot_min[si] == usize::MAX {
                continue;
            }
            if slot_min[si] == slot_max[si]
                && (slot_written_before_read[si]
                    || func
                        .slot_single_block_lifetime
                        .get(si)
                        .is_some_and(Option::is_some))
            {
                continue;
            }
            loop {
                let mut changed = false;
                for &(lo, hi) in &back_spans {
                    if slot_min[si] <= hi && lo <= slot_max[si] {
                        if lo < slot_min[si] {
                            slot_min[si] = lo;
                            changed = true;
                        }
                        if hi > slot_max[si] {
                            slot_max[si] = hi;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    }

    // Each placed entry: (slot_idx, rpo_min, rpo_max, optional verified single-block (blk, start_rank, end_rank), lo, hi).
    let mut placed: Vec<(usize, usize, usize, Option<(u32, u32, u32)>, u32, u32)> = Vec::new();
    let compact_pack = !kfrc_cfg_ir::PassEnv::get().is_disabled("compact_slot_pack");
    // Only SlotAddr can reference this storage. In particular, forwarding an
    // indirect return leaves the declaration for ABI metadata, but all writes
    // now use the caller's pointer. Addressable ZSTs still need full alignment.
    let mut order: Vec<usize> = (0..n_slots)
        .filter(|&si| slot_has_addr[si])
        .collect();
    order.sort_by_key(|&si| {
        let has_verified_liveness = func
            .slot_liveness_verified
            .get(si)
            .copied()
            .unwrap_or(false);
        let span = if has_verified_liveness {
            // Prioritize larger verified slots so non-conflicting `?`/`sret` temporaries
            // pack tightly into shared frame regions before small slots fill gaps.
            n_rpo.saturating_sub(1)
        } else if slot_escaped[si]
            || func.slots[si].is_indirect_ret
            || slot_min[si] == usize::MAX
        {
            n_rpo
        } else {
            slot_max[si] - slot_min[si]
        };
        (std::cmp::Reverse(span), std::cmp::Reverse(func.slots[si].size))
    });

    let mut max_local_slot_align = 8u32;
    let mut shared_in_block = false;
    for si in order {
        let slot = &func.slots[si];
        let (align, size) = slot_layout(slot, compact_pack);
        max_local_slot_align = max_local_slot_align.max(align);
        let is_unbounded =
            slot_escaped[si] || slot.is_indirect_ret || slot_min[si] == usize::MAX;
        let (s_min, s_max) = if is_unbounded {
            (0, n_rpo)
        } else {
            (slot_min[si], slot_max[si])
        };
        // A5 (`rust-semantics.md`) + C3: Only trust `slot_single_block_lifetime` when `isel/slots.rs`
        // independently confirms the slot is unescaped, confined to one block, AND its recorded
        // post-`fsched` `BlockId` matches `rpo[s_min]`.
        let s_intra = if !is_unbounded && s_min == s_max {
            func.slot_single_block_lifetime
                .get(si)
                .copied()
                .flatten()
                .filter(|&(sb, _, _)| sb == rpo[s_min].0)
        } else {
            None
        };

        let mut cand = 0u32;
        loop {
            // The slot starts at [rbp - cand_end] in a downward-growing frame.
            let cand_end = align_up(cand + size, align);
            cand = cand_end - size;
            let mut conflict_end = None;
            let mut overlaps = false;
            for &(p_si, p_min, p_max, p_intra, p_lo, p_hi) in &placed {
                let time_overlap =
                    if let Some(conflicts) = func.slots_have_verified_conflict(si, p_si) {
                        conflicts
                    } else {
                        let block_overlap = s_min <= p_max && p_min <= s_max;
                        if !block_overlap {
                            false
                        } else if let (Some((sb, sl, sd)), Some((pb, pl, pd))) = (s_intra, p_intra)
                            && sb == pb
                        {
                            // Disjoint verified `[StorageLive, StorageDead]` intervals in the same block!
                            sl <= pd && pl <= sd
                        } else {
                            true
                        }
                    };
                let space_overlap = cand < p_hi && p_lo < cand_end;
                // Distinct lifetimes may still share bytes inside one block.
                // Only the final placement matters for subsequent load folding.
                overlaps |= space_overlap && s_min <= p_max && p_min <= s_max;
                if time_overlap && space_overlap {
                    conflict_end = Some(conflict_end.map_or(p_hi, |prev: u32| prev.max(p_hi)));
                }
            }
            if let Some(next) = conflict_end {
                cand = next;
            } else {
                shared_in_block |= overlaps;
                placed.push((si, s_min, s_max, s_intra, cand, cand_end));
                *local_frame_bytes = (*local_frame_bytes).max(cand_end);
                slot_offsets[si] = -(cand_end as i32);
                break;
            }
        }
    }

    if *local_frame_bytes > 128 && placed.len() > 1 {
        prioritize_locals(
            func,
            slot_offsets,
            &access_count,
            *local_frame_bytes,
            max_local_slot_align,
            compact_pack,
        );
    }

    (max_local_slot_align, shared_in_block)
}

/// Move *groups* of overlapping colored slots together, preserving the
/// alignment and relative address of every member. RA chooses the frame
/// register later: unless RSP is mandatory, require a non-regression in
/// both short-displacement windows. Never grow the frame for locality.
fn prioritize_locals(
    func: &Function,
    offsets: &mut [i32],
    counts: &[u64],
    frame: u32,
    max_align: u32,
    compact_pack: bool,
) {
    struct Group {
        lo: u32,
        hi: u32,
        align: u32,
        heat: u64,
    }
    let mut items = Vec::new();
    for (i, (&disp, slot)) in offsets.iter().zip(&func.slots).enumerate() {
        if disp >= 0 { continue; }
        let hi = disp.unsigned_abs();
        let (align, size) = slot_layout(slot, compact_pack);
        let lo = hi - size;
        items.push((lo, hi, align, i));
    }
    items.sort_unstable();
    let mut groups = Vec::<Group>::new();
    let mut group_of = Vec::with_capacity(items.len());
    for &(lo, hi, align, i) in &items {
        if let Some(g) = groups.last_mut() && lo < g.hi {
            g.hi = g.hi.max(hi);
            g.align = g.align.max(align);
            g.heat += counts[i];
        } else {
            groups.push(Group { lo, hi, align, heat: counts[i] });
        }
        group_of.push(groups.len() - 1);
    }
    if groups.len() < 2 { return; }
    let mut order: Vec<_> = (0..groups.len()).collect();
    order.sort_by_key(|&i| {
        let g = &groups[i];
        (std::cmp::Reverse(g.heat.saturating_mul(64) / u64::from(g.hi - g.lo)), i)
    });
    let top = align_up(frame, max_align.max(16));
    let score = |ends: &[u32]| {
        let mut hits = (0u64, 0u64);
        for (&end, &(_, _, _, i)) in ends.iter().zip(&items) {
            if end <= 128 { hits.0 += counts[i]; }
            if top - end < 128 { hits.1 += counts[i]; }
        }
        hits
    };
    let mut ends: Vec<_> = items.iter().map(|&(_, hi, _, _)| hi).collect();
    let mut best = score(&ends);
    let mut starts = vec![0; groups.len()];
    for _ in 0..2 {
        let mut next = 0u64;
        for &i in &order {
            let g = &groups[i];
            let phase = (u64::from(g.lo).wrapping_sub(next)) % u64::from(g.align);
            starts[i] = next + phase;
            next = starts[i] + u64::from(g.hi - g.lo);
        }
        if next <= u64::from(frame) {
            for ((end, &i), &(_, hi, _, _)) in ends.iter_mut().zip(&group_of).zip(&items) {
                *end = starts[i] as u32 + (hi - groups[i].lo);
            }
            let hits = score(&ends);
            if (max_align > 16 && hits.1 > best.1)
                || (max_align <= 16 && hits != best && hits.0 >= best.0 && hits.1 >= best.1)
            {
                best = hits;
                for (&end, &(_, _, _, i)) in ends.iter().zip(&items) {
                    offsets[i] = -(end as i32);
                }
            }
        }
        order.reverse();
    }
}

/// Merge identical terminating tail blocks (bare `Trap`, identical `Ret`, identical `TailCallDirect`,
/// or identical cold panic blocks) into one canonical block!
pub(super) fn merge_identical_tail_blocks(mfunc: &mut MFunc) {
    if mfunc.blocks.len() < 2 {
        return;
    }
    let mut remap: HashMap<u32, u32> = HashMap::default();
    let mut seen: Vec<(u32, usize)> = Vec::new();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        let prev_falls_through = !matches!(
            mfunc.blocks[bi - 1].insts.last(),
            Some(
                MInst::Jmp { .. }
                    | MInst::Ret { .. }
                    | MInst::Trap
                    | MInst::TailCallDirect { .. }
                    | MInst::JumpTable { .. }
            )
        );
        if prev_falls_through {
            continue;
        }
        let is_self_contained_tail = matches!(
            blk.insts.last(),
            Some(
                MInst::Trap
                    | MInst::Ret { .. }
                    | MInst::TailCallDirect { .. }
                    | MInst::Jmp { .. }
            )
        );
        if !is_self_contained_tail || blk.insts.is_empty() || blk.insts.len() > 8 {
            continue;
        }
        if let Some(&(canon_lbl, _)) = seen
            .iter()
            .find(|&&(_, prev_bi)| mfunc.blocks[prev_bi].insts == blk.insts)
        {
            if blk.label != canon_lbl {
                remap.insert(blk.label, canon_lbl);
            }
        } else {
            seen.push((blk.label, bi));
        }
    }
    if remap.is_empty() {
        return;
    }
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

/// Fast post-ISel dead virtual register elimination across Bank-0 GPR and Bank-1 Float/SIMD ops.
pub(super) fn eliminate_dead_vreg_defs(mfunc: &mut MFunc, pair_loads: &[bool]) {
    let pairs = if !pair_loads.is_empty() && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_pair_load") {
        pair_loads
    } else {
        &[]
    };
    let n = mfunc.vreg_count as usize;
    if n == 0 {
        return;
    }
    let mut used = vec![false; n];
    for _ in 0..3 {
        used.fill(false);
        for blk in &mfunc.blocks {
            for inst in &blk.insts {
                mark_read_vregs(inst, &mut used);
            }
        }
        let mut removed_any = false;
        for blk in &mut mfunc.blocks {
            let before = blk.insts.len();
            blk.insts.retain(|inst| match inst {
                MInst::Load { dst: Reg::Virt(v), bytes: 8, .. }
                    if pairs.get(v.0 as usize) == Some(&true) => used[v.0 as usize],
                _ => match pure_def_vreg(inst) {
                    Some(vr) => used[vr.0 as usize],
                    None => true,
                },
            });
            if blk.insts.len() < before {
                removed_any = true;
            }
        }
        if !removed_any {
            break;
        }
    }
}

pub(super) fn pure_def_vreg(inst: &MInst) -> Option<VReg> {
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::Movsx { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::ShrdCl { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::LeaSymbol { dst, .. } | MInst::LeaTable { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatToIntXmm { dst, .. } => match *dst {
            Reg::Virt(v) => Some(v),
            Reg::Phys(_) => None,
        },
        MInst::ZeroXmm { dst }
        | MInst::ZeroVecWide { dst, .. }
        | MInst::MovToXmm { xmm: dst, .. }
        | MInst::MovHiToXmm { dst, .. }
        | MInst::MovXmm { dst, .. }
        | MInst::MovVecWide { dst, .. }
        | MInst::BroadcastVecWide { dst, .. }
        | MInst::FloatBinOpXmm { dst, .. }
        | MInst::FloatToFloatXmm { dst, .. }
        | MInst::IntToFloatXmm { dst, .. }
        | MInst::FloatUnaryXmm { dst, .. }
        | MInst::Vpternlogq512 {
            dst,
            src3_mem: None,
            ..
        } => match *dst {
            XmmOperand::Virt(v) => Some(v),
            XmmOperand::Phys(_) => None,
        },
        MInst::Simd128Xmm {
            dst, bitmask_dst, ..
        }
        | MInst::SimdWideXmm {
            dst,
            bitmask_dst,
            rhs_mem: None,
            ..
        } => {
            if let Some(d) = bitmask_dst {
                match *d {
                    Reg::Virt(v) => Some(v),
                    Reg::Phys(_) => None,
                }
            } else {
                match *dst {
                    XmmOperand::Virt(v) => Some(v),
                    XmmOperand::Phys(_) => None,
                }
            }
        }
        _ => None,
    }
}

pub(super) fn mark_read_vregs(inst: &MInst, used: &mut [bool]) {
    inst.for_each_use_reg(|r| {
        if let Reg::Virt(v) = r
            && (v.0 as usize) < used.len()
        {
            used[v.0 as usize] = true;
        }
    });
    inst.for_each_use_xmm(|x| {
        if let XmmOperand::Virt(v) = x
            && (v.0 as usize) < used.len()
        {
            used[v.0 as usize] = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{RecordedTypes, SizeAlign};

    #[test]
    fn forwarded_return_needs_no_local_frame_but_addressable_zst_does() {
        use kfrc_cfg_ir::{
            alias::AliasDomain,
            ir::{InstRec, StackSlotDecl},
        };
        let mut types = RecordedTypes::new();
        let unit = types.intern_shape(TypeShape::Unit);
        let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: unit });
        let mut f = Function::new(
            "forwarded",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            unit,
            types,
        );
        let entry = f.new_block();
        f.add_slot(StackSlotDecl {
            size: 128,
            align: 16,
            ty: unit,
            alias: AliasDomain::local(0),
            is_indirect_ret: true,
        });
        let mut offsets = Vec::new();
        let mut bytes = 0;
        assert_eq!(
            assign_colored_slot_offsets(
                &f, &[entry], &HashSet::default(), &mut offsets, &mut bytes, None,
            ),
            (8, false)
        );
        assert_eq!(bytes, 0);

        let dom = AliasDomain::local(1);
        let slot = f.add_slot(StackSlotDecl {
            size: 0,
            align: 64,
            ty: unit,
            alias: dom,
            is_indirect_ret: false,
        });
        f.append_inst(
            entry,
            InstRec::new(Opcode::SlotAddr, dom, slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        );
        assert_eq!(
            assign_colored_slot_offsets(
                &f, &[entry], &HashSet::default(), &mut offsets, &mut bytes, None,
            ),
            (64, false)
        );
        assert_eq!(bytes, 64);
        assert_eq!(offsets[1], -64);
    }

    #[test]
    fn word_scans_start_aligned_and_small_locals_fill_the_gap() {
        use kfrc_cfg_ir::{alias::AliasDomain, ir::{InstRec, StackSlotDecl}};
        for size in [17, 23, 30, 63, 129, 255] {
            let mut types = RecordedTypes::new();
            let unit = types.intern_shape(TypeShape::Unit);
            let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: unit });
            let abi = FunctionAbi { args: vec![], ret: PassMode::Ignore, c_variadic: false };
            let mut f = Function::new("scan", abi, unit, types);
            let b = f.new_block();
            for n in [size, 8 - size % 8] {
                let alias = AliasDomain::local(f.slots.len() as u32);
                let slot = f.add_slot(StackSlotDecl {
                    size: n, align: 1, ty: unit, alias, is_indirect_ret: false,
                });
                f.append_inst(
                    b, InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    ptr, ValueFact::NonNull,
                );
            }
            let mut offsets = Vec::new();
            let mut frame = 0;
            assign_colored_slot_offsets(
                &f, &[b], &HashSet::default(), &mut offsets, &mut frame, None,
            );
            assert_eq!(frame, size.next_multiple_of(8));
            assert_eq!(offsets[0] % 8, 0);
            assert_eq!(offsets[0] + size as i32, offsets[1]);
        }
    }

    #[test]
    fn density_packing_keeps_overlapping_colored_slots_together() {
        let mut types = RecordedTypes::new();
        let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new("packed", FunctionAbi {
            args: vec![], ret: PassMode::Ignore, c_variadic: false,
        }, unit, types);
        let mut add = |size, align| f.add_slot(kfrc_cfg_ir::ir::StackSlotDecl {
            size, align, ty: unit, alias: kfrc_cfg_ir::alias::AliasDomain::NONE,
            is_indirect_ret: false,
        });
        add(256, 16);
        add(32, 16);
        add(8, 8); // alias of an interior subrange of the second slot
        add(320, 16);
        let mut offsets = [-256, -288, -272, -608];
        prioritize_locals(&f, &mut offsets, &[0, 40, 80, 0], 608, 16, true);

        assert!(offsets[1].unsigned_abs() <= 128 || 608 + offsets[1] < 128);
        assert_eq!(offsets[2] - offsets[1], 16);
        let mut groups = [(offsets[0], 256), (offsets[1], 32), (offsets[3], 320)];
        groups.sort();
        assert_eq!(groups[0].0, -608);
        for pair in groups.windows(2) {
            assert!(pair[0].0 + pair[0].1 <= pair[1].0);
        }
        assert!(groups.iter().all(|&(start, size)| start % 16 == 0 && start + size <= 0));
    }
}
