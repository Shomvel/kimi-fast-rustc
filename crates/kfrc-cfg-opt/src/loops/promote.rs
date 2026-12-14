use super::*;

/// Loop Scalar Promotion + Partial-Escape Loop SROA (inspired by `forge-opt/src/promote.rs`).
///
/// For natural loops with an unconditional `preheader -> Goto(header)`:
/// identifies loop-invariant unescaped `Local` / `Unique` scalar memory locations (e.g.
/// `&mut self` fields like `fastrand::Rng::seed`, `adler2` `U32X4` accumulators, or
/// partial-escape stack slots whose address only escapes after the loop) that are stored
/// (and optionally loaded) in `header` with zero aliasing writes/calls in the loop.
/// Hoists the initial `Load` into `preheader`, threads the value as a loop-header
/// `BlockParam` (eliminating ALL in-loop loads & stores!), and sinks a single final `Store`
/// onto each loop exit edge.
pub(super) fn run_loop_scalar_promote(
    func: &mut Function,
    callees: &dyn CalleeProvider,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 160 {
        return;
    }
    let mut promoted_loops: HashSet<BlockId> = HashSet::default();
    let unit_ty = func.types.intern(
        TypeShape::Unit,
        Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
    );

    // Recompute DomTree/predecessors/def_block after each promoted loop so inserted writeback
    // blocks never leave stale dominator or predecessor info for outer/subsequent loops!
    for _pass in 0..4 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut def_block = vec![BlockId::NONE; func.num_insts()];
        for &p in &func.param_values {
            def_block[p.index()] = BlockId(0);
        }
        for (bi, b) in func.blocks.iter().enumerate() {
            let bb = BlockId(bi as u32);
            for &p in &b.params {
                def_block[p.index()] = bb;
            }
            for &v in &b.insts {
                if !func.inst(v).is_dead() {
                    def_block[v.index()] = bb;
                }
            }
        }
        let mut promoted_any = false;
        // Visit deepest (innermost) loops first so hot inner loops always own the GPR budget!
        let mut rpo = dom.rpo.clone();
        rpo.sort_by_key(|&bb| std::cmp::Reverse(func.blocks[bb.index()].loop_depth));
        for header in rpo {
        if promoted_loops.contains(&header) || func.blocks[header.index()].is_cold {
            continue;
        }
        let h_pos = dom.rpo_pos[header.index()];
        let mut outside_preds = Vec::new();
        let mut back_preds = Vec::new();
        for &p in &preds[header.index()] {
            if dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            if dom.rpo_pos[p.index()] >= h_pos {
                back_preds.push(p);
            } else {
                outside_preds.push(p);
            }
        }
        if back_preds.is_empty() || outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        if !dom.dominates(preheader, header) {
            continue;
        }
        if !matches!(
            func.blocks[preheader.index()].term,
            Terminator::Goto(t) if t.block == header
        ) {
            continue;
        }

        // Collect natural loop blocks (deterministic RPO order).
        let Some(loop_blocks) = crate::util::collect_natural_loop(&preds, &dom, header, &back_preds)
        else {
            continue;
        };
        let h_depth = func.blocks[header.index()].loop_depth;
        if !PassEnv::get().is_disabled("carried_load")
            && carried_load::run(func, preheader, &loop_blocks, &preds, &dom, &def_block)
        {
            promoted_loops.extend(loop_blocks);
            stats.scalars_promoted += 1;
            promoted_any = true;
            break;
        }
        let allow_cold_call = !PassEnv::get().is_disabled("promote_cold_call");
        let allow_post_loop = !PassEnv::get().is_disabled("promote_post_loop_escape");
        let max_loop_blocks = if allow_cold_call || allow_post_loop { 40 } else { 16 };
        let has_inner_loop = loop_blocks
            .iter()
            .any(|&lb| func.blocks[lb.index()].loop_depth > h_depth);
        if loop_blocks.len() > max_loop_blocks || (has_inner_loop && !allow_post_loop) {
            continue;
        }
        // Skip loops with direct `Return` inside the loop body only when new exit-return writeback is disabled.
        if !(allow_cold_call || allow_post_loop)
            && loop_blocks
                .iter()
                .any(|lb| matches!(func.blocks[lb.index()].term, Terminator::Return(_)))
        {
            continue;
        }

        // Gather loop-wide escape state, calls/traps, and all memory accesses per domain.
        let mut loop_escape = func.blocks[header.index()].escape_in;
        let preheader_escape = func.blocks[preheader.index()].escape_out;
        let mut loop_has_write_call_or_fence = false;
        let mut loop_has_asm_or_opaque = false;
        let mut loop_has_trap_or_call = false;
        let mut bad_domains: HashSet<AliasDomain> = HashSet::default();
        let mut hot_bad_domains: HashSet<AliasDomain> = HashSet::default();
        let mut cold_unsafe_domains: HashSet<AliasDomain> = HashSet::default();
        let mut cold_touch_bbs: HashMap<AliasDomain, Vec<BlockId>> = HashMap::default();
        macro_rules! mark_bad {
            ($dom:expr, $is_cold_bb:expr, $bb:expr, $unsafe_cold:expr) => {{
                let d: AliasDomain = $dom;
                if !d.is_none() {
                    bad_domains.insert(d);
                    if $is_cold_bb {
                        if $unsafe_cold {
                            cold_unsafe_domains.insert(d);
                        }
                        let entry = cold_touch_bbs.entry(d).or_default();
                        if !entry.contains(&$bb) {
                            entry.push($bb);
                        }
                    } else {
                        hot_bad_domains.insert(d);
                    }
                }
            }};
        }

        #[derive(Clone, Debug)]
        struct FieldCand {
            root: ValueId,
            offset: u64,
            size: u64,
            ty: kfrc_body::TyId,
            domain: AliasDomain,
            load_bbs: Vec<BlockId>,
            store_bbs: Vec<BlockId>,
            has_store: bool,
        }

        let sole_latch = if back_preds.len() == 1 && back_preds[0] != header && dom.dominates(header, back_preds[0]) {
            Some(back_preds[0])
        } else {
            None
        };
        let mut domain_fields: HashMap<AliasDomain, Vec<FieldCand>> = HashMap::default();
        let mut hot_domain_fields: HashMap<AliasDomain, Vec<FieldCand>> = HashMap::default();

        for &lb in &loop_blocks {
            let lb_is_cold = func.blocks[lb.index()].infrequent();
            loop_escape = loop_escape.merge(func.blocks[lb.index()].escape_out);
            if matches!(func.blocks[lb.index()].term, Terminator::Trap { .. }) {
                loop_has_trap_or_call = true;
            }
            let lb_insts = func.blocks[lb.index()].insts.clone();
            for v in lb_insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Call => {
                        let cdecl = &func.callees[rec.aux as usize];
                        let summary = callees.get_summary(&cdecl.symbol);
                        let is_no_write = cdecl.atomic_kind.is_none()
                            && summary.is_some_and(|s| s.no_write);
                        if !is_no_write {
                            loop_has_write_call_or_fence = true;
                        }
                        if cdecl.atomic_kind.is_some()
                            || !summary.is_some_and(|s| s.nounwind)
                        {
                            loop_has_trap_or_call = true;
                        }
                        for (ai, &raw) in func.extra_slice(rec.a, rec.b).iter().enumerate() {
                            if (raw as usize) < func.num_insts() {
                                let av = ValueId(raw);
                                let d = func.value_ptr_alias(av);
                                let arg_is_ref_or_nocap = matches!(
                                    func.types.shape(func.ty(av)),
                                    TypeShape::Reference { .. }
                                ) || (ai < 64
                                    && summary
                                        .is_some_and(|s| (s.nocapture_mask & (1u64 << ai)) != 0));
                                mark_bad!(d, lb_is_cold, lb, !arg_is_ref_or_nocap);
                            }
                        }
                    }
                    Opcode::CallIndirect | Opcode::InlineAsm => {
                        loop_has_write_call_or_fence = true;
                        loop_has_trap_or_call = true;
                        if rec.op == Opcode::InlineAsm {
                            loop_has_asm_or_opaque = true;
                        }
                        for &raw in func.extra_slice(rec.a, rec.b) {
                            if (raw as usize) < func.num_insts() {
                                mark_bad!(func.value_ptr_alias(ValueId(raw)), lb_is_cold, lb, true);
                            }
                        }
                    }
                    Opcode::BoundsCheck => {
                        loop_has_trap_or_call = true;
                    }
                    Opcode::HeapAlloc | Opcode::HeapFree | Opcode::Opaque => {
                        // L27: Explicitly block promotion across heap lifecycle ops and Opaque barriers
                        // (prevents write-after-free on loop exit or escaped pointer writes).
                        loop_has_write_call_or_fence = true;
                        loop_has_trap_or_call = true;
                        if rec.op == Opcode::Opaque {
                            loop_has_asm_or_opaque = true;
                        }
                        func.for_each_operand(v, |op| {
                            if op.index() < func.num_insts() {
                                mark_bad!(func.value_ptr_alias(op), lb_is_cold, lb, true);
                            }
                        });
                    }
                    Opcode::BinOp
                        if kfrc_cfg_ir::ir::decode_binop(rec.aux).may_trap()
                            || rec.is_pinned() =>
                    {
                        // L27: Trapping integer Div/Rem/DivExact can exit abnormally mid-loop.
                        loop_has_trap_or_call = true;
                    }
                    Opcode::CopyBytes => {
                        mark_bad!(rec.alias, lb_is_cold, lb, true);
                        for &raw in func.extra_slice(rec.a, rec.b) {
                            if (raw as usize) < func.num_insts() {
                                mark_bad!(func.ptr_access_alias(ValueId(raw)), lb_is_cold, lb, true);
                            }
                        }
                    }
                    Opcode::Load | Opcode::Store => {
                        let is_store = rec.op == Opcode::Store;
                        if is_store && (rec.b as usize) < func.num_insts() {
                            let stored_dom = func.value_ptr_alias(ValueId(rec.b));
                            if !stored_dom.is_none() {
                                mark_bad!(stored_dom, lb_is_cold, lb, true);
                            }
                        }
                        let dom_tag = rec.alias;
                        let ptr_v = ValueId(rec.a);
                        let ptr_dom = func.value_ptr_alias(ptr_v);
                        if lb_is_cold && allow_cold_call {
                            if !dom_tag.is_none() && dom_tag.is_local() {
                                let entry = cold_touch_bbs.entry(dom_tag).or_default();
                                if !entry.contains(&lb) {
                                    entry.push(lb);
                                }
                            }
                            if !ptr_dom.is_none() && ptr_dom.is_local() {
                                let entry = cold_touch_bbs.entry(ptr_dom).or_default();
                                if !entry.contains(&lb) {
                                    entry.push(lb);
                                }
                            }
                        }
                        // Only promote unescaped `Local` or `Unique` domains.
                        let valid_dom = !dom_tag.is_none()
                            && (dom_tag.is_local() || dom_tag.unique_index().is_some())
                            && (ptr_dom.is_none() || ptr_dom == dom_tag)
                            && func.inst(ptr_v).op != Opcode::Load;
                        if !valid_dom {
                            mark_bad!(dom_tag, lb_is_cold, lb, false);
                            mark_bad!(ptr_dom, lb_is_cold, lb, false);
                            continue;
                        }
                        let val_ty = if is_store {
                            func.ty(ValueId(rec.b))
                        } else {
                            func.ty(v)
                        };
                        let is_float =
                            matches!(func.types.shape(val_ty), TypeShape::Float { .. });
                        let vec_bits = func.vec_width_bits(val_ty);
                        let is_scalar = func.scalar_int_info(val_ty).is_some_and(|(b, _)| b <= 64)
                            || is_float
                            || vec_bits.is_some()
                            || matches!(
                                func.types.shape(val_ty),
                                TypeShape::RawPointer { .. }
                                    | TypeShape::Reference { .. }
                                    | TypeShape::PlaceAddress { .. }
                                    | TypeShape::Adt { .. }
                                    | TypeShape::Tuple(_)
                            );
                        let sz = func.types.size_align(val_ty).map_or(0, |sa| sa.size);
                        let Some((root, total_off)) = canonicalize_ptr_offset(func, ptr_v, rec.aux) else {
                            mark_bad!(dom_tag, lb_is_cold, lb, false);
                            continue;
                        };
                        let sz_ok = matches!(sz, 1 | 2 | 4 | 8)
                            || (vec_bits.is_some() && matches!(sz, 16 | 32 | 64));
                        if !is_scalar
                            || !sz_ok
                            || u32::try_from(total_off).is_err()
                            || root.index() >= def_block.len()
                            || !def_block[root.index()].is_valid()
                            || loop_blocks.contains(&def_block[root.index()])
                            || !dom.dominates(def_block[root.index()], preheader)
                        {
                            mark_bad!(dom_tag, lb_is_cold, lb, false);
                            continue;
                        }
                        macro_rules! record_field {
                            ($map:expr, $bad_set:expr) => {{
                                let entry = $map.entry(dom_tag).or_default();
                                if let Some(existing) = entry
                                    .iter_mut()
                                    .find(|c| c.root == root && c.offset == total_off)
                                {
                                    let existing_is_float = matches!(
                                        func.types.shape(existing.ty),
                                        TypeShape::Float { .. }
                                    );
                                    let existing_vec = func.vec_width_bits(existing.ty);
                                    let same_repr = existing.ty == val_ty
                                        || (vec_bits.is_some() && existing_vec == vec_bits)
                                        || (existing.size == sz
                                            && !is_float
                                            && !existing_is_float
                                            && vec_bits.is_none()
                                            && existing_vec.is_none()
                                            && (matches!(sz, 1 | 2 | 4 | 8)
                                                && (func.scalar_int_info(existing.ty).is_none()
                                                    || func.scalar_int_info(val_ty).is_none()
                                                    || func.scalar_int_info(existing.ty)
                                                        == func.scalar_int_info(val_ty))));
                                    if !same_repr || existing.size != sz {
                                        $bad_set.insert(dom_tag);
                                    } else {
                                        // L21: Widen mixed 1/2/4/8B scalar/ADT types (e.g. `Option<NonZeroU32>`
                                        // + `u32`, or `&T` + `usize`) to neutral unsigned `u8`/`u16`/`u32`/`u64`
                                        // so preheader loads never fabricate `NonNull` or `NonZero*` validity!
                                        if existing.ty != val_ty && !is_float && vec_bits.is_none() {
                                            let neutral_w = match sz {
                                                1 => Some(kfrc_body::IntegerWidth::W8),
                                                2 => Some(kfrc_body::IntegerWidth::W16),
                                                4 => Some(kfrc_body::IntegerWidth::W32),
                                                8 => Some(kfrc_body::IntegerWidth::W64),
                                                _ => None,
                                            };
                                            if let Some(width) = neutral_w {
                                                existing.ty = func.types.intern(
                                                    TypeShape::Int {
                                                        width,
                                                        signed: false,
                                                    },
                                                    Some(kfrc_body::SizeAlign {
                                                        size: sz,
                                                        align: sz,
                                                    }),
                                                );
                                            }
                                        }
                                        if is_store {
                                            existing.has_store = true;
                                            if !existing.store_bbs.contains(&lb) {
                                                existing.store_bbs.push(lb);
                                            }
                                        } else if !existing.load_bbs.contains(&lb) {
                                            existing.load_bbs.push(lb);
                                        }
                                    }
                                } else {
                                    // Verify same `root` and non-overlapping byte ranges within `dom_tag`.
                                    let conflict = entry.iter().any(|c| {
                                        c.root != root
                                            || (total_off < c.offset + c.size
                                                && c.offset < total_off + sz)
                                    });
                                    if conflict {
                                        $bad_set.insert(dom_tag);
                                    } else {
                                        entry.push(FieldCand {
                                            root,
                                            offset: total_off,
                                            size: sz,
                                            ty: val_ty,
                                            domain: dom_tag,
                                            load_bbs: if is_store { Vec::new() } else { vec![lb] },
                                            store_bbs: if is_store { vec![lb] } else { Vec::new() },
                                            has_store: is_store,
                                        });
                                    }
                                }
                            }};
                        }
                        record_field!(domain_fields, bad_domains);
                        if !lb_is_cold {
                            record_field!(hot_domain_fields, hot_bad_domains);
                        }
                    }
                    _ => {}
                }
            }
        }

        if loop_has_asm_or_opaque || (!allow_post_loop && !allow_cold_call && loop_has_write_call_or_fence) {
            continue;
        }

        // Helper: verify that from a single writer block `w_bb != header` inside `loop_blocks`,
        // EVERY loop block reachable from `w_bb` without returning to `header` is dominated by
        // `w_bb`, AND `w_bb` dominates `sole_latch`. This guarantees exact SSA dominance & exact
        // exit writeback for `header`-read / `w_bb`-write Rust iterators (`ChunksExact`, `slice::Iter`)!
        let writer_is_clean = |w_bb: BlockId| -> bool {
            let Some(latch_bb) = sole_latch else {
                return false;
            };
            if !dom.dominates(w_bb, latch_bb) {
                return false;
            }
            let mut visited: HashSet<BlockId> = HashSet::default();
            let mut stack = vec![w_bb];
            visited.insert(w_bb);
            while let Some(cur) = stack.pop() {
                let mut ok = true;
                func.blocks[cur.index()].term.for_each_target(|t| {
                    if t.block != header && loop_blocks.contains(&t.block) {
                        if !dom.dominates(w_bb, t.block) {
                            ok = false;
                        } else if visited.insert(t.block) {
                            stack.push(t.block);
                        }
                    }
                });
                if !ok {
                    return false;
                }
            }
            true
        };

        // Partition valid fields into:
        // 1) Read-only invariant fields (`!has_store`): hoist single `Load` to `preheader`!
        // 2) Mutable fields with a single clean `store_bb` (`w_bb`): promote to `BlockParam`!
        let mut to_hoist_ro: Vec<FieldCand> = Vec::new();
        let mut to_promote: Vec<(FieldCand, BlockId)> = Vec::new();
        for (dom_tag, fields) in domain_fields {
            if bad_domains.contains(&dom_tag) || dom_tag.is_escaped(loop_escape) {
                continue;
            }
            if dom_tag.unique_index().is_some()
                && (loop_has_write_call_or_fence || loop_has_trap_or_call)
            {
                continue;
            }
            if dom_tag.is_local() && !allow_post_loop && loop_has_write_call_or_fence {
                continue;
            }
            for f in fields {
                if !f.has_store {
                    if !f.load_bbs.is_empty() {
                        to_hoist_ro.push(f);
                    }
                    continue;
                }
                if f.store_bbs.len() != 1 {
                    continue;
                }
                let w_bb = f.store_bbs[0];
                if func.blocks[w_bb.index()].loop_depth != h_depth {
                    continue;
                }
                let ok = if w_bb == header {
                    // Stored in `header`: all reads must be in `header` or blocks dominated by `header` (all of `loop_blocks`!).
                    true
                } else if writer_is_clean(w_bb) {
                    // Stored in `w_bb != header` (e.g. `sole_latch` or iterator advance block):
                    // every read must be either in `header` (reads entry `bp`) OR in `w_bb` / dominated by `w_bb`!
                    f.load_bbs
                        .iter()
                        .all(|&lbb| lbb == header || lbb == w_bb || dom.dominates(w_bb, lbb))
                } else {
                    false
                };
                if ok {
                    to_promote.push((f, w_bb));
                }
            }
        }
        to_hoist_ro.sort_by_key(|c| (c.domain.0, c.offset));
        let pref_bb = sole_latch.unwrap_or(header);
        to_promote.sort_by_key(|(c, wb)| (*wb != pref_bb, c.domain.0, c.offset));
        to_promote.truncate(8);

        // Wave 20 (`promote_cold_call`): If no regular promotion applied, check for a `Local`
        // domain (e.g. `Vec` in `shlex::parse_word`) that only calls/escapes inside `is_cold`
        // blocks of the loop (like `grow_one`). Flush before the cold block and reload after it!
        if to_hoist_ro.is_empty() && to_promote.is_empty() && allow_cold_call && !has_inner_loop {
            let mut cold_doms: Vec<AliasDomain> = cold_touch_bbs
                .keys()
                .copied()
                .filter(|d| {
                    d.is_local()
                        && !hot_bad_domains.contains(d)
                        && !cold_unsafe_domains.contains(d)
                        && !d.is_escaped(preheader_escape)
                        && hot_domain_fields.get(d).is_some_and(|fs| !fs.is_empty())
                })
                .collect();
            cold_doms.sort_by_key(|d| d.0);
            let mut promoted_cold = false;
            for cdom in cold_doms {
                let c_bbs = &cold_touch_bbs[&cdom];
                let Some(fields) = hot_domain_fields.get(&cdom) else {
                    continue;
                };
                if c_bbs.is_empty() || fields.len() > 6 {
                    continue;
                }
                let cold_entries_ok = c_bbs.iter().all(|&cb| {
                    func.blocks[cb.index()].infrequent()
                        && func.blocks[cb.index()].loop_depth == h_depth
                        && !preds[cb.index()].is_empty()
                        && preds[cb.index()].iter().all(|&p| {
                            dom.rpo_pos[p.index()] == u32::MAX
                                || (loop_blocks.contains(&p)
                                    && !func.blocks[p.index()].infrequent()
                                    && !c_bbs.contains(&p))
                        })
                });
                if !cold_entries_ok {
                    continue;
                }
                let mut inner_succs: Vec<BlockId> = Vec::new();
                for &cb in c_bbs {
                    func.blocks[cb.index()].term.for_each_target(|t| {
                        if t.block != header
                            && loop_blocks.contains(&t.block)
                            && !inner_succs.contains(&t.block)
                        {
                            inner_succs.push(t.block);
                        }
                    });
                }
                if inner_succs.len() > 1 {
                    continue;
                }
                let merge_bb = inner_succs.first().copied();
                if let Some(mbb) = merge_bb {
                    if func.blocks[mbb.index()].infrequent()
                        || func.blocks[mbb.index()].loop_depth != h_depth
                        || c_bbs.contains(&mbb)
                        || !writer_is_clean(mbb)
                        || c_bbs.iter().any(|&cb| dom.dominates(mbb, cb))
                    {
                        continue;
                    }
                }
                let mut cold_fields: Vec<(FieldCand, Option<BlockId>)> = Vec::new();
                let mut all_fields_ok = true;
                for f in fields {
                    if !f.has_store {
                        if !f.load_bbs.is_empty() {
                            cold_fields.push((f.clone(), None));
                        }
                        continue;
                    }
                    if f.store_bbs.len() != 1 {
                        all_fields_ok = false;
                        break;
                    }
                    let w_bb = f.store_bbs[0];
                    if func.blocks[w_bb.index()].loop_depth != h_depth {
                        all_fields_ok = false;
                        break;
                    }
                    let field_ok = if let Some(mbb) = merge_bb {
                        (w_bb == mbb || dom.dominates(mbb, w_bb))
                            && writer_is_clean(w_bb)
                            && f.load_bbs.iter().all(|&lbb| {
                                lbb == header
                                    || lbb == mbb
                                    || lbb == w_bb
                                    || dom.dominates(w_bb, lbb)
                                    || !dom.dominates(mbb, lbb)
                            })
                    } else if w_bb == header {
                        true
                    } else {
                        writer_is_clean(w_bb)
                            && f.load_bbs
                                .iter()
                                .all(|&lbb| lbb == header || lbb == w_bb || dom.dominates(w_bb, lbb))
                            && c_bbs.iter().all(|&cb| {
                                let all_before = preds[cb.index()]
                                    .iter()
                                    .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                                    .all(|&p| p != w_bb && !dom.dominates(w_bb, p));
                                let all_after = preds[cb.index()]
                                    .iter()
                                    .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                                    .all(|&p| p == w_bb || dom.dominates(w_bb, p));
                                all_before || all_after
                            })
                    };
                    if !field_ok {
                        all_fields_ok = false;
                        break;
                    }
                    cold_fields.push((f.clone(), Some(w_bb)));
                }
                if !all_fields_ok || cold_fields.is_empty() {
                    continue;
                }
                cold_fields.sort_by_key(|(c, _)| c.offset);

                // Emit initial `Load`s in `preheader`, `BlockParam`s on `header`, and optional `merge_bb`.
                let mut pre_init_vals = Vec::with_capacity(cold_fields.len());
                let mut bp_vals = Vec::with_capacity(cold_fields.len());
                let mut merge_bp_vals = Vec::with_capacity(cold_fields.len());
                for (cand, _) in &cold_fields {
                    let fact = crate::forward::type_value_fact(func, cand.ty);
                    let init_v = func.append_inst(
                        preheader,
                        InstRec::new(Opcode::Load, cand.domain, cand.offset as u32, cand.root.0, 0),
                        cand.ty,
                        fact,
                    );
                    let bp = func.add_block_param(header, cand.ty);
                    if fact != ValueFact::Unknown {
                        func.facts_mut()[bp.index()] = fact;
                    }
                    pre_init_vals.push(init_v);
                    bp_vals.push(bp);
                    if let Some(mbb) = merge_bb {
                        let mbp = func.add_block_param(mbb, cand.ty);
                        if fact != ValueFact::Unknown {
                            func.facts_mut()[mbp.index()] = fact;
                        }
                        merge_bp_vals.push(mbp);
                    }
                }
                if let Terminator::Goto(t) = func.blocks[preheader.index()].term {
                    let mut new_args = func.edge_arg_slice(t.args).to_vec();
                    new_args.extend_from_slice(&pre_init_vals);
                    let nr = func.push_edge_args(&new_args);
                    func.blocks[preheader.index()].term = Terminator::Goto(JumpTarget {
                        block: t.block,
                        args: nr,
                    });
                }

                // Track per-field value after writer (starts at `merge_bp` if `merge_bb.is_some()` else `bp`).
                let mut after_writer: Vec<ValueId> = if merge_bb.is_some() {
                    merge_bp_vals.clone()
                } else {
                    bp_vals.clone()
                };

                // Rewrite `header` (only `w_bb == Some(header)` writes here, when `merge_bb.is_none()`).
                let header_insts = func.blocks[header.index()].insts.clone();
                for v in header_insts {
                    let rec = func.inst(v);
                    if rec.is_dead() {
                        continue;
                    }
                    if matches!(rec.op, Opcode::Load | Opcode::Store)
                        && rec.alias == cdom
                        && let Some((root, off)) = canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                        && let Some(ci) = cold_fields
                            .iter()
                            .position(|(c, _)| c.root == root && c.offset == off)
                    {
                        if rec.op == Opcode::Load {
                            let cv = if cold_fields[ci].1 == Some(header) {
                                after_writer[ci]
                            } else {
                                bp_vals[ci]
                            };
                            if func.ty(v) == func.ty(cv) {
                                *func.inst_mut(v) =
                                    InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                            } else {
                                *func.inst_mut(v) = InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                    cv.0,
                                    0,
                                );
                            }
                        } else {
                            let sv = ValueId(rec.b);
                            let cand_ty = cold_fields[ci].0.ty;
                            if func.ty(sv) == cand_ty {
                                after_writer[ci] = sv;
                                func.inst_mut(v).mark_dead();
                            } else {
                                *func.inst_mut(v) = InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                    sv.0,
                                    0,
                                );
                                func.set_ty(v, cand_ty);
                                after_writer[ci] = v;
                            }
                        }
                    }
                }

                // Rewrite writer blocks `w_bb != header`.
                let mut writer_bbs: Vec<BlockId> = cold_fields
                    .iter()
                    .filter_map(|&(_, wb)| wb.filter(|&b| b != header))
                    .collect();
                writer_bbs.sort_by_key(|b| b.0);
                writer_bbs.dedup();
                for w_bb in &writer_bbs {
                    let insts = func.blocks[w_bb.index()].insts.clone();
                    for v in insts {
                        let rec = func.inst(v);
                        if rec.is_dead() {
                            continue;
                        }
                        if matches!(rec.op, Opcode::Load | Opcode::Store)
                            && rec.alias == cdom
                            && let Some((root, off)) =
                                canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                            && let Some(ci) = cold_fields.iter().position(|(c, wb)| {
                                *wb == Some(*w_bb) && c.root == root && c.offset == off
                            })
                        {
                            if rec.op == Opcode::Load {
                                let cv = after_writer[ci];
                                if func.ty(v) == func.ty(cv) {
                                    *func.inst_mut(v) =
                                        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                                } else {
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::Cast,
                                        AliasDomain::NONE,
                                        kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                        cv.0,
                                        0,
                                    );
                                }
                            } else {
                                let sv = ValueId(rec.b);
                                let cand_ty = cold_fields[ci].0.ty;
                                if func.ty(sv) == cand_ty {
                                    after_writer[ci] = sv;
                                    func.inst_mut(v).mark_dead();
                                } else {
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::Cast,
                                        AliasDomain::NONE,
                                        kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                        sv.0,
                                        0,
                                    );
                                    func.set_ty(v, cand_ty);
                                    after_writer[ci] = v;
                                }
                            }
                        }
                    }
                }

                // Rewrite remaining non-cold loads in `loop_blocks`.
                for &lb in &loop_blocks {
                    if lb == header || c_bbs.contains(&lb) {
                        continue;
                    }
                    let insts = func.blocks[lb.index()].insts.clone();
                    for v in insts {
                        let rec = func.inst(v);
                        if rec.is_dead() || rec.op != Opcode::Load || rec.alias != cdom {
                            continue;
                        }
                        if let Some((root, off)) = canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                            && let Some(ci) = cold_fields
                                .iter()
                                .position(|(c, _)| c.root == root && c.offset == off)
                        {
                            let wb = cold_fields[ci].1;
                            if wb == Some(lb) {
                                continue;
                            }
                            let cv = if let Some(w_bb) = wb {
                                if w_bb == header || dom.dominates(w_bb, lb) {
                                    after_writer[ci]
                                } else if let Some(mbb) = merge_bb
                                    && (lb == mbb || dom.dominates(mbb, lb))
                                {
                                    merge_bp_vals[ci]
                                } else {
                                    bp_vals[ci]
                                }
                            } else if let Some(mbb) = merge_bb
                                && (lb == mbb || dom.dominates(mbb, lb))
                            {
                                merge_bp_vals[ci]
                            } else {
                                bp_vals[ci]
                            };
                            if func.ty(v) == func.ty(cv) {
                                *func.inst_mut(v) =
                                    InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                            } else {
                                *func.inst_mut(v) = InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                    cv.0,
                                    0,
                                );
                            }
                        }
                    }
                }

                // Helper: live value of field `ci` at the end of hot block `b`.
                let hot_val_at_end = |b: BlockId, ci: usize| -> ValueId {
                    if let Some(w_bb) = cold_fields[ci].1
                        && (w_bb == header || b == w_bb || dom.dominates(w_bb, b))
                    {
                        return after_writer[ci];
                    }
                    if let Some(mbb) = merge_bb
                        && (b == mbb || dom.dominates(mbb, b))
                    {
                        return merge_bp_vals[ci];
                    }
                    bp_vals[ci]
                };

                // Flush at TOP of each cold block `cb` and reload at BOTTOM if `cb` returns to loop.
                let mut cold_reloaded: HashMap<BlockId, Vec<ValueId>> = HashMap::default();
                for &cb in c_bbs {
                    let first_pred = preds[cb.index()]
                        .iter()
                        .copied()
                        .find(|p| dom.rpo_pos[p.index()] != u32::MAX)
                        .unwrap_or(header);
                    let mut flush_insts = Vec::with_capacity(cold_fields.len());
                    for (ci, (cand, _)) in cold_fields.iter().enumerate() {
                        let fv = hot_val_at_end(first_pred, ci);
                        let st = func.alloc_inst(
                            InstRec::new(
                                Opcode::Store,
                                cand.domain,
                                cand.offset as u32,
                                cand.root.0,
                                fv.0,
                            ),
                            unit_ty,
                            ValueFact::Unknown,
                        );
                        flush_insts.push(st);
                    }
                    let old_insts = std::mem::take(&mut func.blocks[cb.index()].insts);
                    let mut new_insts = Vec::with_capacity(flush_insts.len() + old_insts.len());
                    new_insts.extend_from_slice(&flush_insts);
                    new_insts.extend_from_slice(&old_insts);
                    func.blocks[cb.index()].insts = new_insts;

                    let mut returns_to_loop = false;
                    func.blocks[cb.index()].term.for_each_target(|t| {
                        if t.block == header || Some(t.block) == merge_bb {
                            returns_to_loop = true;
                        }
                    });
                    if returns_to_loop {
                        let mut rel = Vec::with_capacity(cold_fields.len());
                        for (cand, _) in &cold_fields {
                            let fact = crate::forward::type_value_fact(func, cand.ty);
                            let lv = func.append_inst(
                                cb,
                                InstRec::new(
                                    Opcode::Load,
                                    cand.domain,
                                    cand.offset as u32,
                                    cand.root.0,
                                    0,
                                ),
                                cand.ty,
                                fact,
                            );
                            rel.push(lv);
                        }
                        cold_reloaded.insert(cb, rel);
                    }
                }

                // Patch edges to `header`, `merge_bb`, and loop exits!
                let lb_list: Vec<BlockId> = loop_blocks.iter().copied().collect();
                for lb in lb_list {
                    let is_cb = c_bbs.contains(&lb);
                    let edge_vals: Vec<ValueId> = if is_cb {
                        cold_reloaded.get(&lb).cloned().unwrap_or_default()
                    } else {
                        (0..cold_fields.len())
                            .map(|ci| hot_val_at_end(lb, ci))
                            .collect()
                    };
                    let mut term = func.blocks[lb.index()].term.clone();
                    let mut changed_term = false;
                    let mut patch_target = |t: &mut JumpTarget| {
                        if t.block == header || Some(t.block) == merge_bb {
                            let mut args = func.edge_arg_slice(t.args).to_vec();
                            args.extend_from_slice(&edge_vals);
                            t.args = func.push_edge_args(&args);
                            changed_term = true;
                        } else if !is_cb && !loop_blocks.contains(&t.block) {
                            let orig = *t;
                            let wb_bb = func.new_block();
                            func.blocks[wb_bb.index()].is_cold =
                                func.blocks[orig.block.index()].is_cold;
                            func.blocks[wb_bb.index()].loop_depth =
                                func.blocks[orig.block.index()].loop_depth;
                            for ((cand, _), &cv) in cold_fields.iter().zip(&edge_vals) {
                                func.append_inst(
                                    wb_bb,
                                    InstRec::new(
                                        Opcode::Store,
                                        cand.domain,
                                        cand.offset as u32,
                                        cand.root.0,
                                        cv.0,
                                    ),
                                    unit_ty,
                                    ValueFact::Unknown,
                                );
                            }
                            func.blocks[wb_bb.index()].term = Terminator::Goto(orig);
                            *t = JumpTarget {
                                block: wb_bb,
                                args: RangeU32::EMPTY,
                            };
                            changed_term = true;
                        }
                    };
                    term.for_each_target_mut(&mut patch_target);
                    if changed_term {
                        func.blocks[lb.index()].term = term;
                    }
                }

                for &lb in &loop_blocks {
                    promoted_loops.insert(lb);
                }
                stats.scalars_promoted += cold_fields.len() as u32;
                promoted_any = true;
                promoted_cold = true;
                break;
            }
            if promoted_cold {
                break;
            }
        }

        if to_hoist_ro.is_empty() && to_promote.is_empty() {
            continue;
        }

        // 0. Hoist read-only loop-invariant fields directly into `preheader` (e.g. `ChunksExact.chunk_size`)!
        for cand in &to_hoist_ro {
            let fact = crate::forward::type_value_fact(func, cand.ty);
            let init_v = func.append_inst(
                preheader,
                InstRec::new(Opcode::Load, cand.domain, cand.offset as u32, cand.root.0, 0),
                cand.ty,
                fact,
            );
            for &lbb in &cand.load_bbs {
                let insts = func.blocks[lbb.index()].insts.clone();
                for v in insts {
                    let rec = func.inst(v);
                    if !rec.is_dead()
                        && rec.op == Opcode::Load
                        && rec.alias == cand.domain
                        && canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                            == Some((cand.root, cand.offset))
                    {
                        if func.ty(v) == cand.ty {
                            func.insts_mut()[v.index()] =
                                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, init_v.0, 0);
                        } else {
                            let crec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                init_v.0,
                                0,
                            );
                            *func.inst_mut(v) = crec;
                        }
                    }
                }
            }
            stats.licm_hoisted += 1;
        }

        if to_promote.is_empty() {
            for &lb in &loop_blocks {
                promoted_loops.insert(lb);
            }
            promoted_any = true;
            break;
        }

        // 1. Emit initial `Load`s in `preheader`, add `BlockParam`s on `header`, append to preheader edge.
        let mut pre_init_vals: Vec<ValueId> = Vec::with_capacity(to_promote.len());
        let mut bp_vals: Vec<ValueId> = Vec::with_capacity(to_promote.len());
        for (cand, _) in &to_promote {
            let fact = crate::forward::type_value_fact(func, cand.ty);
            let init_v = func.append_inst(
                preheader,
                InstRec::new(Opcode::Load, cand.domain, cand.offset as u32, cand.root.0, 0),
                cand.ty,
                fact,
            );
            let bp = func.add_block_param(header, cand.ty);
            if fact != ValueFact::Unknown {
                func.facts_mut()[bp.index()] = fact;
            }
            pre_init_vals.push(init_v);
            bp_vals.push(bp);
        }
        if let Terminator::Goto(t) = func.blocks[preheader.index()].term {
            let mut new_args = func.edge_arg_slice(t.args).to_vec();
            new_args.extend_from_slice(&pre_init_vals);
            let nr = func.push_edge_args(&new_args);
            func.blocks[preheader.index()].term = Terminator::Goto(JumpTarget {
                block: t.block,
                args: nr,
            });
        }

        // 2. Rewrite matching `Load`s -> `Copy(cur)` and `Store`s -> update `after_writer[ci]` & mark dead!
        let mut after_writer = bp_vals.clone();
        // First process `header` (updates `after_writer` for `w_bb == header` fields, forwards `bp` for `w_bb != header` reads).
        let header_insts = func.blocks[header.index()].insts.clone();
        for v in header_insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if matches!(rec.op, Opcode::Load | Opcode::Store)
                && let Some((root, off)) = canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                && let Some(ci) = to_promote
                    .iter()
                    .position(|(c, _)| c.domain == rec.alias && c.root == root && c.offset == off)
            {
                if rec.op == Opcode::Load {
                    let cv = if to_promote[ci].1 == header {
                        after_writer[ci]
                    } else {
                        bp_vals[ci]
                    };
                    if func.ty(v) == func.ty(cv) {
                        *func.inst_mut(v) =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                    } else {
                        let crec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            cv.0,
                            0,
                        );
                        *func.inst_mut(v) = crec;
                    }
                } else {
                    let sv = ValueId(rec.b);
                    let cand_ty = to_promote[ci].0.ty;
                    if func.ty(sv) == cand_ty {
                        after_writer[ci] = sv;
                        func.inst_mut(v).mark_dead();
                    } else {
                        let crec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            sv.0,
                            0,
                        );
                        *func.inst_mut(v) = crec;
                        func.set_ty(v, cand_ty);
                        after_writer[ci] = v;
                    }
                }
            }
        }
        // Next process each distinct `w_bb != header` (updating `after_writer[ci]` in linear order).
        let mut writer_bbs: Vec<BlockId> = to_promote
            .iter()
            .map(|&(_, wb)| wb)
            .filter(|&wb| wb != header)
            .collect();
        writer_bbs.sort_by_key(|b| b.0);
        writer_bbs.dedup();
        for w_bb in &writer_bbs {
            let insts = func.blocks[w_bb.index()].insts.clone();
            for v in insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if matches!(rec.op, Opcode::Load | Opcode::Store)
                    && let Some((root, off)) =
                        canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                    && let Some(ci) = to_promote.iter().position(|(c, wb)| {
                        *wb == *w_bb && c.domain == rec.alias && c.root == root && c.offset == off
                    })
                {
                    if rec.op == Opcode::Load {
                        let cv = after_writer[ci];
                        if func.ty(v) == func.ty(cv) {
                            *func.inst_mut(v) =
                                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                        } else {
                            let crec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                cv.0,
                                0,
                            );
                            *func.inst_mut(v) = crec;
                        }
                    } else {
                        let sv = ValueId(rec.b);
                        let cand_ty = to_promote[ci].0.ty;
                        if func.ty(sv) == cand_ty {
                            after_writer[ci] = sv;
                            func.inst_mut(v).mark_dead();
                        } else {
                            let crec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                sv.0,
                                0,
                            );
                            *func.inst_mut(v) = crec;
                            func.set_ty(v, cand_ty);
                            after_writer[ci] = v;
                        }
                    }
                }
            }
        }
        // Finally rewrite any remaining `Load`s in other `loop_blocks` dominated by `w_bb`.
        for &lb in &loop_blocks {
            if lb == header {
                continue;
            }
            let insts = func.blocks[lb.index()].insts.clone();
            for v in insts {
                let rec = func.inst(v);
                if rec.is_dead() || rec.op != Opcode::Load {
                    continue;
                }
                if let Some((root, off)) = canonicalize_ptr_offset(func, ValueId(rec.a), rec.aux)
                    && let Some(ci) = to_promote.iter().position(|(c, wb)| {
                        *wb != lb
                            && c.domain == rec.alias
                            && c.root == root
                            && c.offset == off
                            && (*wb == header || dom.dominates(*wb, lb))
                    })
                {
                    let cv = after_writer[ci];
                    if func.ty(v) == func.ty(cv) {
                        *func.inst_mut(v) =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                    } else {
                        let crec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            cv.0,
                            0,
                        );
                        *func.inst_mut(v) = crec;
                    }
                }
            }
        }

        // 3. Patch all back-edges to `header` and insert writeback blocks on all exit edges
        //    leaving `loop_blocks` (selecting `after_writer[ci]` when `lb` is dominated by
        //    `w_bb`, otherwise `bp_vals[ci]`!)!
        let lb_list: Vec<BlockId> = loop_blocks.iter().copied().collect();
        for lb in lb_list {
            let edge_vals: Vec<ValueId> = to_promote
                .iter()
                .enumerate()
                .map(|(ci, &(_, w_bb))| {
                    if w_bb == header || lb == w_bb || dom.dominates(w_bb, lb) {
                        after_writer[ci]
                    } else {
                        bp_vals[ci]
                    }
                })
                .collect();
            if matches!(func.blocks[lb.index()].term, Terminator::Return(_)) {
                for ((cand, _), &cv) in to_promote.iter().zip(&edge_vals) {
                    if !cand.domain.is_local() {
                        func.append_inst(
                            lb,
                            InstRec::new(
                                Opcode::Store,
                                cand.domain,
                                cand.offset as u32,
                                cand.root.0,
                                cv.0,
                            ),
                            unit_ty,
                            ValueFact::Unknown,
                        );
                    }
                }
            }
            let mut term = func.blocks[lb.index()].term.clone();
            let mut changed_term = false;
            let mut patch_target = |t: &mut JumpTarget| {
                if t.block == header {
                    let mut args = func.edge_arg_slice(t.args).to_vec();
                    args.extend_from_slice(&edge_vals);
                    t.args = func.push_edge_args(&args);
                    changed_term = true;
                } else if !loop_blocks.contains(&t.block) {
                    let orig = *t;
                    let wb_bb = func.new_block();
                    func.blocks[wb_bb.index()].is_cold = func.blocks[orig.block.index()].is_cold;
                    func.blocks[wb_bb.index()].loop_depth =
                        func.blocks[orig.block.index()].loop_depth;
                    for ((cand, _), &cv) in to_promote.iter().zip(&edge_vals) {
                        func.append_inst(
                            wb_bb,
                            InstRec::new(
                                Opcode::Store,
                                cand.domain,
                                cand.offset as u32,
                                cand.root.0,
                                cv.0,
                            ),
                            unit_ty,
                            ValueFact::Unknown,
                        );
                    }
                    func.blocks[wb_bb.index()].term = Terminator::Goto(orig);
                    *t = JumpTarget {
                        block: wb_bb,
                        args: RangeU32::EMPTY,
                    };
                    changed_term = true;
                }
            };
            term.for_each_target_mut(&mut patch_target);
            if changed_term {
                func.blocks[lb.index()].term = term;
            }
        }

        for &lb in &loop_blocks {
            promoted_loops.insert(lb);
        }
        stats.scalars_promoted += to_promote.len() as u32;
        promoted_any = true;
        break;
        }
        if !promoted_any {
            break;
        }
    }
}

