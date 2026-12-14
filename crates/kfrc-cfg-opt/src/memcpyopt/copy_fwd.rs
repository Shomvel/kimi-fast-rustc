use super::*;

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
    func.analyze_cfg_and_escapes();
    let mut global_esc = kfrc_cfg_ir::alias::EscapeState::EMPTY;
    for b in &func.blocks {
        global_esc = global_esc.merge(b.escape_in).merge(b.escape_out);
    }

    let n_slots = func.slots.len();
    let dom = kfrc_cfg_ir::ir::DomTree::build(func);
    let rpo = &dom.rpo;
    let preds = func.predecessors();
    let mut in_rpo = vec![false; func.blocks.len()];
    for &bb in rpo {
        in_rpo[bb.index()] = true;
    }

    // Track defining block of every ValueId so cross-block forwarding strictly preserves dominance.
    let mut def_block: Vec<Option<BlockId>> = vec![None; func.num_insts()];
    for &p in &func.param_values {
        if p.index() < def_block.len() {
            def_block[p.index()] = Some(BlockId(0));
        }
    }
    for &bb in rpo {
        for &p in &func.blocks[bb.index()].params {
            if p.index() < def_block.len() {
                def_block[p.index()] = Some(bb);
            }
        }
        for &v in &func.blocks[bb.index()].insts {
            if v.index() < def_block.len() {
                def_block[v.index()] = Some(bb);
            }
        }
    }

    let mut val_slot: Vec<Option<SlotId>> = vec![None; func.num_insts()];
    let enable_ipa_fnattr = !kfrc_cfg_ir::PassEnv::get().is_disabled("ipa_fnattr");
    let mut slot_escaped: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
    let mut slot_mut_escaped: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
    for &bb in rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some(SlotId(rec.aux)),
                Opcode::Copy | Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                _ => {}
            }
        }
    }
    let mark_esc = |v: ValueId, val_slot: &[Option<SlotId>], esc: &mut [bool]| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some(sid) = val_slot[v.index()]
            && sid.index() < esc.len()
        {
            esc[sid.index()] = true;
        }
    };
    for block in &func.blocks {
        match &block.term {
            Terminator::Return(Some(rv)) => {
                mark_esc(*rv, &val_slot, &mut slot_escaped);
                mark_esc(*rv, &val_slot, &mut slot_mut_escaped);
            }
            Terminator::Branch { cond, .. } => {
                mark_esc(*cond, &val_slot, &mut slot_escaped);
                mark_esc(*cond, &val_slot, &mut slot_mut_escaped);
            }
            Terminator::Switch { discriminant, .. } => {
                mark_esc(*discriminant, &val_slot, &mut slot_escaped);
                mark_esc(*discriminant, &val_slot, &mut slot_mut_escaped);
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                mark_esc(a, &val_slot, &mut slot_escaped);
                mark_esc(a, &val_slot, &mut slot_mut_escaped);
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Load => {}
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::Store => {
                    mark_esc(ValueId(rec.b), &val_slot, &mut slot_escaped);
                    mark_esc(ValueId(rec.b), &val_slot, &mut slot_mut_escaped);
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for &raw in args.iter().skip(2) {
                        mark_esc(ValueId(raw), &val_slot, &mut slot_escaped);
                        mark_esc(ValueId(raw), &val_slot, &mut slot_mut_escaped);
                    }
                }
                Opcode::Call => {
                    func.for_each_operand(v, |op| {
                        mark_esc(op, &val_slot, &mut slot_escaped);
                        if !enable_ipa_fnattr || !func.is_freeze_shared_ref_val(op) {
                            mark_esc(op, &val_slot, &mut slot_mut_escaped);
                        }
                    });
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        mark_esc(op, &val_slot, &mut slot_escaped);
                        mark_esc(op, &val_slot, &mut slot_mut_escaped);
                    });
                }
            }
        }
    }

    let eff_dom = |f: &Function, rec_alias: AliasDomain, ptr_v: ValueId| -> (AliasDomain, AliasDomain) {
        let d1 = if rec_alias.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            rec_alias
        };
        let d2 = if ptr_v.is_valid() && ptr_v.index() < f.num_insts() {
            f.ptr_access_alias(ptr_v)
        } else {
            AliasDomain::SHARED_UNKNOWN
        };
        (d1, d2)
    };

    let ranges_overlap = |a_off: u64, a_len: u64, b_off: u64, b_len: u64| -> bool {
        let a_end = a_off.saturating_add(a_len);
        let b_end = b_off.saturating_add(b_len);
        a_off < b_end && b_off < a_end
    };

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
                if enable_dom_fwd {
                    return false;
                }
            } else {
                // Same stack slot: check exact byte-range overlap when both ranges are known.
                if enable_dom_fwd
                    && let (Some((s_off, s_len)), Some(d_len)) = (slot_range, dst_bytes)
                {
                    return ranges_overlap(s_off, s_len, d_off, d_len);
                }
                return true;
            }
        }
        if !slot_escaped[sid.index()] {
            // Unescaped local slot: only a direct write to `sid` itself can clobber it!
            return false;
        }
        let dom = f.slots[sid.index()].alias;
        write_may_clobber_read(w1, dom, global_esc) || write_may_clobber_read(w2, dom, global_esc)
    };

    let is_pure_alloc_call = |f: &Function, rec: InstRec| -> bool {
        if !enable_dom_fwd || rec.op != Opcode::Call {
            return false;
        }
        let Some(callee) = f.callees.get(rec.aux as usize) else {
            return false;
        };
        let sym = callee.symbol.as_str();
        sym == "__rust_alloc"
            || sym == "__rust_alloc_zeroed"
            || sym == "malloc"
            || sym == "calloc"
            || sym.contains("exchange_malloc")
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
    let mut active_out: Vec<Option<HashMap<(SlotId, u64), ActiveCopy>>> =
        vec![None; func.blocks.len()];

    // Lookup any active copy into `sid` covering `[op_off, op_off + req_bytes)`, following
    // chained local-slot copies up to depth 4 (e.g. `s_out -> s_cf -> s0`).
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
                let Some((next_sid, next_base)) = cur_ac.src_slot else {
                    break;
                };
                if next_sid == sid {
                    break;
                }
                let Some(next_off) = next_base.checked_add(cur_delta) else {
                    break;
                };
                let Some((next_ac, next_delta)) = lookup_one(next_sid, next_off, req_bytes) else {
                    break;
                };
                cur_ac = next_ac;
                cur_delta = next_delta;
            }
        }
        Some((cur_ac, cur_delta))
    };

    let rpo_owned: Vec<BlockId> = rpo.clone();
    for bb in rpo_owned {
        let bi = bb.index();
        let insts = func.blocks[bi].insts.clone();
        let mut new_insts: Vec<ValueId> = Vec::with_capacity(insts.len());
        // Map `(mid_slot, mid_off)` -> active copy source.
        let mut active: HashMap<(SlotId, u64), ActiveCopy> = HashMap::default();
        if enable_dom_fwd && bb != BlockId(0) {
            let rpreds: Vec<BlockId> = preds[bi]
                .iter()
                .copied()
                .filter(|p| in_rpo[p.index()])
                .collect();
            if !rpreds.is_empty() && rpreds.iter().all(|p| active_out[p.index()].is_some()) {
                let first = active_out[rpreds[0].index()].as_ref().unwrap();
                for (&key, &ac) in first {
                    let src_dom_ok = ac.src_ptr.index() < def_block.len()
                        && def_block[ac.src_ptr.index()]
                            .is_some_and(|db| dom.dominates(db, bb));
                    if !src_dom_ok {
                        continue;
                    }
                    let all_agree = rpreds[1..]
                        .iter()
                        .all(|p| active_out[p.index()].as_ref().unwrap().get(&key) == Some(&ac));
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

        for v in insts {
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
                    if req_bytes > 0
                        && let Some((ss_sid, base_off)) = trace_slot_offset(func, src_v)
                        && let Some(load_off) = base_off.checked_add(u64::from(rec.aux))
                        && let Some((ac, delta)) =
                            lookup_subslice(&active, ss_sid, load_off, req_bytes)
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
                    if let Some((sid, _)) = trace_slot_offset(func, eff_ptr) {
                        last_full_write.remove(&sid);
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        let bytes_opt = const_copy_bytes(func, rec);
                        let src_slot = trace_slot_offset(func, src_v);
                        let dst_slot = trace_slot_offset(func, dst_v);

                        // Can we forward `src_v` (exact or sub-slice!) through an active copy?
                        let mut effective_src = src_v;
                        if let (Some(total), Some((ss_sid, ss_off))) = (bytes_opt, src_slot)
                            && let Some((ac, delta)) = lookup_subslice(&active, ss_sid, ss_off, total)
                            && dst_v != ac.src_ptr
                            && dst_slot.is_none_or(|ds| ac.src_slot.map(|s| s.0) != Some(ds.0))
                        {
                            let new_src = if delta == 0 {
                                ac.src_ptr
                            } else {
                                let src_ty = func.ty(src_v);
                                let fa_id = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::FieldAddr,
                                        ac.src_dom,
                                        delta as u32,
                                        ac.src_ptr.0,
                                        0,
                                    ),
                                    src_ty,
                                    ValueFact::Unknown,
                                );
                                if fa_id.index() >= def_block.len() {
                                    def_block.resize(fa_id.index() + 1, None);
                                }
                                def_block[fa_id.index()] = Some(bb);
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
                        let eff_src_slot_off = trace_slot_offset(func, effective_src);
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
                        let (w1, w2) = eff_dom(func, rec.alias, dst_v);
                        let dst_is_unescaped_local = dst_slot
                            .is_some_and(|(ds, _)| ds.index() < n_slots && !slot_escaped[ds.index()]);
                        active.retain(|&(mid_slot, mid_off), ac| {
                            if dst_v == ac.src_ptr
                                || write_clobbers_slot(
                                    mid_slot,
                                    Some((mid_off, ac.total_bytes)),
                                    dst_slot,
                                    bytes_opt,
                                    w1,
                                    w2,
                                    func,
                                    &slot_escaped,
                                )
                            {
                                return false;
                            }
                            if let Some((src_sid, src_off)) = ac.src_slot {
                                !write_clobbers_slot(
                                    src_sid,
                                    Some((src_off, ac.total_bytes)),
                                    dst_slot,
                                    bytes_opt,
                                    w1,
                                    w2,
                                    func,
                                    &slot_escaped,
                                )
                            } else if dst_is_unescaped_local {
                                true
                            } else {
                                !write_may_clobber_read(w1, ac.src_dom, global_esc)
                                    && !write_may_clobber_read(w2, ac.src_dom, global_esc)
                            }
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
                    let (w1, w2) = eff_dom(func, rec.alias, dst_v);
                    let store_bytes = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(
                        func,
                        func.ty(ValueId(rec.b)),
                    ));
                    let dst_slot = trace_slot_offset(func, dst_v)
                        .and_then(|(s, bo)| bo.checked_add(u64::from(rec.aux)).map(|o| (s, o)));
                    let dst_bytes_opt = (store_bytes > 0).then_some(store_bytes);
                    let dst_is_unescaped_local = dst_slot
                        .is_some_and(|(ds, _)| ds.index() < n_slots && !slot_escaped[ds.index()]);
                    if let Some((ds, _)) = dst_slot {
                        last_full_write.remove(&ds);
                    }
                    active.retain(|&(mid_slot, mid_off), ac| {
                        if dst_v == ac.src_ptr
                            || write_clobbers_slot(
                                mid_slot,
                                Some((mid_off, ac.total_bytes)),
                                dst_slot,
                                dst_bytes_opt,
                                w1,
                                w2,
                                func,
                                &slot_escaped,
                            )
                        {
                            return false;
                        }
                        if let Some((src_sid, src_off)) = ac.src_slot {
                            !write_clobbers_slot(
                                src_sid,
                                Some((src_off, ac.total_bytes)),
                                dst_slot,
                                dst_bytes_opt,
                                w1,
                                w2,
                                func,
                                &slot_escaped,
                            )
                        } else if dst_is_unescaped_local {
                            true
                        } else {
                            !write_may_clobber_read(w1, ac.src_dom, global_esc)
                                && !write_may_clobber_read(w2, ac.src_dom, global_esc)
                        }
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
                    } else if matches!(rec.op, Opcode::HeapAlloc) || is_pure_alloc_call(func, rec) {
                        // Pure allocator calls (`HeapAlloc` / `exchange_malloc` / `__rust_alloc`)
                        // allocate fresh heap memory and never mutate local stack slots (unless
                        // a slot address was explicitly passed as a call operand).
                        let mut arg_slots: Vec<SlotId> = Vec::new();
                        func.for_each_operand(v, |op| {
                            if let Some((sid, _)) = trace_slot_offset(func, op) {
                                arg_slots.push(sid);
                            }
                        });
                        active.retain(|&(mid_slot, _), ac| {
                            if arg_slots.contains(&mid_slot) {
                                return false;
                            }
                            if let Some((src_sid, _)) = ac.src_slot {
                                !arg_slots.contains(&src_sid)
                            } else if enable_ipa_fnattr {
                                true
                            } else {
                                !write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    ac.src_dom,
                                    global_esc,
                                )
                            }
                        });
                    } else {
                        let clob_esc = if enable_ipa_fnattr {
                            &slot_mut_escaped
                        } else {
                            &slot_escaped
                        };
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
                            if mid_clobbered {
                                return false;
                            }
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
                                !write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    ac.src_dom,
                                    global_esc,
                                )
                            }
                        });
                    }
                }
                Opcode::StorageDead => {
                    let sid = SlotId(rec.aux);
                    storage_dead_markers.entry(sid).or_default().push(v);
                }
                Opcode::StorageLive => {
                    let sid = SlotId(rec.aux);
                    storage_dead_markers.remove(&sid);
                    last_full_write.remove(&sid);
                    active.retain(|&(mid_slot, _), ac| {
                        mid_slot != sid && ac.src_slot.map(|s| s.0) != Some(sid)
                    });
                }
                Opcode::BinOp
                    if kfrc_cfg_ir::ir::decode_binop(rec.aux).may_trap() || rec.is_pinned() =>
                {
                    // L27: Do not forward/reorder across trapping integer Div/Rem/DivExact.
                    active.clear();
                }
                _ => {}
            }
            new_insts.push(v);
        }
        new_insts.retain(|&v| !func.inst(v).is_dead());
        func.blocks[bi].insts = new_insts;
        if enable_dom_fwd {
            active_out[bi] = Some(active);
        }
    }
    for src_sid in extended_src_slots {
        func.erase_slot_storage_dead(src_sid);
    }
}

