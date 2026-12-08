use super::*;

/// Pass 1.5: Build-in-Place for `Opcode::SimdWide`:
/// If `SimdWide(dst = tmp_slot, lhs, rhs)` is immediately followed (with no intervening
/// memory/side-effecting instructions) by `CopyBytes(final_dst, tmp_slot, 32 | 64)`, and
/// `tmp_slot` is an unescaped local slot with NO other uses anywhere in the function, and
/// `final_dst` is defined before `SimdWide`, rewrite `SimdWide`'s `dst` directly to `final_dst`
/// and eliminate `CopyBytes`! (Safe even if `final_dst == lhs || final_dst == rhs` because
/// VEX/EVEX 3-operand ops read both inputs before writing `dst`!)
pub(super) fn run_simd_wide_build_in_place(func: &mut Function, stats: &mut MemcpyOptStats) {
    if !func.compute_flags().has(FuncFlags::HAS_SIMD) || func.slots.is_empty() {
        return;
    }
    let n_slots = func.slots.len();
    let mut slot_use_count = vec![0u32; n_slots];
    let mut slot_bad = vec![false; n_slots];
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; func.insts.len()];
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some((SlotId(rec.aux), 0)),
                Opcode::Copy => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len()
                        && let Some((sid, off)) = val_slot[rec.a as usize]
                        && let Some(no) = off.checked_add(u64::from(rec.aux))
                    {
                        val_slot[v.index()] = Some((sid, no));
                    }
                }
                _ => {}
            }
        }
    }
    let touch = |v: ValueId,
                 val_slot: &[Option<(SlotId, u64)>],
                 counts: &mut [u32],
                 bad: &mut [bool],
                 is_bad: bool| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some((sid, off)) = val_slot[v.index()]
        {
            counts[sid.index()] = counts[sid.index()].saturating_add(1);
            if is_bad || off != 0 {
                bad[sid.index()] = true;
            }
        }
    };
    for block in &func.blocks {
        match &block.term {
            Terminator::Return(Some(rv)) => touch(*rv, &val_slot, &mut slot_use_count, &mut slot_bad, true),
            Terminator::Branch { cond, .. } => touch(*cond, &val_slot, &mut slot_use_count, &mut slot_bad, true),
            Terminator::Switch { discriminant, .. } => touch(*discriminant, &val_slot, &mut slot_use_count, &mut slot_bad, true),
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                touch(a, &val_slot, &mut slot_use_count, &mut slot_bad, true);
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::SimdWide => {
                    let (_, sop) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
                    let args = func.extra_slice(rec.a, rec.b);
                    if !sop.is_bitmask() && args.len() == 3 {
                        touch(ValueId(args[0]), &val_slot, &mut slot_use_count, &mut slot_bad, false);
                        touch(ValueId(args[1]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                        touch(ValueId(args[2]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                    } else {
                        for &raw in args {
                            touch(ValueId(raw), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        touch(ValueId(args[0]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                        touch(ValueId(args[1]), &val_slot, &mut slot_use_count, &mut slot_bad, false);
                        touch(ValueId(args[2]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        touch(op, &val_slot, &mut slot_use_count, &mut slot_bad, true);
                    });
                }
            }
        }
    }

    // Track instruction positions within each block to verify `final_dst` dominates `SimdWide`.
    let mut def_in_block: HashMap<ValueId, (BlockId, usize)> = HashMap::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, &v) in block.insts.iter().enumerate() {
            def_in_block.insert(v, (BlockId(bi as u32), ii));
        }
    }

    for bi in 0..func.blocks.len() {
        let bb = BlockId(bi as u32);
        let insts = func.blocks[bi].insts.clone();
        for i in 0..insts.len() {
            let sv = insts[i];
            let srec = func.inst(sv);
            if srec.is_dead() || srec.op != Opcode::SimdWide {
                continue;
            }
            let (is_512, sop) = kfrc_cfg_ir::ir::decode_simd_wide(srec.aux);
            if sop.is_bitmask() || srec.b != 3 {
                continue;
            }
            let expected_bytes = if is_512 { 64u64 } else { 32u64 };
            let tmp_v = ValueId(func.extra[srec.a as usize]);
            let Some((tmp_sid, 0)) = val_slot[tmp_v.index()] else {
                continue;
            };
            if slot_bad[tmp_sid.index()] || slot_use_count[tmp_sid.index()] != 2 {
                continue;
            }
            // Scan forward in the same block until the matching `CopyBytes` (only skipping pure
            // non-side-effecting instructions like `Const` / `SlotAddr` / `FieldAddr`).
            for j in (i + 1)..insts.len() {
                let cv = insts[j];
                let crec = func.inst(cv);
                if crec.is_dead() {
                    continue;
                }
                if crec.op == Opcode::CopyBytes {
                    let cargs = func.extra_slice(crec.a, crec.b);
                    if cargs.len() >= 3
                        && const_copy_bytes(func, crec) == Some(expected_bytes)
                        && val_slot[cargs[1] as usize] == Some((tmp_sid, 0))
                    {
                        let final_dst = ValueId(cargs[0]);
                        let defined_after = matches!(
                            def_in_block.get(&final_dst),
                            Some(&(dbb, dpos)) if dbb == bb && dpos >= i
                        );
                        if !defined_after && val_slot[final_dst.index()] != Some((tmp_sid, 0)) {
                            // Rewrite `SimdWide` destination directly to `final_dst`!
                            func.extra[srec.a as usize] = final_dst.0;
                            let new_alias = if !crec.alias.is_none() {
                                crec.alias
                            } else {
                                let da = func.inst(final_dst).alias;
                                if da.is_none() {
                                    AliasDomain::SHARED_UNKNOWN
                                } else {
                                    da
                                }
                            };
                            func.insts[sv.index()].alias = new_alias;
                            func.insts[cv.index()].mark_dead();
                            stats.narrow_or_inplace_copies += 1;
                        }
                    }
                    break;
                }
                if crec.op.has_side_effects() || crec.op == Opcode::Load {
                    break;
                }
            }
        }
    }
}

/// Pass 2: Unified Build-in-Place + Slot Merging + Narrow Copies.
///
/// Tracks every local `StackSlot` across the entire function. If a slot `s`:
/// - Never escapes (no `Escape`, never stored as a value, never passed to calls/edges/returns,
///   never dynamically indexed via `IndexAddr`, never read by any `Load`),
/// - Is written ONLY by constant-offset `Store`s in ONE single block `bb`,
/// - Is read ONLY by ONE `CopyBytes(dst, s + 0, N)` in that SAME block `bb` AFTER all its `Store`s,
/// - And `dst` is NOT derived from `s`,
/// - And there are `<= 8` `Store`s to `s` (or total written bytes `< N` and `<= 16` stores),
/// then replaces `CopyBytes(dst, s, N)` right in place with direct `Store(dst + off, val)`
/// for each store whose byte range lies within `[0, N)`, and marks the original `Store`s to `s`
/// and `CopyBytes` dead!
pub(super) fn run_narrow_and_inplace_copies(func: &mut Function, stats: &mut MemcpyOptStats) {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }

    #[derive(Clone, Debug)]
    struct SlotStore {
        inst: ValueId,
        offset: u64,
        size: u64,
        val: ValueId,
    }

    #[derive(Clone, Default)]
    struct SlotSummary {
        ineligible: bool,
        write_block: Option<BlockId>,
        stores: Vec<SlotStore>,
        copy_read: Option<(BlockId, usize, ValueId, ValueId, u64)>, // (bb, inst_pos, copy_v, dst_v, bytes)
        seen_copy_read: bool,
    }

    // 1. Identify all ValueIds derived purely from each SlotId (plus constant offset).
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; func.insts.len()];
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    val_slot[v.index()] = Some((SlotId(rec.aux), 0));
                }
                Opcode::Copy => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len()
                        && let Some((sid, base_off)) = val_slot[rec.a as usize]
                        && let Some(new_off) = base_off.checked_add(u64::from(rec.aux))
                    {
                        val_slot[v.index()] = Some((sid, new_off));
                    }
                }
                _ => {}
            }
        }
    }

    let mut info = vec![SlotSummary::default(); n_slots];
    let mark_inelig = |v: ValueId, val_slot: &[Option<(SlotId, u64)>], info: &mut [SlotSummary]| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some((sid, _)) = val_slot[v.index()]
        {
            info[sid.index()].ineligible = true;
        }
    };

    // 2. Scan every block & terminator globally to enforce airtight soundness invariants.
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        // Any slot pointer flowing into a terminator (Return / edge args) is ineligible.
        match &block.term {
            Terminator::Return(Some(rv)) => mark_inelig(*rv, &val_slot, &mut info),
            Terminator::Branch { cond, .. } => mark_inelig(*cond, &val_slot, &mut info),
            Terminator::Switch { discriminant, .. } => {
                mark_inelig(*discriminant, &val_slot, &mut info)
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                mark_inelig(a, &val_slot, &mut info);
            }
        });

        for (ii, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::Store => {
                    // Storing the slot's ADDRESS as a value escapes it!
                    mark_inelig(ValueId(rec.b), &val_slot, &mut info);
                    if let Some((sid, base_off)) = val_slot[rec.a as usize] {
                        let ss = &mut info[sid.index()];
                        if ss.seen_copy_read {
                            // Write AFTER the CopyBytes in the same block -> ineligible!
                            ss.ineligible = true;
                        } else if ss.write_block.is_some_and(|wb| wb != bb) {
                            // Written in multiple blocks -> ineligible!
                            ss.ineligible = true;
                        } else if let (Some(off), Some(sz)) = (
                            base_off.checked_add(u64::from(rec.aux)),
                            func.types.size_align(func.ty(ValueId(rec.b))).map(|sa| sa.size),
                        ) && matches!(sz, 1 | 2 | 4 | 8)
                        {
                            ss.write_block = Some(bb);
                            ss.stores.push(SlotStore {
                                inst: v,
                                offset: off,
                                size: sz,
                                val: ValueId(rec.b),
                            });
                        } else {
                            ss.ineligible = true;
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        // Writing to a slot via CopyBytes makes it ineligible for pure-store replay.
                        mark_inelig(dst_v, &val_slot, &mut info);
                        mark_inelig(ValueId(args[2]), &val_slot, &mut info);
                        if let Some((sid, src_off)) = val_slot[src_v.index()] {
                            let ss = &mut info[sid.index()];
                            let dst_same_slot = val_slot[dst_v.index()]
                                .is_some_and(|(dsid, _)| dsid == sid);
                            if src_off != 0
                                || ss.seen_copy_read
                                || dst_same_slot
                                || ss.write_block != Some(bb)
                            {
                                ss.ineligible = true;
                            } else if let Some(total_bytes) = const_copy_bytes(func, rec)
                                && total_bytes > 0
                            {
                                ss.seen_copy_read = true;
                                ss.copy_read = Some((bb, ii, v, dst_v, total_bytes));
                            } else {
                                ss.ineligible = true;
                            }
                        }
                    } else {
                        for &raw in args {
                            mark_inelig(ValueId(raw), &val_slot, &mut info);
                        }
                    }
                }
                _ => {
                    // Any Load, IndexAddr, Call, Escape, BinOp, MakeAggregate, etc. using a slot
                    // pointer makes that slot ineligible.
                    func.for_each_operand(v, |op| {
                        mark_inelig(op, &val_slot, &mut info);
                    });
                }
            }
        }
    }

    // 3. Collect eligible transformations grouped by block.
    let mut rewrites_by_block: HashMap<BlockId, Vec<(ValueId, ValueId, Vec<SlotStore>)>> =
        HashMap::default();
    let mut dead_stores: HashSet<ValueId> = HashSet::default();

    for ss in &info {
        if ss.ineligible || ss.stores.is_empty() {
            continue;
        }
        let Some((bb, _pos, copy_v, dst_v, total_bytes)) = ss.copy_read else {
            continue;
        };
        // Reject any store that partially straddles the copy boundary `total_bytes`.
        let straddles = ss
            .stores
            .iter()
            .any(|st| st.offset < total_bytes && st.offset + st.size > total_bytes);
        if straddles {
            continue;
        }
        let in_range: Vec<SlotStore> = ss
            .stores
            .iter()
            .filter(|st| st.offset + st.size <= total_bytes)
            .cloned()
            .collect();
        let written_bytes: u64 = in_range.iter().map(|s| s.size).sum();
        // Profitability: always rewrite if <= 8 scalar stores (eliminates tmp slot + memcpy!),
        // or if narrow copy saves substantial bytes (`written_bytes < total_bytes` and <= 16 stores).
        let profitable = in_range.len() <= 8
            || (written_bytes < total_bytes && in_range.len() <= 16 && total_bytes >= 32);
        if !profitable {
            continue;
        }
        for st in &ss.stores {
            dead_stores.insert(st.inst);
        }
        rewrites_by_block
            .entry(bb)
            .or_default()
            .push((copy_v, dst_v, in_range));
    }

    if rewrites_by_block.is_empty() {
        return;
    }

    let unit_ty = func
        .types
        .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));

    // 4. Apply rewrites in deterministic block order: replace `CopyBytes` with direct
    //    `Store(dst + off, val)` at the exact `CopyBytes` position, and delete dead writes.
    let mut sorted_rewrites: Vec<_> = rewrites_by_block.into_iter().collect();
    sorted_rewrites.sort_by_key(|(bb, _)| bb.0);
    for (bb, rewrites) in sorted_rewrites {
        let mut by_copy: HashMap<ValueId, (ValueId, Vec<SlotStore>)> = HashMap::default();
        for (cv, dv, stores) in rewrites {
            by_copy.insert(cv, (dv, stores));
        }
        let old_insts = func.blocks[bb.index()].insts.clone();
        let mut new_insts = Vec::with_capacity(old_insts.len() + 8);
        for v in old_insts {
            if dead_stores.contains(&v) {
                func.insts[v.index()].mark_dead();
                stats.dead_slot_writes_removed += 1;
                continue;
            }
            if let Some((dst_v, stores)) = by_copy.remove(&v) {
                let copy_alias = {
                    let ca = func.inst(v).alias;
                    if !ca.is_none() {
                        ca
                    } else {
                        let da = func.inst(dst_v).alias;
                        if da.is_none() {
                            AliasDomain::SHARED_UNKNOWN
                        } else {
                            da
                        }
                    }
                };
                // Validate all byte offsets BEFORE marking the source CopyBytes dead so we
                // never drop replacement stores on offset overflow.
                if stores.iter().any(|st| u32::try_from(st.offset).is_err()) {
                    continue;
                }
                func.insts[v.index()].mark_dead();
                for st in stores {
                    let off_u32 = st.offset as u32;
                    // Store directly at `dst_v + off_u32` (no FieldAddr needed for small offsets,
                    // or use `Store`'s built-in `aux` byte offset!).
                    let sv = func.alloc_inst(
                        InstRec::new(Opcode::Store, copy_alias, off_u32, dst_v.0, st.val.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                    new_insts.push(sv);
                }
                stats.narrow_or_inplace_copies += 1;
                continue;
            }
            new_insts.push(v);
        }
        func.blocks[bb.index()].insts = new_insts;
    }
}

/// Pass 3: `sret` NRVO (Multi-Block Return-Slot Copy Elision).
///
/// When a function returns indirectly via `sret` (`param_values[0]`, `PassMode::Indirect`)
/// and constructs the return value in a local stack slot `tmp` (across 1 or more blocks,
/// even via helper calls writing `&mut tmp`) followed by the function's ONLY write to `sret`:
/// `CopyBytes(sret + 0, tmp + 0, N)` (`N == tmp.size`), redirect every `SlotAddr(tmp)` directly
/// to `Copy(sret)` (updating `AliasDomain::local(tmp)` -> `AliasDomain::unique(0)`), kill the
/// `CopyBytes`, and zero `func.slots[tmp].size`!
pub(super) fn run_sret_nrvo(func: &mut Function, stats: &mut MemcpyOptStats) {
    if func.abi.ret != kfrc_body::PassMode::Indirect || func.param_values.is_empty() {
        return;
    }
    let sret_p = func.param_values[0];
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }

    let mut sret_off: Vec<Option<u64>> = vec![None; func.insts.len()];
    let mut slot_off: Vec<Option<(usize, u64)>> = vec![None; func.insts.len()];
    sret_off[sret_p.index()] = Some(0);
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        slot_off[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => {
                    if (rec.a as usize) < sret_off.len() {
                        sret_off[v.index()] = sret_off[rec.a as usize];
                        slot_off[v.index()] = slot_off[rec.a as usize];
                    }
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if (rec.a as usize) < sret_off.len() {
                        sret_off[v.index()] = sret_off[rec.a as usize];
                        slot_off[v.index()] = slot_off[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < sret_off.len() {
                        if let Some(o) = sret_off[rec.a as usize] {
                            sret_off[v.index()] = o.checked_add(u64::from(rec.aux));
                        }
                        if let Some((si, o)) = slot_off[rec.a as usize]
                            && let Some(no) = o.checked_add(u64::from(rec.aux))
                        {
                            slot_off[v.index()] = Some((si, no));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut sret_other_use = false;
    let mut nrvo_cand: Option<(usize, ValueId, BlockId)> = None;
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                if a.index() < sret_off.len() && sret_off[a.index()].is_some() {
                    sret_other_use = true;
                }
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        if sret_off[src_v.index()].is_some() {
                            sret_other_use = true;
                        }
                        if let Some(doff) = sret_off[dst_v.index()] {
                            if doff == 0
                                && nrvo_cand.is_none()
                                && let Some((si, soff)) = slot_off[src_v.index()]
                                && soff == 0
                                && !func.slots[si].is_indirect_ret
                                && func.slots[si].size >= 16
                                && const_copy_bytes(func, rec)
                                    == Some(u64::from(func.slots[si].size))
                            {
                                nrvo_cand = Some((si, v, bb));
                            } else {
                                sret_other_use = true;
                            }
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < sret_off.len()
                            && sret_off[op.index()].is_some()
                        {
                            sret_other_use = true;
                        }
                    });
                }
            }
        }
    }
    if sret_other_use {
        return;
    }
    let Some((target_si, copy_v, copy_bb)) = nrvo_cand else {
        return;
    };
    if !matches!(func.blocks[copy_bb.index()].term, Terminator::Return(_)) {
        return;
    }
    let copy_pos = func.blocks[copy_bb.index()]
        .insts
        .iter()
        .position(|&x| x == copy_v)
        .unwrap_or(0);
    for &v in &func.blocks[copy_bb.index()].insts[copy_pos + 1..] {
        let rec = func.inst(v);
        if rec.is_dead() {
            continue;
        }
        let mut touches_si = false;
        func.for_each_operand(v, |op| {
            if op.is_valid()
                && op.index() < slot_off.len()
                && slot_off[op.index()].is_some_and(|(s, _)| s == target_si)
            {
                touches_si = true;
            }
        });
        if touches_si {
            return;
        }
    }

    let old_dom = func.slots[target_si].alias;
    let new_dom = AliasDomain::unique(0);
    func.insts[copy_v.index()].mark_dead();
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = &mut func.insts[v.index()];
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::SlotAddr && rec.aux as usize == target_si {
                *rec = InstRec::new(Opcode::Copy, new_dom, 0, sret_p.0, 0);
                func.facts[v.index()] = ValueFact::NonNull;
            } else if rec.alias == old_dom {
                rec.alias = new_dom;
            }
        }
    }
    func.slots[target_si].size = 0;
    stats.narrow_or_inplace_copies += 1;
}

