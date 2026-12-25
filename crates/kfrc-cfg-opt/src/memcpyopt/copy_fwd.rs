use kfrc_cfg_ir::ir::DomTree;

use super::*;

/// Elide stack copies from immutable `READONLY_CONST` `.rodata` symbols when the
/// destination slot has a single dominating full-slot `CopyBytes` write, zero other
/// writes, and zero address-observing escapes (even when read via dynamic `IndexAddr`).
fn elide_readonly_const_slot_copies(func: &mut Function, dom: &DomTree, stats: &mut MemcpyOptStats) {
    let n_slots = func.slots.len();
    if n_slots == 0 { return; }
    let rpo = &dom.rpo;
    let n_insts = func.num_insts();
    let mut ptr_slot: Vec<Option<SlotId>> = vec![None; n_insts];
    let mut slot_base: Vec<Option<SlotId>> = vec![None; n_insts];
    let mut slot_addrs: Vec<Vec<ValueId>> = vec![Vec::new(); n_slots];
    let mut derived_ptrs: Vec<Vec<ValueId>> = vec![Vec::new(); n_slots];
    let mut reads: Vec<Vec<(BlockId, usize, ValueId)>> = vec![Vec::new(); n_slots];
    let mut write_copy: Vec<Option<(BlockId, usize, ValueId, InstRec)>> = vec![None; n_slots];
    let mut disqualified: Vec<bool> = func
        .slots
        .iter()
        .enumerate()
        .map(|(si, s)| s.is_indirect_ret || func.is_slot_retired(SlotId(si as u32)) || s.size == 0)
        .collect();

    let resolve_rodata_inst = |f: &Function, mut v: ValueId| -> Option<InstRec> {
        for _ in 0..8 {
            let r = f.inst(v);
            match r.op {
                Opcode::SymbolAddr
                    if r.alias == AliasDomain::READONLY_CONST || is_readonly_rodata_ptr(f, v) =>
                {
                    return Some(InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, r.aux, 0, 0));
                }
                Opcode::Const
                    if matches!(f.consts.get(r.aux as usize), Some(ConstData::SymbolAddress { .. }))
                        && (r.alias == AliasDomain::READONLY_CONST || is_readonly_rodata_ptr(f, v)) =>
                {
                    return Some(InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, r.aux, 0, 0));
                }
                Opcode::Copy => v = ValueId(r.a),
                Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => v = ValueId(r.a),
                Opcode::FieldAddr if r.aux == 0 => v = ValueId(r.a),
                _ => return None,
            }
        }
        None
    };

    for &bb in rpo {
        let block = &func.blocks[bb.index()];
        for (pos, v, rec) in func.live_positions(&block.insts) {
            match rec.op {
                Opcode::SlotAddr => {
                    let sid = SlotId(rec.aux);
                    if sid.index() < n_slots {
                        ptr_slot[v.index()] = Some(sid);
                        slot_base[v.index()] = Some(sid);
                        slot_addrs[sid.index()].push(v);
                    }
                }
                Opcode::Copy => {
                    let s = ptr_slot[rec.a as usize];
                    ptr_slot[v.index()] = s;
                    slot_base[v.index()] = slot_base[rec.a as usize];
                    if let Some(sid) = s {
                        derived_ptrs[sid.index()].push(v);
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    let s = ptr_slot[rec.a as usize];
                    ptr_slot[v.index()] = s;
                    slot_base[v.index()] = slot_base[rec.a as usize];
                    if let Some(sid) = s {
                        derived_ptrs[sid.index()].push(v);
                    }
                }
                Opcode::FieldAddr => {
                    let s = ptr_slot[rec.a as usize];
                    ptr_slot[v.index()] = s;
                    if rec.aux == 0 {
                        slot_base[v.index()] = slot_base[rec.a as usize];
                    }
                    if let Some(sid) = s {
                        derived_ptrs[sid.index()].push(v);
                    }
                }
                Opcode::IndexAddr => {
                    if let Some(sid) = ptr_slot[rec.b as usize] {
                        disqualified[sid.index()] = true;
                    }
                    let s = ptr_slot[rec.a as usize];
                    ptr_slot[v.index()] = s;
                    if let Some(sid) = s {
                        derived_ptrs[sid.index()].push(v);
                    }
                }
                Opcode::Load => {
                    if let Some(sid) = ptr_slot[rec.a as usize] {
                        if rec.is_pinned() {
                            disqualified[sid.index()] = true;
                        } else {
                            reads[sid.index()].push((bb, pos, v));
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        for &raw in &args[2..] {
                            if let Some(sid) = ptr_slot.get(raw as usize).copied().flatten() {
                                disqualified[sid.index()] = true;
                            }
                        }
                        if let Some(sid) = ptr_slot[src_v.index()] {
                            reads[sid.index()].push((bb, pos, v));
                        }
                        if let Some(sid) = ptr_slot[dst_v.index()] {
                            let ok = !disqualified[sid.index()]
                                && write_copy[sid.index()].is_none()
                                && slot_base[dst_v.index()] == Some(sid)
                                && ptr_slot[src_v.index()] != Some(sid)
                                && const_copy_bytes(func, rec) == Some(u64::from(func.slots[sid.index()].size));
                            if ok && let Some(ro_rec) = resolve_rodata_inst(func, src_v) {
                                write_copy[sid.index()] = Some((bb, pos, v, ro_rec));
                            } else {
                                disqualified[sid.index()] = true;
                            }
                        }
                    } else {
                        func.for_each_operand(v, |op| {
                            if let Some(sid) = ptr_slot.get(op.index()).copied().flatten() {
                                disqualified[sid.index()] = true;
                            }
                        });
                    }
                }
                Opcode::StorageLive | Opcode::StorageDead => {}
                _ => {
                    func.for_each_operand(v, |op| {
                        if let Some(sid) = ptr_slot.get(op.index()).copied().flatten() {
                            disqualified[sid.index()] = true;
                        }
                    });
                }
            }
        }
        func.for_each_term_operand(&block.term, |op| {
            if let Some(sid) = ptr_slot.get(op.index()).copied().flatten() {
                disqualified[sid.index()] = true;
            }
        });
    }

    if rpo.len() < func.blocks.len() {
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in rpo {
            in_rpo[bb.index()] = true;
        }
        for (bi, block) in func.blocks.iter().enumerate() {
            if in_rpo[bi] { continue; }
            for (_, rec) in func.live_insts(&block.insts) {
                if rec.op == Opcode::SlotAddr && (rec.aux as usize) < n_slots {
                    disqualified[rec.aux as usize] = true;
                }
            }
        }
    }

    for si in 0..n_slots {
        if disqualified[si] { continue; }
        let Some((copy_bb, copy_pos, copy_v, ro_rec)) = write_copy[si] else { continue; };
        if slot_addrs[si].is_empty() { continue; }
        let all_dominated = reads[si].iter().all(|&(r_bb, r_pos, _)| {
            if r_bb == copy_bb { r_pos > copy_pos } else { dom.dominates(copy_bb, r_bb) }
        });
        if !all_dominated { continue; }

        func.insts_mut()[copy_v.index()].mark_dead();
        for &sa_v in &slot_addrs[si] {
            *func.inst_mut(sa_v) = ro_rec;
        }
        for &pv in &derived_ptrs[si] {
            let r = func.inst_mut(pv);
            if matches!(r.op, Opcode::FieldAddr | Opcode::IndexAddr) {
                r.alias = AliasDomain::READONLY_CONST;
            }
        }
        for &(_, _, rv) in &reads[si] {
            let r = func.inst_mut(rv);
            if r.op == Opcode::Load {
                r.alias = AliasDomain::READONLY_CONST;
            }
        }
        func.retire_slot_and_erase_markers(SlotId(si as u32));
        stats.copies_forwarded += 1;
    }
}

/// Pass 1: Dominator-aware Copy Forwarding (`CopyBytes(mid, src, N)` -> `CopyBytes(dst, mid, N)`
/// and `Load(mid + off)` rewritten to use `src` directly when neither `mid` nor `src`
/// is clobbered in between). Uses an unlimited per-`StackSlot` `Vec<bool>` escape table so
/// functions with >64 inlined slots (`memchr`, `crc32fast`, `httparse`, `regex-syntax`) never
/// overflow to `LOCAL_OVERFLOW`!
pub(super) fn run_copy_forwarding(func: &mut Function, stats: &mut MemcpyOptStats) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct ActiveCopy {
        src_ptr: ValueId,
        src_slot: Option<(SlotId, u64)>,
        src_dom: AliasDomain,
        total_bytes: u64,
    }

    let enable_dom_fwd = !kfrc_cfg_ir::PassEnv::get().is_disabled("copy_fwd_dom");

    // Use the conservative function-wide escape state for non-slot `Unique`/`Shared` domains,
    // PLUS an exact unlimited per-slot `slot_escaped: Vec<bool>` for ALL local `StackSlot`s.
    let (dom, preds) = func.analyze_cfg_with_dominators();
    elide_readonly_const_slot_copies(func, &dom, stats);
    let mut global_esc = kfrc_cfg_ir::alias::EscapeState::EMPTY;
    for b in &func.blocks {
        global_esc = global_esc.merge(b.escape_in).merge(b.escape_out);
    }

    let n_slots = func.slots.len();
    let rpo = &dom.rpo;

    // Track defining block of every ValueId so cross-block forwarding strictly preserves dominance.
    let mut def_block = func.definition_blocks(rpo.iter().copied());

    // Use the same RPO projections for escapes, invalidation and DSE. A
    // bounded backwards walk can miss the ninth copy of a private pointer.
    let mut val_slot = slot_offsets(func, rpo);
    let enable_ipa_fnattr = !kfrc_cfg_ir::PassEnv::get().is_disabled("ipa_fnattr");
    let mut slot_mut_escaped = vec![false; n_slots];
    let slot_escaped =
        slot_escapes(func, func.block_ids(), &val_slot, enable_ipa_fnattr.then_some(&mut slot_mut_escaped));

    let write_clobbers_slot = |sid: SlotId,
                               slot_range: Option<(u64, u64)>,
                               dst_slot: Option<(SlotId, u64)>,
                               dst_bytes: Option<u64>,
                               w1: AliasDomain,
                               w2: AliasDomain,
                               f: &Function,
                               slot_escaped: &[bool]|
     -> bool {
        if let Some((ds, d_off)) = dst_slot {
            if ds != sid {
                // Two distinct local stack allocations at different frame offsets never alias,
                // even when `sid` has escaped or `n_slots >= 64` overflows 64-bit `AliasDomain`.
                if enable_dom_fwd { return false; }
            } else {
                // Same stack slot: check exact byte-range overlap when both ranges are known.
                if enable_dom_fwd && let (Some((s_off, s_len)), Some(d_len)) = (slot_range, dst_bytes) {
                    return ranges_overlap(s_off, s_len, d_off, d_len);
                }
                return true;
            }
        }
        let dom = f.slots[sid.index()].alias;
        if !slot_escaped[sid.index()] && w1 != dom && w2 != dom { return false; }
        write_may_clobber_read(w1, dom, global_esc) || write_may_clobber_read(w2, dom, global_esc)
    };

    let clobbers_copy =
        |f: &Function, mid_slot, mid_off, ac: &ActiveCopy, dst_v, dst_slot: Option<(SlotId, u64)>, bytes, w1| {
            let w2 = f.ptr_access_alias(dst_v);
            let writes = |sid, off| {
                write_clobbers_slot(sid, Some((off, ac.total_bytes)), dst_slot, bytes, w1, w2, f, &slot_escaped)
            };
            dst_v == ac.src_ptr
                || writes(mid_slot, mid_off)
                || match (ac.src_slot, dst_slot) {
                    (Some((sid, off)), _) => writes(sid, off),
                    (None, Some((sid, _))) => touches_slot(f, sid, None, ac.src_dom, global_esc),
                    (None, None) => {
                        write_may_clobber_read(w1, ac.src_dom, global_esc)
                            || write_may_clobber_read(w2, ac.src_dom, global_esc)
                    }
                }
        };

    // C5: Track all source slots whose lifetimes are extended by forwarding so we erase any
    // stale `StorageDead(src_slot)` across the function once after the per-block sweep.
    let mut extended_src_slots: HashSet<SlotId> = HashSet::default();
    let has_any_storage_dead = func.blocks.iter().any(|b| {
        b.insts.iter().any(|&v| {
            let r = func.inst(v);
            !r.is_dead() && r.op == Opcode::StorageDead
        })
    });

    // Per-block outgoing active copy maps for dominator-safe cross-block forwarding in RPO.
    let mut active_out: Vec<Option<HashMap<(SlotId, u64), ActiveCopy>>> = vec![None; func.blocks.len()];

    // Prefer the first private snapshot over another read from an unknown
    // external pointer. Multiple consumers can share that snapshot, including
    // an eventual copy to a potentially overlapping external destination.
    // Direct loads can still read the original source.
    let lookup_subslice = |active: &HashMap<(SlotId, u64), ActiveCopy>,
                           sid: SlotId,
                           op_off: u64,
                           req_bytes: u64|
     -> Option<(ActiveCopy, u64)> {
        let lookup_one = |s: SlotId, off: u64, req: u64| -> Option<(ActiveCopy, u64)> {
            if let Some(&ac) = active.get(&(s, off))
                && ac.total_bytes >= req
            {
                return Some((ac, 0));
            }
            for (&(mid_sid, mid_off), &ac) in active {
                if mid_sid == s
                    && off >= mid_off
                    && let Some(delta) = off.checked_sub(mid_off)
                    && let Some(end) = delta.checked_add(req)
                    && end <= ac.total_bytes
                    && u32::try_from(delta).is_ok()
                {
                    return Some((ac, delta));
                }
            }
            None
        };
        let (mut cur_ac, mut cur_delta) = lookup_one(sid, op_off, req_bytes)?;
        if enable_dom_fwd {
            for _ in 0..3 {
                let Some((next_sid, next_base)) = cur_ac.src_slot else { break; };
                if next_sid == sid { break; }
                let Some(next_off) = next_base.checked_add(cur_delta) else { break; };
                let Some((next_ac, next_delta)) = lookup_one(next_sid, next_off, req_bytes) else { break; };
                if next_ac.src_dom.is_shared_unknown() { break; }
                cur_ac = next_ac;
                cur_delta = next_delta;
            }
        }
        Some((cur_ac, cur_delta))
    };

    let mut new_insts = Vec::new();
    for &bb in rpo {
        let bi = bb.index();
        let len = func.blocks[bi].insts.len();
        new_insts.clear();
        new_insts.reserve(len);
        // Map `(mid_slot, mid_off)` -> active copy source.
        let mut active: HashMap<(SlotId, u64), ActiveCopy> = HashMap::default();
        if enable_dom_fwd && bb != BlockId(0) {
            let rpreds: Vec<BlockId> =
                preds[bi].iter().copied().filter(|p| dom.rpo_pos[p.index()] != u32::MAX).collect();
            if !rpreds.is_empty() && rpreds.iter().all(|p| active_out[p.index()].is_some()) {
                let first = active_out[rpreds[0].index()].as_ref().unwrap();
                for (&key, &ac) in first {
                    let src_dom_ok = ac.src_ptr.index() < def_block.len()
                        && def_block[ac.src_ptr.index()].is_some_and(|db| dom.dominates(db, bb));
                    if !src_dom_ok { continue; }
                    let all_agree =
                        rpreds[1..].iter().all(|p| active_out[p.index()].as_ref().unwrap().get(&key) == Some(&ac));
                    if all_agree {
                        active.insert(key, ac);
                    }
                }
            }
        }
        // Track the latest unread full-slot write to each unescaped local slot so an immediately
        // superseding full-slot write (e.g. `MaybeUninit::zeroed()` before `_mm256_loadu_si256`
        // in `memchr`!) kills the dead prior write!
        let mut last_full_write: HashMap<SlotId, ValueId> = HashMap::default();
        // Track `StorageDead(slot)` markers seen earlier in this block so forwarding a read
        // or copy past `StorageDead(src_slot)` erases the stale marker (matching LLVM MemCpyOpt)
        // instead of letting downstream `StorageDead`-based DSE kill live stores!
        let mut storage_dead_markers: HashMap<SlotId, Vec<ValueId>> = HashMap::default();

        for pos in 0..len {
            let v = func.blocks[bi].insts[pos];
            let rec = func.inst(v);
            if rec.is_dead() {
                new_insts.push(v);
                continue;
            }
            match rec.op {
                Opcode::Load => {
                    // Stage 2b: Forward `Load` (including 16/32/64B SIMD vectors) reading a
                    // sub-range of an active `CopyBytes(mid_slot, src, N)` directly to `src + delta`!
                    let src_v = ValueId(rec.a);
                    let req_bytes = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(v)));
                    if !rec.is_pinned()
                        && req_bytes > 0
                        && let Some((ss_sid, base_off)) = val_slot[src_v.index()]
                        && let Some(load_off) = base_off.checked_add(u64::from(rec.aux))
                        && let Some((ac, delta)) = lookup_subslice(&active, ss_sid, load_off, req_bytes)
                        && let Ok(delta32) = u32::try_from(delta)
                    {
                        func.insts_mut()[v.index()].a = ac.src_ptr.0;
                        func.insts_mut()[v.index()].aux = delta32;
                        func.insts_mut()[v.index()].alias = ac.src_dom;
                        if let Some((src_sid, _)) = ac.src_slot {
                            if let Some(markers) = storage_dead_markers.remove(&src_sid) {
                                for mv in markers {
                                    func.insts_mut()[mv.index()].mark_dead();
                                }
                            }
                            if has_any_storage_dead {
                                extended_src_slots.insert(src_sid);
                            }
                        }
                        stats.copies_forwarded += 1;
                    }
                    let eff_ptr = ValueId(func.inst(v).a);
                    if let Some((sid, _)) = val_slot[eff_ptr.index()] {
                        last_full_write.remove(&sid);
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        let bytes_opt = const_copy_bytes(func, rec);
                        let src_slot = val_slot[src_v.index()];
                        let dst_slot = val_slot[dst_v.index()];

                        // Can we forward `src_v` (exact or sub-slice!) through an active copy?
                        let mut effective_src = src_v;
                        if let (Some(total), Some((ss_sid, ss_off))) = (bytes_opt, src_slot)
                            && let Some((ac, delta)) = lookup_subslice(&active, ss_sid, ss_off, total)
                            && dst_v != ac.src_ptr
                            && !(ac.src_dom.is_shared_unknown() && dst_slot.is_some())
                            && disjoint_copy_endpoints(
                                (dst_slot, func.memory_access_alias(rec)),
                                (ac.src_slot, ac.src_dom),
                                global_esc,
                            )
                        {
                            let new_src = if delta == 0 {
                                ac.src_ptr
                            } else {
                                let src_ty = func.ty(src_v);
                                let fa_id =
                                    func.alloc_value(InstRec::field_addr(ac.src_dom, ac.src_ptr, delta as u32), src_ty);
                                if fa_id.index() >= def_block.len() {
                                    def_block.resize(fa_id.index() + 1, None);
                                }
                                def_block[fa_id.index()] = Some(bb);
                                val_slot.resize(fa_id.index() + 1, None);
                                val_slot[fa_id.index()] =
                                    ac.src_slot.and_then(|(sid, base)| base.checked_add(delta).map(|off| (sid, off)));
                                new_insts.push(fa_id);
                                fa_id
                            };
                            let src_slot_extra_idx = rec.a as usize + 1;
                            func.extra[src_slot_extra_idx] = new_src.0;
                            effective_src = new_src;
                            if let Some((src_sid, _)) = ac.src_slot {
                                if let Some(markers) = storage_dead_markers.remove(&src_sid) {
                                    for mv in markers {
                                        func.insts_mut()[mv.index()].mark_dead();
                                    }
                                }
                                if has_any_storage_dead {
                                    extended_src_slots.insert(src_sid);
                                }
                            }
                            stats.copies_forwarded += 1;
                        }

                        // Mark effective source slot as read (cancels overwrite DSE on it).
                        let eff_src_slot_off = val_slot[effective_src.index()];
                        let eff_src_slot = eff_src_slot_off.map(|(s, _)| s);
                        if let Some(ss) = eff_src_slot {
                            last_full_write.remove(&ss);
                        }
                        // If writing the entire unescaped destination slot without reading it,
                        // kill any prior unread full write to the same slot!
                        if let (Some(total), Some((dsid, 0))) = (bytes_opt, dst_slot)
                            && dsid.index() < n_slots
                            && !slot_escaped[dsid.index()]
                            && total >= u64::from(func.slots[dsid.index()].size)
                            && eff_src_slot != Some(dsid)
                        {
                            if let Some(prev_w) = last_full_write.insert(dsid, v) {
                                func.insts_mut()[prev_w.index()].mark_dead();
                                stats.dead_slot_writes_removed += 1;
                            }
                        } else if let Some((dsid, _)) = dst_slot {
                            last_full_write.remove(&dsid);
                        }

                        // Invalidate active entries whose `mid` or `src` may be clobbered by `dst_v`.
                        let w1 = func.memory_access_alias(rec);
                        active.retain(|&(slot, off), ac| {
                            !clobbers_copy(func, slot, off, ac, dst_v, dst_slot, bytes_opt, w1)
                        });

                        // Record this copy if `dst` is an unescaped local slot with known byte size.
                        if let (Some(total), Some(ds)) = (bytes_opt, dst_slot)
                            && total > 0
                            && ds.0.index() < n_slots
                            && !slot_escaped[ds.0.index()]
                        {
                            let src_dom = if let Some((sid, _)) = eff_src_slot_off {
                                func.slots[sid.index()].alias
                            } else {
                                func.ptr_access_alias(effective_src)
                            };
                            active.insert(
                                ds,
                                ActiveCopy {
                                    src_ptr: effective_src,
                                    src_slot: eff_src_slot_off,
                                    src_dom,
                                    total_bytes: total,
                                },
                            );
                        }
                    } else {
                        active.clear();
                    }
                }
                Opcode::Store => {
                    let dst_v = ValueId(rec.a);
                    let w1 = func.memory_access_alias(rec);
                    let store_bytes = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(ValueId(rec.b))));
                    let dst_slot =
                        val_slot[dst_v.index()].and_then(|(s, bo)| bo.checked_add(u64::from(rec.aux)).map(|o| (s, o)));
                    let dst_bytes_opt = (store_bytes > 0).then_some(store_bytes);
                    if let Some((ds, _)) = dst_slot {
                        last_full_write.remove(&ds);
                    }
                    active.retain(|&(slot, off), ac| {
                        !clobbers_copy(func, slot, off, ac, dst_v, dst_slot, dst_bytes_opt, w1)
                    });
                }
                Opcode::Call
                | Opcode::CallIndirect
                | Opcode::InlineAsm
                | Opcode::HeapAlloc
                | Opcode::HeapFree
                | Opcode::Opaque => {
                    // L27: HeapFree/HeapAlloc/Opaque/Calls can invalidate or alias heap/escaped
                    // pointers; conservatively drop all potentially affected forwarding entries.
                    if matches!(rec.op, Opcode::HeapFree | Opcode::Opaque) {
                        active.clear();
                        last_full_write.clear();
                    } else if matches!(rec.op, Opcode::HeapAlloc) || (enable_dom_fwd && crate::is_allocation(func, v)) {
                        // Recognized allocation operations
                        // allocate fresh heap memory and never mutate local stack slots (unless
                        // a slot address was explicitly passed as a call operand).
                        let mut arg_slots: Vec<SlotId> = Vec::new();
                        func.for_each_operand(v, |op| {
                            if let Some(&Some((sid, _))) = val_slot.get(op.index()) {
                                arg_slots.push(sid);
                            }
                        });
                        active.retain(|&(mid_slot, _), ac| {
                            if arg_slots.contains(&mid_slot) { return false; }
                            if let Some((src_sid, _)) = ac.src_slot {
                                !arg_slots.contains(&src_sid)
                            } else if enable_ipa_fnattr {
                                true
                            } else {
                                !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, ac.src_dom, global_esc)
                            }
                        });
                    } else {
                        let clob_esc = if enable_ipa_fnattr { &slot_mut_escaped } else { &slot_escaped };
                        active.retain(|&(mid_slot, mid_off), ac| {
                            let mid_clobbered = write_clobbers_slot(
                                mid_slot,
                                Some((mid_off, ac.total_bytes)),
                                None,
                                None,
                                AliasDomain::SHARED_UNKNOWN,
                                AliasDomain::SHARED_UNKNOWN,
                                func,
                                clob_esc,
                            );
                            if mid_clobbered { return false; }
                            if let Some((src_sid, src_off)) = ac.src_slot {
                                !write_clobbers_slot(
                                    src_sid,
                                    Some((src_off, ac.total_bytes)),
                                    None,
                                    None,
                                    AliasDomain::SHARED_UNKNOWN,
                                    AliasDomain::SHARED_UNKNOWN,
                                    func,
                                    clob_esc,
                                )
                            } else {
                                !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, ac.src_dom, global_esc)
                            }
                        });
                    }
                }
                Opcode::StorageDead => {
                    let sid = SlotId(rec.aux);
                    // Only an exact source slot can have its lifetime extended.
                    active.retain(|_, ac| {
                        ac.src_slot.is_some() || !touches_slot(func, sid, None, ac.src_dom, global_esc)
                    });
                    storage_dead_markers.entry(sid).or_default().push(v);
                }
                Opcode::StorageLive => {
                    let sid = SlotId(rec.aux);
                    storage_dead_markers.remove(&sid);
                    last_full_write.remove(&sid);
                    active.retain(|&(mid_slot, _), ac| {
                        mid_slot != sid && !touches_slot(func, sid, ac.src_slot, ac.src_dom, global_esc)
                    });
                }
                Opcode::BoundsCheck => active.clear(),
                Opcode::BinOp if kfrc_cfg_ir::ir::decode_binop(rec.aux).may_trap() || rec.is_pinned() => {
                    // L27: Do not forward/reorder across trapping integer Div/Rem/DivExact.
                    active.clear();
                }
                _ => {}
            }
            new_insts.push(v);
        }
        new_insts.retain(|&v| !func.inst(v).is_dead());
        std::mem::swap(&mut func.blocks[bi].insts, &mut new_insts);
        if enable_dom_fwd {
            active_out[bi] = Some(active);
        }
    }
    for src_sid in extended_src_slots {
        func.erase_slot_storage_dead(src_sid);
    }
}
