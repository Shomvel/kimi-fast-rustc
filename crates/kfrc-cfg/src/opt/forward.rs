//! Double-Buffered Fused Forward Reducer (Turboshaft-style, Issue #24 P0.1 & P0.3).
//!
//! Performs **one linear RPO sweep** from `input: &Function` into a fresh `output: Function`:
//! 1. **On-the-fly Partial Evaluation Inlining**: When a direct `Call` is profitable to inline,
//!    copies the callee's blocks in RPO while immediately substituting actual arguments,
//!    known constants, active enum variants, and alias domains — unreachable match arms and
//!    constant branches are never even allocated in `output`!
//! 2. **First-class Semantic Value Folding**:
//!    - `Field(MakeAggregate(..), i)` -> direct field `ValueId`
//!    - `Field(UpdateField(base, f, val), i)` -> `val` if `i == f` else `Field(base, i)`
//!    - `Discriminant(MakeVariant(v, ..))` -> `Const(source_discriminant(v))`
//!    - `VariantPayload(MakeVariant(v, fields), v, i)` -> direct payload `ValueId`
//!    - `SlicePtr(MakeSlice(p, _))` -> `p`; `SliceLen(MakeSlice(_, l))` -> `l`
//! 3. **Algebraic & Constant Folding** (including lattice-derived `Const` / `KnownVariant`).
//! 4. **Scoped Dominator-Tree GVN** (pure expression deduplication without global graph walks).
//! 5. **Alias-Domain Store-to-Load Forwarding & Redundant Load Elimination** using O(1)
//!    `write_may_clobber_read(writer, reader, escape_state)`.
//! 6. **Branch/Switch Folding, Jump Threading of Trivial Blocks, Cold TailMerge, and Linear DCE**.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    AggregateLayout, BinaryOp, FieldLayout, TyId, TypeOracle, TypeShape, UnaryOp,
};

use crate::alias::{AliasDomain, EscapeState, write_may_clobber_read};
use crate::eval::eval_binop;
use crate::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    TrapKind, ValueFact, ValueId, decode_binop, decode_unop, encode_binop,
};
use crate::opt::lattice::LatticeResult;
use crate::summary::FunctionSummary;

/// Program-level callee provider for on-the-fly partial-evaluation inlining.
pub trait CalleeProvider {
    fn get_body(&self, symbol: &str) -> Option<&Function>;
    fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary>;
    /// True if `symbol` is crate-internal, non-address-taken, and has exactly one call site.
    fn is_sole_call_site(&self, _symbol: &str) -> bool {
        false
    }
}

/// Empty provider when optimizing a single function in isolation.
pub struct NoCallees;
impl CalleeProvider for NoCallees {
    fn get_body(&self, _symbol: &str) -> Option<&Function> {
        None
    }
    fn get_summary(&self, _symbol: &str) -> Option<&FunctionSummary> {
        None
    }
}

/// Crate-wide map provider for interprocedural partial-evaluation inlining.
pub struct MapCalleeProvider<'a> {
    pub bodies: &'a HashMap<String, Function>,
    pub summaries: &'a HashMap<String, FunctionSummary>,
    pub sole_call_sites: Option<&'a kfrc_body::fx_hash::HashSet<String>>,
}

