//! Semantic Enum Variant Copy Trimming (`variant_copy_trim`, Phase U4).
//!
//! When `CopyBytes(dst, src, N)` copies a large local enum slot (`N >= 24`) and
//! `SemanticQuery` + `EnumLayout` prove that `src` holds a single active variant `v_idx`
//! whose tag + payload fields occupy strictly fewer bytes `[0, active_end)` (`active_end + 8 <= N`),
//! trims the copy length from `N` down to `active_end`, skipping uninitialized tail padding /
//! inactive variant payload bytes (e.g. `regex-syntax::Ast`/`Hir`, `serde_json::Value`).

use super::*;
use kfrc_body::TagEncoding;
use kfrc_cfg_ir::ir::DomTree;

/// Compute the exact maximum occupied byte extent `[0, max_end)` of variant `v_idx` for enum `ty`,
/// covering BOTH the enum tag field and every payload field of `v_idx`.
/// Returns `None` conservatively if `ty` is a union, lacks complete `EnumLayout` / `AggregateLayout`,
/// or any field lacks `size_align`.
pub(crate) fn variant_active_byte_end(
    func: &Function,
    ty: kfrc_body::TyId,
    v_idx: u32,
) -> Option<u64> {
    if func.types.is_union(ty) {
        return None;
    }
    let total_sz = func.types.size_align(ty)?.size;
    let el = func.types.enum_layout(ty)?;
    let tag_fl = el.tag?;
    let agg = func.types.aggregate(ty)?;
    if agg.variants.len() < 2 {
        return None;
    }
    let v_fields = agg.variants.get(v_idx as usize)?;
    let tag_sz = func.types.size_align(tag_fl.ty)?.size;
    let mut max_end = tag_fl.offset.checked_add(tag_sz)?;
    for fl in v_fields {
        let f_sz = func.types.size_align(fl.ty)?.size;
        if f_sz > 0 {
            let fend = fl.offset.checked_add(f_sz)?;
            if fend > max_end {
                max_end = fend;
            }
        }
    }
    if max_end == 0 || max_end > total_sz {
        return None;
    }
    Some(max_end)
}

/// Map a proven scalar tag value `raw_tag` (read from or written to `el.tag`) uniquely to a
/// variant index `v_idx` via `EnumLayout::encoding`.
fn variant_from_tag_value(el: &kfrc_body::EnumLayout, raw_tag: u64) -> Option<u32> {
    let raw = u128::from(raw_tag);
    match &el.encoding {
        TagEncoding::Direct { discriminants } => {
            let mut found = None;
            for (i, &d) in discriminants.iter().enumerate() {
                if d == raw {
                    if found.is_some() {
                        return None;
                    }
                    found = u32::try_from(i).ok();
                }
            }
            found
        }
        TagEncoding::Niche {
            untagged_variant,
            niche_variants,
            niche_start,
        } => {
            let n_start = *niche_variants.start();
            let n_end = *niche_variants.end();
            if n_start > n_end {
                return None;
            }
            let count = u128::from(n_end - n_start);
            let niche_hi = niche_start.checked_add(count)?;
            if raw >= *niche_start && raw <= niche_hi {
                let delta = u32::try_from(raw - *niche_start).ok()?;
                Some(n_start + delta)
            } else {
                Some(*untagged_variant)
            }
        }
        TagEncoding::Single { variant, .. } => Some(*variant),
        TagEncoding::Empty => None,
    }
}