/// Stage 1/2 (Blueprint §4.3 ②): Straight-line full-overwrite Dead Store Elimination (DSE).
///
/// Within each basic block, removes an earlier `Store` to `(base_ptr, [off1, off1 + len1))`
/// when a subsequent `Store` to the exact same `base_ptr` completely covers `[off1, off1 + len1)`
/// with no intervening aliasing `Load`, `Call`, `Fence`, atomic, or trapping observation point
/// (unescaped `Local` slots remain safe across traps/bounds checks).
pub fn run_straight_line_overwrite_dse(func: &mut Function) -> u32 {
    struct PendingStore {
        inst_v: ValueId,
        base_ptr: ValueId,
        off: u64,
        len: u64,
        alias: AliasDomain,
    }

    let trace_base_off = |f: &Function, mut v: ValueId| -> Option<(ValueId, u64)> {
        let mut off = 0u64;
        for _ in 0..8 {
            if !v.is_valid() || v.index() >= f.insts.len() {
                break;
            }
            let r = f.inst(v);
            match r.op {
                Opcode::Copy => v = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    v = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    off = off.checked_add(u64::from(r.aux))?;
                    v = ValueId(r.a);
                }
                Opcode::IndexAddr => {
                    let idx_v = ValueId(r.b);
                    let k = match f.fact(idx_v) {
                        ValueFact::Const(c) => c,
                        _ => {
                            let ir = f.inst(idx_v);
                            if ir.op == Opcode::Const
                                && let ConstData::Scalar(c) = f.consts[ir.aux as usize]
                            {
                                c as u64
                            } else {
                                break;
                            }
                        }
                    };
                    let delta = k.checked_mul(u64::from(r.aux))?;
                    off = off.checked_add(delta)?;
                    v = ValueId(r.a);
                }
                _ => break,
            }
        }
        Some((v, off))
    };

    let mut removed = 0u32;
    let mut pending: Vec<PendingStore> = Vec::with_capacity(16);

    for bi in 0..func.blocks.len() {
        let insts = &func.blocks[bi].insts;
        let mut store_cnt = 0u32;
        for &v in insts {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::Store {
                store_cnt += 1;
                if store_cnt >= 2 {
                    break;
                }
            }
        }
        if store_cnt < 2 {
            continue;
        }
        let escape_out = func.blocks[bi].escape_out;
        pending.clear();
        let mut dead_stores: Vec<ValueId> = Vec::new();

        for &v in insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Store => {
                    let val_v = ValueId(rec.b);
                    let w = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(val_v)));
                    if w > 0
                        && let Some((base_ptr, base_off)) = trace_base_off(func, ValueId(rec.a))
                        && let Some(total_off) = base_off.checked_add(u64::from(rec.aux))
                        && let Some(end_off) = total_off.checked_add(w)
                    {
                        pending.retain(|ps| {
                            if ps.base_ptr == base_ptr
                                && total_off <= ps.off
                                && end_off >= ps.off.saturating_add(ps.len)
                            {
                                dead_stores.push(ps.inst_v);
                                false
                            } else {
                                true
                            }
                        });
                        if pending.len() >= 32 {
                            pending.remove(0);
                        }
                        pending.push(PendingStore {
                            inst_v: v,
                            base_ptr,
                            off: total_off,
                            len: w,
                            alias: rec.alias,
                        });
                    }
                }
                Opcode::Load => {
                    if pending.is_empty() {
                        continue;
                    }
                    let ld_w = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(v)));
                    let ld_loc = trace_base_off(func, ValueId(rec.a))
                        .and_then(|(bp, bo)| bo.checked_add(u64::from(rec.aux)).map(|o| (bp, o)));
                    pending.retain(|ps| {
                        if !write_may_clobber_read(ps.alias, rec.alias, escape_out) {
                            return true;
                        }
                        if ld_w > 0
                            && let Some((ld_bp, ld_off)) = ld_loc
                            && ld_bp == ps.base_ptr
                        {
                            let ps_end = ps.off.saturating_add(ps.len);
                            let ld_end = ld_off.saturating_add(ld_w);
                            if ps_end <= ld_off || ld_end <= ps.off {
                                return true;
                            }
                        }
                        false
                    });
                }
                Opcode::BoundsCheck => {
                    // Traps may unwind: only unescaped local stack slots are unobserved on unwind.
                    pending.retain(|ps| ps.alias.is_local() && !ps.alias.is_escaped(escape_out));
                }
                Opcode::BinOp if decode_binop(rec.aux).may_trap() => {
                    pending.retain(|ps| ps.alias.is_local() && !ps.alias.is_escaped(escape_out));
                }
                Opcode::Const
                | Opcode::Copy
                | Opcode::SymbolAddr
                | Opcode::TlsAddr
                | Opcode::SlotAddr
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::BinOp
                | Opcode::UnaryOp
                | Opcode::CheckedBinOp
                | Opcode::IntIntrinsic
                | Opcode::Cast
                | Opcode::Select
                | Opcode::MakeAggregate
                | Opcode::MakeVariant
                | Opcode::Field
                | Opcode::Discriminant
                | Opcode::SliceLen
                | Opcode::PackWords
                | Opcode::ExtractWord
                | Opcode::Simd128
                | Opcode::Assume
                | Opcode::Escape => {}
                _ => {
                    // `Call`, `CallIndirect`, `CopyBytes`, `Fence`, `Atomic*`, `HeapFree`, `SimdWide`
                    pending.clear();
                }
            }
        }
        for dv in dead_stores {
            func.insts[dv.index()].mark_dead();
            removed += 1;
        }
    }

    if removed > 0 {
        func.recompute_uses();
    }
    removed
}
