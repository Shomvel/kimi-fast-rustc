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

#[derive(Clone, Copy)]
enum ElideDest {
    LocalSlot { sid: SlotId, off: u64 },
    CallerSret { sret_p: ValueId, off: u64 },
}

impl ElideDest {
    fn alias(self, f: &Function) -> AliasDomain {
        match self {
            Self::LocalSlot { sid, .. } => f.slots[sid.index()].alias,
            Self::CallerSret { sret_p, .. } => sret_alias(f, sret_p),
        }
    }
}

pub(super) fn run_sret_call_slot_elision(
    func: &mut Function,
    stats: &mut MemcpyOptStats,
    rpo: &[BlockId],
) -> bool {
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
        if !run_one_round(func, stats, rpo) {
            break;
        }
        any_changed = true;
    }
    any_changed
}

fn run_one_round(func: &mut Function, stats: &mut MemcpyOptStats, rpo: &[BlockId]) -> bool {
    let n_slots = func.slots.len();
    let caller_sret = caller_sret_layout(func);
    let mut used = vec![false; func.num_insts()];
    let offsets = ReturnOffsets::trace(func, rpo, caller_sret.map(|c| c.0), Some(&mut used));
    let multi_arm = !kfrc_cfg_ir::PassEnv::get().is_disabled("sret_multi_arm");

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
    let pred_cnt = func.incoming_counts(func.block_ids());

    // 1. Classify uses. A pointer escaping as a value also counts as a read.
    impl SlotUses {
        fn escape(&mut self, bb: BlockId, pos: usize) {
            self.other_use = true;
            self.escapes.push((bb, pos));
            self.reads.push((bb, pos));
        }
    }
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        let escape = |op: ValueId, pos, uses: &mut [SlotUses], escaped: &mut bool| {
            if let Some((sid, _)) = offsets.slot(op) {
                uses[sid.index()].escape(bb, pos);
            } else if offsets.caller(op).is_some() {
                *escaped = true;
            }
        };
        func.for_each_term_operand(&block.term, |op| {
            if !matches!(block.term, Terminator::Return(_)) || caller_sret.is_none_or(|c| c.0 != op)
            {
                escape(op, block.insts.len(), &mut slot_uses, &mut sret_escaped);
            }
        });
        for (ii, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() || projection_offset(rec).is_some() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Escape | Opcode::StorageDead => {}
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        slot_uses[si].storage_live_in.push((bb, ii, v));
                    }
                }
                Opcode::Call => {
                    let args = func.extra_slice(rec.a, rec.b);
                    let is_sret_call =
                        matches!(func.types.shape(func.ty(v)), TypeShape::PlaceAddress { .. });
                    for (ai, &raw) in args.iter().enumerate() {
                        let op = ValueId(raw);
                        let output = is_sret_call && ai == 0;
                        if !(multi_arm && output) && offsets.caller(op).is_some() {
                            sret_escaped = true;
                        }
                        if let Some((sid, off)) = offsets.slot(op) {
                            let su = &mut slot_uses[sid.index()];
                            if output && off == 0 && su.sret_call.is_none() {
                                su.sret_call = Some((bb, ii, v));
                            } else if multi_arm && output {
                                // Another arm writes the slot without reading or escaping it.
                                su.other_use = true;
                            } else {
                                su.escape(bb, ii);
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
                        if let Some((dsid, _)) = offsets.slot(dst_v) {
                            slot_uses[dsid.index()].other_use = true;
                        }
                        if let Some((lsid, _)) = offsets.slot(len_v) {
                            slot_uses[lsid.index()].other_use = true;
                            slot_uses[lsid.index()].escapes.push((bb, ii));
                        }
                        if offsets.caller(len_v).is_some() {
                            sret_escaped = true;
                        }
                        if let Some((ssid, soff)) = offsets.slot(src_v) {
                            let su = &mut slot_uses[ssid.index()];
                            su.reads.push((bb, ii));
                            let same_slot =
                                offsets.slot(dst_v).is_some_and(|(dsid, _)| dsid == ssid);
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
                            if let Some((sid, _)) = offsets.slot(ValueId(raw)) {
                                slot_uses[sid.index()].escape(bb, ii);
                            }
                        }
                    }
                }
                Opcode::Load | Opcode::Store => {
                    if let Some((sid, _)) = offsets.slot(ValueId(rec.a)) {
                        let su = &mut slot_uses[sid.index()];
                        su.other_use = true;
                        if rec.op == Opcode::Load {
                            su.reads.push((bb, ii));
                        }
                    }
                    if rec.op == Opcode::Store {
                        escape(ValueId(rec.b), ii, &mut slot_uses, &mut sret_escaped);
                    }
                }
                _ => func.for_each_rec_operand(rec, |op| {
                    escape(op, ii, &mut slot_uses, &mut sret_escaped);
                }),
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
        call_pos: usize,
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
        if used[call_v.index()] {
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
        let mut chain = vec![bb_call];
        let mut cur = bb_call;
        while cur != bb_copy && chain.len() <= 4 {
            let Terminator::Goto(jt) = func.blocks[cur.index()].term else {
                break;
            };
            if pred_cnt[jt.block.index()] != 1 || chain.contains(&jt.block) {
                break;
            }
            cur = jt.block;
            chain.push(cur);
        }
        if cur != bb_copy || (bb_call == bb_copy && call_pos >= copy_pos) {
            continue;
        }

        // Classify destination `dst_v`.
        let call_rec = func.inst(call_v);
        let call_args = func.extra_slice(call_rec.a, call_rec.b);
        let mut move_storage_live: Option<ValueId> = None;

        let dest = if let Some((ds, doff)) = offsets.slot(dst_v) {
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
                .any(|&raw| offsets.slot(ValueId(raw)).is_some_and(|(s, _)| s == ds))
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
        } else if let Some(doff) = offsets.caller(dst_v)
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
                .any(|&raw| offsets.caller(ValueId(raw)).is_some())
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
        let dst_dom = dest.alias(func);
        let hazard = chain.iter().any(|&bb| {
            let block = &func.blocks[bb.index()];
            let start = if bb == bb_call { call_pos + 1 } else { 0 };
            let end = if bb == bb_copy {
                copy_pos
            } else {
                block.insts.len()
            };
            let touches = |ptr: ValueId, alias: AliasDomain, write: bool| {
                match dest {
                    ElideDest::LocalSlot { sid, .. } => {
                        if let Some((slot, _)) = offsets.slot(ptr) {
                            return sid == slot;
                        }
                    }
                    ElideDest::CallerSret { .. } if offsets.caller(ptr).is_some() => return true,
                    _ => {}
                }
                // A read can observe the new destination. A write can
                // overwrite it. Alias checks are directional.
                let (writer, reader) = if write {
                    (alias, dst_dom)
                } else {
                    (dst_dom, alias)
                };
                alias.is_shared_unknown()
                    || write_may_clobber_read(writer, reader, block.escape_out)
            };
            block.insts[start..end].iter().any(|&v| {
                let r = func.inst(v);
                if r.is_dead() {
                    return false;
                }
                match r.op {
                    Opcode::StorageDead => {
                        matches!(dest, ElideDest::LocalSlot { sid, .. } if sid.0 == r.aux)
                    }
                    Opcode::Load | Opcode::Store => touches(
                        ValueId(r.a),
                        func.memory_access_alias(r),
                        r.op == Opcode::Store,
                    ),
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(r.a, r.b);
                        args.first().is_some_and(|&a| {
                            touches(ValueId(a), func.memory_access_alias(r), true)
                        }) || args.get(1).is_some_and(|&a| {
                            touches(ValueId(a), func.ptr_access_alias(ValueId(a)), false)
                        })
                    }
                    Opcode::Call | Opcode::CallIndirect | Opcode::InlineAsm | Opcode::HeapFree => {
                        !crate::is_allocation(func, v)
                    }
                    _ => false,
                }
            })
        });
        if hazard {
            continue;
        }

        // Hoisting StorageLive must not extend a previous lifetime.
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
                        if offsets.slot(op).is_some_and(|(s, _)| s == sid) {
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
            call_pos,
            copy_v,
            dest,
            move_storage_live,
        });
    }

    if planned.is_empty() {
        return false;
    }

    // 4. Apply all planned rewrites grouped by `bb_call`.
    let unit_ty = func.types.intern_unit();
    let u8_ty = func.types.intern_int(IntegerWidth::W8, false);
    let ptr_u8_ty = func
        .types
        .intern_thin_ptr(u8_ty, kfrc_body::Mutability::Mut);

    // Emit in original block/instruction order so newly allocated ValueIds
    // remain deterministic. Each call has at most one return slot.
    planned.sort_unstable_by_key(|rw| (rw.bb_call.0, rw.call_pos));
    let moved: HashSet<_> = planned.iter().filter_map(|p| p.move_storage_live).collect();
    for group in planned.chunk_by(|a, b| a.bb_call == b.bb_call) {
        let bb = group[0].bb_call;
        let mut calls = group.iter().peekable();
        let old_insts = std::mem::take(&mut func.blocks[bb.index()].insts);
        let mut new_insts = Vec::with_capacity(old_insts.len() + group.len() * 3);
        for v in old_insts {
            if !moved.is_empty() && moved.contains(&v) {
                func.insts_mut()[v.index()].mark_dead();
                continue;
            }
            if let Some(rw) = calls.next_if(|rw| rw.call_v == v) {
                let call_rec = func.inst(rw.call_v);
                let old_args: Vec<u32> = func.extra_slice(call_rec.a, call_rec.b).to_vec();
                let old_arg0_ty = func.ty(ValueId(old_args[0]));
                let base_dom = rw.dest.alias(func);
                let (base_v, off) = match rw.dest {
                    ElideDest::LocalSlot { sid, off } => {
                        if rw.move_storage_live.is_some() {
                            let sl = func.alloc_value(
                                InstRec::new(Opcode::StorageLive, AliasDomain::NONE, sid.0, 0, 0),
                                unit_ty,
                            );
                            new_insts.push(sl);
                        }
                        let slot_ty = func.slots[sid.index()].ty;
                        let sa_ty = func
                            .types
                            .intern_shape(TypeShape::PlaceAddress { pointee: slot_ty });
                        let sa = func.alloc_inst(
                            InstRec::new(Opcode::SlotAddr, base_dom, sid.0, 0, 0),
                            sa_ty,
                            ValueFact::NonNull,
                        );
                        new_insts.push(sa);
                        (sa, off)
                    }
                    ElideDest::CallerSret { sret_p, off } => (sret_p, off),
                };
                let ptr_v = if off == 0 {
                    base_v
                } else {
                    let fa = func.alloc_inst(
                        InstRec::field_addr(base_dom, base_v, off as u32),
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
                stats.narrow_or_inplace_copies += 1;
            }
            new_insts.push(v);
        }
        func.blocks[bb.index()].insts = new_insts;
    }
    for rw in planned {
        func.retire_slot_and_erase_markers(rw.slot_a);
    }
    true
}