/// Pass 1.25 / Pass 3: Fixpoint Dead-Slot Write Elimination (DSE).
/// Eliminates `CopyBytes(dead_slot, ...)`, `Store(dead_slot, ...)`, and non-bitmask
/// `SimdWide(dead_slot, ...)` when `dead_slot` is an unescaped local `StackSlot` that is
/// NEVER read, passed to a call, returned, edge-passed, or dynamically indexed anywhere
/// in the function. Runs to a fixpoint (up to 6 rounds) so entire dead copy chains collapse!
pub(super) fn run_dead_slot_write_dse(func: &mut Function, stats: &mut MemcpyOptStats) {
    stats.dead_slot_writes_removed += run_dead_slot_dse(func);
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("storage_dead_dse") {
        let sd = run_storage_dead_cross_block_dse(func);
        if sd > 0 {
            stats.dead_slot_writes_removed += sd;
            stats.dead_slot_writes_removed += run_dead_slot_dse(func);
        }
    }
}

/// Unified dead-local-slot DSE shared by S-IR `memcpyopt` and L-IR `post_lir::lir_cleanup`.
/// Eliminates `Store` and `CopyBytes` targeting local stack slots that are never read,
/// copied from, or escaped (including through `FieldAddr`/`IndexAddr`/`Cast(PtrToPtr)`
/// and `AliasDomain::Local`), and retires unread non-`is_indirect_ret` slots.
pub fn run_dead_slot_dse(func: &mut Function) -> u32 {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return 0;
    }
    let rpo = func.compute_rpo();
    let mut val_slot: Vec<Option<SlotId>> = vec![None; func.num_insts()];
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr if (rec.aux as usize) < n_slots => {
                    val_slot[v.index()] = Some(SlotId(rec.aux));
                }
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                _ => {}
            }
        }
    }

    let mut total_removed = 0u32;
    let mut final_slot_used = vec![true; n_slots];
    for _iter in 0..6 {
        let mut slot_used: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
        let mark = |v: ValueId, val_slot: &[Option<SlotId>], used: &mut [bool]| {
            if v.is_valid()
                && v.index() < val_slot.len()
                && let Some(sid) = val_slot[v.index()]
                && sid.index() < used.len()
            {
                used[sid.index()] = true;
            }
        };

        for block in &func.blocks {
            match &block.term {
                Terminator::Return(Some(rv)) => mark(*rv, &val_slot, &mut slot_used),
                Terminator::Branch { cond, .. } => mark(*cond, &val_slot, &mut slot_used),
                Terminator::Switch { discriminant, .. } => {
                    mark(*discriminant, &val_slot, &mut slot_used);
                }
                _ => {}
            }
            block.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    mark(a, &val_slot, &mut slot_used);
                }
            });
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr
                    | Opcode::Copy
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::StorageLive
                    | Opcode::StorageDead => {}
                    Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                    Opcode::Store => {
                        // Writing to `rec.a` does not read it; storing the address `rec.b` escapes it.
                        mark(ValueId(rec.b), &val_slot, &mut slot_used);
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if args.len() >= 3 {
                            // `args[0]` is dst (write-only); `args[1]` (src) and `args[2]` (cnt) are read.
                            mark(ValueId(args[1]), &val_slot, &mut slot_used);
                            mark(ValueId(args[2]), &val_slot, &mut slot_used);
                        } else {
                            for &raw in args {
                                mark(ValueId(raw), &val_slot, &mut slot_used);
                            }
                        }
                    }
                    _ => {
                        func.for_each_operand(v, |op| mark(op, &val_slot, &mut slot_used));
                        if let Some(id) = rec.alias.local_index()
                            && (id as usize) < n_slots
                        {
                            slot_used[id as usize] = true;
                        }
                    }
                }
            }
        }

        let mut removed_this_round = 0u32;
        for bi in 0..func.blocks.len() {
            for &v in &func.blocks[bi].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let dead_dst = match rec.op {
                    Opcode::Store => {
                        let dst = ValueId(rec.a);
                        dst.index() < val_slot.len()
                            && val_slot[dst.index()]
                                .is_some_and(|sid| !slot_used[sid.index()])
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        args.len() >= 3
                            && (args[0] as usize) < val_slot.len()
                            && val_slot[args[0] as usize]
                                .is_some_and(|sid| !slot_used[sid.index()])
                    }
                    _ => false,
                };
                if dead_dst {
                    func.inst_table.get_mut(v).mark_dead();
                    removed_this_round += 1;
                }
            }
        }
        total_removed += removed_this_round;
        final_slot_used = slot_used;
        if removed_this_round == 0 {
            break;
        }
    }
    for (si, &alive) in final_slot_used.iter().enumerate() {
        if !alive {
            func.retire_slot_and_erase_markers(SlotId(si as u32));
        }
    }
    total_removed
}

