use super::*;

/// Lightweight zero-clone Dry-Run Callsite Preview (LLVM `CallAnalyzer` inspired):
/// walks only blocks of `callee` reachable under the caller's known `Const`/`KnownVariant`
/// actual arguments, returning the pruned residual cost (hot + 0.25 * cold) in < 2 us!
pub(super) fn preview_const_pruned_residual_cost(
    callee: &Function,
    caller: &Function,
    args: &[ValueId],
) -> Option<u32> {
    if callee.blocks.is_empty() || callee.blocks.len() > 64 || callee.insts.len() > 512 {
        return None;
    }
    let mut const_vals: Vec<Option<u64>> = vec![None; callee.insts.len()];
    let mut var_vals: Vec<Option<u32>> = vec![None; callee.insts.len()];
    for (pi, &pv) in callee.param_values.iter().enumerate() {
        if let Some(&actual) = args.get(pi) {
            match caller.fact(actual) {
                ValueFact::Const(c) => const_vals[pv.index()] = Some(c),
                ValueFact::KnownVariant(vi) => var_vals[pv.index()] = Some(vi),
                _ => {}
            }
        }
    }
    let mut visited = vec![false; callee.blocks.len()];
    let mut queue = Vec::with_capacity(callee.blocks.len().min(16));
    visited[0] = true;
    queue.push(BlockId(0));
    let mut hot_cost = 0u32;
    let mut cold_cost = 0u32;
    let mut qi = 0usize;
    while qi < queue.len() {
        let bb = queue[qi];
        qi += 1;
        let blk = &callee.blocks[bb.index()];
        for &v in &blk.insts {
            let r = callee.inst(v);
            if r.is_dead() {
                continue;
            }
            // Propagate constants/variants cheaply across straight-line ops in the reachable block.
            match r.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = callee.consts[r.aux as usize]
                        && let Ok(u) = u64::try_from(c)
                    {
                        const_vals[v.index()] = Some(u);
                    }
                    continue;
                }
                Opcode::Copy => {
                    const_vals[v.index()] = const_vals[r.a as usize];
                    var_vals[v.index()] = var_vals[r.a as usize];
                    continue;
                }
                Opcode::Cast => {
                    if let Some(c) = const_vals[r.a as usize] {
                        const_vals[v.index()] = Some(c);
                        continue;
                    }
                }
                Opcode::Discriminant => {
                    if let Some(vi) = var_vals[r.a as usize] {
                        const_vals[v.index()] = Some(u64::from(vi));
                        continue;
                    }
                }
                Opcode::BinOp => {
                    if let (Some(a), Some(b)) = (const_vals[r.a as usize], const_vals[r.b as usize])
                    {
                        let folded = match decode_binop(r.aux) {
                            BinaryOp::Eq => Some(u64::from(a == b)),
                            BinaryOp::Ne => Some(u64::from(a != b)),
                            BinaryOp::Lt if !r.is_signed() => Some(u64::from(a < b)),
                            BinaryOp::Le if !r.is_signed() => Some(u64::from(a <= b)),
                            BinaryOp::Gt if !r.is_signed() => Some(u64::from(a > b)),
                            BinaryOp::Ge if !r.is_signed() => Some(u64::from(a >= b)),
                            BinaryOp::BitAnd => Some(a & b),
                            BinaryOp::BitOr => Some(a | b),
                            BinaryOp::BitXor => Some(a ^ b),
                            BinaryOp::Add => Some(a.wrapping_add(b)),
                            BinaryOp::Sub => Some(a.wrapping_sub(b)),
                            _ => None,
                        };
                        if let Some(fc) = folded {
                            const_vals[v.index()] = Some(fc);
                            continue;
                        }
                    }
                }
                _ => {}
            }
            let c: u32 = match r.op {
                Opcode::Assume
                | Opcode::Escape
                | Opcode::PackWords
                | Opcode::ExtractWord
                | Opcode::MakeSlice
                | Opcode::SlicePtr
                | Opcode::SliceLen
                | Opcode::SlotAddr => 0,
                Opcode::Call => 4 + r.b.min(6),
                Opcode::CallIndirect => 6 + r.b.min(6),
                Opcode::InlineAsm => 4 + r.b.min(6),
                Opcode::CopyBytes => 4,
                _ => 1,
            };
            if blk.is_cold {
                cold_cost = cold_cost.saturating_add(c);
            } else {
                hot_cost = hot_cost.saturating_add(c);
            }
        }
        let mut push_t = |tb: BlockId| {
            if !visited[tb.index()] {
                visited[tb.index()] = true;
                queue.push(tb);
            }
        };
        match &blk.term {
            Terminator::Goto(t) => push_t(t.block),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                if let Some(c) = const_vals[cond.index()] {
                    push_t(if c != 0 {
                        then_target.block
                    } else {
                        else_target.block
                    });
                } else {
                    push_t(then_target.block);
                    push_t(else_target.block);
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                if let Some(d) = const_vals[discriminant.index()] {
                    if let Some((_, t)) = cases.iter().find(|&&(val, _)| val == d) {
                        push_t(t.block);
                    } else {
                        push_t(otherwise.block);
                    }
                } else {
                    for &(_, t) in cases {
                        push_t(t.block);
                    }
                    push_t(otherwise.block);
                }
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
    }
    Some(hot_cost + cold_cost / 4)
}

