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
        if loop_blocks.len() > 16
            || loop_blocks
                .iter()
                .any(|&lb| func.blocks[lb.index()].loop_depth > h_depth)
        {
            continue;
        }
        // Skip loops with direct `Return` inside the loop body (keeps exit writeback clean).
        if loop_blocks
            .iter()
            .any(|lb| matches!(func.blocks[lb.index()].term, Terminator::Return(_)))
        {
            continue;
        }

        // Gather loop-wide escape state, calls/traps, and all memory accesses per domain.
        let mut loop_escape = func.blocks[header.index()].escape_in;
        let mut loop_has_write_call_or_fence = false;
        let mut loop_has_trap_or_call = false;
        let mut bad_domains: HashSet<AliasDomain> = HashSet::default();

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

        for &lb in &loop_blocks {
            loop_escape = loop_escape.merge(func.blocks[lb.index()].escape_out);
            if matches!(func.blocks[lb.index()].term, Terminator::Trap { .. }) {
                loop_has_trap_or_call = true;
            }
            for &v in &func.blocks[lb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Call => {
                        let cdecl = &func.callees[rec.aux as usize];
                        let is_no_write = cdecl.atomic_kind.is_none()
                            && callees.get_summary(&cdecl.symbol).is_some_and(|s| s.no_write);
                        if !is_no_write {
                            loop_has_write_call_or_fence = true;
                        }
                        if cdecl.atomic_kind.is_some()
                            || !callees.get_summary(&cdecl.symbol).is_some_and(|s| s.nounwind)
                        {
                            loop_has_trap_or_call = true;
                        }
                        for &raw in func.extra_slice(rec.a, rec.b) {
                            if (raw as usize) < func.num_insts() {
                                bad_domains.insert(func.value_ptr_alias(ValueId(raw)));
                            }
                        }
                    }
                    Opcode::CallIndirect | Opcode::InlineAsm => {
                        loop_has_write_call_or_fence = true;
                        loop_has_trap_or_call = true;
                        for &raw in func.extra_slice(rec.a, rec.b) {
                            if (raw as usize) < func.num_insts() {
                                bad_domains.insert(func.value_ptr_alias(ValueId(raw)));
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
                        func.for_each_operand(v, |op| {
                            if op.index() < func.num_insts() {
                                bad_domains.insert(func.value_ptr_alias(op));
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
                        bad_domains.insert(rec.alias);
                        for &raw in func.extra_slice(rec.a, rec.b) {
                            if (raw as usize) < func.num_insts() {
                                bad_domains.insert(func.ptr_access_alias(ValueId(raw)));
                            }
                        }
                    }
                    Opcode::Load | Opcode::Store => {
                        let is_store = rec.op == Opcode::Store;
                        let dom_tag = rec.alias;
                        let ptr_v = ValueId(rec.a);
                        let ptr_dom = func.value_ptr_alias(ptr_v);
                        // Only promote unescaped `Local` or `Unique` domains.
                        let valid_dom = !dom_tag.is_none()
                            && (dom_tag.is_local() || dom_tag.unique_index().is_some())
                            && (ptr_dom.is_none() || ptr_dom == dom_tag)
                            && func.inst(ptr_v).op != Opcode::Load;
                        if !valid_dom {
                            if !dom_tag.is_none() {
                                bad_domains.insert(dom_tag);
                            }
                            if !ptr_dom.is_none() {
                                bad_domains.insert(ptr_dom);
                            }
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
                            bad_domains.insert(dom_tag);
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
                            bad_domains.insert(dom_tag);
                            continue;
                        }
                        let entry = domain_fields.entry(dom_tag).or_default();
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
                                bad_domains.insert(dom_tag);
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
                                bad_domains.insert(dom_tag);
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
                    }
                    _ => {}
                }
            }
        }

        if loop_has_write_call_or_fence {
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
            if dom_tag.unique_index().is_some() && loop_has_trap_or_call {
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

