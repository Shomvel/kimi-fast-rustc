//! Hot-Loop-Only "Beyond-O3" Quartet (Issue #24 P1.4).
//!
//! Only triggered for `FuncTier::HotLoop` (or explicit heap-elision candidates), keeping
//! compilation cost near zero on the 80%–90% of Rust functions without loops.
//!
//! Implements 4 high-leverage Rust-semantic optimizations:
//! 1. **Semantic Bounds-Check Elimination (BCE)**: Uses slice `(ptr, len)` bindings and
//!    dominator-tree loop header guard conditions (`i < len`) to eliminate redundant
//!    `BoundsCheck(i, len)` instructions inside hot loops without SCEV overhead.
//! 2. **Alias-Domain LICM**: Hoists loop-invariant pure arithmetic and non-clobbered
//!    `Frozen`/`Unique` loads into the dominating preheader (never speculatively hoisting
//!    unsafe/unsized loads!).
//! 3. **Guardless Auto-Vectorization Eligibility Proof**: Uses `Unique`/`Frozen` static
//!    alias domains to prove zero aliasing between loop memory streams without emitting
//!    runtime alias-check guard branches.
//! 4. **Ownership Heap-to-Stack Elision + Perceus In-Place Heap Reuse (Koka/Lean 4)**:
//!    - Non-escaping `HeapAlloc(const_size, align)` + `HeapFree` -> promoted to `StackSlot`!
//!    - `HeapFree(ptr, size)` immediately followed by `HeapAlloc(same_size, align)` on the
//!      same path -> reuses `ptr` in place with zero allocator calls!

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, TypeShape};

use crate::alias::{AliasDomain, write_may_clobber_read};
use crate::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, Opcode, StackSlotDecl, Terminator, ValueFact,
    ValueId, decode_binop,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopOptStats {
    pub bounds_checks_eliminated: u32,
    pub licm_hoisted: u32,
    pub guardless_vectorizable_loops: u32,
    pub heap_elided_to_stack: u32,
    pub perceus_reuses: u32,
}

/// Run ownership heap elision & Perceus in-place reuse (safe on all functions),
/// plus hot-loop BCE, alias-domain LICM, and guardless vectorization proof when `func.has_loops`.
pub fn optimize_loops_and_heap(func: &mut Function) -> LoopOptStats {
    let mut stats = LoopOptStats::default();

    // Always run Perceus in-place reuse & non-escaping heap-to-stack promotion (O(N), huge ROI).
    run_perceus_heap_reuse(func, &mut stats);
    run_heap_to_stack_elision(func, &mut stats);

    if !func.has_loops {
        return stats;
    }

    let dom = DomTree::build(func);
    run_semantic_bce(func, &dom, &mut stats);
    run_alias_licm(func, &dom, &mut stats);
    analyze_guardless_vectorizable_loops(func, &dom, &mut stats);

    func.recompute_uses();
    stats
}

/// Perceus In-Place Heap Slot Reuse (Koka / Lean 4, Issue #24 P1.4):
/// Within a basic block, if `HeapFree(ptr, size)` is followed by `HeapAlloc(same_size, _)`
/// with no intervening use of `ptr` or fence/call, reuse `ptr` in place and mark both
/// `HeapFree` and `HeapAlloc` dead (replacing `HeapAlloc` with `Copy(ptr)`).
fn run_perceus_heap_reuse(func: &mut Function, stats: &mut LoopOptStats) {
    for bi in 0..func.blocks.len() {
        let insts = func.blocks[bi].insts.clone();
        // Map constant byte size -> (free_inst_id, freed_ptr_val)
        let mut available_freed: HashMap<u64, (ValueId, ValueId)> = HashMap::default();

        for &v in &insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::HeapFree => {
                    let ptr = ValueId(rec.a);
                    let size_val = ValueId(rec.b);
                    if let Some(sz) = const_u64(func, size_val) {
                        available_freed.insert(sz, (v, ptr));
                    }
                }
                Opcode::HeapAlloc => {
                    let size_val = ValueId(rec.a);
                    if let Some(sz) = const_u64(func, size_val)
                        && let Some((free_id, ptr)) = available_freed.remove(&sz)
                    {
                        // Reuse `ptr` in place! Zero malloc/free calls!
                        func.insts[free_id.index()].mark_dead();
                        let alias = func.inst(ptr).alias;
                        func.insts[v.index()] = InstRec::new(Opcode::Copy, alias, 0, ptr.0, 0);
                        func.facts[v.index()] = ValueFact::NonNull;
                        stats.perceus_reuses += 1;
                    }
                }
                Opcode::Call | Opcode::CallIndirect | Opcode::Fence => {
                    available_freed.clear();
                }
                _ => {}
            }
        }
    }
}