/// On-the-fly Partial-Evaluation Inlining (Issue #24 P0.3).
///
/// Copies reachable callee blocks into `out` while substituting actual arguments immediately.
/// Any constant branch or match arm resolved by the callsite arguments is pruned on the fly
/// so dead callee blocks are never even created!
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_callee_partial_eval(
    out: &mut Function,
    call_bb: BlockId,
    callee: &Function,
    args: &[ValueId],
    ret_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    caller_escape: &mut EscapeState,
    callees: &dyn CalleeProvider,
    recurse_depth: u8,
    stats: &mut ForwardStats,
) -> Option<(BlockId, ValueId)> {
    let callee_dom = DomTree::build(callee);
    let rpo = &callee_dom.rpo;
    if rpo.is_empty() {
        return None;
    }

    // O(1) identity type mapping when caller & callee share the same frozen `Arc<RecordedTypes>` base!
    let shared_base_len = if out.types.shares_base(&callee.types) {
        out.types.base_len()
    } else {
        0
    };
    let mut ty_cache: Vec<Option<TyId>> = vec![
        None;
        if shared_base_len > 0 {
            callee.types.overlay_len()
        } else {
            callee.types.total_len()
        }
    ];
    // Propagate immutable non-TLS `.rodata` constants (<= 1024B, including relocated
    // `core::panic::Location` / filename strings / small lookup tables) from `callee` into `out`
    // so `try_fold_rodata_load`, `isel::is_zero_rodata_vec`, and cross-crate Thin-Import work
    // seamlessly even when the callee references crate-private `.rodata` DAGs.
    for obj in &callee.data_objects {
        if !obj.writable
            && !obj.thread_local
            && obj.bytes.len() <= 1024
            && !out.data_objects.iter().any(|o| o.symbol == obj.symbol)
        {
            out.data_objects.push(obj.clone());
        }
    }

    // Remap callee's local stack slots directly into the caller (including slot types!).
    // Clear `is_indirect_ret` because the inlined callee returns via SSA `cont_ret_param`
    // rather than the caller's hidden sret pointer — enabling SROA, Mem2Reg, DSE, and slot coloring!
    let slot_base = out.slots.len() as u32;
    for slot in &callee.slots {
        let mut s = slot.clone();
        let new_idx = out.slots.len() as u32;
        s.alias = AliasDomain::local(new_idx);
        s.is_indirect_ret = false;
        s.ty = remap_ty(callee, out, &mut ty_cache, s.ty);
        out.slots.push(s);
    }

    // Value mapping from callee ValueId -> caller ValueId.
    let mut cmap: Vec<ValueId> = vec![ValueId::NONE; callee.insts.len()];
    for (i, &cp) in callee.param_values.iter().enumerate() {
        cmap[cp.index()] = *args.get(i)?;
    }

    // Remap every callee AliasDomain into the caller's namespace!
    // - `Local(k)` -> `Local(slot_base + k)`
    // - `Unique(u)` / `Frozen(f)` belonging to `callee.param_values[i]` -> `out.value_ptr_alias(args[i])`
    // - Any other `Unique`/`Frozen` (e.g. internal `HeapAlloc`) -> `SHARED_UNKNOWN`
    let mut alias_map = [AliasDomain::SHARED_UNKNOWN; 256];
    alias_map[AliasDomain::NONE.0 as usize] = AliasDomain::NONE;
    alias_map[AliasDomain::READONLY_CONST.0 as usize] = AliasDomain::READONLY_CONST;
    alias_map[AliasDomain::LOCAL_OVERFLOW.0 as usize] = AliasDomain::LOCAL_OVERFLOW;
    for k in 0..AliasDomain::MAX_TRACKED_LOCALS {
        alias_map[AliasDomain::local(k).0 as usize] = AliasDomain::local(slot_base + k);
    }
    for (i, &cp) in callee.param_values.iter().enumerate() {
        let c_dom = callee.inst(cp).alias;
        // L42: Use `value_ptr_alias`, NEVER raw `inst().alias`, so a pointer loaded
        // from a `Frozen`/`Local`/`Unique` container does NOT inherit the container's domain!
        let a_dom = out.value_ptr_alias(args[i]);
        if c_dom.unique_index().is_some()
            || (c_dom.is_frozen_or_const() && c_dom != AliasDomain::READONLY_CONST)
        {
            alias_map[c_dom.0 as usize] = if a_dom.is_none() {
                AliasDomain::SHARED_UNKNOWN
            } else {
                a_dom
            };
        } else if a_dom.is_local() || a_dom.unique_index().is_some() {
            // Argument passed to an untagged/raw/shared callee param escapes its caller domain.
            caller_escape.mark_escaped(a_dom);
        }
    }

    // Fast path: single-block pure/straight-line callee (most Rust wrappers, getters, `?`, closures)!
    if rpo.len() == 1
        && let Terminator::Return(ret_opt) = &callee.blocks[rpo[0].index()].term
    {
        let mut mem_cache = HashMap::default();
        let mut esc = *caller_escape;
        let mut cur_bb = call_bb;
        for &cv in &callee.blocks[rpo[0].index()].insts {
            let rec = callee.inst(cv);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::Call
                && recurse_depth < 2
                && let Some((next_bb, sub_val)) = try_inline_tiny_leaf_call(
                    callee,
                    out,
                    cur_bb,
                    cv,
                    &cmap,
                    &mut ty_cache,
                    gvn,
                    &mut esc,
                    callees,
                    recurse_depth + 1,
                    stats,
                )
            {
                cur_bb = next_bb;
                mem_cache.clear();
                cmap[cv.index()] = sub_val;
                continue;
            }
            let nv = reduce_inlined_inst(
                callee,
                out,
                cur_bb,
                cv,
                slot_base,
                &alias_map,
                &cmap,
                &mut ty_cache,
                gvn,
                &mut mem_cache,
                &mut esc,
                stats,
            );
            out.mark_inst_escapes(nv, &mut esc);
            cmap[cv.index()] = nv;
        }
        *caller_escape = caller_escape.merge(esc);
        let ret_val = match ret_opt {
            Some(rv) => resolve_val(&cmap, *rv),
            None => emit_const_scalar(out, cur_bb, 0, ret_ty, gvn),
        };
        return Some((cur_bb, ret_val));
    }

    // Multi-block partial-evaluation inlining:
    // Reachability is discovered dynamically in RPO while substituting callsite facts,
    // using dominator-scoped GVN so sibling callee branches never share non-dominating values!
    let cont_bb = out.new_block();
    let cont_ret_param = out.add_block_param(cont_bb, ret_ty);

    let mut cblock_map: Vec<Option<BlockId>> = vec![None; callee.blocks.len()];
    cblock_map[rpo[0].index()] = Some(call_bb);

    let caller_entry_gvn = gvn.clone();
    let mut cgvn_by_block: Vec<Option<HashMap<GvnKey, ValueId>>> =
        vec![None; callee.blocks.len()];
    let mut emitted = vec![false; callee.blocks.len()];

    loop {
        let mut progressed = false;
        for &cbb in rpo {
            let Some(out_bb) = cblock_map[cbb.index()] else {
                continue;
            };
            if emitted[cbb.index()] {
                continue;
            }
            emitted[cbb.index()] = true;
            progressed = true;

            let mut local_gvn = if cbb == rpo[0] {
                caller_entry_gvn.clone()
            } else {
                let idom = callee_dom.idom[cbb.index()];
                if idom.is_valid()
                    && let Some(ref dom_gvn) = cgvn_by_block[idom.index()]
                {
                    dom_gvn.clone()
                } else {
                    caller_entry_gvn.clone()
                }
            };

            let mut mem_cache = HashMap::default();
            let mut esc = *caller_escape;
            let mut callee_aborted_unreachable = false;
            let mut cur_out_bb = out_bb;
            for &cv in &callee.blocks[cbb.index()].insts {
                let rec = callee.inst(cv);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::Assume {
                    let cond = resolve_val(&cmap, ValueId(rec.a));
                    if const_scalar_of(out, cond) == Some(0) {
                        callee_aborted_unreachable = true;
                        stats.branches_folded += 1;
                        break;
                    }
                }
                if rec.op == Opcode::Call
                    && recurse_depth < 2
                    && let Some((next_bb, sub_val)) = try_inline_tiny_leaf_call(
                        callee,
                        out,
                        cur_out_bb,
                        cv,
                        &cmap,
                        &mut ty_cache,
                        &mut local_gvn,
                        &mut esc,
                        callees,
                        recurse_depth + 1,
                        stats,
                    )
                {
                    cur_out_bb = next_bb;
                    mem_cache.clear();
                    cmap[cv.index()] = sub_val;
                    continue;
                }
                let nv = reduce_inlined_inst(
                    callee,
                    out,
                    cur_out_bb,
                    cv,
                    slot_base,
                    &alias_map,
                    &cmap,
                    &mut ty_cache,
                    &mut local_gvn,
                    &mut mem_cache,
                    &mut esc,
                    stats,
                );
                out.mark_inst_escapes(nv, &mut esc);
                cmap[cv.index()] = nv;
            }
            let out_bb = cur_out_bb;
            *caller_escape = caller_escape.merge(esc);
            if callee_aborted_unreachable {
                cgvn_by_block[cbb.index()] = Some(local_gvn);
                out.blocks[out_bb.index()].term = Terminator::Unreachable;
                continue;
            }

            let mut ensure_block =
                |out: &mut Function,
                 cmap: &mut [ValueId],
                 ty_cache: &mut [Option<TyId>],
                 target_cbb: BlockId|
                 -> BlockId {
                    if let Some(existing) = cblock_map[target_cbb.index()] {
                        return existing;
                    }
                    let nb = out.new_block();
                    out.blocks[nb.index()].is_cold = callee.blocks[target_cbb.index()].is_cold;
                    for &bp in &callee.blocks[target_cbb.index()].params {
                        let mapped_ty = remap_ty(callee, out, ty_cache, callee.ty(bp));
                        let nbp = out.add_block_param(nb, mapped_ty);
                        cmap[bp.index()] = nbp;
                    }
                    cblock_map[target_cbb.index()] = Some(nb);
                    nb
                };

            let make_edge = |out: &mut Function,
                             cmap: &[ValueId],
                             dst: BlockId,
                             old_args: RangeU32|
             -> JumpTarget {
                let slice = callee.edge_arg_slice(old_args);
                if slice.is_empty() {
                    JumpTarget {
                        block: dst,
                        args: RangeU32::EMPTY,
                    }
                } else {
                    let mapped: Vec<ValueId> =
                        slice.iter().map(|&a| resolve_val(cmap, a)).collect();
                    let r = out.push_edge_args(&mapped);
                    JumpTarget { block: dst, args: r }
                }
            };

            let term = match &callee.blocks[cbb.index()].term {
                Terminator::Goto(t) => {
                    let dst = ensure_block(out, &mut cmap, &mut ty_cache, t.block);
                    Terminator::Goto(make_edge(out, &cmap, dst, t.args))
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    let c = resolve_val(&cmap, *cond);
                    // Partial evaluation: if branch condition folded to a constant from caller args,
                    // the dead arm is NEVER EVEN ALLOCATED in `out`!
                    if let Some(cv) = const_scalar_of(out, c) {
                        stats.branches_folded += 1;
                        stats.dead_callee_blocks_skipped += 1;
                        let chosen = if cv != 0 { *then_target } else { *else_target };
                        let dst = ensure_block(out, &mut cmap, &mut ty_cache, chosen.block);
                        Terminator::Goto(make_edge(out, &cmap, dst, chosen.args))
                    } else {
                        let td = ensure_block(out, &mut cmap, &mut ty_cache, then_target.block);
                        let ed = ensure_block(out, &mut cmap, &mut ty_cache, else_target.block);
                        Terminator::Branch {
                            cond: c,
                            then_target: make_edge(out, &cmap, td, then_target.args),
                            else_target: make_edge(out, &cmap, ed, else_target.args),
                        }
                    }
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    let d = resolve_val(&cmap, *discriminant);
                    if let Some(dv) = const_scalar_of(out, d) {
                        stats.branches_folded += 1;
                        stats.dead_callee_blocks_skipped += cases.len() as u32;
                        let chosen = cases
                            .iter()
                            .find(|&&(k, _)| k == dv)
                            .map_or(*otherwise, |&(_, t)| t);
                        let dst = ensure_block(out, &mut cmap, &mut ty_cache, chosen.block);
                        Terminator::Goto(make_edge(out, &cmap, dst, chosen.args))
                    } else {
                        let mut mcases = Vec::with_capacity(cases.len());
                        for &(k, t) in cases {
                            let dst = ensure_block(out, &mut cmap, &mut ty_cache, t.block);
                            mcases.push((k, make_edge(out, &cmap, dst, t.args)));
                        }
                        let odst = ensure_block(out, &mut cmap, &mut ty_cache, otherwise.block);
                        Terminator::Switch {
                            discriminant: d,
                            cases: mcases,
                            otherwise: make_edge(out, &cmap, odst, otherwise.args),
                        }
                    }
                }
                Terminator::Return(rv) => {
                    let val = match rv {
                        Some(v) => resolve_val(&cmap, *v),
                        None => emit_const_scalar(out, out_bb, 0, ret_ty, &mut local_gvn),
                    };
                    let r = out.push_edge_args(&[val]);
                    Terminator::Goto(JumpTarget {
                        block: cont_bb,
                        args: r,
                    })
                }
                Terminator::Trap { reason } => Terminator::Trap { reason: *reason },
                Terminator::Unreachable => Terminator::Unreachable,
            };
            out.blocks[out_bb.index()].term = term;
            if cbb == rpo[0] {
                // Only `call_bb` (callee entry) is guaranteed to dominate `cont_bb`!
                *gvn = local_gvn.clone();
            }
            cgvn_by_block[cbb.index()] = Some(local_gvn);
        }
        if !progressed {
            break;
        }
    }

    Some((cont_bb, cont_ret_param))
}