/// L1-3 (`storage_dead_dse`): Flow-sensitive cross-block Dead Store Elimination driven by
/// `StorageDead` / `StorageLive` / `Return` backward liveness over unescaped `Local(0..64)` slots.
///
/// Unlike whole-function `run_dead_slot_dse` (which only removes writes to slots unread anywhere),
/// this eliminates `Store` and `CopyBytes` to a reused/partially-live local slot whenever every
/// outgoing CFG path hits `StorageDead(slot)`, `StorageLive(slot)`, or function exit before any
/// read of `slot`.
fn run_storage_dead_cross_block_dse(func: &mut Function) -> u32 {
    let n_slots = func.slots.len().min(64);
    let n_blocks = func.blocks.len();
    if n_slots == 0 || n_blocks == 0 || n_blocks > 512 {
        return 0;
    }

    let rpo = func.compute_rpo();
    let mut val_slot: Vec<Option<u8>> = vec![None; func.num_insts()];
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr if (rec.aux as usize) < n_slots => {
                    val_slot[v.index()] = Some(rec.aux as u8);
                }
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                _ => {}
            }
        }
    }

    // 1. Identify strictly unescaped local slots (`eligible_mask`).
    let mut eligible_mask = 0u64;
    for si in 0..n_slots {
        if !func.slots[si].is_indirect_ret && !func.is_slot_retired(SlotId(si as u32)) {
            eligible_mask |= 1u64 << si;
        }
    }
    if eligible_mask == 0 {
        return 0;
    }

    let disqualify = |v: ValueId, val_slot: &[Option<u8>], elig: &mut u64| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some(si) = val_slot[v.index()]
        {
            *elig &= !(1u64 << si);
        }
    };
    let mut has_any_storage_dead = false;
    for block in &func.blocks {
        match &block.term {
            Terminator::Return(Some(rv)) => disqualify(*rv, &val_slot, &mut eligible_mask),
            Terminator::Branch { cond, .. } => disqualify(*cond, &val_slot, &mut eligible_mask),
            Terminator::Switch { discriminant, .. } => {
                disqualify(*discriminant, &val_slot, &mut eligible_mask);
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                disqualify(a, &val_slot, &mut eligible_mask);
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr
                | Opcode::Copy
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::StorageLive
                | Opcode::Load => {}
                Opcode::StorageDead => {
                    has_any_storage_dead = true;
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::Store => {
                    disqualify(ValueId(rec.b), &val_slot, &mut eligible_mask);
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        disqualify(ValueId(args[2]), &val_slot, &mut eligible_mask);
                    } else {
                        for &raw in args {
                            disqualify(ValueId(raw), &val_slot, &mut eligible_mask);
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| disqualify(op, &val_slot, &mut eligible_mask));
                    if let Some(id) = rec.alias.local_index()
                        && (id as usize) < n_slots
                    {
                        eligible_mask &= !(1u64 << id);
                    }
                }
            }
        }
    }
    if eligible_mask == 0 || (!has_any_storage_dead && n_blocks < 2) {
        return 0;
    }

    // 2. Summarize per-block backward `use_mask` and `kill_mask`.
    let mut use_mask = vec![0u64; n_blocks];
    let mut kill_mask = vec![0u64; n_blocks];
    for bi in 0..n_blocks {
        let mut blk_use = 0u64;
        let mut blk_kill = 0u64;
        for &v in func.blocks[bi].insts.iter().rev() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageDead | Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots && (eligible_mask & (1u64 << si)) != 0 {
                        let bit = 1u64 << si;
                        blk_use &= !bit;
                        blk_kill |= bit;
                    }
                }
                Opcode::Load => {
                    if let Some(si) = val_slot[rec.a as usize]
                        && (eligible_mask & (1u64 << si)) != 0
                    {
                        let bit = 1u64 << si;
                        blk_use |= bit;
                        blk_kill &= !bit;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3
                        && let Some(si) = val_slot[args[1] as usize]
                        && (eligible_mask & (1u64 << si)) != 0
                    {
                        let bit = 1u64 << si;
                        blk_use |= bit;
                        blk_kill &= !bit;
                    }
                }
                _ => {}
            }
        }
        use_mask[bi] = blk_use;
        kill_mask[bi] = blk_kill;
    }

    // 3. Backward bitset fixpoint over RPO reversed.
    let mut live_in = vec![0u64; n_blocks];
    let mut live_out = vec![0u64; n_blocks];
    for _ in 0..16 {
        let mut changed = false;
        for &bb in rpo.iter().rev() {
            let bi = bb.index();
            let mut out_m = 0u64;
            func.blocks[bi].term.for_each_target(|t| {
                out_m |= live_in[t.block.index()];
            });
            let in_m = (use_mask[bi] | (out_m & !kill_mask[bi])) & eligible_mask;
            if out_m != live_out[bi] || in_m != live_in[bi] {
                live_out[bi] = out_m;
                live_in[bi] = in_m;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // 4. Backward sweep per block: eliminate writes to slots that are strictly dead after the write!
    let mut removed = 0u32;
    for &bb in &rpo {
        let bi = bb.index();
        let mut live = live_out[bi];
        let insts = func.blocks[bi].insts.clone();
        for v in insts.into_iter().rev() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageDead | Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots && (eligible_mask & (1u64 << si)) != 0 {
                        live &= !(1u64 << si);
                    }
                }
                Opcode::Load => {
                    if let Some(si) = val_slot[rec.a as usize]
                        && (eligible_mask & (1u64 << si)) != 0
                    {
                        live |= 1u64 << si;
                    }
                }
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.a as usize]
                        && (eligible_mask & (1u64 << si)) != 0
                        && (live & (1u64 << si)) == 0
                    {
                        func.inst_table.get_mut(v).mark_dead();
                        removed += 1;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_si = val_slot[args[0] as usize];
                        let src_si = val_slot[args[1] as usize];
                        if let Some(si) = dst_si
                            && (eligible_mask & (1u64 << si)) != 0
                            && (live & (1u64 << si)) == 0
                        {
                            func.inst_table.get_mut(v).mark_dead();
                            removed += 1;
                            continue;
                        }
                        if let Some(si) = src_si
                            && (eligible_mask & (1u64 << si)) != 0
                        {
                            live |= 1u64 << si;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    removed
}