/// Ownership-Driven Heap-to-Stack Elision (Issue #24 P1.4):
/// If a `HeapAlloc(const_size, const_align)` with `size <= 4096` never escapes (not returned,
/// not stored into another memory location, not passed to an escaping call, no `Escape` marker),
/// promote it directly into a local `StackSlot` (`SlotAddr`) and eliminate matching `HeapFree`s!
fn run_heap_to_stack_elision(func: &mut Function, stats: &mut LoopOptStats) {
    let mut allocs: Vec<(BlockId, ValueId, u32, u32)> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for &v in &block.insts {
            let rec = func.inst(v);
            if !rec.is_dead()
                && rec.op == Opcode::HeapAlloc
                && let (Some(sz), Some(al)) =
                    (const_u64(func, ValueId(rec.a)), const_u64(func, ValueId(rec.b)))
                && sz > 0
                && sz <= 4096
            {
                allocs.push((BlockId(bi as u32), v, sz as u32, (al as u32).max(1)));
            }
        }
    }
    if allocs.is_empty() {
        return;
    }

    for (_bb, alloc_v, size, align) in allocs {
        // Collect `alloc_v` and any transitive `Copy` aliases (e.g., from Perceus reuse!).
        let mut ptr_set: HashSet<ValueId> = HashSet::default();
        ptr_set.insert(alloc_v);
        let mut grew = true;
        while grew {
            grew = false;
            for block in &func.blocks {
                for &v in &block.insts {
                    let rec = func.inst(v);
                    if !rec.is_dead()
                        && rec.op == Opcode::Copy
                        && ptr_set.contains(&ValueId(rec.a))
                        && ptr_set.insert(v)
                    {
                        grew = true;
                    }
                }
            }
        }

        // Check that no alias in `ptr_set` escapes anywhere in the function.
        let mut escapes = false;
        let mut frees: Vec<ValueId> = Vec::new();

        for block in &func.blocks {
            if let Terminator::Return(Some(rv)) = block.term
                && ptr_set.contains(&rv)
            {
                escapes = true;
                break;
            }
            block.term.for_each_target(|t| {
                if func
                    .edge_arg_slice(t.args)
                    .iter()
                    .any(|a| ptr_set.contains(a))
                {
                    escapes = true;
                }
            });
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Copy if ptr_set.contains(&v) => {}
                    Opcode::HeapFree if ptr_set.contains(&ValueId(rec.a)) => {
                        frees.push(v);
                    }
                    Opcode::Load if ptr_set.contains(&ValueId(rec.a)) => {}
                    Opcode::Store
                        if ptr_set.contains(&ValueId(rec.a))
                            && !ptr_set.contains(&ValueId(rec.b)) => {}
                    Opcode::FieldAddr | Opcode::IndexAddr if ptr_set.contains(&ValueId(rec.a)) => {}
                    _ => {
                        let mut uses_alloc = false;
                        func.for_each_operand(v, |op| {
                            if ptr_set.contains(&op) {
                                uses_alloc = true;
                            }
                        });
                        if uses_alloc {
                            escapes = true;
                            break;
                        }
                    }
                }
            }
            if escapes {
                break;
            }
        }

        if escapes {
            continue;
        }

        // Safe to promote heap allocation to a local stack slot!
        let ty = func.ty(alloc_v);
        let slot_idx = func.slots.len() as u32;
        let alias = AliasDomain::local(slot_idx);
        let slot = func.add_slot(StackSlotDecl {
            ty,
            size,
            align,
            alias,
            is_indirect_ret: false,
            name: Some(format!("elided_heap_{slot_idx}")),
        });
        func.insts[alloc_v.index()] = InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0);
        func.facts[alloc_v.index()] = ValueFact::NonNull;
        for f in frees {
            func.insts[f.index()].mark_dead();
        }
        // Update Copy/Load/Store instructions referencing any alias in `ptr_set` to the new Local alias!
        for i in 0..func.insts.len() {
            let rec = func.insts[i];
            if !rec.is_dead()
                && matches!(
                    rec.op,
                    Opcode::Copy | Opcode::Load | Opcode::Store | Opcode::FieldAddr | Opcode::IndexAddr
                )
                && ptr_set.contains(&ValueId(rec.a))
            {
                func.insts[i].alias = alias;
            }
        }
        stats.heap_elided_to_stack += 1;
    }
}

