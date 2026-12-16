use super::*;

/// Semantic Bounds-Check Elimination (BCE, Issue #24 P1.4 + Gap 4):
/// 1. Uses the unified [`crate::semantic::DomRelationTable`] + [`crate::semantic::SemanticQuery`]
///    dominator-scoped proofs (`lt_u`, `u_ge_const`, `eq_vars`, `AddUnchecked`, 5D ranges, and
///    `Assume` / `BoundsCheck` propagation) to eliminate redundant `BoundsCheck(idx, len)` ops.
/// 2. Coalesces straight-line runs of constant-index `BoundsCheck(Const(k_i), len)` on the same
///    `len` with zero intervening side effects into a single `BoundsCheck(Const(k_max), len)`
///    (e.g. `base64::decode_chunk_8` `chunk[0..8]`).
pub(super) fn run_semantic_bce(
    func: &mut Function,
    dom: &DomTree,
    semantic: Option<&crate::semantic::SemanticAnalysis>,
    stats: &mut LoopOptStats,
) {
    let sem_vals: &[crate::semantic::SemanticVal] =
        semantic.map_or(&[][..], |s| s.vals.as_slice());
    let owned_dr = if semantic.is_none_or(|s| s.dom_rel.is_none())
        && !crate::semantic::DomRelationTable::should_skip(func)
    {
        Some(crate::semantic::DomRelationTable::build_with_vals(
            func, dom, sem_vals,
        ))
    } else {
        None
    };
    let dom_rel = semantic
        .and_then(|s| s.dom_rel.as_ref())
        .or(owned_dr.as_ref());
    let assume_dom_bce = !kfrc_cfg_ir::PassEnv::get().is_disabled("assume_dom_bce");

    for &bb in &dom.rpo {
        // Pass 1: Eliminate any BoundsCheck(idx, len) already proven by dominating guards,
        // `DomRelationTable`, 5D `SemanticVal` ranges, `eq_vars`, `AddUnchecked`, or earlier
        // block-internal `Assume` / `BoundsCheck` instructions.
        let mut local_rel = dom_rel
            .and_then(|dr| dr.entry.get(bb.index()).cloned())
            .unwrap_or_default();
        let mut has_surviving_const_bc = false;
        let bb_insts = func.blocks[bb.index()].insts.clone();
        for v in bb_insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if assume_dom_bce && rec.op == Opcode::Assume {
                local_rel.step_inst(func, sem_vals, v);
                continue;
            }
            if rec.op != Opcode::BoundsCheck {
                continue;
            }
            let idx = ValueId(rec.a);
            let len = ValueId(rec.b);
            let proven = crate::semantic::SemanticQuery::with_block_rel(
                func,
                sem_vals,
                Some(&local_rel),
            )
            .provably_lt_u(idx, len, bb);
            if proven {
                func.inst_table.get_mut(v).mark_dead();
                stats.bounds_checks_eliminated += 1;
            } else {
                if assume_dom_bce {
                    local_rel.step_inst(func, sem_vals, v);
                }
                if crate::semantic::const_u64_with_vals(func, sem_vals, idx).is_some() {
                    has_surviving_const_bc = true;
                }
            }
        }

        // Pass 2: Coalesce straight-line ascending constant-index `BoundsCheck(Const(k), len)` runs
        // on the same `len` with zero intervening side effects (e.g. `chunk[0]..chunk[7]` -> single
        // `BoundsCheck(7, len)` at the first check's position)!
        if has_surviving_const_bc {
            let old_insts = func.blocks[bb.index()].insts.clone();
            // Run state for active `len`: `(first_pos, first_v, len, max_k, to_kill)`.
            let mut active: Option<(usize, ValueId, ValueId, u64, Vec<ValueId>)> = None;
            let mut coalesces: Vec<(usize, ValueId, u64, Vec<ValueId>)> = Vec::new();
            let flush = |active: &mut Option<(usize, ValueId, ValueId, u64, Vec<ValueId>)>,
                         out: &mut Vec<(usize, ValueId, u64, Vec<ValueId>)>| {
                if let Some((first_pos, first_v, _len, max_k, to_kill)) = active.take()
                    && !to_kill.is_empty()
                {
                    out.push((first_pos, first_v, max_k, to_kill));
                }
            };
            for (pos, &v) in old_insts.iter().enumerate() {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::BoundsCheck => {
                        let idx = ValueId(rec.a);
                        let len = ValueId(rec.b);
                        if let Some(ic) = crate::semantic::const_u64_with_vals(func, sem_vals, idx)
                        {
                            if let Some((_, _, alen, ref mut max_k, ref mut to_kill)) = active
                                && alen == len
                            {
                                if ic > *max_k {
                                    *max_k = ic;
                                }
                                to_kill.push(v);
                            } else {
                                flush(&mut active, &mut coalesces);
                                active = Some((pos, v, len, ic, Vec::new()));
                            }
                        } else {
                            flush(&mut active, &mut coalesces);
                        }
                    }
                    // Pure/read-only ops that cannot cause observable side effects before a trap.
                    Opcode::Const
                    | Opcode::Copy
                    | Opcode::Cast
                    | Opcode::UnaryOp
                    | Opcode::Select
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::SymbolAddr
                    | Opcode::SlicePtr
                    | Opcode::SliceLen
                    | Opcode::MakeSlice
                    | Opcode::MakeAggregate
                    | Opcode::MakeVariant
                    | Opcode::Field
                    | Opcode::Discriminant
                    | Opcode::VariantPayload
                    | Opcode::PackWords
                    | Opcode::ExtractWord
                    | Opcode::Load
                    | Opcode::VecUnary
                    | Opcode::VecBinOp
                    | Opcode::VecOp3
                    | Opcode::Assume
                    | Opcode::Escape
                    | Opcode::StorageLive
                    | Opcode::StorageDead => {}
                    Opcode::BinOp if !decode_binop(rec.aux).may_trap() && !rec.is_pinned() => {}
                    _ => {
                        flush(&mut active, &mut coalesces);
                    }
                }
            }
            flush(&mut active, &mut coalesces);

            if !coalesces.is_empty() {
                let mut insert_before: HashMap<usize, ValueId> = HashMap::default();
                for (first_pos, first_v, max_k, to_kill) in coalesces {
                    let idx_ty = func.ty(ValueId(func.inst(first_v).a));
                    let cid = func.add_const(ConstData::Scalar(u128::from(max_k)));
                    let k_val = func.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        idx_ty,
                        ValueFact::Const(max_k),
                    );
                    func.inst_table.get_mut(first_v).a = k_val.0;
                    insert_before.insert(first_pos, k_val);
                    for kv in to_kill {
                        func.inst_table.get_mut(kv).mark_dead();
                        stats.bounds_checks_eliminated += 1;
                    }
                }
                let mut new_insts = Vec::with_capacity(old_insts.len() + insert_before.len());
                for (pos, v) in old_insts.into_iter().enumerate() {
                    if let Some(kv) = insert_before.remove(&pos) {
                        new_insts.push(kv);
                    }
                    if !func.inst(v).is_dead() {
                        new_insts.push(v);
                    }
                }
                func.blocks[bb.index()].insts = new_insts;
            }
        }
    }
}

