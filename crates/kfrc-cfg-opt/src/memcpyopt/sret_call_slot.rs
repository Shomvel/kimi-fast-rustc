//! Wave 7A-2: `sret` Call-Slot Copy Elision (`sret_call_slot_elision`).
//!
//! Eliminates temporary stack-slot staging around indirect-return (`sret`) calls:
//! ```text
//!   call_v = Call(callee, [SlotAddr(slotA), arg1, ...])   // return ty = PlaceAddress { pointee }
//!   ... (no accesses to slotA or dst) ...
//!   CopyBytes(dst, SlotAddr(slotA), N)                    // N == slotA.size == sizeof(pointee)
//! ```
//! When `slotA` is written exclusively by `call_v` and read exclusively by `CopyBytes` (which
//! post-dominates `call_v` via straight-line or single-predecessor `Goto` chain), and `dst` is
//! a provably non-aliasing, properly aligned local stack slot (`ds + doff`) or caller `sret`
//! (`param_values[0] + doff`), rewrites `call_v`'s `args[0]` directly to `dst`, deletes the
//! `CopyBytes`, and retires `slotA`.

use super::*;
use kfrc_cfg_ir::ir::DomTree;

fn is_pure_alloc_call(func: &Function, rec: InstRec) -> bool {
    if rec.op == Opcode::HeapAlloc {
        return true;
    }
    if rec.op == Opcode::Call
        && let Some(callee) = func.callees.get(rec.aux as usize)
    {
        let sym = callee.symbol.as_str();
        return sym.contains("exchange_malloc")
            || sym == "__rust_alloc"
            || sym == "__rust_alloc_zeroed"
            || sym == "malloc"
            || sym == "calloc";
    }
    false
}

#[derive(Clone, Copy)]
enum ElideDest {
    LocalSlot { sid: SlotId, off: u64 },
    CallerSret { sret_p: ValueId, off: u64 },
}

pub(super) fn run_sret_call_slot_elision(func: &mut Function, stats: &mut MemcpyOptStats) -> bool {
    if kfrc_cfg_ir::PassEnv::get().is_disabled("sret_call_slot_elision") {
        return false;
    }
    if func.slots.is_empty() {
        return false;
    }
    let mut any_changed = false;
    let max_rounds = if kfrc_cfg_ir::PassEnv::get().is_disabled("sret_multi_arm") {
        4
    } else {
        16
    };
    for _round in 0..max_rounds {
        if !run_one_round(func, stats) {
            break;
        }
        any_changed = true;
    }
    any_changed
}