impl CalleeProvider for MapCalleeProvider<'_> {
    fn get_body(&self, symbol: &str) -> Option<&Function> {
        self.bodies.get(symbol)
    }
    fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary> {
        self.summaries.get(symbol)
    }
    fn is_sole_call_site(&self, symbol: &str) -> bool {
        self.sole_call_sites
            .is_some_and(|set| set.contains(symbol))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForwardStats {
    pub calls_inlined: u32,
    pub dead_callee_blocks_skipped: u32,
    pub constants_folded: u32,
    pub aggregates_folded: u32,
    pub variants_folded: u32,
    pub gvn_hits: u32,
    pub loads_forwarded: u32,
    pub branches_folded: u32,
    pub cold_tails_merged: u32,
    pub dead_insts_removed: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GvnKey {
    op: u8,
    flags: u8,
    aux: u32,
    a: u32,
    b: u32,
    ty: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MemLocKey {
    base: ValueId,
    offset: u32,
    ty: u32,
}

#[derive(Clone, Copy, Debug)]
struct CachedMemVal {
    val: ValueId,
    domain: AliasDomain,
}

/// Run one double-buffered Turboshaft-style fused forward pass.
pub fn fused_forward_reduce(
    input: &Function,
    lattice: Option<&LatticeResult>,
    callees: &dyn CalleeProvider,
    enable_inline: bool,
) -> (Function, ForwardStats) {
    let mut stats = ForwardStats::default();
    let dom = DomTree::build(input);
    let mut out = Function::new(
        input.symbol.clone(),
        input.abi.clone(),
        input.return_ty,
        input.types.clone(),
    );
    out.stage = input.stage;
    out.calling_conv = input.calling_conv;
    out.slots = input.slots.clone();
    out.symbols = input.symbols.clone();
    out.indirect_abis = input.indirect_abis.clone();
    out.intrinsics = input.intrinsics.clone();
    out.data_objects = input.data_objects.clone();

    // Map old ValueId -> new ValueId in `out`.
    let mut val_map: Vec<ValueId> = vec![ValueId::NONE; input.insts.len()];
    for (i, &old_p) in input.param_values.iter().enumerate() {
        let rec = input.inst(old_p);
        let ty = input.ty(old_p);
        let fact = input.fact(old_p);
        let new_p = out.alloc_inst(rec, ty, fact);
        out.param_values.push(new_p);
        out.param_tys.push(input.param_tys[i]);
        val_map[old_p.index()] = new_p;
    }

    // Allocate reachable output blocks in RPO.
    let mut block_map: Vec<Option<BlockId>> = vec![None; input.blocks.len()];
    for &old_bb in &dom.rpo {
        if let Some(lat) = lattice
            && !lat.reachable_blocks[old_bb.index()]
        {
            continue;
        }
        let new_bb = out.new_block();
        out.blocks[new_bb.index()].loop_depth = input.blocks[old_bb.index()].loop_depth;
        out.blocks[new_bb.index()].is_cold = input.blocks[old_bb.index()].is_cold;
        block_map[old_bb.index()] = Some(new_bb);
        for &old_bp in &input.blocks[old_bb.index()].params {
            let new_bp = out.add_block_param(new_bb, input.ty(old_bp));
            out.facts[new_bp.index()] = input.fact(old_bp);
            val_map[old_bp.index()] = new_bp;
        }
    }

    // Walk blocks in RPO, maintaining a dominator-scoped GVN table and single-pred mem_cache.
    let mut gvn_by_block: Vec<HashMap<GvnKey, ValueId>> = vec![HashMap::default(); out.blocks.len()];
    let mut mem_by_block: Vec<HashMap<MemLocKey, CachedMemVal>> =
        vec![HashMap::default(); out.blocks.len()];
    let input_preds = input.predecessors();
    // Track canonical shared cold trap blocks for Cold TailMerge (Issue #24 P1.5).
    let mut cold_trap_blocks: HashMap<TrapKind, BlockId> = HashMap::default();
    // Deferred terminators (wired after all block params and inlined continuations exist).
    let mut deferred_terms: Vec<(BlockId, BlockId)> = Vec::new();
    // Tracks the actual exit block for each old block (changes if inlining splits the block!).
    let mut block_tail: Vec<Option<BlockId>> = block_map.clone();

    for &old_bb in &dom.rpo {
        let Some(start_bb) = block_map[old_bb.index()] else {
            continue;
        };
        let mut cur_bb = start_bb;

        // Inherit GVN map from immediate dominator.
        let mut gvn = if dom.idom[old_bb.index()].is_valid()
            && let Some(dom_new) = block_map[dom.idom[old_bb.index()].index()]
        {
            gvn_by_block[dom_new.index()].clone()
        } else {
            HashMap::default()
        };

        // Cross-block alias-domain memory cache:
        // If `old_bb` has a unique reachable predecessor, inherit its exact exit `mem_cache`!
        let reachable_preds: Vec<BlockId> = input_preds[old_bb.index()]
            .iter()
            .copied()
            .filter(|p| block_map[p.index()].is_some())
            .collect();
        let mut mem_cache: HashMap<MemLocKey, CachedMemVal> = if reachable_preds.len() == 1
            && let Some(p_new) = block_map[reachable_preds[0].index()]
            && p_new.index() < mem_by_block.len()
        {
            mem_by_block[p_new.index()].clone()
        } else {
            HashMap::default()
        };
        let mut cur_escape = input.blocks[old_bb.index()].escape_in;

        for &old_v in &input.blocks[old_bb.index()].insts {
            let rec = input.inst(old_v);
            if rec.is_dead() {
                continue;
            }
            let ty = input.ty(old_v);

            // 1. Check if the combined optimistic lattice already proved this pure inst a constant!
            if !rec.is_pinned()
                && !matches!(rec.op, Opcode::Const | Opcode::Param | Opcode::BlockParam)
                && let Some(lat) = lattice
                && let Some(c) = lat.values[old_v.index()].as_const()
                && input.scalar_int_info(ty).is_some()
            {
                let new_v = emit_const_scalar(&mut out, cur_bb, c, ty, &mut gvn);
                val_map[old_v.index()] = new_v;
                stats.constants_folded += 1;
                continue;
            }

            // 2. On-the-fly Partial-Evaluation Inlining (Issue #24 P0.3)!
            if enable_inline && rec.op == Opcode::Call {
                let callee_decl = &input.callees[rec.aux as usize];
                if callee_decl.symbol != input.symbol
                    && let Some(callee_fn) = callees.get_body(&callee_decl.symbol)
                {
                    let args: Vec<ValueId> = input
                        .extra_slice(rec.a, rec.b)
                        .iter()
                        .map(|&raw| resolve_val(&val_map, ValueId(raw)))
                        .collect();
                    let has_const_or_variant = args.iter().any(|&a| {
                        matches!(
                            out.fact(a),
                            ValueFact::Const(_) | ValueFact::KnownVariant(_)
                        )
                    });
                    let in_loop = input.blocks[old_bb.index()].loop_depth > 0;
                    let in_cold = input.blocks[old_bb.index()].is_cold;
                    let summary = callees
                        .get_summary(&callee_decl.symbol)
                        .cloned()
                        .unwrap_or_else(|| FunctionSummary::compute(callee_fn));

                    let is_sole = callees.is_sole_call_site(&callee_decl.symbol);
                    let caller_not_huge = out.insts.len() <= 450;
                    let profitable = if in_cold {
                        // In cold blocks, inline trivial wrappers or tiny sole-call-site helpers (zero bloat!).
                        summary.passthrough_param.is_some()
                            || summary.hot_insts <= 4
                            || (is_sole && summary.live_insts <= 20)
                    } else if is_sole {
                        summary.live_insts <= 160 && summary.block_count <= 20
                    } else {
                        (caller_not_huge || summary.hot_insts <= 6)
                            && summary.should_inline_at(in_loop, has_const_or_variant)
                    };
                    if profitable
                        && let Some((cont_bb, ret_val)) = inline_callee_partial_eval(
                            &mut out,
                            cur_bb,
                            callee_fn,
                            &args,
                            ty,
                            &mut gvn,
                            &mut stats,
                        )
                    {
                        cur_bb = cont_bb;
                        // Resize gvn_by_block if inlining added new blocks.
                        if gvn_by_block.len() < out.blocks.len() {
                            gvn_by_block.resize_with(out.blocks.len(), HashMap::default);
                        }
                        if summary.may_write_memory {
                            mem_cache.clear();
                        }
                        val_map[old_v.index()] = ret_val;
                        stats.calls_inlined += 1;
                        continue;
                    }
                }
            }

            // 3. Single-instruction fused reduction (semantic fold + algebraic + GVN + alias mem).
            let new_v = reduce_single_inst(
                input,
                &mut out,
                cur_bb,
                old_v,
                &val_map,
                &mut gvn,
                &mut mem_cache,
                &mut cur_escape,
                &mut stats,
            );
            val_map[old_v.index()] = new_v;
        }

        if cur_bb.index() >= gvn_by_block.len() {
            gvn_by_block.resize_with(cur_bb.index() + 1, HashMap::default);
        }
        if start_bb.index() >= mem_by_block.len() {
            mem_by_block.resize_with(start_bb.index() + 1, HashMap::default);
        }
        gvn_by_block[start_bb.index()] = gvn;
        mem_by_block[start_bb.index()] = mem_cache;
        block_tail[old_bb.index()] = Some(cur_bb);
        deferred_terms.push((old_bb, cur_bb));
    }

    // Wire terminators with constant-branch folding and Cold TailMerge!
    for (old_bb, cur_bb) in deferred_terms {
        let map_target = |out: &mut Function, t: JumpTarget| -> JumpTarget {
            let dst = block_map[t.block.index()].expect("live target block mapped");
            let old_args = input.edge_arg_slice(t.args);
            if old_args.is_empty() {
                JumpTarget {
                    block: dst,
                    args: RangeU32::EMPTY,
                }
            } else {
                let mapped: Vec<ValueId> = old_args
                    .iter()
                    .map(|&a| resolve_val(&val_map, a))
                    .collect();
                let range = out.push_edge_args(&mapped);
                JumpTarget {
                    block: dst,
                    args: range,
                }
            }
        };

        let new_term = match &input.blocks[old_bb.index()].term {
            Terminator::Goto(t) => Terminator::Goto(map_target(&mut out, *t)),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                let c = resolve_val(&val_map, *cond);
                if let Some(cv) = const_scalar_of(&out, c) {
                    stats.branches_folded += 1;
                    if cv != 0 {
                        Terminator::Goto(map_target(&mut out, *then_target))
                    } else {
                        Terminator::Goto(map_target(&mut out, *else_target))
                    }
                } else if then_target.block == else_target.block
                    && input.edge_arg_slice(then_target.args)
                        == input.edge_arg_slice(else_target.args)
                {
                    stats.branches_folded += 1;
                    Terminator::Goto(map_target(&mut out, *then_target))
                } else {
                    let mut tt = map_target(&mut out, *then_target);
                    let mut et = map_target(&mut out, *else_target);
                    // Cold TailMerge: collapse identical empty Trap target blocks into one shared cold trap!
                    tt = maybe_merge_cold_trap(&mut out, tt, &mut cold_trap_blocks, &mut stats);
                    et = maybe_merge_cold_trap(&mut out, et, &mut cold_trap_blocks, &mut stats);
                    Terminator::Branch {
                        cond: c,
                        then_target: tt,
                        else_target: et,
                    }
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let d = resolve_val(&val_map, *discriminant);
                if let Some(dv) = const_scalar_of(&out, d) {
                    stats.branches_folded += 1;
                    if let Some(&(_, t)) = cases.iter().find(|&&(k, _)| k == dv) {
                        Terminator::Goto(map_target(&mut out, t))
                    } else {
                        Terminator::Goto(map_target(&mut out, *otherwise))
                    }
                } else {
                    let mapped_cases: Vec<(u64, JumpTarget)> = cases
                        .iter()
                        .map(|&(k, t)| {
                            let mt = map_target(&mut out, t);
                            (
                                k,
                                maybe_merge_cold_trap(&mut out, mt, &mut cold_trap_blocks, &mut stats),
                            )
                        })
                        .collect();
                    let mo = map_target(&mut out, *otherwise);
                    let mo = maybe_merge_cold_trap(&mut out, mo, &mut cold_trap_blocks, &mut stats);
                    Terminator::Switch {
                        discriminant: d,
                        cases: mapped_cases,
                        otherwise: mo,
                    }
                }
            }
            Terminator::Return(rv) => {
                Terminator::Return(rv.map(|v| resolve_val(&val_map, v)))
            }
            Terminator::Trap { reason } => Terminator::Trap { reason: *reason },
            Terminator::Unreachable => Terminator::Unreachable,
        };
        out.blocks[cur_bb.index()].term = new_term;
    }

    // 4. Linear reverse DCE pass using the 1-byte saturating use count!
    out.recompute_uses();
    let rpo_out = out.compute_rpo();
    for &bb in rpo_out.iter().rev() {
        let insts = std::mem::take(&mut out.blocks[bb.index()].insts);
        let mut kept = Vec::with_capacity(insts.len());
        for &v in insts.iter().rev() {
            let rec = out.inst(v);
            if !rec.is_pinned() && rec.uses == 0 && rec.op != Opcode::Param && rec.op != Opcode::BlockParam {
                out.insts[v.index()].mark_dead();
                // Decrement operand refcounts so cascading dead chains vanish in ONE sweep!
                let mut ops = Vec::new();
                out.for_each_operand(v, |op| ops.push(op));
                for op in ops {
                    if op.is_valid() && op.index() < out.insts.len() {
                        out.insts[op.index()].dec_use();
                    }
                }
                stats.dead_insts_removed += 1;
            } else {
                kept.push(v);
            }
        }
        kept.reverse();
        out.blocks[bb.index()].insts = kept;
    }

    // 5. Linear Block Coalescing (O(B) per merge): merge `bbA -> Goto(bbB(args))` whenever `bbB`
    //    has a single predecessor (`bbA`), turning folded branch/inlined chains into straight-line blocks!
    merge_linear_blocks(&mut out);

    // 6. Cross-Block Dominator Single-Store Local-Slot Promotion (Mem2Reg):
    //    For any unescaped `Local` slot written exactly once at offset 0 (no escapes, no partial
    //    field writes) where that single store dominates every load of the slot, replace every
    //    load directly with the stored SSA value!
    promote_single_store_local_slots(&mut out, &mut stats);

    out.analyze_cfg_and_escapes();
    out.recompute_uses();
    (out, stats)
}

/// Promote single-store unescaped `Local` stack slots to pure SSA values across basic blocks!
fn promote_single_store_local_slots(func: &mut Function, stats: &mut ForwardStats) {
    if func.slots.is_empty() {
        return;
    }
    let n_slots = func.slots.len();
    let dom = DomTree::build(func);

    // Identify ValueIds directly equal to `SlotAddr(si)` (offset 0, no FieldAddr/IndexAddr).
    let mut exact_slot_ptr: Vec<Option<usize>> = vec![None; func.insts.len()];
    let mut any_slot_ptr: Vec<Option<usize>> = vec![None; func.insts.len()];
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    exact_slot_ptr[v.index()] = Some(si);
                    any_slot_ptr[v.index()] = Some(si);
                }
                Opcode::Copy => {
                    exact_slot_ptr[v.index()] = exact_slot_ptr[rec.a as usize];
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                }
                Opcode::FieldAddr | Opcode::IndexAddr => {
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                }
                _ => {}
            }
        }
    }

    // Check eligibility per slot:
    // - not indirect return
    // - exactly 1 `Store(exact_slot_ptr, val)` with offset 0
    // - zero escapes / calls / FieldAddr / IndexAddr / partial stores
    // - every `Load` uses `exact_slot_ptr` with offset 0 and matching type
    let mut ineligible = vec![false; n_slots];
    for (si, s) in func.slots.iter().enumerate() {
        if s.is_indirect_ret || s.size == 0 {
            ineligible[si] = true;
        }
    }
    // `(store_block, store_inst, stored_val, store_pos)`
    let mut single_store: Vec<Option<(BlockId, ValueId, ValueId, usize)>> = vec![None; n_slots];
    let mut loads_of_slot: Vec<Vec<(BlockId, ValueId, usize)>> = vec![Vec::new(); n_slots];

    for &bb in &dom.rpo {
        let block = &func.blocks[bb.index()];
        if let Terminator::Return(Some(rv)) = block.term
            && let Some(si) = any_slot_ptr[rv.index()]
        {
            ineligible[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some(si) = any_slot_ptr[arg.index()] {
                    ineligible[si] = true;
                }
            }
        });
        for (pos, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy => {}
                Opcode::FieldAddr | Opcode::IndexAddr => {
                    if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                Opcode::Store => {
                    if let Some(si) = any_slot_ptr[rec.b as usize] {
                        ineligible[si] = true;
                    }
                    if let Some(si) = exact_slot_ptr[rec.a as usize] {
                        if rec.aux != 0 || single_store[si].is_some() {
                            ineligible[si] = true;
                        } else {
                            single_store[si] = Some((bb, v, ValueId(rec.b), pos));
                        }
                    } else if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                Opcode::Load => {
                    if let Some(si) = exact_slot_ptr[rec.a as usize] {
                        if rec.aux != 0 {
                            ineligible[si] = true;
                        } else {
                            loads_of_slot[si].push((bb, v, pos));
                        }
                    } else if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < any_slot_ptr.len()
                            && let Some(si) = any_slot_ptr[op.index()]
                        {
                            ineligible[si] = true;
                        }
                    });
                }
            }
        }
    }

    for si in 0..n_slots {
        if ineligible[si] || loads_of_slot[si].is_empty() {
            continue;
        }
        let Some((s_bb, s_inst, stored_val, s_pos)) = single_store[si] else {
            continue;
        };
        let stored_ty = func.ty(stored_val);
        let all_dominated = loads_of_slot[si].iter().all(|&(l_bb, l_inst, l_pos)| {
            func.ty(l_inst) == stored_ty
                && ((l_bb == s_bb && s_pos < l_pos) || (l_bb != s_bb && dom.dominates(s_bb, l_bb)))
        });
        if !all_dominated {
            continue;
        }
        // Promote every load to `Copy(stored_val)` and kill the single store + stack slot!
        for &(_, l_inst, _) in &loads_of_slot[si] {
            let alias = func.inst(stored_val).alias;
            func.insts[l_inst.index()] = InstRec::new(Opcode::Copy, alias, 0, stored_val.0, 0);
            func.facts[l_inst.index()] = func.fact(stored_val);
            stats.loads_forwarded += 1;
        }
        func.insts[s_inst.index()].mark_dead();
        func.slots[si].size = 0;
    }
}