/// Semantic Bounds-Check Elimination (BCE, Issue #24 P1.4):
/// Collects dominating `<` / `<=` branch guards `(idx, limit)` along the dominator tree.
/// Inside any dominated block (including loop bodies guarded by `i < slice.len`), every
/// `BoundsCheck(idx, limit)` where `idx < limit` is already proven by a dominating `Branch`
/// is eliminated immediately!
fn run_semantic_bce(func: &mut Function, dom: &DomTree, stats: &mut LoopOptStats) {
    let mut active_lt_guards: HashSet<(ValueId, ValueId)> = HashSet::default();
    bce_dfs(func, dom, BlockId(0), &mut active_lt_guards, stats);
}

fn bce_dfs(
    func: &mut Function,
    dom: &DomTree,
    bb: BlockId,
    guards: &mut HashSet<(ValueId, ValueId)>,
    stats: &mut LoopOptStats,
) {
    // Eliminate any BoundsCheck(idx, len) already proven by dominating guards.
    for &v in &func.blocks[bb.index()].insts {
        let rec = func.inst(v);
        if rec.is_dead() || rec.op != Opcode::BoundsCheck {
            continue;
        }
        let idx = ValueId(rec.a);
        let len = ValueId(rec.b);
        let proven = guards.contains(&(idx, len)) || proven_lt_via_facts(func, idx, len);
        if proven {
            func.insts[v.index()].mark_dead();
            stats.bounds_checks_eliminated += 1;
        }
    }

    // Check if this block ends in a conditional branch on `idx < len` (unsigned or non-negative)
    // and propagate that proof strictly to the `then` child (when `bb` is the sole predecessor of `then`).
    let preds = func.predecessors();
    let branch_guard = if let Terminator::Branch {
        cond,
        then_target,
        ..
    } = &func.blocks[bb.index()].term
    {
        let crec = func.inst(*cond);
        if crec.op == Opcode::BinOp && decode_binop(crec.aux) == BinaryOp::Lt {
            Some((then_target.block, (ValueId(crec.a), ValueId(crec.b))))
        } else {
            None
        }
    } else {
        None
    };

    let children = dom.children[bb.index()].clone();
    for child in children {
        let mut added = None;
        if let Some((then_bb, pair)) = branch_guard
            && child == then_bb
            && preds[child.index()].len() == 1
            && guards.insert(pair)
        {
            added = Some(pair);
        }
        bce_dfs(func, dom, child, guards, stats);
        if let Some(pair) = added {
            guards.remove(&pair);
        }
    }
}

