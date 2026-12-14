use super::*;

/// Semantic Bounds-Check Elimination (BCE, Issue #24 P1.4 + Gap 4):
/// 1. Collects dominating unsigned `<`/`<=`/`>`/`>=`/`==`/`!=` branch guards along the dominator
///    tree, tracking both dynamic `(idx, len)` proofs and constant lower bounds `len >= K`.
/// 2. Coalesces straight-line runs of constant-index `BoundsCheck(Const(k_i), len)` on the same
///    `len` with zero intervening side effects into a single `BoundsCheck(Const(k_max), len)`
///    (e.g. `base64::decode_chunk_8` `chunk[0..8]`), and propagates `len >= k_max + 1` downward.
pub(super) fn run_semantic_bce(
    func: &mut Function,
    dom: &DomTree,
    semantic: Option<&crate::semantic::SemanticAnalysis>,
    stats: &mut LoopOptStats,
) {
    let mut active_lt_guards: HashSet<(ValueId, ValueId)> = HashSet::default();
    let mut active_len_min: HashMap<ValueId, u64> = HashMap::default();
    let preds = func.predecessors();
    let sem_wiring = !kfrc_cfg_ir::PassEnv::get().is_disabled("semantic_query_wiring");
    let owned_dr = if sem_wiring
        && semantic.is_none_or(|s| s.dom_rel.is_none())
        && !crate::semantic::DomRelationTable::should_skip(func)
    {
        let vals = semantic.map_or(&[][..], |s| s.vals.as_slice());
        Some(crate::semantic::DomRelationTable::build_with_vals(
            func, dom, vals,
        ))
    } else {
        None
    };
    let sem_vals: &[crate::semantic::SemanticVal] = if sem_wiring {
        semantic.map_or(&[][..], |s| s.vals.as_slice())
    } else {
        &[]
    };
    let dom_rel = if sem_wiring {
        semantic
            .and_then(|s| s.dom_rel.as_ref())
            .or(owned_dr.as_ref())
    } else {
        None
    };
    bce_dfs(
        func,
        dom,
        &preds,
        BlockId(0),
        &mut active_lt_guards,
        &mut active_len_min,
        sem_vals,
        dom_rel,
        sem_wiring,
        stats,
    );
}

fn const_u64_of(func: &Function, v: ValueId) -> Option<u64> {
    match func.fact(v) {
        ValueFact::Const(c) => Some(c),
        _ => {
            let r = func.inst(v);
            if r.op == Opcode::Const
                && let Some(&ConstData::Scalar(c)) = func.consts.get(r.aux as usize)
            {
                Some(c as u64)
            } else {
                None
            }
        }
    }
}

fn upper_bound_of(func: &Function, v: ValueId) -> Option<u64> {
    match func.fact(v) {
        ValueFact::Const(c) => Some(c),
        ValueFact::UnsignedRange { max, .. } => Some(max),
        _ => const_u64_of(func, v),
    }
}