/// Merge single-predecessor `Goto` chains (`bbA -> bbB`) in O(B) time.
pub fn merge_linear_blocks(func: &mut Function) {
    let mut merged_any = true;
    while merged_any {
        merged_any = false;
        let preds = func.predecessors();
        let rpo = func.compute_rpo();
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in &rpo {
            in_rpo[bb.index()] = true;
        }
        let mut pred_count = vec![0usize; func.blocks.len()];
        for &bb in &rpo {
            for &p in &preds[bb.index()] {
                if in_rpo[p.index()] {
                    pred_count[bb.index()] += 1;
                }
            }
        }
        for &bb in &rpo {
            let target = match func.blocks[bb.index()].term {
                Terminator::Goto(t)
                    if t.block != bb
                        && t.block != BlockId(0)
                        && pred_count[t.block.index()] == 1 =>
                {
                    t
                }
                _ => continue,
            };
            let dst = target.block;
            let args: Vec<ValueId> = func.edge_arg_slice(target.args).to_vec();
            let dst_params = std::mem::take(&mut func.blocks[dst.index()].params);
            let dst_insts = std::mem::take(&mut func.blocks[dst.index()].insts);
            let dst_term = std::mem::replace(
                &mut func.blocks[dst.index()].term,
                Terminator::Unreachable,
            );

            for (bp, arg) in dst_params.into_iter().zip(args) {
                let alias = func.inst(arg).alias;
                func.insts[bp.index()] = InstRec::new(Opcode::Copy, alias, 0, arg.0, 0);
                func.facts[bp.index()] = func.fact(arg);
                func.blocks[bb.index()].insts.push(bp);
            }
            func.blocks[bb.index()].insts.extend(dst_insts);
            func.blocks[bb.index()].term = dst_term;
            merged_any = true;
            break;
        }
    }
}