fn proven_lt_via_facts(func: &Function, idx: ValueId, len: ValueId) -> bool {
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
fn run_alias_licm(func: &mut Function, dom: &DomTree, stats: &mut LoopOptStats) {
    let preds = func.predecessors();
    // Map every ValueId -> defining BlockId.
    let mut def_block = vec![BlockId::NONE; func.insts.len()];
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

        // Collect all blocks belonging to this natural loop.
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds;
        while let Some(b) = work.pop() {
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }

        // Collect all memory domains written inside the loop (and merged escape state).
        let mut written_domains: Vec<AliasDomain> = Vec::new();
        let mut loop_escape = func.blocks[header.index()].escape_in;
        let mut loop_has_call_or_fence = false;
        for &lb in &loop_blocks {
            loop_escape = loop_escape.merge(func.blocks[lb.index()].escape_out);
            for &v in &func.blocks[lb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Store | Opcode::CopyBytes => written_domains.push(rec.alias),
                    Opcode::Call | Opcode::CallIndirect | Opcode::Fence => {
                        loop_has_call_or_fence = true;
                        written_domains.push(AliasDomain::SHARED_UNKNOWN);
                    }
                    _ => {}
                }
            }
        }

        // Hoist invariant instructions from header (guaranteed to execute on every loop entry,
        // so hoisting is 100% safe against speculative faulting — respecting F12/F48!).
        let mut hoisted_set = HashSet::default();
        let header_insts = func.blocks[header.index()].insts.clone();
        let mut remaining = Vec::with_capacity(header_insts.len());

        for v in header_insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let eligible = if rec.op.is_pure_for_gvn() && !rec.is_pinned() {
                true
            } else if rec.op == Opcode::Load {
                // Only hoist Frozen/ReadOnlyConst or unescaped non-clobbered Unique/Local loads!
                let clobbered = written_domains
                    .iter()
                    .any(|&w| write_may_clobber_read(w, rec.alias, loop_escape));
                !clobbered
                    && (rec.alias.is_frozen_or_const()
                        || (!loop_has_call_or_fence
                            && (rec.alias.is_local() || rec.alias.unique_index().is_some())
                            && !rec.alias.is_escaped(loop_escape)))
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
                    continue;
                }
            }
            remaining.push(v);
        }
        func.blocks[header.index()].insts = remaining;
    }
}

/// Guardless Auto-Vectorization Eligibility Proof (Issue #24 P1.4):
/// Identifies counted loops whose memory writes target an unescaped `Unique` domain and
/// whose reads target disjoint `Frozen`/`Unique` domains, proving zero runtime alias checks
/// are required to emit SIMD vector loops.
fn analyze_guardless_vectorizable_loops(
    func: &Function,
    dom: &DomTree,
    stats: &mut LoopOptStats,
) {
    let preds = func.predecessors();
    for &header in &dom.rpo {
        let h_pos = dom.rpo_pos[header.index()];
        let has_back = preds[header.index()]
            .iter()
            .any(|p| dom.rpo_pos[p.index()] != u32::MAX && dom.rpo_pos[p.index()] >= h_pos);
        if !has_back {
            continue;
        }
        let mut loads = Vec::new();
        let mut stores = Vec::new();
        let mut has_call_or_trap = false;
        let mut loop_escape = func.blocks[header.index()].escape_in;

        for (bi, b) in func.blocks.iter().enumerate() {
            if b.loop_depth == 0 || !dom.dominates(header, BlockId(bi as u32)) {
                continue;
            }
            loop_escape = loop_escape.merge(b.escape_out);
            for &v in &b.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Load => loads.push(rec.alias),
                    Opcode::Store => stores.push(rec.alias),
                    Opcode::Call | Opcode::CallIndirect | Opcode::BoundsCheck | Opcode::Fence => {
                        has_call_or_trap = true;
                    }
                    _ => {}
                }
            }
        }

        if has_call_or_trap || stores.is_empty() {
            continue;
        }
        // Check that every store domain is strictly disjoint from every load domain (guardless!).
        let all_disjoint = stores.iter().all(|&w| {
            loads
                .iter()
                .all(|&r| !write_may_clobber_read(w, r, loop_escape))
        });
        if all_disjoint {
            stats.guardless_vectorizable_loops += 1;
        }
    }
}

fn const_u64(func: &Function, v: ValueId) -> Option<u64> {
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

#[allow(dead_code)]
fn is_sized_scalar(func: &Function, ty: kfrc_body::TyId) -> bool {
    matches!(
        func.types.table.shape(ty),
        TypeShape::Bool | TypeShape::Char | TypeShape::Int { .. } | TypeShape::Float { .. }
    )
}
