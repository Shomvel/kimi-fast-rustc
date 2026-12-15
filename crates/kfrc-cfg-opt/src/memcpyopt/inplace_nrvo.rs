use super::*;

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

    #[derive(Clone, Debug)]
    struct SlotSubCopy {
        inst: ValueId,
        pos: usize,
        offset: u64,
        len: u64,
        src: ValueId,
        len_v: ValueId,
        align: u32,
        src_dom: AliasDomain,
    }

    #[derive(Clone, Default)]
    struct SlotSummary {
        ineligible: bool,
        write_block: Option<BlockId>,
        stores: Vec<SlotStore>,
        sub_copies: Vec<SlotSubCopy>,
        copy_read: Option<(BlockId, usize, ValueId, ValueId, u64)>, // (bb, inst_pos, copy_v, dst_v, bytes)
        seen_copy_read: bool,
    }

    let allow_pair = !kfrc_cfg_ir::PassEnv::get().is_disabled("inplace_pair");
    let allow_subcopy = !kfrc_cfg_ir::PassEnv::get().is_disabled("inplace_subcopy_merge");
    let allow_alloc_subcopy = allow_subcopy
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("alloc_inplace_subcopy");
    let max_subcopies: usize = if allow_alloc_subcopy { 2 } else { 1 };

    let trace_alloc_root = |f: &Function, mut v: ValueId| -> Option<ValueId> {
        for _ in 0..8 {
            if !v.is_valid() || v.index() >= f.num_insts() {
                return None;
            }
            let r = f.inst(v);
            match r.op {
                Opcode::Copy | Opcode::FieldAddr => v = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    v = ValueId(r.a);
                }
                _ if crate::is_allocation(f, v) => return Some(v),
                _ => return None,
            }
        }
        None
    };

    // 1. Identify all ValueIds derived purely from each SlotId (plus constant offset).
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; func.num_insts()];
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
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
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
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::StorageLive | Opcode::StorageDead => {
                    // A lifetime boundary between the first write and the
                    // snapshot can discard the very bytes being forwarded.
                    let ss = &mut info[rec.aux as usize];
                    if ss.write_block == Some(bb) && !ss.seen_copy_read {
                        ss.ineligible = true;
                    }
                }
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
                        ) && off.checked_add(sz).is_some_and(|end| end <= u64::from(func.slots[sid.index()].size))
                            && (matches!(sz, 1 | 2 | 4 | 8)
                            || (allow_pair && sz == 16 && return_place::pair_snapshot(func, ValueId(rec.b)))
                            || (func.vec_width_bits(func.ty(ValueId(rec.b))).is_some()
                                && matches!(sz, 16 | 32 | 64)))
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
                        let len_v = ValueId(args[2]);
                        mark_inelig(len_v, &val_slot, &mut info);
                        let mut handled_dst_subcopy = false;
                        if allow_subcopy
                            && let Some((dsid, doff)) = val_slot[dst_v.index()]
                        {
                            let dss = &mut info[dsid.index()];
                            let src_same_slot = val_slot[src_v.index()]
                                .is_some_and(|(ssid, _)| ssid == dsid);
                            if !dss.seen_copy_read
                                && dss.sub_copies.len() < max_subcopies
                                && !src_same_slot
                                && dss.write_block.is_none_or(|wb| wb == bb)
                                && let Some(sub_len) = const_copy_bytes(func, rec)
                                && sub_len > 0
                            {
                                let raw_src_dom = func.ptr_access_alias(src_v);
                                let src_dom = if raw_src_dom.is_none() {
                                    AliasDomain::SHARED_UNKNOWN
                                } else {
                                    raw_src_dom
                                };
                                dss.write_block = Some(bb);
                                dss.sub_copies.push(SlotSubCopy {
                                    inst: v,
                                    pos: ii,
                                    offset: doff,
                                    len: sub_len,
                                    src: src_v,
                                    len_v,
                                    align: rec.aux,
                                    src_dom,
                                });
                                handled_dst_subcopy = true;
                            }
                        }
                        if !handled_dst_subcopy {
                            // Writing to a slot via unhandled CopyBytes makes it ineligible.
                            mark_inelig(dst_v, &val_slot, &mut info);
                        }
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
                                && total_bytes <= u64::from(func.slots[sid.index()].size)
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
    // Soundness: never rewrite both the source slot and destination slot of a chained copy
    // (`slot1 -> slot2 -> slot3`) in the same pass — otherwise deleting `slot1`'s stores while
    // replaying `CopyBytes(slot3, slot1)` reads uninitialized bytes!
    #[allow(clippy::type_complexity)]
    let mut rewrites_by_block: HashMap<
        BlockId,
        Vec<(ValueId, ValueId, Vec<SlotSubCopy>, Vec<SlotStore>)>,
    > = HashMap::default();
    let mut dead_stores: HashSet<ValueId> = HashSet::default();
    let mut rewritten_slots: HashSet<SlotId> = HashSet::default();
    let mut subcopy_src_slots: HashSet<SlotId> = HashSet::default();

    // Pass 3a: pure-store slots first (no sub_copies); Pass 3b: slots with 1..=2 sub_copies only
    // when neither their sub_copy source slots nor their own slot conflict with another rewrite.
    for pass in 0..2u8 {
        for (si, ss) in info.iter().enumerate() {
            let sid = SlotId(si as u32);
            if ss.ineligible || (ss.stores.is_empty() && ss.sub_copies.is_empty()) {
                continue;
            }
            if (pass == 0) != ss.sub_copies.is_empty() {
                continue;
            }
            if rewritten_slots.contains(&sid) || subcopy_src_slots.contains(&sid) {
                continue;
            }
            let Some((bb, pos, copy_v, dst_v, total_bytes)) = ss.copy_read else {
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
            let mut valid_sub_copies: Vec<SlotSubCopy> = Vec::with_capacity(ss.sub_copies.len());
            if !ss.sub_copies.is_empty() {
                let dst_dom = {
                    let ca = func.inst(copy_v).alias;
                    if !ca.is_none() {
                        ca
                    } else {
                        func.ptr_access_alias(dst_v)
                    }
                };
                let dst_slot = val_slot[dst_v.index()];
                if let Some((ds_id, _)) = dst_slot
                    && rewritten_slots.contains(&ds_id)
                {
                    continue;
                }
                let blk_insts = &func.blocks[bb.index()].insts;
                let fresh_alloc_pos = if allow_alloc_subcopy {
                    trace_alloc_root(func, dst_v)
                        .and_then(|av| blk_insts[..pos].iter().position(|&iv| iv == av))
                } else {
                    None
                };
                let esc = func.blocks[bb.index()].escape_out;
                let mut all_sub_ok = true;
                for (sci, sc) in ss.sub_copies.iter().enumerate() {
                    // Sub-copy must lie completely inside `[0, total_bytes)`, be disjoint from all
                    // scalar stores and other sub-copies to `s`, be provably disjoint from `dst_v`,
                    // not read a slot that is itself being rewritten in this pass, and not be
                    // clobbered or StorageDead between `sc.pos` and `pos`.
                    let sc_end = match sc.offset.checked_add(sc.len) {
                        Some(e) if e <= total_bytes => e,
                        _ => {
                            all_sub_ok = false;
                            break;
                        }
                    };
                    if u32::try_from(sc.offset).is_err() {
                        all_sub_ok = false;
                        break;
                    }
                    let overlaps_store = ss.stores.iter().any(|st| {
                        let st_end = st.offset.saturating_add(st.size);
                        st.offset < sc_end && sc.offset < st_end
                    });
                    if overlaps_store {
                        all_sub_ok = false;
                        break;
                    }
                    let overlaps_other_sub = ss.sub_copies[..sci].iter().any(|prev| {
                        let p_end = prev.offset.saturating_add(prev.len);
                        prev.offset < sc_end && sc.offset < p_end
                    });
                    if overlaps_other_sub {
                        all_sub_ok = false;
                        break;
                    }
                    let src_slot = val_slot[sc.src.index()];
                    if let Some((ss_id, _)) = src_slot
                        && rewritten_slots.contains(&ss_id)
                    {
                        all_sub_ok = false;
                        break;
                    }
                    let fresh_alloc_after_sc = fresh_alloc_pos.is_some_and(|ap| ap > sc.pos);
                    let disjoint_dst_src = fresh_alloc_after_sc
                        || match (dst_slot, src_slot) {
                            (Some((ds, _)), Some((ss_id, _))) => ds != ss_id,
                            _ => {
                                !dst_dom.is_none()
                                    && !sc.src_dom.is_none()
                                    && !dst_dom.is_shared_unknown()
                                    && !sc.src_dom.is_shared_unknown()
                                    && !write_may_clobber_read(dst_dom, sc.src_dom, esc)
                            }
                        };
                    if !disjoint_dst_src {
                        all_sub_ok = false;
                        break;
                    }
                    let mut clobbered = false;
                    for &mid_v in &blk_insts[sc.pos + 1..pos] {
                        let mr = func.inst(mid_v);
                        if mr.is_dead() {
                            continue;
                        }
                        match mr.op {
                            Opcode::StorageDead => {
                                if let Some((ss_id, _)) = src_slot
                                    && mr.aux == ss_id.0
                                {
                                    clobbered = true;
                                    break;
                                }
                            }
                            Opcode::Store => {
                                let w_slot = val_slot[mr.a as usize];
                                let raw_w = if mr.alias.is_none() {
                                    func.ptr_access_alias(ValueId(mr.a))
                                } else {
                                    mr.alias
                                };
                                let w_dom = if raw_w.is_none() {
                                    AliasDomain::SHARED_UNKNOWN
                                } else {
                                    raw_w
                                };
                                let same_or_unknown = match (w_slot, src_slot) {
                                    (Some((ws, _)), Some((ss_id, _))) => ws == ss_id,
                                    (Some((ws, _)), None)
                                        if ws == sid
                                            || !func.slots[ws.index()].alias.is_escaped(esc) =>
                                    {
                                        false
                                    }
                                    _ => {
                                        w_dom.is_shared_unknown()
                                            || sc.src_dom.is_shared_unknown()
                                            || write_may_clobber_read(w_dom, sc.src_dom, esc)
                                    }
                                };
                                if same_or_unknown {
                                    clobbered = true;
                                    break;
                                }
                            }
                            Opcode::CopyBytes => {
                                let margs = func.extra_slice(mr.a, mr.b);
                                let w_slot = margs.first().and_then(|&a| val_slot[a as usize]);
                                let raw_w = if mr.alias.is_none() {
                                    margs
                                        .first()
                                        .map_or(AliasDomain::SHARED_UNKNOWN, |&a| {
                                            func.ptr_access_alias(ValueId(a))
                                        })
                                } else {
                                    mr.alias
                                };
                                let w_dom = if raw_w.is_none() {
                                    AliasDomain::SHARED_UNKNOWN
                                } else {
                                    raw_w
                                };
                                let same_or_unknown = match (w_slot, src_slot) {
                                    (Some((ws, _)), Some((ss_id, _))) => ws == ss_id,
                                    (Some((ws, _)), None)
                                        if ws == sid
                                            || !func.slots[ws.index()].alias.is_escaped(esc) =>
                                    {
                                        false
                                    }
                                    _ => {
                                        w_dom.is_shared_unknown()
                                            || sc.src_dom.is_shared_unknown()
                                            || write_may_clobber_read(w_dom, sc.src_dom, esc)
                                    }
                                };
                                if same_or_unknown {
                                    clobbered = true;
                                    break;
                                }
                            }
                            Opcode::HeapAlloc => {}
                            Opcode::Call
                                if allow_alloc_subcopy && crate::is_allocation(func, mid_v) =>
                            {
                                // A recognized allocator call cannot
                                // mutate `sc.src` unless `src_slot` was passed as an operand.
                                if let Some((ss_id, _)) = src_slot {
                                    let mut passed = false;
                                    func.for_each_operand(mid_v, |op| {
                                        if val_slot
                                            .get(op.index())
                                            .and_then(|x| *x)
                                            .is_some_and(|(s, _)| s == ss_id)
                                        {
                                            passed = true;
                                        }
                                    });
                                    if passed {
                                        clobbered = true;
                                        break;
                                    }
                                }
                            }
                            Opcode::Call
                            | Opcode::CallIndirect
                            | Opcode::InlineAsm
                            | Opcode::HeapFree => {
                                clobbered = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    if clobbered {
                        all_sub_ok = false;
                        break;
                    }
                    valid_sub_copies.push(sc.clone());
                }
                if !all_sub_ok {
                    continue;
                }
            }
            let in_range: Vec<SlotStore> = ss
                .stores
                .iter()
                .filter(|st| st.offset + st.size <= total_bytes)
                .cloned()
                .collect();
            let written_bytes: u64 = in_range.iter().map(|s| s.size).sum::<u64>()
                + valid_sub_copies.iter().map(|sc| sc.len).sum::<u64>();
            // Profitability: always rewrite if <= 8 scalar stores (+ optional 1..=2 sub-copies,
            // eliminating tmp slot + outer memcpy!), or if narrow copy saves substantial bytes.
            let profitable = in_range.len() <= 8
                || (written_bytes < total_bytes && in_range.len() <= 16 && total_bytes >= 32)
                || (valid_sub_copies.is_empty()
                    && in_range.len() == ss.stores.len()
                    && written_bytes == total_bytes
                    && val_slot[dst_v.index()].is_some_and(|(slot, offset)| {
                        offset.checked_add(total_bytes).is_some_and(|end| {
                            end <= u64::from(func.slots[slot.index()].size)
                        })
                    })
                    // A contiguous sequence of stores that initializes every byte
                    // immediately before a stack copy already pays for exactly the
                    // same stores. Retargeting them costs no extra instructions or
                    // live ranges across other user computations.
                    && in_range.iter().try_fold(0u64, |end, st| {
                        (end == st.offset).then_some(end + st.size)
                    }) == Some(total_bytes)
                    && func.blocks[bb.index()].insts[..pos]
                        .iter()
                        .rev()
                        .copied()
                        .filter(|&v| {
                            let r = func.inst(v);
                            !r.is_dead() && !matches!(r.op, Opcode::Const | Opcode::SlotAddr)
                        })
                        .take(in_range.len())
                        .eq(in_range.iter().rev().map(|st| st.inst)));
            if !profitable {
                continue;
            }
            rewritten_slots.insert(sid);
            for sc in &valid_sub_copies {
                if let Some((ss_id, _)) = val_slot[sc.src.index()] {
                    subcopy_src_slots.insert(ss_id);
                }
            }
            for st in &ss.stores {
                dead_stores.insert(st.inst);
            }
            for sc in &valid_sub_copies {
                dead_stores.insert(sc.inst);
            }
            rewrites_by_block
                .entry(bb)
                .or_default()
                .push((copy_v, dst_v, valid_sub_copies, in_range));
        }
    }

    if rewrites_by_block.is_empty() {
        return;
    }

    let unit_ty = func
        .types
        .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let ptr_u8_ty = func.types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: kfrc_body::Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 4. Apply rewrites in deterministic block order: replace `CopyBytes` with direct
    //    `CopyBytes(dst + sub_off, inner_src, sub_len)` + `Store(dst + off, val)` at the exact
    //    `CopyBytes` position, and delete dead writes.
    let mut sorted_rewrites: Vec<_> = rewrites_by_block.into_iter().collect();
    sorted_rewrites.sort_by_key(|(bb, _)| bb.0);
    for (bb, rewrites) in sorted_rewrites {
        #[allow(clippy::type_complexity)]
        let mut by_copy: HashMap<ValueId, (ValueId, Vec<SlotSubCopy>, Vec<SlotStore>)> =
            HashMap::default();
        for (cv, dv, sc, stores) in rewrites {
            by_copy.insert(cv, (dv, sc, stores));
        }
        let old_insts = func.blocks[bb.index()].insts.clone();
        let mut new_insts = Vec::with_capacity(old_insts.len() + 8);
        for v in old_insts {
            if dead_stores.contains(&v) {
                func.insts_mut()[v.index()].mark_dead();
                stats.dead_slot_writes_removed += 1;
                continue;
            }
            if let Some((dst_v, sub_copies, stores)) = by_copy.remove(&v) {
                let copy_alias = {
                    let ca = func.inst(v).alias;
                    if !ca.is_none() {
                        ca
                    } else {
                        func.ptr_access_alias(dst_v)
                    }
                };
                // Validate all byte offsets BEFORE marking the source CopyBytes dead so we
                // never drop replacement stores on offset overflow.
                if stores.iter().any(|st| u32::try_from(st.offset).is_err()) {
                    new_insts.push(v);
                    continue;
                }
                func.insts_mut()[v.index()].mark_dead();
                for sc in sub_copies {
                    let sub_dst = if sc.offset == 0 {
                        dst_v
                    } else {
                        let fa = func.alloc_inst(
                            InstRec::new(
                                Opcode::FieldAddr,
                                copy_alias,
                                sc.offset as u32,
                                dst_v.0,
                                0,
                            ),
                            ptr_u8_ty,
                            ValueFact::NonNull,
                        );
                        new_insts.push(fa);
                        fa
                    };
                    let (ea, eb) = func.push_extra(&[sub_dst.0, sc.src.0, sc.len_v.0]);
                    let cv = func.alloc_inst(
                        InstRec::new(Opcode::CopyBytes, copy_alias, sc.align, ea, eb),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                    new_insts.push(cv);
                }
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
    let nrvo_fix = !kfrc_cfg_ir::PassEnv::get().is_disabled("sret_nrvo_fix");
    let (sret_size, sret_align) = if nrvo_fix {
        let Some(sz) = kfrc_cfg_ir::abi::sret_return_size(func) else {
            return;
        };
        let al = match func.types.shape(func.return_ty) {
            TypeShape::PlaceAddress { pointee } => {
                func.types.size_align(*pointee).map_or(1, |sa| sa.align)
            }
            _ => func.types.size_align(func.return_ty).map_or(1, |sa| sa.align),
        };
        (sz, al)
    } else {
        if func.abi.ret != kfrc_body::PassMode::Indirect || func.param_values.is_empty() {
            return;
        }
        let sz = func
            .types
            .size_align(func.return_ty)
            .map_or(u64::MAX, |sa| sa.size);
        let al = func
            .types
            .size_align(func.return_ty)
            .map_or(u64::MAX, |sa| sa.align);
        (sz, al)
    };
    let sret_p = func.param_values[0];
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }

    let mut sret_off: Vec<Option<u64>> = vec![None; func.num_insts()];
    let mut slot_off: Vec<Option<(usize, u64)>> = vec![None; func.num_insts()];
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
    let mut return_blocks = 0u32;
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        match &block.term {
            Terminator::Return(rv) => {
                return_blocks += 1;
                if let Some(rv) = rv
                    && *rv != sret_p
                    && rv.index() < sret_off.len()
                    && sret_off[rv.index()].is_some()
                {
                    sret_other_use = true;
                }
            }
            Terminator::Branch { cond, .. } => {
                if cond.index() < sret_off.len() && sret_off[cond.index()].is_some() {
                    sret_other_use = true;
                }
            }
            Terminator::Switch { discriminant, .. } => {
                if discriminant.index() < sret_off.len() && sret_off[discriminant.index()].is_some()
                {
                    sret_other_use = true;
                }
            }
            _ => {}
        }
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
                                && !func.is_slot_retired(SlotId(si as u32))
                                && (nrvo_fix || !func.slots[si].is_indirect_ret)
                                && func.slots[si].size >= 16
                                && u64::from(func.slots[si].size) <= sret_size
                                && u64::from(func.slots[si].align) <= sret_align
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
    if sret_other_use || (nrvo_fix && return_blocks != 1) {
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
        if matches!(
            rec.op,
            Opcode::Call
                | Opcode::CallIndirect
                | Opcode::InlineAsm
                | Opcode::Store
                | Opcode::CopyBytes
        ) {
            return;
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
    let sret_ty = func.ty(sret_p);
    let new_dom = {
        let d = func.inst(sret_p).alias;
        if d.is_none() {
            AliasDomain::unique(0)
        } else {
            d
        }
    };
    func.insts_mut()[copy_v.index()].mark_dead();
    for block in &func.blocks {
        for &v in &block.insts {
            let v_ty = func.ty(v);
            let rec = func.inst_table.get_mut(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::SlotAddr && rec.aux as usize == target_si {
                *rec = if v_ty == sret_ty {
                    InstRec::new(Opcode::Copy, new_dom, 0, sret_p.0, 0)
                } else {
                    InstRec::new(
                        Opcode::Cast,
                        new_dom,
                        encode_cast(CastKind::PtrToPtr),
                        sret_p.0,
                        0,
                    )
                };
                func.inst_table.set_fact(v, ValueFact::NonNull);
            } else if matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead)
                && rec.aux as usize == target_si
            {
                // C5: Erase lifetime markers for retired NRVO slot immediately.
                rec.mark_dead();
            } else if old_dom.is_local() && rec.alias == old_dom {
                rec.alias = new_dom;
            }
        }
    }
    func.retire_slot(SlotId(target_si as u32));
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

    let trace_base_off = kfrc_cfg_ir::pointer::trace_base_offset_u64;

    let mut removed = 0u32;
    let mut pending: Vec<PendingStore> = Vec::with_capacity(16);

    for bi in 0..func.blocks.len() {
        let insts = &func.blocks[bi].insts;
        let mut store_cnt = 0u32;
        let mut has_storage_dead = false;
        for &v in insts {
            let r = func.inst(v);
            if !r.is_dead() {
                if r.op == Opcode::Store {
                    store_cnt += 1;
                } else if r.op == Opcode::StorageDead {
                    has_storage_dead = true;
                }
            }
        }
        if store_cnt == 0 || (store_cnt < 2 && !has_storage_dead) {
            continue;
        }
        let escape_out = func.blocks[bi].escape_out;
        pending.clear();
        let mut dead_stores: Vec<ValueId> = Vec::new();

        for (pos, &v) in insts.iter().enumerate() {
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
                Opcode::StorageDead => {
                    // A5 (`rust-semantics.md`): When an unescaped local stack slot's lifetime ends
                    // at `StorageDead(slot)`, all pending unread stores to that slot are dead —
                    // PROVIDED no later instruction in this block still references `slot` (e.g.
                    // after copy/NRVO lifetime extension) before a fresh `StorageLive(slot)`.
                    let slot_idx = rec.aux;
                    let dom = AliasDomain::local(slot_idx);
                    if !dom.is_escaped(escape_out)
                        && !func
                            .slots
                            .get(slot_idx as usize)
                            .is_some_and(|s| s.is_indirect_ret)
                    {
                        let mut later_ref = false;
                        for &lv in &insts[pos + 1..] {
                            let lrec = func.inst(lv);
                            if lrec.is_dead() {
                                continue;
                            }
                            if lrec.op == Opcode::StorageLive && lrec.aux == slot_idx {
                                break;
                            }
                            if lrec.op == Opcode::StorageDead {
                                continue;
                            }
                            if lrec.alias == dom {
                                later_ref = true;
                                break;
                            }
                            func.for_each_operand(lv, |op| {
                                if !later_ref
                                    && let Some((bp, _)) = trace_base_off(func, op)
                                    && bp.is_valid()
                                    && bp.index() < func.num_insts()
                                {
                                    let br = func.inst(bp);
                                    if br.op == Opcode::SlotAddr && br.aux == slot_idx {
                                        later_ref = true;
                                    }
                                }
                            });
                            if later_ref {
                                break;
                            }
                        }
                        if !later_ref {
                            pending.retain(|ps| {
                                let same_slot = {
                                    let br = func.inst(ps.base_ptr);
                                    br.op == Opcode::SlotAddr && br.aux == slot_idx
                                };
                                if same_slot {
                                    dead_stores.push(ps.inst_v);
                                    false
                                } else {
                                    true
                                }
                            });
                        }
                    }
                }
                Opcode::StorageLive
                | Opcode::Const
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
                | Opcode::VecUnary
                | Opcode::VecBinOp
                | Opcode::VecOp3
                | Opcode::Assume
                | Opcode::Escape => {}
                _ => {
                    // `Call`, `CallIndirect`, `CopyBytes`, `Fence`, `Atomic*`, `HeapFree`
                    pending.clear();
                }
            }
        }
        for dv in dead_stores {
            func.insts_mut()[dv.index()].mark_dead();
            removed += 1;
        }
    }

    if removed > 0 {
        func.recompute_uses();
    }
    removed
}