fn maybe_merge_cold_trap(
    out: &mut Function,
    target: JumpTarget,
    canonical: &mut HashMap<TrapKind, BlockId>,
    stats: &mut ForwardStats,
) -> JumpTarget {
    if !target.args.is_empty() {
        return target;
    }
    let b = &out.blocks[target.block.index()];
    if b.params.is_empty()
        && b.insts.is_empty()
        && let Terminator::Trap { reason } = b.term
    {
        if let Some(&canon_bb) = canonical.get(&reason) {
            if canon_bb != target.block {
                stats.cold_tails_merged += 1;
                return JumpTarget {
                    block: canon_bb,
                    args: RangeU32::EMPTY,
                };
            }
        } else {
            canonical.insert(reason, target.block);
        }
    }
    target
}

#[allow(clippy::too_many_arguments)]
fn reduce_single_inst(
    input: &Function,
    out: &mut Function,
    bb: BlockId,
    old_v: ValueId,
    val_map: &[ValueId],
    gvn: &mut HashMap<GvnKey, ValueId>,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    cur_escape: &mut EscapeState,
    stats: &mut ForwardStats,
) -> ValueId {
    let rec = input.inst(old_v);
    let ty = input.ty(old_v);
    let fact = input.fact(old_v);

    match rec.op {
        Opcode::Copy => resolve_val(val_map, ValueId(rec.a)),

        Opcode::Const => {
            let data = input.consts[rec.aux as usize].clone();
            if let ConstData::Scalar(c) = data {
                emit_const_scalar(out, bb, c as u64, ty, gvn)
            } else {
                let cid = out.add_const(data);
                out.append_inst(
                    bb,
                    InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                    ty,
                    fact,
                )
            }
        }

        // --- First-class Semantic Aggregate / Variant / Slice Folding ---
        Opcode::Field => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let brec = out.inst(base);
            if brec.op == Opcode::MakeAggregate {
                let fields = out.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.aux as usize) {
                    stats.aggregates_folded += 1;
                    return ValueId(raw);
                }
            }
            if brec.op == Opcode::UpdateField {
                if brec.aux == rec.aux {
                    stats.aggregates_folded += 1;
                    return ValueId(brec.b);
                }
                // Walk through non-matching field update to its base!
                let mut cur = ValueId(brec.a);
                let mut steps = 0;
                while steps < 8 {
                    let crec = out.inst(cur);
                    if crec.op == Opcode::UpdateField {
                        if crec.aux == rec.aux {
                            stats.aggregates_folded += 1;
                            return ValueId(crec.b);
                        }
                        cur = ValueId(crec.a);
                    } else if crec.op == Opcode::MakeAggregate {
                        let fields = out.extra_slice(crec.a, crec.b);
                        if let Some(&raw) = fields.get(rec.aux as usize) {
                            stats.aggregates_folded += 1;
                            return ValueId(raw);
                        }
                        break;
                    } else {
                        break;
                    }
                    steps += 1;
                }
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::Field, AliasDomain::NONE, rec.aux, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::Discriminant => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let known_var = match out.fact(base) {
                ValueFact::KnownVariant(v) => Some(v),
                _ if out.inst(base).op == Opcode::MakeVariant => Some(out.inst(base).aux),
                _ => None,
            };
            if let Some(var) = known_var {
                let disc = out
                    .types
                    .semantic()
                    .discriminant(out.ty(base), var)
                    .unwrap_or(u128::from(var));
                stats.variants_folded += 1;
                return emit_const_scalar(out, bb, disc as u64, ty, gvn);
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::VariantPayload => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let brec = out.inst(base);
            if brec.op == Opcode::MakeVariant && brec.aux == rec.aux {
                let fields = out.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.b as usize) {
                    stats.variants_folded += 1;
                    return ValueId(raw);
                }
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, rec.aux, base.0, rec.b),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::SlicePtr => {
            let base = resolve_val(val_map, ValueId(rec.a));
            if out.inst(base).op == Opcode::MakeSlice {
                stats.aggregates_folded += 1;
                return ValueId(out.inst(base).a);
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::SlicePtr, rec.alias, 0, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::SliceLen => {
            let base = resolve_val(val_map, ValueId(rec.a));
            if out.inst(base).op == Opcode::MakeSlice {
                stats.aggregates_folded += 1;
                return ValueId(out.inst(base).b);
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        // --- Algebraic & Constant Folding + Scoped GVN ---
        Opcode::BinOp => {
            let l = resolve_val(val_map, ValueId(rec.a));
            let r = resolve_val(val_map, ValueId(rec.b));
            let op = decode_binop(rec.aux);

            if let (Some(lc), Some(rc)) = (const_scalar_of(out, l), const_scalar_of(out, r))
                && let Ok(res) = eval_binop(op, lc, rc, rec.is_signed())
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, res, ty, gvn);
            }

            // Strength reduction & algebraic identities!
            if let Some(rc) = const_scalar_of(out, r) {
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Sub | BinaryOp::SubUnchecked
                    | BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::BitXor
                    | BinaryOp::Shl | BinaryOp::ShlUnchecked | BinaryOp::Shr | BinaryOp::ShrUnchecked
                        if rc == 0 =>
                    {
                        stats.constants_folded += 1;
                        return l;
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::Div | BinaryOp::DivExact
                        if rc == 1 =>
                    {
                        stats.constants_folded += 1;
                        return l;
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::BitAnd if rc == 0 => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    // `x * 2^k` -> `x << k`
                    BinaryOp::Mul | BinaryOp::MulUnchecked if rc.is_power_of_two() => {
                        let shift = rc.trailing_zeros() as u64;
                        let sh_val = emit_const_scalar(out, bb, shift, ty, gvn);
                        let mut nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Shl),
                            l.0,
                            sh_val.0,
                        );
                        nrec.flags = rec.flags;
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    // Unsigned `x / 2^k` -> `x >> k`
                    BinaryOp::Div | BinaryOp::DivExact
                        if !rec.is_signed() && rc.is_power_of_two() =>
                    {
                        let shift = rc.trailing_zeros() as u64;
                        let sh_val = emit_const_scalar(out, bb, shift, ty, gvn);
                        let nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Shr),
                            l.0,
                            sh_val.0,
                        );
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    _ => {}
                }
            }
            if let Some(lc) = const_scalar_of(out, l) {
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::BitOr | BinaryOp::BitXor
                        if lc == 0 =>
                    {
                        stats.constants_folded += 1;
                        return r;
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked if lc == 1 => {
                        stats.constants_folded += 1;
                        return r;
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::BitAnd if lc == 0 => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    _ => {}
                }
            }
            if l == r {
                match op {
                    BinaryOp::Sub | BinaryOp::SubUnchecked | BinaryOp::BitXor | BinaryOp::Lt
                    | BinaryOp::Gt | BinaryOp::Ne => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 1, ty, gvn);
                    }
                    BinaryOp::BitAnd | BinaryOp::BitOr => {
                        stats.constants_folded += 1;
                        return l;
                    }
                    _ => {}
                }
            }

            // Canonicalize commutative operands for better GVN hits (`a + b == b + a`).
            let (ca, cb) = if is_commutative(op) && l.0 > r.0 {
                (r, l)
            } else {
                (l, r)
            };
            let mut nrec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, rec.aux, ca.0, cb.0);
            nrec.flags = rec.flags;
            if nrec.is_pinned() {
                out.append_inst(bb, nrec, ty, fact)
            } else {
                emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
            }
        }

        Opcode::UnaryOp => {
            let x = resolve_val(val_map, ValueId(rec.a));
            if let Some(xc) = const_scalar_of(out, x) {
                let res = match decode_unop(rec.aux) {
                    UnaryOp::Not => !xc,
                    UnaryOp::Neg => (xc as i64).wrapping_neg() as u64,
                    UnaryOp::PtrMetadata => xc,
                };
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, res, ty, gvn);
            }
            let nrec = InstRec::new(Opcode::UnaryOp, AliasDomain::NONE, rec.aux, x.0, 0);
            emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
        }

        Opcode::Select => {
            let c = resolve_val(val_map, ValueId(rec.aux));
            let t = resolve_val(val_map, ValueId(rec.a));
            let e = resolve_val(val_map, ValueId(rec.b));
            if t == e {
                stats.constants_folded += 1;
                return t;
            }
            if let Some(cv) = const_scalar_of(out, c) {
                stats.constants_folded += 1;
                return if cv != 0 { t } else { e };
            }
            let nrec = InstRec::new(Opcode::Select, AliasDomain::NONE, c.0, t.0, e.0);
            emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
        }

        // --- Alias-Domain Memory Forwarding & Clobbering ---
        Opcode::Load => {
            let addr = resolve_val(val_map, ValueId(rec.a));
            let key = MemLocKey {
                base: addr,
                offset: rec.aux,
                ty: ty.0,
            };
            if let Some(cached) = mem_cache.get(&key) {
                stats.loads_forwarded += 1;
                return cached.val;
            }
            let nrec = InstRec::new(Opcode::Load, rec.alias, rec.aux, addr.0, 0);
            let loaded = out.append_inst(bb, nrec, ty, fact);
            mem_cache.insert(
                key,
                CachedMemVal {
                    val: loaded,
                    domain: rec.alias,
                },
            );
            loaded
        }

        Opcode::Store => {
            let addr = resolve_val(val_map, ValueId(rec.a));
            let val = resolve_val(val_map, ValueId(rec.b));
            let writer_dom = rec.alias;
            // O(1) per-entry invalidation using static Rust alias domains + flow-sensitive escape!
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(writer_dom, cached.domain, *cur_escape)
            });
            let key = MemLocKey {
                base: addr,
                offset: rec.aux,
                ty: out.ty(val).0,
            };
            mem_cache.insert(
                key,
                CachedMemVal {
                    val,
                    domain: writer_dom,
                },
            );
            let nrec = InstRec::new(Opcode::Store, writer_dom, rec.aux, addr.0, val.0);
            out.append_inst(bb, nrec, ty, fact)
        }

        Opcode::Escape => {
            let ptr = resolve_val(val_map, ValueId(rec.a));
            cur_escape.mark_escaped(rec.alias);
            let nrec = InstRec::new(Opcode::Escape, rec.alias, rec.aux, ptr.0, 0);
            out.append_inst(bb, nrec, ty, fact)
        }

        Opcode::Fence => {
            // Release/SeqCst fence invalidates non-Frozen cached loads cleanly without effect chains!
            mem_cache.retain(|_, cached| cached.domain.is_frozen_or_const());
            out.append_inst(bb, rec, ty, fact)
        }

        Opcode::BoundsCheck => {
            let idx = resolve_val(val_map, ValueId(rec.a));
            let len = resolve_val(val_map, ValueId(rec.b));
            if let (Some(ic), Some(lc)) = (const_scalar_of(out, idx), const_scalar_of(out, len))
                && ic < lc
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, 0, ty, gvn);
            }
            out.append_inst(
                bb,
                InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, idx.0, len.0),
                ty,
                fact,
            )
        }

        // --- Generic remapping for all remaining ops ---
        _ => {
            let mut nrec = rec;
            if rec.op.uses_extra_slice() {
                let mapped: Vec<u32> = input
                    .extra_slice(rec.a, rec.b)
                    .iter()
                    .map(|&raw| resolve_val(val_map, ValueId(raw)).0)
                    .collect();
                let (start, len) = out.push_extra(&mapped);
                nrec.a = start;
                nrec.b = len;
                if rec.op == Opcode::Call {
                    let callee = input.callees[rec.aux as usize].clone();
                    nrec.aux = out.add_callee(callee).0;
                    // Calls only clobber domains that may alias SharedUnknown!
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(
                            AliasDomain::SHARED_UNKNOWN,
                            cached.domain,
                            *cur_escape,
                        )
                    });
                } else if rec.op == Opcode::CallIndirect || rec.op == Opcode::CopyBytes {
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(
                            AliasDomain::SHARED_UNKNOWN,
                            cached.domain,
                            *cur_escape,
                        )
                    });
                }
                let out_fact = if rec.op == Opcode::MakeVariant {
                    ValueFact::KnownVariant(rec.aux)
                } else {
                    fact
                };
                out.append_inst(bb, nrec, ty, out_fact)
            } else {
                match rec.op {
                    Opcode::Opaque
                    | Opcode::Cast
                    | Opcode::FieldAddr
                    | Opcode::Assume
                    | Opcode::ExtractWord => {
                        nrec.a = resolve_val(val_map, ValueId(rec.a)).0;
                    }
                    Opcode::CheckedBinOp
                    | Opcode::UpdateField
                    | Opcode::MakeSlice
                    | Opcode::IndexAddr
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::PackWords => {
                        nrec.a = resolve_val(val_map, ValueId(rec.a)).0;
                        nrec.b = resolve_val(val_map, ValueId(rec.b)).0;
                    }
                    Opcode::SlotAddr | Opcode::SymbolAddr | Opcode::TlsAddr => {}
                    _ => {}
                }
                if nrec.op.is_pure_for_gvn() && !nrec.is_pinned() {
                    emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
                } else {
                    out.append_inst(bb, nrec, ty, fact)
                }
            }
        }
    }
}