fn run_one_round(func: &mut Function, stats: &mut MemcpyOptStats) -> bool {
    let n_slots = func.slots.len();
    let n_insts = func.num_insts();
    let n_blocks = func.blocks.len();

    let caller_sret: Option<(ValueId, u64, u64)> =
        kfrc_cfg_ir::abi::sret_return_size(func).and_then(|sz| {
            let sp = *func.param_values.first()?;
            let align = match func.types.shape(func.return_ty) {
                TypeShape::PlaceAddress { pointee } => {
                    func.types.size_align(*pointee).map_or(1, |sa| sa.align)
                }
                _ => func.types.size_align(func.return_ty).map_or(1, |sa| sa.align),
            };
            Some((sp, sz, align))
        });

    // 1. Trace every SSA value's `(SlotId, const_off)` and `(caller_sret, const_off)`,
    //    plus SSA use counts and defining `(BlockId, inst_pos)`.
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; n_insts];
    let mut val_sret_off: Vec<Option<u64>> = vec![None; n_insts];
    let mut use_count: Vec<u32> = vec![0; n_insts];
    if let Some((sp, _, _)) = caller_sret {
        val_sret_off[sp.index()] = Some(0);
    }

    // Track per-slot real uses and escapes.
    #[derive(Default)]
    struct SlotUses {
        sret_call: Option<(BlockId, usize, ValueId)>,
        copy_read: Option<(BlockId, usize, ValueId, ValueId, u64)>, // (bb, pos, copy_v, dst_v, len)
        other_use: bool,
        escapes: Vec<(BlockId, usize)>,
        reads: Vec<(BlockId, usize)>,
        storage_live_in: Vec<(BlockId, usize, ValueId)>,
    }
    let mut slot_uses: Vec<SlotUses> = (0..n_slots).map(|_| SlotUses::default()).collect();
    let mut sret_escaped = false;

    // Precompute predecessor counts for single-pred Goto chains.
    let mut pred_cnt = vec![0u32; n_blocks];
    for block in &func.blocks {
        block.term.for_each_target(|t| {
            pred_cnt[t.block.index()] = pred_cnt[t.block.index()].saturating_add(1);
        });
    }

    // Pass 1a: pointer provenance + SSA use counts.
    for block in &func.blocks {
        match &block.term {
            Terminator::Return(Some(v))
            | Terminator::Branch { cond: v, .. }
            | Terminator::Switch {
                discriminant: v, ..
            } => {
                if v.is_valid() && v.index() < n_insts {
                    use_count[v.index()] = use_count[v.index()].saturating_add(1);
                }
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                if a.is_valid() && a.index() < n_insts {
                    use_count[a.index()] = use_count[a.index()].saturating_add(1);
                }
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts {
                    use_count[op.index()] = use_count[op.index()].saturating_add(1);
                }
            });
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some((SlotId(rec.aux), 0));
                    }
                }
                Opcode::Copy => {
                    if (rec.a as usize) < n_insts {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                        val_sret_off[v.index()] = val_sret_off[rec.a as usize];
                    }
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if (rec.a as usize) < n_insts {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                        val_sret_off[v.index()] = val_sret_off[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < n_insts {
                        if let Some((sid, o)) = val_slot[rec.a as usize]
                            && let Some(no) = o.checked_add(u64::from(rec.aux))
                        {
                            val_slot[v.index()] = Some((sid, no));
                        }
                        if let Some(o) = val_sret_off[rec.a as usize]
                            && let Some(no) = o.checked_add(u64::from(rec.aux))
                        {
                            val_sret_off[v.index()] = Some(no);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Pass 1b: classify every use of every slot and caller sret.
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        let term_pos = block.insts.len();
        let mut mark_term_val = |op: ValueId, is_ret_sret: bool| {
            if !op.is_valid() || op.index() >= n_insts {
                return;
            }
            if let Some((sid, _)) = val_slot[op.index()] {
                let su = &mut slot_uses[sid.index()];
                su.other_use = true;
                su.escapes.push((bb, term_pos));
                su.reads.push((bb, term_pos));
            }
            if !is_ret_sret && val_sret_off[op.index()].is_some() {
                sret_escaped = true;
            }
        };
        match &block.term {
            Terminator::Return(Some(v)) => {
                let is_ret_sret = caller_sret.is_some_and(|(sp, _, _)| *v == sp);
                mark_term_val(*v, is_ret_sret);
            }
            Terminator::Branch { cond, .. } => mark_term_val(*cond, false),
            Terminator::Switch { discriminant, .. } => mark_term_val(*discriminant, false),
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                mark_term_val(a, false);
            }
        });

        for (ii, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        slot_uses[si].storage_live_in.push((bb, ii, v));
                    }
                }
                Opcode::StorageDead => {}
                Opcode::Call => {
                    let enable_multi_arm =
                        !kfrc_cfg_ir::PassEnv::get().is_disabled("sret_multi_arm");
                    let args = func.extra_slice(rec.a, rec.b);
                    let is_sret_call = matches!(
                        func.types.shape(func.ty(v)),
                        TypeShape::PlaceAddress { .. }
                    );
                    for (ai, &raw) in args.iter().enumerate() {
                        let op = ValueId(raw);
                        if !op.is_valid() || op.index() >= n_insts {
                            continue;
                        }
                        if !(enable_multi_arm && ai == 0 && is_sret_call)
                            && val_sret_off[op.index()].is_some()
                        {
                            sret_escaped = true;
                        }
                        if let Some((sid, off)) = val_slot[op.index()] {
                            let su = &mut slot_uses[sid.index()];
                            if ai == 0 && is_sret_call && off == 0 && su.sret_call.is_none() {
                                su.sret_call = Some((bb, ii, v));
                            } else if enable_multi_arm && ai == 0 && is_sret_call {
                                // Wave 21 (`sret_multi_arm`): write-only `sret` out-param on
                                // another arm does not escape or read the destination slot; keep
                                // `other_use = true` so this slot is not itself treated as a
                                // single-call temp, without blocking sibling arms from eliding
                                // into it.
                                su.other_use = true;
                            } else {
                                su.other_use = true;
                                su.escapes.push((bb, ii));
                                su.reads.push((bb, ii));
                            }
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        let len_v = ValueId(args[2]);
                        if let Some((dsid, _)) = val_slot[dst_v.index()] {
                            slot_uses[dsid.index()].other_use = true;
                        }
                        if let Some((lsid, _)) = val_slot[len_v.index()] {
                            slot_uses[lsid.index()].other_use = true;
                            slot_uses[lsid.index()].escapes.push((bb, ii));
                        }
                        if val_sret_off[len_v.index()].is_some() {
                            sret_escaped = true;
                        }
                        if let Some((ssid, soff)) = val_slot[src_v.index()] {
                            let su = &mut slot_uses[ssid.index()];
                            su.reads.push((bb, ii));
                            let same_slot = val_slot[dst_v.index()]
                                .is_some_and(|(dsid, _)| dsid == ssid);
                            if !same_slot
                                && soff == 0
                                && su.copy_read.is_none()
                                && let Some(len) = const_copy_bytes(func, rec)
                                && len > 0
                            {
                                su.copy_read = Some((bb, ii, v, dst_v, len));
                            } else {
                                su.other_use = true;
                            }
                        }
                    } else {
                        for &raw in args {
                            let op = ValueId(raw);
                            if let Some((sid, _)) = val_slot[op.index()] {
                                slot_uses[sid.index()].other_use = true;
                                slot_uses[sid.index()].escapes.push((bb, ii));
                                slot_uses[sid.index()].reads.push((bb, ii));
                            }
                        }
                    }
                }
                Opcode::Load => {
                    let addr = ValueId(rec.a);
                    if let Some((sid, _)) = val_slot[addr.index()] {
                        let su = &mut slot_uses[sid.index()];
                        su.other_use = true;
                        su.reads.push((bb, ii));
                    }
                }
                Opcode::Store => {
                    let addr = ValueId(rec.a);
                    let val = ValueId(rec.b);
                    if let Some((sid, _)) = val_slot[addr.index()] {
                        slot_uses[sid.index()].other_use = true;
                    }
                    if let Some((vsid, _)) = val_slot[val.index()] {
                        let su = &mut slot_uses[vsid.index()];
                        su.other_use = true;
                        su.escapes.push((bb, ii));
                        su.reads.push((bb, ii));
                    }
                    if val_sret_off[val.index()].is_some() {
                        sret_escaped = true;
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if !op.is_valid() || op.index() >= n_insts {
                            return;
                        }
                        if let Some((sid, _)) = val_slot[op.index()] {
                            let su = &mut slot_uses[sid.index()];
                            su.other_use = true;
                            su.escapes.push((bb, ii));
                            su.reads.push((bb, ii));
                        }
                        if val_sret_off[op.index()].is_some() {
                            sret_escaped = true;
                        }
                    });
                }
            }
        }
    }

    // 2. Find eligible candidates. Lazily compute DomTree only if at least one candidate exists.
    let mut dom_opt: Option<DomTree> = None;
    let mut used_dest_slots: HashSet<SlotId> = HashSet::default();
    let mut used_caller_sret = false;

    struct PlannedRewrite {
        slot_a: SlotId,
        bb_call: BlockId,
        call_v: ValueId,
        copy_v: ValueId,
        dest: ElideDest,
        move_storage_live: Option<ValueId>,
    }
    let mut planned: Vec<PlannedRewrite> = Vec::new();

    for (si, su) in slot_uses.iter().enumerate() {
        let slot_a = SlotId(si as u32);
        if su.other_use
            || func.slots[si].is_indirect_ret
            || func.is_slot_retired(slot_a)
            || func.slots[si].size < 16
        {
            continue;
        }
        let (Some((bb_call, call_pos, call_v)), Some((bb_copy, copy_pos, copy_v, dst_v, copy_len))) =
            (su.sret_call, su.copy_read)
        else {
            continue;
        };
        if use_count[call_v.index()] != 0 {
            continue;
        }
        let TypeShape::PlaceAddress { pointee } = func.types.shape(func.ty(call_v)) else {
            continue;
        };
        let Some(sret_sa) = func.types.size_align(*pointee) else {
            continue;
        };
        if sret_sa.size != u64::from(func.slots[si].size) || copy_len != sret_sa.size {
            continue;
        }

        // Verify straight-line or single-predecessor Goto chain from bb_call to bb_copy.
        let mut chain: Vec<BlockId> = Vec::new();
        if bb_call == bb_copy {
            if call_pos >= copy_pos {
                continue;
            }
            chain.push(bb_call);
        } else {
            let mut cur = bb_call;
            let mut ok = false;
            chain.push(cur);
            for _ in 0..4 {
                let Terminator::Goto(jt) = func.blocks[cur.index()].term else {
                    break;
                };
                if pred_cnt[jt.block.index()] != 1 || chain.contains(&jt.block) {
                    break;
                }
                cur = jt.block;
                chain.push(cur);
                if cur == bb_copy {
                    ok = true;
                    break;
                }
            }
            if !ok {
                continue;
            }
        }

        // Classify destination `dst_v`.
        let call_rec = func.inst(call_v);
        let call_args = func.extra_slice(call_rec.a, call_rec.b);
        let mut move_storage_live: Option<ValueId> = None;

        let dest = if let Some((ds, doff)) = val_slot[dst_v.index()] {
            if ds == slot_a
                || func.is_slot_retired(ds)
                || used_dest_slots.contains(&ds)
                || u32::try_from(doff).is_err()
                || doff
                    .checked_add(copy_len)
                    .is_none_or(|e| e > u64::from(func.slots[ds.index()].size))
                || u64::from(func.slots[ds.index()].align) < sret_sa.align
                || !doff.is_multiple_of(sret_sa.align)
            {
                continue;
            }
            // `ds` must NOT be passed in `call_args[1..]`.
            if call_args[1..]
                .iter()
                .any(|&raw| val_slot[raw as usize].is_some_and(|(s, _)| s == ds))
            {
                continue;
            }
            let dsu = &slot_uses[ds.index()];
            // `ds` must NOT have escaped before `call_v`.
            if !dsu.escapes.is_empty() {
                if func.blocks[bb_call.index()].loop_depth != 0 {
                    continue;
                }
                let dom = dom_opt.get_or_insert_with(|| DomTree::build(func));
                let all_after_copy = dsu.escapes.iter().all(|&(eb, epos)| {
                    (eb == bb_copy && epos > copy_pos)
                        || (eb != bb_copy && eb != bb_call && dom.dominates(bb_copy, eb))
                });
                if !all_after_copy {
                    continue;
                }
            }
            // Unwind safety: if callee may unwind, ensure `ds` is never read outside the normal
            // post-copy region (never read in cold/cleanup blocks or non-dominated blocks).
            if !func.is_nounwind {
                let dom = dom_opt.get_or_insert_with(|| DomTree::build(func));
                let reads_safe = dsu.reads.iter().all(|&(rb, rpos)| {
                    !func.blocks[rb.index()].is_cold
                        && ((rb == bb_copy && rpos > copy_pos)
                            || (rb != bb_copy && dom.dominates(bb_copy, rb)))
                });
                if !reads_safe {
                    continue;
                }
            }
            // Check StorageLive(ds) between call_v and copy_v:
            let mut sl_between_bad = false;
            for &(sl_bb, sl_pos, sl_v) in &dsu.storage_live_in {
                let in_between = if bb_call == bb_copy {
                    sl_bb == bb_call && sl_pos > call_pos && sl_pos < copy_pos
                } else {
                    (sl_bb == bb_call && sl_pos > call_pos)
                        || (sl_bb == bb_copy && sl_pos < copy_pos)
                        || chain[1..chain.len().saturating_sub(1)].contains(&sl_bb)
                };
                if in_between {
                    if sl_bb == bb_call && move_storage_live.is_none() {
                        move_storage_live = Some(sl_v);
                    } else {
                        sl_between_bad = true;
                        break;
                    }
                }
            }
            if sl_between_bad {
                continue;
            }
            ElideDest::LocalSlot { sid: ds, off: doff }
        } else if let Some(doff) = val_sret_off[dst_v.index()]
            && let Some((sp, sret_sz, sret_align)) = caller_sret
        {
            if used_caller_sret
                || sret_escaped
                || u32::try_from(doff).is_err()
                || doff.checked_add(copy_len).is_none_or(|e| e > sret_sz)
                || sret_align < sret_sa.align
                || !doff.is_multiple_of(sret_sa.align)
            {
                continue;
            }
            if call_args[1..]
                .iter()
                .any(|&raw| val_sret_off[raw as usize].is_some())
            {
                continue;
            }
            ElideDest::CallerSret {
                sret_p: sp,
                off: doff,
            }
        } else {
            continue;
        };

        // 3. Verify no intervening instruction strictly between `call_v` and `copy_v` reads or
        //    clobbers `dest` (or emits StorageDead on `ds`).
        let dst_dom = match dest {
            ElideDest::LocalSlot { sid, .. } => func.slots[sid.index()].alias,
            ElideDest::CallerSret { sret_p, .. } => {
                let d = func.inst(sret_p).alias;
                if d.is_none() {
                    AliasDomain::unique(0)
                } else {
                    d
                }
            }
        };
        let mut intervening_hazard = false;
        for (ci, &blk_id) in chain.iter().enumerate() {
            let insts = &func.blocks[blk_id.index()].insts;
            let start = if ci == 0 { call_pos + 1 } else { 0 };
            let end = if ci + 1 == chain.len() {
                copy_pos
            } else {
                insts.len()
            };
            let norm_dom = |d: AliasDomain| {
                if d.is_none() {
                    AliasDomain::SHARED_UNKNOWN
                } else {
                    d
                }
            };
            let esc = func.blocks[blk_id.index()].escape_out;
            for &mid_v in &insts[start..end] {
                let mr = func.inst(mid_v);
                if mr.is_dead() {
                    continue;
                }
                match mr.op {
                    Opcode::StorageDead => {
                        if let ElideDest::LocalSlot { sid, .. } = dest
                            && mr.aux == sid.0
                        {
                            intervening_hazard = true;
                            break;
                        }
                    }
                    Opcode::Load => {
                        let ptr = ValueId(mr.a);
                        let m_dom = norm_dom(if mr.alias.is_none() {
                            func.ptr_access_alias(ptr)
                        } else {
                            mr.alias
                        });
                        let touches_dst = match dest {
                            ElideDest::LocalSlot { sid, .. } => {
                                if let Some((ps, _)) = val_slot[ptr.index()] {
                                    ps == sid
                                } else {
                                    m_dom.is_shared_unknown()
                                        || write_may_clobber_read(dst_dom, m_dom, esc)
                                }
                            }
                            ElideDest::CallerSret { .. } => {
                                val_sret_off[ptr.index()].is_some()
                                    || m_dom.is_shared_unknown()
                                    || write_may_clobber_read(dst_dom, m_dom, esc)
                            }
                        };
                        if touches_dst {
                            intervening_hazard = true;
                            break;
                        }
                    }
                    Opcode::Store => {
                        let ptr = ValueId(mr.a);
                        let m_dom = norm_dom(if mr.alias.is_none() {
                            func.ptr_access_alias(ptr)
                        } else {
                            mr.alias
                        });
                        let touches_dst = match dest {
                            ElideDest::LocalSlot { sid, .. } => {
                                if let Some((ps, _)) = val_slot[ptr.index()] {
                                    ps == sid
                                } else {
                                    m_dom.is_shared_unknown()
                                        || write_may_clobber_read(m_dom, dst_dom, esc)
                                }
                            }
                            ElideDest::CallerSret { .. } => {
                                val_sret_off[ptr.index()].is_some()
                                    || m_dom.is_shared_unknown()
                                    || write_may_clobber_read(m_dom, dst_dom, esc)
                            }
                        };
                        if touches_dst {
                            intervening_hazard = true;
                            break;
                        }
                    }
                    Opcode::CopyBytes => {
                        let margs = func.extra_slice(mr.a, mr.b);
                        let dst_hit = margs.first().is_some_and(|&a| match dest {
                            ElideDest::LocalSlot { sid, .. } => val_slot[a as usize].map_or_else(
                                || {
                                    let w_dom = norm_dom(if mr.alias.is_none() {
                                        func.ptr_access_alias(ValueId(a))
                                    } else {
                                        mr.alias
                                    });
                                    w_dom.is_shared_unknown()
                                        || write_may_clobber_read(w_dom, dst_dom, esc)
                                },
                                |(s, _)| s == sid,
                            ),
                            ElideDest::CallerSret { .. } => {
                                let w_dom = norm_dom(if mr.alias.is_none() {
                                    func.ptr_access_alias(ValueId(a))
                                } else {
                                    mr.alias
                                });
                                val_sret_off[a as usize].is_some()
                                    || w_dom.is_shared_unknown()
                                    || write_may_clobber_read(w_dom, dst_dom, esc)
                            }
                        });
                        let src_hit = mr.op == Opcode::CopyBytes
                            && margs.get(1).is_some_and(|&a| match dest {
                                ElideDest::LocalSlot { sid, .. } => val_slot[a as usize]
                                    .map_or_else(
                                        || {
                                            let r_dom = norm_dom(func.ptr_access_alias(ValueId(a)));
                                            r_dom.is_shared_unknown()
                                                || write_may_clobber_read(dst_dom, r_dom, esc)
                                        },
                                        |(s, _)| s == sid,
                                    ),
                                ElideDest::CallerSret { .. } => {
                                    let r_dom = norm_dom(func.ptr_access_alias(ValueId(a)));
                                    val_sret_off[a as usize].is_some()
                                        || r_dom.is_shared_unknown()
                                        || write_may_clobber_read(dst_dom, r_dom, esc)
                                }
                            });
                        if dst_hit || src_hit {
                            intervening_hazard = true;
                            break;
                        }
                    }
                    Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::InlineAsm
                    | Opcode::HeapFree => {
                        if !is_pure_alloc_call(func, mr) {
                            intervening_hazard = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if intervening_hazard {
                break;
            }
        }
        if intervening_hazard {
            continue;
        }

        // Also avoid rewriting if `bb_call` already has a `StorageDead(ds)` before `call_v`
        // when we're moving `StorageLive(ds)` before `call_v` — actually moving `StorageLive(ds)`
        // before `call_v` is still after any earlier `StorageDead(ds)`? Not if `StorageDead` is
        // between `call_v` and `sl_v`, which we already rejected above! Just ensure no `ds` access
        // exists in `bb_call` BEFORE `call_v` when `move_storage_live.is_some()`.
        if move_storage_live.is_some()
            && let ElideDest::LocalSlot { sid, .. } = dest
        {
            let used_before = func.blocks[bb_call.index()].insts[..call_pos]
                .iter()
                .any(|&pv| {
                    let pr = func.inst(pv);
                    if pr.is_dead() {
                        return false;
                    }
                    let mut hit = pr.op == Opcode::StorageDead && pr.aux == sid.0;
                    func.for_each_operand(pv, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && val_slot[op.index()].is_some_and(|(s, _)| s == sid)
                        {
                            hit = true;
                        }
                    });
                    hit
                });
            if used_before {
                continue;
            }
        }

        match dest {
            ElideDest::LocalSlot { sid, .. } => {
                used_dest_slots.insert(sid);
            }
            ElideDest::CallerSret { .. } => {
                used_caller_sret = true;
            }
        }
        planned.push(PlannedRewrite {
            slot_a,
            bb_call,
            call_v,
            copy_v,
            dest,
            move_storage_live,
        });
    }

    if planned.is_empty() {
        return false;
    }

    // 4. Apply all planned rewrites grouped by `bb_call`.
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

    let mut by_block: HashMap<BlockId, Vec<PlannedRewrite>> = HashMap::default();
    let mut kill_sl: HashSet<ValueId> = HashSet::default();
    for p in planned {
        if let Some(sl) = p.move_storage_live {
            kill_sl.insert(sl);
        }
        by_block.entry(p.bb_call).or_default().push(p);
    }

    let mut sorted_blocks: Vec<_> = by_block.into_iter().collect();
    sorted_blocks.sort_by_key(|(bb, _)| bb.0);

    let mut retired_slots: Vec<SlotId> = Vec::new();
    for (bb, rewrites) in sorted_blocks {
        let mut by_call: HashMap<ValueId, PlannedRewrite> = HashMap::default();
        for rw in rewrites {
            by_call.insert(rw.call_v, rw);
        }
        let old_insts = func.blocks[bb.index()].insts.clone();
        let mut new_insts = Vec::with_capacity(old_insts.len() + by_call.len() * 3);
        for v in old_insts {
            if kill_sl.contains(&v) {
                func.insts_mut()[v.index()].mark_dead();
                continue;
            }
            if let Some(rw) = by_call.remove(&v) {
                let call_rec = func.inst(rw.call_v);
                let old_args: Vec<u32> = func.extra_slice(call_rec.a, call_rec.b).to_vec();
                let old_arg0_ty = func.ty(ValueId(old_args[0]));
                let (base_v, base_dom, off) = match rw.dest {
                    ElideDest::LocalSlot { sid, off } => {
                        let dom = func.slots[sid.index()].alias;
                        if rw.move_storage_live.is_some() {
                            let sl = func.alloc_inst(
                                InstRec::new(Opcode::StorageLive, AliasDomain::NONE, sid.0, 0, 0),
                                unit_ty,
                                ValueFact::Unknown,
                            );
                            new_insts.push(sl);
                        }
                        let slot_ty = func.slots[sid.index()].ty;
                        let sa_ty = func
                            .types
                            .intern_shape(TypeShape::PlaceAddress { pointee: slot_ty });
                        let sa = func.alloc_inst(
                            InstRec::new(Opcode::SlotAddr, dom, sid.0, 0, 0),
                            sa_ty,
                            ValueFact::NonNull,
                        );
                        new_insts.push(sa);
                        (sa, dom, off)
                    }
                    ElideDest::CallerSret { sret_p, off } => {
                        let d = func.inst(sret_p).alias;
                        let dom = if d.is_none() {
                            AliasDomain::unique(0)
                        } else {
                            d
                        };
                        (sret_p, dom, off)
                    }
                };
                let ptr_v = if off == 0 {
                    base_v
                } else {
                    let fa = func.alloc_inst(
                        InstRec::new(Opcode::FieldAddr, base_dom, off as u32, base_v.0, 0),
                        ptr_u8_ty,
                        ValueFact::NonNull,
                    );
                    new_insts.push(fa);
                    fa
                };
                let new_arg0 = if func.ty(ptr_v) == old_arg0_ty {
                    ptr_v
                } else {
                    let cast = func.alloc_inst(
                        InstRec::new(
                            Opcode::Cast,
                            base_dom,
                            encode_cast(CastKind::PtrToPtr),
                            ptr_v.0,
                            0,
                        ),
                        old_arg0_ty,
                        ValueFact::NonNull,
                    );
                    new_insts.push(cast);
                    cast
                };
                let mut new_args = old_args;
                new_args[0] = new_arg0.0;
                let (ea, eb) = func.push_extra(&new_args);
                func.insts_mut()[rw.call_v.index()].a = ea;
                func.insts_mut()[rw.call_v.index()].b = eb;
                func.insts_mut()[rw.copy_v.index()].mark_dead();
                retired_slots.push(rw.slot_a);
                stats.narrow_or_inplace_copies += 1;
            }
            new_insts.push(v);
        }
        func.blocks[bb.index()].insts = new_insts;
    }
    for sid in retired_slots {
        func.retire_slot_and_erase_markers(sid);
    }
    true
}