mod scan_fields;
use scan_fields::hoist_scan_fields;

/// Alias-Domain LICM:
/// For each natural loop with a unique dominating preheader, hoists loop-invariant pure
/// instructions and non-clobbered `Frozen`/`Unique` loads out of the loop body into the preheader.
pub(super) fn run_alias_licm(
    func: &mut Function,
    dom: &DomTree,
    callees: &dyn CalleeProvider,
    sem_vals: &[crate::semantic::SemanticVal],
    stats: &mut LoopOptStats,
) {
    // Folding a guard may leave dead blocks pointing at a live latch.
    // Walk precisely the graph used to build dominance; a reachable side
    // entry must still fail the natural-loop check.
    let mut preds = func.predecessors();
    let mut dead_incoming = Vec::new();
    if dom.rpo.len() != func.blocks.len() {
        dead_incoming = vec![false; func.blocks.len()];
        for (i, list) in preds.iter_mut().enumerate() {
            let before = list.len();
            list.retain(|p| dom.rpo_pos[p.index()] != u32::MAX);
            dead_incoming[i] = list.len() != before;
        }
    }
    // Map every ValueId -> defining BlockId.
    let mut def_block = vec![BlockId::NONE; func.num_insts()];
    for &p in &func.param_values {
        def_block[p.index()] = BlockId(0);
    }
    for &bb in &dom.rpo {
        let b = &func.blocks[bb.index()];
        for &p in &b.params {
            def_block[p.index()] = bb;
        }
        for &v in &b.insts {
            if !func.inst(v).is_dead() {
                def_block[v.index()] = bb;
            }
        }
    }

    // Find loop headers (blocks with at least one back-edge predecessor).
    for &header in &dom.rpo {
        let h_pos = dom.rpo_pos[header.index()];
        let mut outside_preds = Vec::new();
        let mut back_preds = Vec::new();
        for &p in &preds[header.index()] {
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

        // Collect all blocks belonging to this natural loop (deterministic RPO order).
        let Some(loop_blocks) = crate::util::collect_natural_loop(&preds, dom, header, &back_preds)
        else {
            continue;
        };

        // Previously an unreachable predecessor of a *body* block stopped
        // loop discovery. In this case only recover immutable argument
        // projections in pure scans. In particular don't extend the lifetime
        // of loop-local objects, or move reads across updates and calls.
        if !dead_incoming.is_empty()
            && loop_blocks.iter().any(|&b| b != header && dead_incoming[b.index()])
        {
            hoist_scan_fields(func, preheader, &loop_blocks, &mut def_block, sem_vals, stats);
            continue;
        }

        // Collect all memory domains written inside the loop (and merged escape state).
        let mut written_domains: Vec<AliasDomain> = Vec::new();
        let mut loop_escape = func.blocks[header.index()].escape_in;
        let mut loop_has_call_or_fence = false;
        let mut loop_has_frozen_load = false;
        for &lb in &loop_blocks {
            loop_escape = loop_escape.merge(func.blocks[lb.index()].escape_out);
            for &v in &func.blocks[lb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Load if rec.alias.is_frozen_or_const() => {
                        loop_has_frozen_load = true;
                    }
                    Opcode::Store | Opcode::CopyBytes => {
                        written_domains.push(func.memory_access_alias(rec));
                    }
                    Opcode::Call => {
                        let cdecl = &func.callees[rec.aux as usize];
                        let is_no_write = cdecl.atomic_kind.is_none()
                            && callees.get_summary(&cdecl.symbol).is_some_and(|s| s.no_write);
                        if !is_no_write {
                            loop_has_call_or_fence = true;
                            written_domains.push(AliasDomain::SHARED_UNKNOWN);
                        }
                    }
                    Opcode::CallIndirect | Opcode::InlineAsm => {
                        loop_has_call_or_fence = true;
                        written_domains.push(AliasDomain::SHARED_UNKNOWN);
                    }
                    Opcode::HeapFree => {
                        // L26: HeapFree invalidates heap memory; treat as write + call barrier.
                        loop_has_call_or_fence = true;
                        written_domains.push(AliasDomain::SHARED_UNKNOWN);
                    }
                    Opcode::HeapAlloc => {
                        // L26: HeapAlloc invokes the allocator; prevent read-only loop assumptions.
                        loop_has_call_or_fence = true;
                    }
                    _ => {}
                }
            }
        }

        // Multi-sweep Body-LICM:
        // - Non-trapping pure instructions (`!Div && !Rem`) can safely hoist from ANY block in
        //   `loop_blocks` to `preheader` even if the loop executes 0 times.
        // - `Load` (non-clobbered Frozen/ReadOnlyConst or unescaped Unique/Local) and `Div`/`Rem`
        //   only hoist from `header` (guaranteed to execute on every entry) when `preheader`
        //   unconditionally transfers control to `header` (`Goto(header)`).
        let preheader_is_uncond = matches!(
            func.blocks[preheader.index()].term,
            Terminator::Goto(t) if t.block == header
        );
        let loop_is_read_only = written_domains.is_empty() && !loop_has_call_or_fence;
        // Record `(norm_base, off, load_sz)` pairs already loaded in blocks dominating `preheader`
        // so identical loads inside a read-only loop are proven dereferenceable even outside `header`
        // (e.g. `dfa.special.max` and `dfa.tt.table.ptr` in `regex_automata::dfa::find_fwd_imp`!).
        let mut dom_deref_loads: HashSet<(ValueId, u32, u64)> = HashSet::default();
        if loop_is_read_only || loop_has_frozen_load {
            let norm_ptr = |f: &Function, mut p: ValueId, mut off: u32| -> (ValueId, u32) {
                for _ in 0..6 {
                    if !p.is_valid() || p.index() >= f.num_insts() {
                        break;
                    }
                    let pr = f.inst(p);
                    match pr.op {
                        Opcode::Copy => p = ValueId(pr.a),
                        Opcode::Cast
                            if kfrc_cfg_ir::ir::decode_cast(pr.aux)
                                == kfrc_body::CastKind::PtrToPtr =>
                        {
                            p = ValueId(pr.a);
                        }
                        Opcode::FieldAddr => {
                            if let Some(no) = off.checked_add(pr.aux) {
                                off = no;
                                p = ValueId(pr.a);
                            } else {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                (p, off)
            };
            // L26: Walk strict dominator chain from entry -> preheader in dominance order
            // and invalidate non-stack/non-rodata deref proofs whenever a `HeapFree` or
            // potentially freeing call/asm occurs between the dominating Load and `preheader`!
            let mut dom_chain = Vec::new();
            let mut cur = preheader;
            while cur.is_valid() {
                dom_chain.push(cur);
                if cur == BlockId(0) {
                    break;
                }
                let next = dom.idom[cur.index()];
                if !next.is_valid() || next == cur {
                    break;
                }
                cur = next;
            }
            dom_chain.reverse();
            for db in dom_chain {
                for &v in &func.blocks[db.index()].insts {
                    let r = func.inst(v);
                    if r.is_dead() {
                        continue;
                    }
                    match r.op {
                        Opcode::Load => {
                            if let Some(sz) = func.types.size_align(func.ty(v)).map(|sa| sa.size) {
                                let (bp, bo) = norm_ptr(func, ValueId(r.a), r.aux);
                                dom_deref_loads.insert((bp, bo, sz));
                            }
                        }
                        Opcode::HeapFree | Opcode::CallIndirect | Opcode::InlineAsm => {
                            dom_deref_loads.retain(|&(bp, _, _)| {
                                bp.index() < func.num_insts()
                                    && matches!(
                                        func.inst(bp).op,
                                        Opcode::SlotAddr | Opcode::SymbolAddr
                                    )
                            });
                        }
                        Opcode::Call => {
                            let cdecl = &func.callees[r.aux as usize];
                            let is_no_write = cdecl.atomic_kind.is_none()
                                && callees.get_summary(&cdecl.symbol).is_some_and(|s| s.no_write);
                            if !is_no_write {
                                dom_deref_loads.retain(|&(bp, _, _)| {
                                    bp.index() < func.num_insts()
                                        && matches!(
                                            func.inst(bp).op,
                                            Opcode::SlotAddr | Opcode::SymbolAddr
                                        )
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let load_dom_deref = |f: &Function, v: ValueId| -> bool {
            if dom_deref_loads.is_empty() {
                return false;
            }
            let r = f.inst(v);
            let Some(sz) = f.types.size_align(f.ty(v)).map(|sa| sa.size) else {
                return false;
            };
            let mut p = ValueId(r.a);
            let mut off = r.aux;
            for _ in 0..6 {
                if !p.is_valid() || p.index() >= f.num_insts() {
                    break;
                }
                let pr = f.inst(p);
                match pr.op {
                    Opcode::Copy => p = ValueId(pr.a),
                    Opcode::Cast
                        if kfrc_cfg_ir::ir::decode_cast(pr.aux)
                            == kfrc_body::CastKind::PtrToPtr =>
                    {
                        p = ValueId(pr.a);
                    }
                    Opcode::FieldAddr => {
                        if let Some(no) = off.checked_add(pr.aux) {
                            off = no;
                            p = ValueId(pr.a);
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            dom_deref_loads.contains(&(p, off, sz))
        };

        // collect_natural_loop already returns blocks in dominance order.
        for _sweep in 0..3 {
            let mut sweep_hoisted = 0u32;
            for &lb in &loop_blocks {
                let is_header = lb == header;
                let lb_insts = func.blocks[lb.index()].insts.clone();
                let mut remaining = Vec::with_capacity(lb_insts.len());
                let mut lb_changed = false;

                // L26: Inside the loop header, a potentially trapping instruction (`Load`,
                // `Div`/`Rem`/`DivExact`) may only be hoisted before any earlier trap/call/barrier
                // in the same block (otherwise an empty-slice `BoundsCheck` followed by `Load`
                // would hoist the `Load` above the `BoundsCheck` and SIGSEGV!).
                let mut header_seen_barrier = false;

                for v in lb_insts {
                    let rec = func.inst(v);
                    if rec.is_dead() {
                        continue;
                    }
                    let may_trap_pure = rec.op == Opcode::BinOp
                        && (decode_binop(rec.aux).may_trap()
                            || matches!(
                                decode_binop(rec.aux),
                                BinaryOp::AddUnchecked
                                    | BinaryOp::SubUnchecked
                                    | BinaryOp::MulUnchecked
                                    | BinaryOp::ShlUnchecked
                                    | BinaryOp::ShrUnchecked
                                    | BinaryOp::Offset
                            ));
                    let header_safe = is_header && preheader_is_uncond && !header_seen_barrier;
                    let eligible = if rec.op.is_pure_for_gvn() && !rec.is_pinned() {
                        !may_trap_pure || header_safe
                    } else if rec.op == Opcode::Load && !rec.is_pinned()
                        && (header_safe
                            || crate::semantic::SemanticQuery::new(func, sem_vals, None)
                                .is_speculatable_load(
                                    lb,
                                    v,
                                    crate::semantic::SpecLoadMode::ReadOnlyLoop {
                                        loop_is_read_only,
                                    },
                                )
                            || ((loop_is_read_only || rec.alias.is_frozen_or_const())
                                && load_dom_deref(func, v)))
                    {
                        // P0-3: Hoist Frozen/ReadOnlyConst loads even across calls/writes,
                        // unescaped non-clobbered Unique/Local loads when call-free,
                        // or ANY loop-invariant Load inside a strictly read-only call-free loop!
                        if loop_is_read_only || rec.alias.is_frozen_or_const() {
                            true
                        } else {
                            let reader = func.memory_access_alias(rec);
                            let clobbered = written_domains
                                .iter()
                                .any(|&w| write_may_clobber_read(w, reader, loop_escape));
                            !clobbered
                                && !loop_has_call_or_fence
                                && (reader.is_local() || reader.unique_index().is_some())
                                && !reader.is_escaped(loop_escape)
                        }
                    } else {
                        false
                    };

                    if eligible {
                        let mut all_ops_outside = true;
                        func.for_each_operand(v, |op| {
                            let db = def_block[op.index()];
                            if loop_blocks.contains(&db) {
                                all_ops_outside = false;
                            }
                        });
                        if all_ops_outside {
                            func.blocks[preheader.index()].insts.push(v);
                            def_block[v.index()] = preheader;
                            stats.licm_hoisted += 1;
                            sweep_hoisted += 1;
                            lb_changed = true;
                            continue;
                        }
                    }
                    if is_header
                        && (matches!(
                            rec.op,
                            Opcode::BoundsCheck
                                | Opcode::Call
                                | Opcode::CallIndirect
                                | Opcode::InlineAsm
                                | Opcode::HeapAlloc
                                | Opcode::HeapFree
                                | Opcode::Opaque
                                | Opcode::Store
                                | Opcode::CopyBytes
                        ) || rec.is_pinned()
                            || may_trap_pure)
                    {
                        header_seen_barrier = true;
                    }
                    remaining.push(v);
                }
                if lb_changed {
                    func.blocks[lb.index()].insts = remaining;
                }
            }
            if sweep_hoisted == 0 {
                break;
            }
        }
    }
}

/// Loop Rotation (Pillar 4B):
/// Converts top-tested `while` loops (`header(cond) -> body -> ... -> latch -> header`) into
/// bottom-tested `do-while` loops (`guard(cond) -> preheader -> body -> ... -> latch(cond) -> body`).
/// Eliminates 1 unconditional jump per iteration AND creates an unconditional `preheader`
/// executing iff iterations >= 1, unlocking Body-LICM on `body`'s loads!
pub(super) fn run_loop_rotate(func: &mut Function, dom: &DomTree, stats: &mut LoopOptStats) {
    if func.blocks.len() > 384 {
        return;
    }
    let preds = func.predecessors();
    let mut rotated_any = HashSet::default();

    // Rotate innermost loops FIRST (descending `loop_depth`) so rotating an outer loop
    // never adds inner loop blocks to `rotated_any` and prevents inner loops from rotating!
    let mut rpo_by_depth: Vec<BlockId> = dom.rpo.clone();
    rpo_by_depth.sort_by(|a, b| {
        func.blocks[b.index()]
            .loop_depth
            .cmp(&func.blocks[a.index()].loop_depth)
    });

    for header in rpo_by_depth {
        if header == BlockId(0) || rotated_any.contains(&header) {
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
        if back_preds.len() != 1 || outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        let latch = back_preds[0];
        if latch == header
            || !dom.dominates(preheader, header)
            || !dom.dominates(header, latch)
            || rotated_any.contains(&latch)
        {
            continue;
        }
        // Latch must jump unconditionally back to `header`.
        let back_edge = match func.blocks[latch.index()].term {
            Terminator::Goto(t) if t.block == header => t,
            _ => continue,
        };
        // Header must be a Branch with one arm entering `body` and the other exiting the loop.
        let (_cond, then_t, else_t) = match func.blocks[header.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        if then_t.block == else_t.block {
            continue;
        }
        // Collect natural loop blocks (deterministic RPO order).
        let Some(loop_blocks) = crate::util::collect_natural_loop(&preds, dom, header, &[latch])
        else {
            continue;
        };
        let then_in = loop_blocks.contains(&then_t.block) && then_t.block != header;
        let else_in = loop_blocks.contains(&else_t.block) && else_t.block != header;
        if then_in == else_in {
            continue;
        }
        let (body_edge, exit_edge, _body_is_then) = if then_in {
            (then_t, else_t, true)
        } else {
            (else_t, then_t, false)
        };
        let body = body_edge.block;
        // Require `body` to have `header` as its unique predecessor, carry no pre-existing
        // params/edge args, share `header`'s loop depth (not an inner loop header), and be
        // disjoint from any previously rotated loop in this pass!
        if preds[body.index()].len() != 1
            || !body_edge.args.is_empty()
            || !func.blocks[body.index()].params.is_empty()
            || func.blocks[body.index()].loop_depth != func.blocks[header.index()].loop_depth
            || rotated_any.contains(&preheader)
            || rotated_any.contains(&exit_edge.block)
            || loop_blocks.iter().any(|b| rotated_any.contains(b))
        {
            continue;
        }
        // Eliminate or hoist trivial loop-invariant `Copy`s sitting in `header` (typically left
        // over from redundant `BlockParam` folding, including cross-typed `u64 = Copy(usize/*ptr)`)
        // before checking clonability / SSA safety!
        let hoist_copy = !kfrc_cfg_ir::PassEnv::get().is_disabled("rotate_hoist_copy");
        let h_params = func.blocks[header.index()].params.clone();
        let h_param_set_init: HashSet<ValueId> = h_params.iter().copied().collect();
        let header_inst_set_init: HashSet<ValueId> =
            func.blocks[header.index()].insts.iter().copied().collect();
        let mut copy_subst: HashMap<ValueId, ValueId> = HashMap::default();
        let mut hoisted_copies: Vec<ValueId> = Vec::new();
        let mut hoisted_copy_set: HashSet<ValueId> = HashSet::default();
        for &v in &func.blocks[header.index()].insts {
            let r = func.inst(v);
            if !r.is_dead() && !r.is_pinned() && r.op == Opcode::Copy {
                let mut src = ValueId(r.a);
                while let Some(&s2) = copy_subst.get(&src) {
                    src = s2;
                }
                let src_outside_header = !h_param_set_init.contains(&src)
                    && (!header_inst_set_init.contains(&src) || hoisted_copy_set.contains(&src));
                if src_outside_header {
                    if func.ty(v) == func.ty(src) {
                        copy_subst.insert(v, src);
                    } else if hoist_copy {
                        hoisted_copies.push(v);
                        hoisted_copy_set.insert(v);
                    }
                }
            }
        }
        if !copy_subst.is_empty() {
            for bi in 0..func.blocks.len() {
                remap_block_operands(func, BlockId(bi as u32), &copy_subst);
            }
            for &v in copy_subst.keys() {
                func.insts_mut()[v.index()].mark_dead();
            }
        }
        if !hoisted_copies.is_empty() {
            func.blocks[header.index()]
                .insts
                .retain(|v| !hoisted_copy_set.contains(v));
            for &v in &hoisted_copies {
                func.blocks[preheader.index()].insts.push(v);
            }
        }
        // Re-read header terminator in case `exit_edge.args` or `cond` was updated by `copy_subst`.
        let (cond, then_t, else_t) = match func.blocks[header.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let (body_edge, exit_edge, body_is_then) = if then_in {
            (then_t, else_t, true)
        } else {
            (else_t, then_t, false)
        };
        let _ = body_edge;
        // Require `header` to contain only small pure/side-effect-free condition instructions (<= 16).
        let header_live: Vec<ValueId> = func.blocks[header.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        if header_live.len() > 16 {
            continue;
        }
        let header_all_clonable = header_live.iter().all(|&v| {
            let r = func.inst(v);
            (r.op.is_pure_for_gvn() || r.op == Opcode::Copy)
                && !r.is_pinned()
                && r.op != Opcode::SlotAddr
        });
        if !header_all_clonable {
            continue;
        }
        let back_args = func.edge_arg_slice(back_edge.args).to_vec();
        if back_args.len() != h_params.len() {
            continue;
        }

        // Verify SSA safety:
        // 1) Pure `header_live` instructions used outside `header` may only be used inside
        //    `loop_blocks` (up to 4 values, lifted into `body` `BlockParam`s fed by `header` on
        //    entry and by the cloned `latch` copy on the backedge — e.g. `slice_len` in Rust
        //    `ChunksExact` headers). Uses outside `loop_blocks` (other than `exit_edge.args`)
        //    are rejected.
        // 2) If any `h_params` are used outside `loop_blocks`, lift them into `exit_edge.block`
        //    `BlockParam`s (LCSSA) whenever `exit_edge.block` has `header` as sole predecessor!
        let allow_header_uses = !kfrc_cfg_ir::PassEnv::get().is_disabled("rotate_header_uses");
        let h_inst_set: HashSet<ValueId> = header_live.iter().copied().collect();
        let h_param_set: HashSet<ValueId> = h_params.iter().copied().collect();
        let exit_sole_pred_is_header = preds[exit_edge.block.index()]
            .iter()
            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
            .all(|&p| p == header);
        let mut ssa_safe = true;
        let mut lcssa_hps: Vec<ValueId> = Vec::new();
        let mut body_hinsts: Vec<ValueId> = Vec::new();
        for (bi, blk) in func.blocks.iter().enumerate() {
            let bb = BlockId(bi as u32);
            if bb == header || (bi < dom.rpo_pos.len() && dom.rpo_pos[bi] == u32::MAX) {
                continue;
            }
            let in_loop = loop_blocks.contains(&bb);
            let dom_by_exit = exit_sole_pred_is_header
                && bi < dom.rpo_pos.len()
                && dom.dominates(exit_edge.block, bb);
            let mut check_op = |op: ValueId| {
                if h_inst_set.contains(&op) {
                    if allow_header_uses && in_loop {
                        if !body_hinsts.contains(&op) {
                            body_hinsts.push(op);
                        }
                    } else {
                        ssa_safe = false;
                    }
                } else if !in_loop && h_param_set.contains(&op) {
                    if dom_by_exit {
                        if !lcssa_hps.contains(&op) {
                            lcssa_hps.push(op);
                        }
                    } else {
                        ssa_safe = false;
                    }
                }
            };
            for &iv in &blk.insts {
                if func.inst(iv).is_dead() {
                    continue;
                }
                func.for_each_operand(iv, &mut check_op);
            }
            check_term_operands(func, bb, &mut check_op);
            if !ssa_safe || body_hinsts.len() > 4 {
                ssa_safe = false;
                break;
            }
        }
        if !ssa_safe {
            continue;
        }
        // Keep `body_hinsts` in deterministic `header_live` order.
        if body_hinsts.len() > 1 {
            body_hinsts.retain(|v| h_inst_set.contains(v));
            let order: Vec<ValueId> = header_live
                .iter()
                .copied()
                .filter(|v| body_hinsts.contains(v))
                .collect();
            body_hinsts = order;
        }
        let mut exit_edge = exit_edge;
        if !lcssa_hps.is_empty() {
            let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
            let mut new_exit_args = func.edge_arg_slice(exit_edge.args).to_vec();
            for &hp in &lcssa_hps {
                let ep = func.add_block_param(exit_edge.block, func.ty(hp));
                func.facts_mut()[ep.index()] = func.fact(hp);
                lcssa_map.insert(hp, ep);
                new_exit_args.push(hp);
            }
            exit_edge.args = func.push_edge_args(&new_exit_args);
            for (bi, _) in (0..func.blocks.len()).enumerate() {
                let ob = BlockId(bi as u32);
                if ob != header && !loop_blocks.contains(&ob) {
                    remap_block_operands(func, ob, &lcssa_map);
                }
            }
        }

        // Perform rotation:
        // 1. Add cloned block parameters to `body` corresponding to `h_params` and `body_hinsts`,
        //    and rewrite all uses inside `loop_blocks \ {header}` to `new_body_params`.
        let mut param_remap: HashMap<ValueId, ValueId> = HashMap::default();
        let mut new_body_params = Vec::with_capacity(h_params.len() + body_hinsts.len());
        for &hp in h_params.iter().chain(body_hinsts.iter()) {
            let ty = func.ty(hp);
            let nbp = func.add_block_param(body, ty);
            func.facts_mut()[nbp.index()] = func.fact(hp);
            func.insts_mut()[nbp.index()].alias = func.inst(hp).alias;
            param_remap.insert(hp, nbp);
            new_body_params.push(nbp);
        }
        for &lb in &loop_blocks {
            if lb != header {
                remap_block_operands(func, lb, &param_remap);
            }
        }

        // 2. Create dedicated unconditional `rot_preheader` block (`guard -> rot_preheader -> body`)
        //    so `body` has a clean unconditional preheader executing iff iterations >= 1!
        let rot_preheader = func.new_block();
        func.blocks[rot_preheader.index()].loop_depth =
            func.blocks[preheader.index()].loop_depth;
        func.blocks[rot_preheader.index()].is_cold = func.blocks[header.index()].is_cold;
        let mut entry_args_vec = Vec::with_capacity(h_params.len() + body_hinsts.len());
        entry_args_vec.extend_from_slice(&h_params);
        entry_args_vec.extend_from_slice(&body_hinsts);
        let entry_body_args = func.push_edge_args(&entry_args_vec);
        func.blocks[rot_preheader.index()].term = Terminator::Goto(JumpTarget {
            block: body,
            args: entry_body_args,
        });
        let guard_to_pre = JumpTarget {
            block: rot_preheader,
            args: RangeU32::EMPTY,
        };
        func.blocks[header.index()].term = if body_is_then {
            Terminator::Branch {
                cond,
                then_target: guard_to_pre,
                else_target: exit_edge,
            }
        } else {
            Terminator::Branch {
                cond,
                then_target: exit_edge,
                else_target: guard_to_pre,
            }
        };

        // 3. Clone `header_live` into `latch`, remapping `h_params[i] -> back_args_remapped[i]`.
        let back_args_remapped: Vec<ValueId> = back_args
            .iter()
            .map(|&a| *param_remap.get(&a).unwrap_or(&a))
            .collect();
        let mut latch_map: HashMap<ValueId, ValueId> = HashMap::default();
        for (&hp, &ba) in h_params.iter().zip(&back_args_remapped) {
            latch_map.insert(hp, ba);
        }
        for &hv in &header_live {
            let cloned = clone_inst_into_block(func, latch, hv, &latch_map);
            latch_map.insert(hv, cloned);
        }
        let latch_cond = *latch_map.get(&cond).unwrap_or(&cond);
        let mut latch_body_args_vec =
            Vec::with_capacity(back_args_remapped.len() + body_hinsts.len());
        latch_body_args_vec.extend_from_slice(&back_args_remapped);
        for &hv in &body_hinsts {
            latch_body_args_vec.push(*latch_map.get(&hv).unwrap_or(&hv));
        }
        let latch_body_args = func.push_edge_args(&latch_body_args_vec);
        let latch_body_target = JumpTarget {
            block: body,
            args: latch_body_args,
        };
        let exit_args_orig = func.edge_arg_slice(exit_edge.args).to_vec();
        let latch_exit_args = if exit_args_orig.is_empty() {
            RangeU32::EMPTY
        } else {
            let mapped: Vec<ValueId> = exit_args_orig
                .iter()
                .map(|&a| *latch_map.get(&a).unwrap_or(&a))
                .collect();
            func.push_edge_args(&mapped)
        };
        let latch_exit_target = JumpTarget {
            block: exit_edge.block,
            args: latch_exit_args,
        };
        func.blocks[latch.index()].term = if body_is_then {
            Terminator::Branch {
                cond: latch_cond,
                then_target: latch_body_target,
                else_target: latch_exit_target,
            }
        } else {
            Terminator::Branch {
                cond: latch_cond,
                then_target: latch_exit_target,
                else_target: latch_body_target,
            }
        };

        for &lb in &loop_blocks {
            rotated_any.insert(lb);
        }
        rotated_any.insert(preheader);
        rotated_any.insert(exit_edge.block);
        stats.loops_rotated += 1;
    }
}

/// Sink pure, non-trapping instructions out of loop blocks (`loop_depth >= 1`) into a
/// unique-predecessor loop-exit successor (`exit_depth < bb_depth`, `preds[exit] == {bb}`)
/// whenever ALL uses of the instruction are dominated by `exit`.
///
/// Scanning loop blocks in reverse instruction order sinks entire dead-in-loop chains
/// (e.g. exit pointer/offset/length arithmetic in byte-scanning loops) while preserving
/// exact SSA order in the exit block.
pub(super) fn run_loop_exit_sink(func: &mut Function, dom: &DomTree) -> u32 {
    let n_blocks = func.blocks.len();
    let n_insts = func.num_insts();
    if n_blocks < 2 || n_insts == 0 {
        return 0;
    }

    // Compute unique predecessor for every reachable block (ignoring dead/unreachable preds).
    // `unique_pred[b] = Some(p)` iff every reachable predecessor edge into `b` comes from `p`.
    let mut unique_pred: Vec<Option<BlockId>> = vec![None; n_blocks];
    let mut multi_pred = vec![false; n_blocks];
    for &bb in &dom.rpo {
        let bi = bb.index();
        func.blocks[bi].term.for_each_target(|t| {
            let si = t.block.index();
            if multi_pred[si] {
                return;
            }
            match unique_pred[si] {
                None => unique_pred[si] = Some(bb),
                Some(prev) if prev == bb => {}
                Some(_) => {
                    unique_pred[si] = None;
                    multi_pred[si] = true;
                }
            }
        });
    }

    // Collect loop blocks that have at least one unique-predecessor exit successor at lower depth.
    let mut cand_blocks: Vec<(u16, BlockId, Vec<BlockId>)> = Vec::new();
    for &bb in &dom.rpo {
        let bi = bb.index();
        let depth = func.blocks[bi].loop_depth;
        if depth == 0 {
            continue;
        }
        let mut exits: Vec<BlockId> = Vec::new();
        func.blocks[bi].term.for_each_target(|t| {
            let succ = t.block;
            let si = succ.index();
            if succ != bb
                && func.blocks[si].loop_depth < depth
                && unique_pred[si] == Some(bb)
                && !exits.contains(&succ)
            {
                exits.push(succ);
            }
        });
        if !exits.is_empty() {
            cand_blocks.push((depth, bb, exits));
        }
    }
    if cand_blocks.is_empty() {
        return 0;
    }
    // Process innermost loops first so values sunk into an outer loop can cascade further out.
    cand_blocks.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));

    #[derive(Clone, Copy)]
    enum UseRef {
        Inst(ValueId),
        Term(BlockId),
    }

    let mut inst_block: Vec<BlockId> = vec![BlockId(0); n_insts];
    let mut users: Vec<Vec<UseRef>> = vec![Vec::new(); n_insts];
    for &bb in &dom.rpo {
        let bi = bb.index();
        for &v in &func.blocks[bi].insts {
            if func.inst(v).is_dead() {
                continue;
            }
            inst_block[v.index()] = bb;
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts {
                    users[op.index()].push(UseRef::Inst(v));
                }
            });
        }
        let mut record_term_use = |op: ValueId| {
            if op.is_valid() && op.index() < n_insts {
                users[op.index()].push(UseRef::Term(bb));
            }
        };
        match &func.blocks[bi].term {
            Terminator::Branch { cond, .. } => record_term_use(*cond),
            Terminator::Switch { discriminant, .. } => record_term_use(*discriminant),
            Terminator::Return(Some(rv)) => record_term_use(*rv),
            _ => {}
        }
        func.blocks[bi].term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                record_term_use(arg);
            }
        });
    }

    let mut total_sunk = 0u32;
    for (_, bb, exits) in cand_blocks {
        let bi = bb.index();
        let orig_insts = func.blocks[bi].insts.clone();
        // Avoid increasing live values across a `Call` inside `bb` when an instruction has >=2
        // non-constant operands.
        let last_call_pos = orig_insts.iter().rposition(|&v| {
            let r = func.inst(v);
            !r.is_dead() && matches!(r.op, Opcode::Call | Opcode::CallIndirect)
        });
        let mut sunk_by_exit: Vec<Vec<ValueId>> = vec![Vec::new(); exits.len()];
        let mut is_sunk = vec![false; orig_insts.len()];

        for (idx, &v) in orig_insts.iter().enumerate().rev() {
            let rec = func.inst(v);
            if rec.is_dead() || rec.is_pinned() {
                continue;
            }
            let pure_ok = (rec.op.is_pure_for_gvn() || rec.op == Opcode::Copy)
                && rec.op != Opcode::SlotAddr
                && !(rec.op == Opcode::BinOp && decode_binop(rec.aux).may_trap());
            if !pure_ok {
                continue;
            }
            let v_users = &users[v.index()];
            if v_users.is_empty() {
                continue;
            }
            if let Some(call_pos) = last_call_pos
                && idx < call_pos
            {
                let mut non_const_ops = 0u32;
                func.for_each_operand(v, |op| {
                    if op.is_valid()
                        && op.index() < n_insts
                        && func.inst(op).op != Opcode::Const
                    {
                        non_const_ops += 1;
                    }
                });
                if non_const_ops >= 2 {
                    continue;
                }
            }

            // Find the unique exit `e` in `exits` dominating all current users of `v`.
            let mut target_exit_idx: Option<usize> = None;
            for (ei, &exit_bb) in exits.iter().enumerate() {
                let all_dom = v_users.iter().all(|&u| {
                    let ub = match u {
                        UseRef::Inst(uv) => inst_block[uv.index()],
                        UseRef::Term(tb) => tb,
                    };
                    dom.dominates(exit_bb, ub)
                });
                if all_dom {
                    target_exit_idx = Some(ei);
                    break;
                }
            }
            if let Some(ei) = target_exit_idx {
                let exit_bb = exits[ei];
                inst_block[v.index()] = exit_bb;
                is_sunk[idx] = true;
                sunk_by_exit[ei].push(v);
                total_sunk += 1;
            }
        }

        if is_sunk.iter().any(|&s| s) {
            let mut kept = Vec::with_capacity(orig_insts.len());
            for (idx, &v) in orig_insts.iter().enumerate() {
                if !is_sunk[idx] {
                    kept.push(v);
                }
            }
            func.blocks[bi].insts = kept;
            for (ei, mut sunk_vec) in sunk_by_exit.into_iter().enumerate() {
                if sunk_vec.is_empty() {
                    continue;
                }
                // Reverse to restore original SSA def-before-use order at start of `exit_bb`.
                sunk_vec.reverse();
                let exit_bb = exits[ei];
                let existing = std::mem::take(&mut func.blocks[exit_bb.index()].insts);
                sunk_vec.extend(existing);
                func.blocks[exit_bb.index()].insts = sunk_vec;
            }
        }
    }
    total_sunk
}

#[cfg(test)]
mod tests;