pub(super) fn bce_dfs(
    func: &mut Function,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    bb: BlockId,
    guards: &mut HashSet<(ValueId, ValueId)>,
    len_min: &mut HashMap<ValueId, u64>,
    sem_vals: &[crate::semantic::SemanticVal],
    dom_rel: Option<&crate::semantic::DomRelationTable>,
    sem_wiring: bool,
    stats: &mut LoopOptStats,
) {
    let mut saved_len_min: Vec<(ValueId, Option<u64>)> = Vec::new();
    let record_len_min = |len: ValueId,
                          min_val: u64,
                          lm: &mut HashMap<ValueId, u64>,
                          saved: &mut Vec<(ValueId, Option<u64>)>| {
        let prev = lm.get(&len).copied();
        if prev.is_none_or(|p| min_val > p) {
            saved.push((len, prev));
            lm.insert(len, min_val);
        }
    };

    // Pass 1: Eliminate any BoundsCheck(idx, len) already proven by dominating guards,
    // `SemanticQuery` (`DomRelationTable` + 5D `SemanticVal` + `eq_vars` + `AddUnchecked`), or
    // `len_min` lower bounds; ingest block-internal `Assume` conditions via `BlockRelations::step_inst`
    // and record surviving `BoundsCheck(idx, len)` guards for downstream instructions and blocks!
    let assume_dom_bce = !kfrc_cfg_ir::PassEnv::get().is_disabled("assume_dom_bce");
    let mut local_rel = if sem_wiring {
        dom_rel
            .and_then(|dr| dr.entry.get(bb.index()).cloned())
            .unwrap_or_default()
    } else {
        crate::semantic::BlockRelations::default()
    };
    let mut added_local_guards: Vec<(ValueId, ValueId)> = Vec::new();
    let mut has_surviving_const_bc = false;
    let bb_insts = func.blocks[bb.index()].insts.clone();
    for v in bb_insts {
        let rec = func.inst(v);
        if rec.is_dead() {
            continue;
        }
        if assume_dom_bce && rec.op == Opcode::Assume {
            if sem_wiring {
                local_rel.step_inst(func, sem_vals, v);
            } else {
                let cond = ValueId(rec.a);
                if cond.is_valid() && cond.index() < func.num_insts() {
                    let crec = func.inst(cond);
                    if !crec.is_dead() && crec.op == Opcode::BinOp && !crec.is_signed() {
                        let lhs = ValueId(crec.a);
                        let rhs = ValueId(crec.b);
                        let lhs_ty = func.ty(lhs);
                        let rhs_ty = func.ty(rhs);
                        if func.vec_width_bits(lhs_ty).is_none()
                            && func.vec_width_bits(rhs_ty).is_none()
                            && func.scalar_int_info(lhs_ty).is_some()
                            && func.scalar_int_info(rhs_ty).is_some()
                        {
                            let lc = const_u64_of(func, lhs);
                            let rc = const_u64_of(func, rhs);
                            match decode_binop(crec.aux) {
                                BinaryOp::Lt => {
                                    if guards.insert((lhs, rhs)) {
                                        added_local_guards.push((lhs, rhs));
                                    }
                                    if let Some(c) = lc {
                                        record_len_min(
                                            rhs,
                                            c.saturating_add(1),
                                            len_min,
                                            &mut saved_len_min,
                                        );
                                    }
                                }
                                BinaryOp::Gt => {
                                    if guards.insert((rhs, lhs)) {
                                        added_local_guards.push((rhs, lhs));
                                    }
                                    if let Some(c) = rc {
                                        record_len_min(
                                            lhs,
                                            c.saturating_add(1),
                                            len_min,
                                            &mut saved_len_min,
                                        );
                                    }
                                }
                                BinaryOp::Ge => {
                                    if let Some(c) = rc {
                                        record_len_min(lhs, c, len_min, &mut saved_len_min);
                                    }
                                }
                                BinaryOp::Le => {
                                    if let Some(c) = lc {
                                        record_len_min(rhs, c, len_min, &mut saved_len_min);
                                    }
                                }
                                BinaryOp::Eq => {
                                    if let Some(c) = rc {
                                        record_len_min(lhs, c, len_min, &mut saved_len_min);
                                    } else if let Some(c) = lc {
                                        record_len_min(rhs, c, len_min, &mut saved_len_min);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            continue;
        }
        if rec.op != Opcode::BoundsCheck {
            continue;
        }
        let idx = ValueId(rec.a);
        let len = ValueId(rec.b);
        let proven_by_min = upper_bound_of(func, idx)
            .zip(len_min.get(&len).copied())
            .is_some_and(|(imax, lmin)| imax < lmin);
        let proven_by_sem = sem_wiring
            && crate::semantic::SemanticQuery::with_block_rel(func, sem_vals, Some(&local_rel))
                .provably_lt_u(idx, len, bb);
        let proven = guards.contains(&(idx, len))
            || proven_by_min
            || proven_by_sem
            || proven_lt_via_facts(func, idx, len);
        if proven {
            func.inst_table.get_mut(v).mark_dead();
            stats.bounds_checks_eliminated += 1;
        } else {
            if assume_dom_bce {
                if sem_wiring {
                    local_rel.step_inst(func, sem_vals, v);
                }
                if guards.insert((idx, len)) {
                    added_local_guards.push((idx, len));
                }
            }
            if let Some(ic) = const_u64_of(func, idx) {
                has_surviving_const_bc = true;
                record_len_min(len, ic.saturating_add(1), len_min, &mut saved_len_min);
            }
        }
    }

    // Pass 2: Coalesce straight-line ascending constant-index `BoundsCheck(Const(k), len)` runs
    // on the same `len` with zero intervening side effects (e.g. `chunk[0]..chunk[7]` -> single
    // `BoundsCheck(7, len)` at the first check's position)!
    if has_surviving_const_bc {
        let old_insts = func.blocks[bb.index()].insts.clone();
        // Run state for active `len`: `(first_pos, first_v, max_k, max_v_list_to_kill)`.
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
                    if let Some(ic) = const_u64_of(func, idx) {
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

    // Check if this block ends in a conditional branch on an unsigned scalar integer comparison
    // and propagate both dynamic `(idx < len)` and constant `len >= K` proofs strictly to the
    // dominated `then` or `else` child (when `bb` is its sole predecessor).
    // C2 soundness: NEVER accept signed comparisons or float/vector comparisons!
    let mut then_lt: Option<(BlockId, (ValueId, ValueId))> = None;
    let mut else_lt: Option<(BlockId, (ValueId, ValueId))> = None;
    let mut then_min: Option<(BlockId, ValueId, u64)> = None;
    let mut else_min: Option<(BlockId, ValueId, u64)> = None;
    if let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = &func.blocks[bb.index()].term
    {
        let crec = func.inst(*cond);
        if !crec.is_dead() && crec.op == Opcode::BinOp && !crec.is_signed() {
            let lhs = ValueId(crec.a);
            let rhs = ValueId(crec.b);
            let lhs_ty = func.ty(lhs);
            let rhs_ty = func.ty(rhs);
            if func.vec_width_bits(lhs_ty).is_none()
                && func.vec_width_bits(rhs_ty).is_none()
                && func.scalar_int_info(lhs_ty).is_some()
                && func.scalar_int_info(rhs_ty).is_some()
            {
                let lc = const_u64_of(func, lhs);
                let rc = const_u64_of(func, rhs);
                match decode_binop(crec.aux) {
                    BinaryOp::Lt => {
                        then_lt = Some((then_target.block, (lhs, rhs)));
                        if let Some(c) = lc {
                            then_min = Some((then_target.block, rhs, c.saturating_add(1)));
                        }
                        if let Some(c) = rc {
                            else_min = Some((else_target.block, lhs, c));
                        }
                    }
                    BinaryOp::Le => {
                        else_lt = Some((else_target.block, (rhs, lhs)));
                        if let Some(c) = lc {
                            then_min = Some((then_target.block, rhs, c));
                        }
                        if let Some(c) = rc {
                            else_min = Some((else_target.block, lhs, c.saturating_add(1)));
                        }
                    }
                    BinaryOp::Gt => {
                        then_lt = Some((then_target.block, (rhs, lhs)));
                        if let Some(c) = rc {
                            then_min = Some((then_target.block, lhs, c.saturating_add(1)));
                        }
                        if let Some(c) = lc {
                            else_min = Some((else_target.block, rhs, c));
                        }
                    }
                    BinaryOp::Ge => {
                        else_lt = Some((else_target.block, (lhs, rhs)));
                        if let Some(c) = rc {
                            then_min = Some((then_target.block, lhs, c));
                        }
                        if let Some(c) = lc {
                            else_min = Some((else_target.block, rhs, c.saturating_add(1)));
                        }
                    }
                    BinaryOp::Eq => {
                        if let Some(c) = rc {
                            then_min = Some((then_target.block, lhs, c));
                        } else if let Some(c) = lc {
                            then_min = Some((then_target.block, rhs, c));
                        }
                    }
                    BinaryOp::Ne => {
                        if let Some(c) = rc {
                            else_min = Some((else_target.block, lhs, c));
                        } else if let Some(c) = lc {
                            else_min = Some((else_target.block, rhs, c));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let children = dom.children[bb.index()].clone();
    for child in children {
        let single_pred = preds[child.index()].len() == 1;
        let mut added_lt = None;
        let mut child_saved_min: Option<(ValueId, Option<u64>)> = None;
        if single_pred {
            if let Some((tbb, pair)) = then_lt
                && child == tbb
                && guards.insert(pair)
            {
                added_lt = Some(pair);
            } else if let Some((ebb, pair)) = else_lt
                && child == ebb
                && guards.insert(pair)
            {
                added_lt = Some(pair);
            }
            let min_opt = if let Some((tbb, len, k)) = then_min
                && child == tbb
            {
                Some((len, k))
            } else if let Some((ebb, len, k)) = else_min
                && child == ebb
            {
                Some((len, k))
            } else {
                None
            };
            if let Some((len, k)) = min_opt {
                let prev = len_min.get(&len).copied();
                if prev.is_none_or(|p| k > p) {
                    child_saved_min = Some((len, prev));
                    len_min.insert(len, k);
                }
            }
        }
        bce_dfs(
            func, dom, preds, child, guards, len_min, sem_vals, dom_rel, sem_wiring, stats,
        );
        if let Some(pair) = added_lt {
            guards.remove(&pair);
        }
        if let Some((len, prev)) = child_saved_min {
            if let Some(p) = prev {
                len_min.insert(len, p);
            } else {
                len_min.remove(&len);
            }
        }
    }

    for pair in added_local_guards {
        guards.remove(&pair);
    }
    for (len, prev) in saved_len_min.into_iter().rev() {
        if let Some(p) = prev {
            len_min.insert(len, p);
        } else {
            len_min.remove(&len);
        }
    }
}

pub(super) fn proven_lt_via_facts(func: &Function, idx: ValueId, len: ValueId) -> bool {
    let idx_max = match func.fact(idx) {
        ValueFact::Const(c) => Some(c),
        ValueFact::UnsignedRange { max, .. } => Some(max),
        _ => None,
    };
    let len_min = match func.fact(len) {
        ValueFact::Const(c) => Some(c),
        ValueFact::UnsignedRange { min, .. } => Some(min),
        _ => None,
    };
    matches!((idx_max, len_min), (Some(imax), Some(lmin)) if imax < lmin)
}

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
    let preds = func.predecessors();
    // Map every ValueId -> defining BlockId.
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

    // Find loop headers (blocks with at least one back-edge predecessor).
    for &header in &dom.rpo {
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

        // Collect all blocks belonging to this natural loop (deterministic RPO order).
        let Some(loop_blocks) = crate::util::collect_natural_loop(&preds, dom, header, &back_preds)
        else {
            continue;
        };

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
                        written_domains.push(rec.alias);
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
        let mut loop_rpo: Vec<BlockId> = dom
            .rpo
            .iter()
            .copied()
            .filter(|b| loop_blocks.contains(b))
            .collect();
        if loop_rpo.is_empty() {
            loop_rpo.push(header);
        }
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

        let mut hoisted_set = HashSet::default();
        for _sweep in 0..3 {
            let mut sweep_hoisted = 0u32;
            for &lb in &loop_rpo {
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
                    } else if rec.op == Opcode::Load
                        && (header_safe
                            || load_is_proven_deref_safe(
                                func,
                                lb,
                                v,
                                sem_vals,
                                loop_is_read_only,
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
                            let clobbered = written_domains
                                .iter()
                                .any(|&w| write_may_clobber_read(w, rec.alias, loop_escape));
                            !clobbered
                                && !loop_has_call_or_fence
                                && (rec.alias.is_local()
                                    || rec.alias.unique_index().is_some())
                                && !rec.alias.is_escaped(loop_escape)
                        }
                    } else {
                        false
                    };

                    if eligible {
                        let mut all_ops_outside = true;
                        func.for_each_operand(v, |op| {
                            let db = def_block[op.index()];
                            if loop_blocks.contains(&db) && !hoisted_set.contains(&op) {
                                all_ops_outside = false;
                            }
                        });
                        if all_ops_outside {
                            func.blocks[preheader.index()].insts.push(v);
                            def_block[v.index()] = preheader;
                            hoisted_set.insert(v);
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