/// Trim oversized `CopyBytes(dst, src, N)` copying a local enum `StackSlot` whose active variant
/// is proven to occupy strictly fewer bytes than `N`.
pub(super) fn run_variant_copy_trim(
    func: &mut Function,
    cache: &mut crate::OptCache,
    stats: &mut MemcpyOptStats,
) {
    if kfrc_cfg_ir::PassEnv::get().is_disabled("variant_copy_trim") || func.slots.is_empty() {
        return;
    }
    let has_enum_slot = func
        .slots
        .iter()
        .any(|s| s.size >= 24 && !func.types.is_union(s.ty) && func.types.enum_layout(s.ty).is_some());
    if !has_enum_slot {
        return;
    }

    // 1. Map every pointer value derived from a local `SlotAddr` to `(SlotId, const_offset)`.
    let nv = func.num_insts();
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; nv];
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some((SlotId(rec.aux), 0)),
                Opcode::Copy => {
                    if (rec.a as usize) < nv {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if (rec.a as usize) < nv {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < nv
                        && let Some((sid, base_off)) = val_slot[rec.a as usize]
                        && let Some(no) = base_off.checked_add(u64::from(rec.aux))
                    {
                        val_slot[v.index()] = Some((sid, no));
                    }
                }
                _ => {}
            }
        }
    }

    // 2. Track per-slot mutation count/blocks and escape status so cross-block dominating tag
    //    proofs are ONLY trusted when the slot is never mutated outside blocks dominating the tag load.
    let mut candidate = false;
    let n_slots = func.slots.len();
    let mut slot_mut_blocks: Vec<Vec<BlockId>> = vec![Vec::new(); n_slots];
    let mut slot_escaped: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
    // Map `(SlotId, tag_offset)` -> list of `(BlockId, load_v)` tag loads.
    let mut slot_tag_loads: Vec<Vec<(BlockId, ValueId)>> = vec![Vec::new(); n_slots];

    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Store => {
                    if let Some((sid, _)) = val_slot.get(rec.a as usize).copied().flatten() {
                        if !slot_mut_blocks[sid.index()].contains(&bb) {
                            slot_mut_blocks[sid.index()].push(bb);
                        }
                    }
                    if let Some((sid, _)) = val_slot.get(rec.b as usize).copied().flatten() {
                        slot_escaped[sid.index()] = true;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        if let Some((sid, 0)) = val_slot[args[1] as usize] {
                            let slot = &func.slots[sid.index()];
                            candidate |= slot.size >= 24
                                && !func.types.is_union(slot.ty)
                                && func.types.enum_layout(slot.ty).is_some();
                        }
                        if let Some((sid, _)) = val_slot.get(args[0] as usize).copied().flatten() {
                            if !slot_mut_blocks[sid.index()].contains(&bb) {
                                slot_mut_blocks[sid.index()].push(bb);
                            }
                        }
                    }
                }
                Opcode::Load => {
                    if let Some((sid, base_off)) = val_slot.get(rec.a as usize).copied().flatten()
                        && let Some(off) = base_off.checked_add(u64::from(rec.aux))
                        && let Some(el) = func.types.enum_layout(func.slots[sid.index()].ty)
                        && let Some(tag_fl) = el.tag
                        && off == tag_fl.offset
                        && func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(tag_fl.ty).map(|s| s.size)
                    {
                        slot_tag_loads[sid.index()].push((bb, v));
                    }
                }
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots && !slot_mut_blocks[si].contains(&bb) {
                        slot_mut_blocks[si].push(bb);
                    }
                }
                Opcode::Call => {
                    let allow_sret_trim = !kfrc_cfg_ir::PassEnv::get().is_disabled("variant_trim_sret");
                    let is_sret_call = allow_sret_trim
                        && (matches!(
                            func.types.shape(func.ty(v)),
                            TypeShape::PlaceAddress { .. }
                        ) || func
                            .callees
                            .get(rec.aux as usize)
                            .is_some_and(|c| matches!(c.abi.ret, kfrc_body::PassMode::Indirect)));
                    let args = func.extra_slice(rec.a, rec.b);
                    for (ai, &raw) in args.iter().enumerate() {
                        if let Some((sid, off)) = val_slot.get(raw as usize).copied().flatten() {
                            if !slot_mut_blocks[sid.index()].contains(&bb) {
                                slot_mut_blocks[sid.index()].push(bb);
                            }
                            // An `sret` output slot (`args[0]` at offset 0) is written by the callee
                            // and never captured past call return, so keep it eligible for post-call
                            // dominating-tag `variant_copy_trim` (e.g. `Result<(), LargeErr>` `Ok(())`).
                            if !(is_sret_call && ai == 0 && off == 0) {
                                slot_escaped[sid.index()] = true;
                            }
                        }
                    }
                }
                Opcode::CallIndirect | Opcode::InlineAsm | Opcode::Escape => {
                    func.for_each_operand(v, |op| {
                        if let Some((sid, _)) = val_slot.get(op.index()).copied().flatten() {
                            slot_escaped[sid.index()] = true;
                            if !slot_mut_blocks[sid.index()].contains(&bb) {
                                slot_mut_blocks[sid.index()].push(bb);
                            }
                        }
                    });
                }
                _ => {}
            }
        }
    }

    if !candidate {
        return;
    }
    let dom = DomTree::build(func);
    let env = kfrc_cfg_ir::PassEnv::get();
    let semantic = if env.is_disabled("lattice") || env.is_disabled("semantic_query_wiring") {
        None
    } else {
        Some(cache.semantic_with_dom(func, true, Some(&dom)))
    };
    let owned_dr = if semantic.is_none_or(|s| s.dom_rel.is_none())
        && !crate::semantic::DomRelationTable::should_skip(func)
    {
        let vals = semantic.map_or(&[][..], |s| s.vals.as_slice());
        Some(crate::semantic::DomRelationTable::build_with_vals(
            func, &dom, vals,
        ))
    } else {
        None
    };
    let sem_vals = semantic.map_or(&[][..], |s| s.vals.as_slice());
    let dom_rel = semantic
        .and_then(|s| s.dom_rel.as_ref())
        .or(owned_dr.as_ref());

    // 3. Collect trimmable `(bb, inst_pos, copy_v, trimmed_len, len_ty)` rewrites.
    let mut trims: Vec<(BlockId, usize, ValueId, u64, kfrc_body::TyId)> = Vec::new();
    {
        let query = crate::semantic::SemanticQuery::new(func, sem_vals, dom_rel);

        for &bb in &dom.rpo {
            let bi = bb.index();
            // Same-block active variant tracker per slot (cleared on any write/call clobbering that slot).
            let mut local_variant: HashMap<SlotId, u32> = HashMap::default();
            let mut local_clobbered: HashSet<SlotId> = HashSet::default();

            for (pos, &v) in func.blocks[bi].insts.iter().enumerate() {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Store => {
                        let dst_ptr = ValueId(rec.a);
                        let val = ValueId(rec.b);
                        if let Some((sid, base_off)) = val_slot.get(dst_ptr.index()).copied().flatten()
                            && let Some(off) = base_off.checked_add(u64::from(rec.aux))
                        {
                            local_clobbered.insert(sid);
                            let slot_ty = func.slots[sid.index()].ty;
                            if let Some(el) = func.types.enum_layout(slot_ty) {
                                if off == 0
                                    && func.ty(val) == slot_ty
                                    && let Some(v_idx) = query.known_single_variant(val, Some(bb))
                                {
                                    local_variant.insert(sid, v_idx);
                                } else if let Some(tag_fl) = el.tag
                                    && off == tag_fl.offset
                                    && func.types.size_align(func.ty(val)).map(|s| s.size)
                                        == func.types.size_align(tag_fl.ty).map(|s| s.size)
                                    && let Some(c) = query.val_facts(val, Some(bb)).as_const()
                                    && let Some(v_idx) = variant_from_tag_value(el, c)
                                {
                                    local_variant.insert(sid, v_idx);
                                } else if el.tag.is_some_and(|tf| {
                                    let tsz = func.types.size_align(tf.ty).map_or(8, |s| s.size);
                                    let vsz = func.types.size_align(func.ty(val)).map_or(8, |s| s.size);
                                    off < tf.offset.saturating_add(tsz)
                                        && off.saturating_add(vsz) > tf.offset
                                }) {
                                    local_variant.remove(&sid);
                                }
                            }
                        } else {
                            // Unknown write may clobber escaped slots.
                            local_variant.retain(|sid, _| !slot_escaped[sid.index()]);
                        }
                    }
                    Opcode::Call => {
                        let args = func.extra_slice(rec.a, rec.b);
                        for &raw in args {
                            if let Some((sid, _)) = val_slot.get(raw as usize).copied().flatten() {
                                local_variant.remove(&sid);
                                local_clobbered.insert(sid);
                            }
                        }
                        local_variant.retain(|sid, _| !slot_escaped[sid.index()]);
                        for sid_i in 0..n_slots {
                            if slot_escaped[sid_i] {
                                local_clobbered.insert(SlotId(sid_i as u32));
                            }
                        }
                    }
                    Opcode::CallIndirect | Opcode::InlineAsm => {
                        local_variant.retain(|sid, _| !slot_escaped[sid.index()]);
                        for sid_i in 0..n_slots {
                            if slot_escaped[sid_i] {
                                local_clobbered.insert(SlotId(sid_i as u32));
                            }
                        }
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if args.len() < 3 {
                            continue;
                        }
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        let len_v = ValueId(args[2]);

                        if let Some((dst_sid, _)) = val_slot.get(dst_v.index()).copied().flatten() {
                            local_variant.remove(&dst_sid);
                            local_clobbered.insert(dst_sid);
                        } else {
                            local_variant.retain(|sid, _| !slot_escaped[sid.index()]);
                        }

                        let Some(orig_len) = query.val_facts(len_v, Some(bb)).as_const() else {
                            continue;
                        };
                        if orig_len < 24 {
                            continue;
                        }
                        let Some((src_sid, src_off)) =
                            val_slot.get(src_v.index()).copied().flatten()
                        else {
                            continue;
                        };
                        if src_off != 0 || Some(src_sid) == val_slot.get(dst_v.index()).copied().flatten().map(|(s, _)| s) {
                            continue;
                        }
                        let slot_ty = func.slots[src_sid.index()].ty;
                        if u64::from(func.slots[src_sid.index()].size) != orig_len {
                            continue;
                        }
                        let Some(el) = func.types.enum_layout(slot_ty) else {
                            continue;
                        };

                        // Resolve proven single active variant from (a) same-block tag write or
                        // (b) dominating tag load narrowed by `DomRelationTable` (`Switch`/`Branch`)
                        // on a non-escaped slot never mutated after the tag load.
                        let mut proven_variant = local_variant.get(&src_sid).copied();
                        if proven_variant.is_none()
                            && !slot_escaped[src_sid.index()]
                            && !local_clobbered.contains(&src_sid)
                        {
                            for &(load_bb, load_v) in &slot_tag_loads[src_sid.index()] {
                                if !dom.dominates(load_bb, bb) {
                                    continue;
                                }
                                // Ensure every mutation of `src_sid` strictly dominates `load_bb`
                                // (or happened before `load_v` in `load_bb` when `load_bb != bb`).
                                let muts_safe = slot_mut_blocks[src_sid.index()].iter().all(|&mb| {
                                    mb != bb
                                        && dom.dominates(mb, load_bb)
                                        && (mb != load_bb || {
                                            let load_pos = func.blocks[load_bb.index()]
                                                .insts
                                                .iter()
                                                .position(|&x| x == load_v);
                                            let last_mut_pos = func.blocks[load_bb.index()]
                                                .insts
                                                .iter()
                                                .rposition(|&x| {
                                                    let r = func.inst(x);
                                                    !r.is_dead()
                                                        && ((r.op == Opcode::Store
                                                            && val_slot
                                                                .get(r.a as usize)
                                                                .copied()
                                                                .flatten()
                                                                .map(|(s, _)| s)
                                                                == Some(src_sid))
                                                            || (r.op == Opcode::CopyBytes
                                                                && func
                                                                    .extra_slice(r.a, r.b)
                                                                    .first()
                                                                    .and_then(|&d| {
                                                                        val_slot
                                                                            .get(d as usize)
                                                                            .copied()
                                                                            .flatten()
                                                                    })
                                                                    .map(|(s, _)| s)
                                                                    == Some(src_sid))
                                                            || (r.op == Opcode::Call
                                                                && func
                                                                    .extra_slice(r.a, r.b)
                                                                    .iter()
                                                                    .any(|&a| {
                                                                        val_slot
                                                                            .get(a as usize)
                                                                            .copied()
                                                                            .flatten()
                                                                            .map(|(s, _)| s)
                                                                            == Some(src_sid)
                                                                    })))
                                                });
                                            matches!((last_mut_pos, load_pos), (Some(mp), Some(lp)) if mp < lp)
                                        })
                                });
                                if !muts_safe {
                                    continue;
                                }
                                if let Some(tag_c) = query.val_facts(load_v, Some(bb)).as_const()
                                    && let Some(v_idx) = variant_from_tag_value(el, tag_c)
                                {
                                    proven_variant = Some(v_idx);
                                    break;
                                }
                            }
                        }

                        if let Some(v_idx) = proven_variant
                            && let Some(active_end) = variant_active_byte_end(func, slot_ty, v_idx)
                            && active_end + 8 <= orig_len
                        {
                            trims.push((bb, pos, v, active_end, func.ty(len_v)));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // 4. Apply copy-length trims cleanly (inserting fresh `Const(active_end)` right before `CopyBytes`).
    // Process in reverse instruction order per block so earlier insertion indices stay exact.
    trims.sort_by(|a, b| a.0.0.cmp(&b.0.0).then_with(|| b.1.cmp(&a.1)));
    for (bb, pos, copy_v, trimmed_len, len_ty) in trims {
        let cid = func.add_const(ConstData::Scalar(u128::from(trimmed_len)));
        let new_len_v = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            len_ty,
            ValueFact::Const(trimmed_len),
        );
        func.blocks[bb.index()].insts.insert(pos, new_len_v);
        let rec = func.inst(copy_v);
        let start = rec.a as usize;
        let len = rec.b as usize;
        if len >= 3 && start + 2 < func.extra.len() {
            func.extra[start + 2] = new_len_v.0;
            stats.narrow_or_inplace_copies += 1;
        }
    }
}