/// On-the-fly Partial-Evaluation Inlining (Issue #24 P0.3).
///
/// Copies reachable callee blocks into `out` while substituting actual arguments immediately.
/// Any constant branch or match arm resolved by the callsite arguments is pruned on the fly
/// so dead callee blocks are never even created!
fn inline_callee_partial_eval(
    out: &mut Function,
    call_bb: BlockId,
    callee: &Function,
    args: &[ValueId],
    ret_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<(BlockId, ValueId)> {
    // Only inline callees without internal StackSlots in the fast single-pass path for now
    // (or remap their stack slots directly into the caller!).
    let slot_base = out.slots.len() as u32;
    for slot in &callee.slots {
        let mut s = slot.clone();
        s.alias = AliasDomain::local(slot_base + out.slots.len() as u32 - slot_base);
        out.slots.push(s);
    }

    let rpo = callee.compute_rpo();
    if rpo.is_empty() {
        return None;
    }

    // Value mapping from callee ValueId -> caller ValueId.
    let mut cmap: Vec<ValueId> = vec![ValueId::NONE; callee.insts.len()];
    for (i, &cp) in callee.param_values.iter().enumerate() {
        cmap[cp.index()] = *args.get(i)?;
    }

    let mut ty_cache: Vec<Option<TyId>> = vec![None; callee.types.table.len()];

    // Fast path: single-block pure/straight-line callee (most Rust wrappers, getters, `?`, closures)!
    if rpo.len() == 1
        && let Terminator::Return(ret_opt) = &callee.blocks[rpo[0].index()].term
    {
        let mut mem_cache = HashMap::default();
        let mut esc = EscapeState::EMPTY;
        for &cv in &callee.blocks[rpo[0].index()].insts {
            let rec = callee.inst(cv);
            if rec.is_dead() {
                continue;
            }
            let nv = reduce_inlined_inst(
                callee,
                out,
                call_bb,
                cv,
                slot_base,
                &cmap,
                &mut ty_cache,
                gvn,
                &mut mem_cache,
                &mut esc,
                stats,
            );
            cmap[cv.index()] = nv;
        }
        let ret_val = match ret_opt {
            Some(rv) => resolve_val(&cmap, *rv),
            None => emit_const_scalar(out, call_bb, 0, ret_ty, gvn),
        };
        return Some((call_bb, ret_val));
    }

    // Multi-block partial-evaluation inlining:
    // Reachability is discovered dynamically while substituting callsite facts!
    let cont_bb = out.new_block();
    let cont_ret_param = out.add_block_param(cont_bb, ret_ty);

    let mut cblock_map: Vec<Option<BlockId>> = vec![None; callee.blocks.len()];
    cblock_map[rpo[0].index()] = Some(call_bb);

    let mut work_order: Vec<BlockId> = vec![rpo[0]];
    let mut visited = vec![false; callee.blocks.len()];
    visited[rpo[0].index()] = true;

    let mut wi = 0usize;
    while wi < work_order.len() {
        let cbb = work_order[wi];
        wi += 1;
        let out_bb = cblock_map[cbb.index()].unwrap();

        let mut mem_cache = HashMap::default();
        let mut esc = EscapeState::EMPTY;
        for &cv in &callee.blocks[cbb.index()].insts {
            let rec = callee.inst(cv);
            if rec.is_dead() {
                continue;
            }
            let nv = reduce_inlined_inst(
                callee,
                out,
                out_bb,
                cv,
                slot_base,
                &cmap,
                &mut ty_cache,
                gvn,
                &mut mem_cache,
                &mut esc,
                stats,
            );
            cmap[cv.index()] = nv;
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
                if !visited[target_cbb.index()] {
                    visited[target_cbb.index()] = true;
                    work_order.push(target_cbb);
                }
                nb
            };

        let make_edge =
            |out: &mut Function, cmap: &[ValueId], dst: BlockId, old_args: RangeU32| -> JumpTarget {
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
                    None => emit_const_scalar(out, out_bb, 0, ret_ty, gvn),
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
    }

    Some((cont_bb, cont_ret_param))
}

fn remap_ty(
    callee: &Function,
    out: &mut Function,
    cache: &mut [Option<TyId>],
    ty: TyId,
) -> TyId {
    let idx = ty.0 as usize;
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
    if !out.types.aggregates.contains_key(&new_ty)
        && let Some(agg) = callee.types.aggregates.get(&ty)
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
    if !out.types.enums.contains_key(&new_ty)
        && let Some(el) = callee.types.enums.get(&ty)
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
fn reduce_inlined_inst(
    callee: &Function,
    out: &mut Function,
    bb: BlockId,
    cv: ValueId,
    slot_base: u32,
    cmap: &[ValueId],
    ty_cache: &mut [Option<TyId>],
    gvn: &mut HashMap<GvnKey, ValueId>,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    esc: &mut EscapeState,
    stats: &mut ForwardStats,
) -> ValueId {
    let rec = callee.inst(cv);
    let mapped_ty = remap_ty(callee, out, ty_cache, callee.ty(cv));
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
            let data = match &callee.consts[rec.aux as usize] {
                ConstData::Scalar(c) => {
                    return emit_const_scalar(out, bb, *c as u64, mapped_ty, gvn);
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
                InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                mapped_ty,
                callee.fact(cv),
            );
        }
        Opcode::SymbolAddr | Opcode::TlsAddr => {
            let new_sym = out.intern_symbol(&callee.symbols[rec.aux as usize]);
            return out.append_inst(
                bb,
                InstRec::new(rec.op, rec.alias, new_sym.0, 0, 0),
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
                InstRec::new(Opcode::IntIntrinsic, rec.alias, new_idx, s, l),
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
            let (s, l) = out.push_extra(&mapped_ops);
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, cached.domain, *esc)
            });
            return out.append_inst(
                bb,
                InstRec::new(Opcode::CallIndirect, rec.alias, new_abi_idx, s, l),
                mapped_ty,
                callee.fact(cv),
            );
        }
        _ => {}
    }
    let nv = reduce_single_inst(callee, out, bb, cv, cmap, gvn, mem_cache, esc, stats);
    // Ensure the emitted instruction's type in `out.tys` uses `mapped_ty` (never stale callee TyId!).
    if nv.index() < out.tys.len() && out.inst(nv).op != Opcode::Param && out.inst(nv).op != Opcode::BlockParam {
        out.tys[nv.index()] = mapped_ty;
    }
    nv
}