pub(super) fn remap_ty(
    callee: &Function,
    out: &mut Function,
    cache: &mut [Option<TyId>],
    ty: TyId,
) -> TyId {
    let shared_base = out.types.shares_base(&callee.types);
    let base_len = if shared_base {
        out.types.base_len()
    } else {
        0
    };
    if shared_base && ty.0 < base_len {
        return ty;
    }
    let idx = (ty.0 - base_len) as usize;
    if idx < cache.len()
        && let Some(mapped) = cache[idx]
    {
        return mapped;
    }
    let shape = match callee.types.shape(ty) {
        TypeShape::Tuple(elems) => {
            let mapped = elems
                .iter()
                .map(|&e| remap_ty(callee, out, cache, e))
                .collect();
            TypeShape::Tuple(mapped)
        }
        TypeShape::Array { element, length } => TypeShape::Array {
            element: remap_ty(callee, out, cache, *element),
            length: *length,
        },
        TypeShape::Slice { element } => TypeShape::Slice {
            element: remap_ty(callee, out, cache, *element),
        },
        TypeShape::Reference {
            mutability,
            pointee,
        } => TypeShape::Reference {
            mutability: *mutability,
            pointee: remap_ty(callee, out, cache, *pointee),
        },
        TypeShape::RawPointer {
            mutability,
            pointee,
        } => TypeShape::RawPointer {
            mutability: *mutability,
            pointee: remap_ty(callee, out, cache, *pointee),
        },
        TypeShape::PlaceAddress { pointee } => TypeShape::PlaceAddress {
            pointee: remap_ty(callee, out, cache, *pointee),
        },
        other => other.clone(),
    };
    let layout = callee.types.size_align(ty);
    let new_ty = out.types.intern(shape, layout);
    if idx < cache.len() {
        cache[idx] = Some(new_ty);
    }
    // Copy aggregate/enum facts when not already present in caller's type table.
    if !out.types.aggregate(new_ty).is_some()
        && let Some(agg) = callee.types.aggregate(ty)
    {
        let mapped_agg = AggregateLayout {
            fields: agg
                .fields
                .iter()
                .map(|fl| FieldLayout {
                    ty: remap_ty(callee, out, cache, fl.ty),
                    offset: fl.offset,
                })
                .collect(),
            variants: agg
                .variants
                .iter()
                .map(|vf| {
                    vf.iter()
                        .map(|fl| FieldLayout {
                            ty: remap_ty(callee, out, cache, fl.ty),
                            offset: fl.offset,
                        })
                        .collect()
                })
                .collect(),
        };
        out.types.record_aggregate(new_ty, mapped_agg);
    }
    if !out.types.enum_layout(new_ty).is_some()
        && let Some(el) = callee.types.enum_layout(ty)
    {
        let mut el_cloned = el.clone();
        if let Some(tag) = &mut el_cloned.tag {
            tag.ty = remap_ty(callee, out, cache, tag.ty);
        }
        out.types.enums.insert(new_ty, el_cloned);
    }
    if out.types.semantic_discriminants(new_ty).is_none()
        && let Some(discs) = callee.types.semantic_discriminants(ty)
    {
        out.types.record_semantic_enum(new_ty, discs.to_vec());
    }
    new_ty
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reduce_inlined_inst(
    callee: &Function,
    out: &mut Function,
    bb: BlockId,
    cv: ValueId,
    slot_base: u32,
    alias_map: &[AliasDomain; 256],
    cmap: &[ValueId],
    ty_cache: &mut [Option<TyId>],
    gvn: &mut HashMap<GvnKey, ValueId>,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    esc: &mut EscapeState,
    stats: &mut ForwardStats,
) -> ValueId {
    let rec = callee.inst(cv);
    let mapped_ty = remap_ty(callee, out, ty_cache, callee.ty(cv));
    let mapped_alias = alias_map[rec.alias.0 as usize];
    match rec.op {
        Opcode::SlotAddr => {
            let new_slot = slot_base + rec.aux;
            let alias = AliasDomain::local(new_slot);
            return out.append_inst(
                bb,
                InstRec::new(Opcode::SlotAddr, alias, new_slot, 0, 0),
                mapped_ty,
                ValueFact::NonNull,
            );
        }
        Opcode::Const => {
            let mut is_wide_scalar = false;
            let data = match &callee.consts[rec.aux as usize] {
                ConstData::Scalar(c) => {
                    if out
                        .types
                        .size_align(mapped_ty)
                        .is_some_and(|sa| sa.size > 8)
                    {
                        is_wide_scalar = true;
                        ConstData::Scalar(*c)
                    } else {
                        return emit_const_scalar(out, bb, *c as u64, mapped_ty, gvn);
                    }
                }
                ConstData::ZeroSized => ConstData::ZeroSized,
                ConstData::SymbolAddress { symbol, addend } => {
                    let new_sym = out.intern_symbol(&callee.symbols[symbol.index()]);
                    ConstData::SymbolAddress {
                        symbol: new_sym,
                        addend: *addend,
                    }
                }
            };
            let cid = out.add_const(data);
            return out.append_inst(
                bb,
                InstRec::new(Opcode::Const, mapped_alias, cid.0, 0, 0),
                mapped_ty,
                if is_wide_scalar {
                    ValueFact::Unknown
                } else {
                    callee.fact(cv)
                },
            );
        }
        Opcode::SymbolAddr | Opcode::TlsAddr => {
            let new_sym = out.intern_symbol(&callee.symbols[rec.aux as usize]);
            return out.append_inst(
                bb,
                InstRec::new(rec.op, mapped_alias, new_sym.0, 0, 0),
                mapped_ty,
                callee.fact(cv),
            );
        }
        Opcode::IntIntrinsic => {
            let intr = callee.intrinsics[rec.aux as usize].clone();
            let new_idx = out.intrinsics.len() as u32;
            out.intrinsics.push(intr);
            let mapped_ops: Vec<u32> = callee
                .extra_slice(rec.a, rec.b)
                .iter()
                .map(|&raw| resolve_val(cmap, ValueId(raw)).0)
                .collect();
            let (s, l) = out.push_extra(&mapped_ops);
            return out.append_inst(
                bb,
                InstRec::new(Opcode::IntIntrinsic, mapped_alias, new_idx, s, l),
                mapped_ty,
                callee.fact(cv),
            );
        }
        Opcode::FloatIntrinsic | Opcode::Simd128 => {
            let mapped_ops: Vec<u32> = callee
                .extra_slice(rec.a, rec.b)
                .iter()
                .map(|&raw| resolve_val(cmap, ValueId(raw)).0)
                .collect();
            let (s, l) = out.push_extra(&mapped_ops);
            return out.append_inst(
                bb,
                InstRec::new(rec.op, mapped_alias, rec.aux, s, l),
                mapped_ty,
                callee.fact(cv),
            );
        }
        Opcode::CallIndirect => {
            let abi = callee.indirect_abis[rec.aux as usize].clone();
            let new_abi_idx = out.indirect_abis.len() as u32;
            out.indirect_abis.push(abi);
            let mapped_ops: Vec<u32> = callee
                .extra_slice(rec.a, rec.b)
                .iter()
                .map(|&raw| resolve_val(cmap, ValueId(raw)).0)
                .collect();
            for &arg_raw in &mapped_ops {
                esc.mark_escaped(out.value_ptr_alias(ValueId(arg_raw)));
            }
            let (s, l) = out.push_extra(&mapped_ops);
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, cached.domain, *esc)
            });
            return out.append_inst(
                bb,
                InstRec::new(Opcode::CallIndirect, mapped_alias, new_abi_idx, s, l),
                mapped_ty,
                callee.fact(cv),
            );
        }
        Opcode::InlineAsm => {
            let asm_decl = callee.inline_asms[rec.aux as usize].clone();
            let new_asm_idx = out.inline_asms.len() as u32;
            out.inline_asms.push(asm_decl);
            let mapped_ops: Vec<u32> = callee
                .extra_slice(rec.a, rec.b)
                .iter()
                .map(|&raw| resolve_val(cmap, ValueId(raw)).0)
                .collect();
            for &arg_raw in &mapped_ops {
                esc.mark_escaped(out.value_ptr_alias(ValueId(arg_raw)));
            }
            let (s, l) = out.push_extra(&mapped_ops);
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, cached.domain, *esc)
            });
            return out.append_inst(
                bb,
                InstRec::new(Opcode::InlineAsm, mapped_alias, new_asm_idx, s, l),
                mapped_ty,
                callee.fact(cv),
            );
        }
        _ => {}
    }
    let empty_path = PathFacts::default();
    let prev_len = out.insts.len();
    let nv = reduce_single_inst(
        callee,
        out,
        bb,
        cv,
        mapped_ty,
        Some(mapped_alias),
        cmap,
        gvn,
        &empty_path,
        mem_cache,
        esc,
        &NoCallees,
        stats,
    );
    // Ensure a newly emitted instruction's type in `out.tys` uses `mapped_ty` (never stale callee
    // TyId!), while NEVER mutating the type of a pre-existing dominating value returned by folding
    // (e.g. a nullable `*mut ()` from `ExtractWord` before a null check must NOT become `&T`!).
    if nv.index() >= prev_len
        && nv.index() < out.tys.len()
        && out.inst(nv).op != Opcode::Param
        && out.inst(nv).op != Opcode::BlockParam
    {
        out.tys[nv.index()] = mapped_ty;
    }
    nv
}