fn resolve_val(map: &[ValueId], v: ValueId) -> ValueId {
    if v.is_valid() && v.index() < map.len() && map[v.index()].is_valid() {
        map[v.index()]
    } else {
        v
    }
}

pub(crate) fn const_scalar_of(func: &Function, v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.insts.len() {
        return None;
    }
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let ConstData::Scalar(c) = func.consts[rec.aux as usize]
    {
        return Some(c as u64);
    }
    None
}

fn emit_const_scalar(
    out: &mut Function,
    bb: BlockId,
    val: u64,
    ty: kfrc_body::TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
) -> ValueId {
    let cid = out.add_const(ConstData::Scalar(u128::from(val)));
    let rec = InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
    let key = GvnKey {
        op: rec.op as u8,
        flags: rec.flags,
        aux: rec.aux,
        a: 0,
        b: 0,
        ty: ty.0,
    };
    if let Some(&existing) = gvn.get(&key) {
        return existing;
    }
    let id = out.append_inst(bb, rec, ty, ValueFact::Const(val));
    gvn.insert(key, id);
    id
}

fn emit_gvn_inst(
    out: &mut Function,
    bb: BlockId,
    rec: InstRec,
    ty: kfrc_body::TyId,
    fact: ValueFact,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> ValueId {
    let key = GvnKey {
        op: rec.op as u8,
        flags: rec.flags,
        aux: rec.aux,
        a: rec.a,
        b: rec.b,
        ty: ty.0,
    };
    if let Some(&existing) = gvn.get(&key) {
        stats.gvn_hits += 1;
        return existing;
    }
    let id = out.append_inst(bb, rec, ty, fact);
    gvn.insert(key, id);
    id
}

fn is_commutative(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add
            | BinaryOp::AddUnchecked
            | BinaryOp::Mul
            | BinaryOp::MulUnchecked
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitOrDisjoint
            | BinaryOp::BitXor
            | BinaryOp::Eq
            | BinaryOp::Ne
    )
}