/// P1-2 + Wave 1A: Up to 2-level direct in-place expansion for tiny leaf calls (`<= 24` live insts,
/// `<= 2` blocks, 0 external calls, 0 loops — e.g. `<*const u8 as Pointer>::distance`) exposed
/// during inlining so deep SIMD wrapper chains (`find_impl -> find_generic -> find_raw -> distance`)
/// never stall on `max_forward_rounds` and leave behind a `vzeroupper + call`.
#[allow(clippy::too_many_arguments)]
fn try_inline_tiny_leaf_call(
    callee: &Function,
    out: &mut Function,
    out_bb: BlockId,
    cv: ValueId,
    cmap: &[ValueId],
    ty_cache: &mut [Option<TyId>],
    gvn: &mut HashMap<GvnKey, ValueId>,
    esc: &mut EscapeState,
    callees: &dyn CalleeProvider,
    next_depth: u8,
    stats: &mut ForwardStats,
) -> Option<(BlockId, ValueId)> {
    let rec = callee.inst(cv);
    let cdecl = callee.callees.get(rec.aux as usize)?;
    if cdecl.atomic_kind.is_some()
        || cdecl.abi.c_variadic
        || cdecl.symbol == out.symbol
        || cdecl.symbol == callee.symbol
    {
        return None;
    }
    let summary = callees.get_summary(&cdecl.symbol)?;
    let is_always = callees.is_always_inline(&cdecl.symbol);
    let max_insts = if is_always { 24 } else { 16 };
    if summary.calls_external
        || !summary.atomic_or_leaf_dispatcher
        || summary.has_loops
        || summary.is_cold_heavy_slowpath
        || summary.live_insts > max_insts
        || summary.block_count > 2
    {
        return None;
    }
    if callees.is_no_inline(&cdecl.symbol)
        || !callees.are_target_features_compatible(&out.symbol, &cdecl.symbol)
    {
        return None;
    }
    let sub_fn = callees.get_body(&cdecl.symbol)?;
    if sub_fn.blocks.len() > 2 || sub_fn.abi.c_variadic {
        return None;
    }
    if sub_fn.blocks.len() == 1 && !matches!(sub_fn.blocks[0].term, Terminator::Return(_)) {
        return None;
    }
    let sub_args: Vec<ValueId> = callee
        .extra_slice(rec.a, rec.b)
        .iter()
        .map(|&raw| resolve_val(cmap, ValueId(raw)))
        .collect();
    if sub_args.len() != sub_fn.param_values.len() {
        return None;
    }
    let mapped_ret_ty = remap_ty(callee, out, ty_cache, callee.ty(cv));
    let (end_bb, ret_val) = inline_callee_partial_eval(
        out,
        out_bb,
        sub_fn,
        &sub_args,
        mapped_ret_ty,
        gvn,
        esc,
        callees,
        next_depth,
        stats,
    )?;
    stats.calls_inlined += 1;
    Some((end_bb, ret_val))
}

