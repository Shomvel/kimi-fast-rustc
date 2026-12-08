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
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};

use crate::alias::{AliasDomain, write_may_clobber_read};
use crate::ir::{
    BlockId, ConstData, DomTree, FuncFlags, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, ValueId, decode_binop,
};
use crate::opt::PassEnv;
use crate::opt::forward::{CalleeProvider, NoCallees};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopOptStats {
    pub bounds_checks_eliminated: u32,
    pub licm_hoisted: u32,
    pub loops_rotated: u32,
    pub scalars_promoted: u32,
    pub loops_runrolled: u32,
    pub loops_unrolled: u32,
    pub loops_idiom_lowered: u32,
    pub loops_vectorized: u32,
    pub guardless_vectorizable_loops: u32,
    pub heap_elided_to_stack: u32,
    pub perceus_reuses: u32,
}

/// Run ownership heap elision & Perceus in-place reuse (safe on all functions),
/// plus hot-loop LoopRotate, Semantic BCE, multi-sweep Alias-Domain Body-LICM,
/// 2x tiny self-loop unrolling, and guardless vectorization proof when `func.has_loops`.
pub fn optimize_loops_and_heap(func: &mut Function) -> LoopOptStats {
    optimize_loops_and_heap_with_callees(func, &NoCallees)
}

/// Callee-aware variant of `optimize_loops_and_heap` using interprocedural `fnattr`
/// (`no_write` / `nocapture`) and `PassEnv` per-pass disable/verify hooks.
pub fn optimize_loops_and_heap_with_callees(
    func: &mut Function,
    callees: &dyn CalleeProvider,
) -> LoopOptStats {
    let env = PassEnv::get();
    let flags = func.compute_flags();
    let mut stats = LoopOptStats::default();

    // Always run Perceus in-place reuse & non-escaping heap-to-stack promotion when heap ops exist.
    if flags.has(FuncFlags::HAS_HEAP_OPS) {
        if !env.is_disabled("perceus") {
            run_perceus_heap_reuse(func, &mut stats);
            env.post_pass(func, "perceus");
        }
        if !env.is_disabled("heap2stack") {
            run_heap_to_stack_elision(func, &mut stats);
            env.post_pass(func, "heap2stack");
        }
    }

    if !func.has_loops {
        return stats;
    }

    // Build `DomTree` lazily once and only rebuild when a sub-pass actually mutates the CFG!
    let mut dom = DomTree::build(func);
    let mut dom_dirty = false;

    if !env.is_disabled("rotate") {
        run_loop_rotate(func, &dom, &mut stats);
        if stats.loops_rotated > 0 {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "rotate");
    }

    if dom_dirty {
        dom = DomTree::build(func);
        dom_dirty = false;
    }
    if flags.has(FuncFlags::HAS_BOUNDS_CHECK) && !env.is_disabled("bce") {
        run_semantic_bce(func, &dom, &mut stats);
        env.post_pass(func, "bce");
    }
    if !env.is_disabled("licm") {
        run_alias_licm(func, &dom, callees, &mut stats);
        env.post_pass(func, "licm");
    }
    if !env.is_disabled("promote") {
        run_loop_scalar_promote(func, &dom, callees, &mut stats);
        if stats.scalars_promoted > 0 {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "promote");
    }
    // Second rotation pass after scalar promotion: newly promoted iterator loops
    // (e.g. `slice::Iter` / `ChunksExact`) now have pure header checks and rotate into
    // clean single-block `do-while` loops ready for full/4x unrolling!
    if stats.scalars_promoted > 0 && !env.is_disabled("rotate") {
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_rot = stats.loops_rotated;
        run_loop_rotate(func, &dom, &mut stats);
        if stats.loops_rotated > prev_rot {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "rotate2");
    }
    let mut runrolled_headers: HashSet<BlockId> = HashSet::default();
    if !env.is_disabled("loop_idiom") {
        let prev_id = stats.loops_idiom_lowered;
        run_loop_idiom_recognize(func, &mut stats);
        if stats.loops_idiom_lowered > prev_id {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "loop_idiom");
    }
    if !env.is_disabled("autovec") {
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_v = stats.loops_vectorized;
        run_guardless_simd_autovec(func, &dom, &mut runrolled_headers, &mut stats);
        if stats.loops_vectorized > prev_v {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "autovec");
    }
    if !env.is_disabled("unroll") {
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_u = stats.loops_unrolled;
        run_const_trip_full_unroll(func, &dom, &mut stats);
        if stats.loops_unrolled > prev_u {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "full_unroll");
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_b = stats.loops_unrolled;
        run_bounded_div_loop_unroll(func, &dom, &mut stats);
        if stats.loops_unrolled > prev_b {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "bounded_unroll");
    }
    if !env.is_disabled("runroll") {
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_r = stats.loops_runrolled;
        run_runtime_unroll_4x(func, &dom, &mut runrolled_headers, &mut stats);
        if stats.loops_runrolled > prev_r {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "runroll");
    }
    if !env.is_disabled("unroll") {
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_u = stats.loops_unrolled;
        run_tiny_self_loop_unroll(func, &dom, &runrolled_headers, &mut stats);
        if stats.loops_unrolled > prev_u {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "unroll");
    }
    if dom_dirty {
        dom = DomTree::build(func);
    }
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
    let preds = func.predecessors();
    bce_dfs(func, dom, &preds, BlockId(0), &mut active_lt_guards, stats);
}

fn bce_dfs(
    func: &mut Function,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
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
        bce_dfs(func, dom, preds, child, guards, stats);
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
fn run_alias_licm(
    func: &mut Function,
    dom: &DomTree,
    callees: &dyn CalleeProvider,
    stats: &mut LoopOptStats,
) {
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

        // Collect all blocks belonging to this natural loop (verify every predecessor stays
        // dominated by `header`; skip irreducible loops with secondary entries!).
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds;
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        if !is_natural {
            continue;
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
                    Opcode::Store | Opcode::CopyBytes | Opcode::SimdWide => {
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
                    Opcode::CallIndirect | Opcode::Fence => {
                        loop_has_call_or_fence = true;
                        written_domains.push(AliasDomain::SHARED_UNKNOWN);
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
        if loop_is_read_only {
            let norm_ptr = |f: &Function, mut p: ValueId, mut off: u32| -> (ValueId, u32) {
                for _ in 0..6 {
                    if !p.is_valid() || p.index() >= f.insts.len() {
                        break;
                    }
                    let pr = f.inst(p);
                    match pr.op {
                        Opcode::Copy => p = ValueId(pr.a),
                        Opcode::Cast
                            if crate::ir::decode_cast(pr.aux) == kfrc_body::CastKind::PtrToPtr =>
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
            for &db in &dom.rpo {
                if !dom.dominates(db, preheader) {
                    continue;
                }
                for &v in &func.blocks[db.index()].insts {
                    let r = func.inst(v);
                    if !r.is_dead() && r.op == Opcode::Load {
                        if let Some(sz) = func.types.size_align(func.ty(v)).map(|sa| sa.size) {
                            let (bp, bo) = norm_ptr(func, ValueId(r.a), r.aux);
                            dom_deref_loads.insert((bp, bo, sz));
                        }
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
                if !p.is_valid() || p.index() >= f.insts.len() {
                    break;
                }
                let pr = f.inst(p);
                match pr.op {
                    Opcode::Copy => p = ValueId(pr.a),
                    Opcode::Cast
                        if crate::ir::decode_cast(pr.aux) == kfrc_body::CastKind::PtrToPtr =>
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

                for v in lb_insts {
                    let rec = func.inst(v);
                    if rec.is_dead() {
                        continue;
                    }
                    let may_trap_pure = rec.op == Opcode::BinOp
                        && matches!(decode_binop(rec.aux), BinaryOp::Div | BinaryOp::Rem);
                    let eligible = if rec.op.is_pure_for_gvn() && !rec.is_pinned() {
                        !may_trap_pure || (is_header && preheader_is_uncond)
                    } else if rec.op == Opcode::Load
                        && ((is_header && preheader_is_uncond)
                            || load_is_proven_deref_safe(func, v)
                            || (loop_is_read_only && load_dom_deref(func, v)))
                    {
                        // Hoist Frozen/ReadOnlyConst, unescaped non-clobbered Unique/Local,
                        // or ANY loop-invariant Load inside a strictly read-only call-free loop!
                        if loop_is_read_only {
                            true
                        } else {
                            let clobbered = written_domains
                                .iter()
                                .any(|&w| write_may_clobber_read(w, rec.alias, loop_escape));
                            !clobbered
                                && (rec.alias.is_frozen_or_const()
                                    || (!loop_has_call_or_fence
                                        && (rec.alias.is_local()
                                            || rec.alias.unique_index().is_some())
                                        && !rec.alias.is_escaped(loop_escape)))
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
fn run_loop_rotate(func: &mut Function, dom: &DomTree, stats: &mut LoopOptStats) {
    if func.blocks.len() > 160 {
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
        // Collect natural loop blocks (verify every member is dominated by `header` so
        // irreducible loops with secondary entries never pull outside blocks into `loop_blocks`!).
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = vec![latch];
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        if !is_natural {
            continue;
        }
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
        // Eliminate trivial loop-invariant `Copy`s sitting in `header` (typically left over
        // from redundant `BlockParam` folding) before checking clonability / SSA safety!
        let h_params = func.blocks[header.index()].params.clone();
        let h_param_set_init: HashSet<ValueId> = h_params.iter().copied().collect();
        let header_inst_set_init: HashSet<ValueId> =
            func.blocks[header.index()].insts.iter().copied().collect();
        let mut copy_subst: HashMap<ValueId, ValueId> = HashMap::default();
        for &v in &func.blocks[header.index()].insts {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::Copy {
                let mut src = ValueId(r.a);
                while let Some(&s2) = copy_subst.get(&src) {
                    src = s2;
                }
                if !h_param_set_init.contains(&src)
                    && !header_inst_set_init.contains(&src)
                    && func.ty(v) == func.ty(src)
                {
                    copy_subst.insert(v, src);
                }
            }
        }
        if !copy_subst.is_empty() {
            for bi in 0..func.blocks.len() {
                remap_block_operands(func, BlockId(bi as u32), &copy_subst);
            }
            for &v in copy_subst.keys() {
                func.insts[v.index()].mark_dead();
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
        // 1) No `header_live` instruction is used outside `header` (except in `exit_edge.args`).
        // 2) If any `h_params` are used outside `loop_blocks`, lift them into `exit_edge.block`
        //    `BlockParam`s (LCSSA) whenever `exit_edge.block` has `header` as sole predecessor!
        let h_inst_set: HashSet<ValueId> = header_live.iter().copied().collect();
        let h_param_set: HashSet<ValueId> = h_params.iter().copied().collect();
        let exit_sole_pred_is_header = preds[exit_edge.block.index()]
            .iter()
            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
            .all(|&p| p == header);
        let mut ssa_safe = true;
        let mut lcssa_hps: Vec<ValueId> = Vec::new();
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
                    ssa_safe = false;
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
            if !ssa_safe {
                break;
            }
        }
        if !ssa_safe {
            continue;
        }
        let mut exit_edge = exit_edge;
        if !lcssa_hps.is_empty() {
            let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
            let mut new_exit_args = func.edge_arg_slice(exit_edge.args).to_vec();
            for &hp in &lcssa_hps {
                let ep = func.add_block_param(exit_edge.block, func.ty(hp));
                func.facts[ep.index()] = func.fact(hp);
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
        // 1. Add cloned block parameters to `body` corresponding to `h_params` and rewrite all uses
        //    of `h_params` inside `loop_blocks \ {header}` to `new_body_params`.
        let mut param_remap: HashMap<ValueId, ValueId> = HashMap::default();
        let mut new_body_params = Vec::with_capacity(h_params.len());
        for &hp in &h_params {
            let ty = func.ty(hp);
            let nbp = func.add_block_param(body, ty);
            func.facts[nbp.index()] = func.fact(hp);
            func.insts[nbp.index()].alias = func.inst(hp).alias;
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
        let entry_body_args = func.push_edge_args(&h_params);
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
        let latch_body_args = func.push_edge_args(&back_args_remapped);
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

/// Lightweight 2x Self-Loop Unrolling (Pillar 4B):
/// For tiny call-free single-block `do-while` self-loops (`<= 28` live insts), unroll 2x
/// (`bb -> bb2 -> bb`) preserving exact per-iteration exit checks. Halves back-edge branch
/// frequency and exposes cross-iteration forwarding & x86-64 ILP!
fn run_tiny_self_loop_unroll(
    func: &mut Function,
    dom: &DomTree,
    skip_headers: &HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 80 {
        return;
    }
    let candidates: Vec<BlockId> = dom.rpo.clone();
    for bb in candidates {
        if bb == BlockId(0) || func.blocks[bb.index()].is_cold || skip_headers.contains(&bb) {
            continue;
        }
        let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let (back_t, exit_t, back_is_then) = if then_t.block == bb && else_t.block != bb {
            (then_t, else_t, true)
        } else if else_t.block == bb && then_t.block != bb {
            (else_t, then_t, false)
        } else {
            continue;
        };
        let live_insts: Vec<ValueId> = func.blocks[bb.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        if live_insts.is_empty() || live_insts.len() > 28 {
            continue;
        }
        let all_unrollable = live_insts.iter().all(|&v| {
            !matches!(
                func.inst(v).op,
                Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::Fence
                    | Opcode::SlotAddr
                    | Opcode::CopyBytes
                    | Opcode::SimdWide
            )
        });
        if !all_unrollable {
            continue;
        }
        let params = func.blocks[bb.index()].params.clone();
        let back_args = func.edge_arg_slice(back_t.args).to_vec();
        if back_args.len() != params.len() {
            continue;
        }

        // Verify no value defined in `bb` (param or inst) is referenced directly in any other block.
        let mut bb_defs: HashSet<ValueId> = HashSet::default();
        for &p in &params {
            bb_defs.insert(p);
        }
        for &iv in &live_insts {
            bb_defs.insert(iv);
        }
        let mut escapes_dom = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            let ob = BlockId(bi as u32);
            if ob == bb {
                continue;
            }
            for &iv in &blk.insts {
                if func.inst(iv).is_dead() {
                    continue;
                }
                func.for_each_operand(iv, |op| {
                    if bb_defs.contains(&op) {
                        escapes_dom = true;
                    }
                });
            }
            check_term_operands(func, ob, |op| {
                if bb_defs.contains(&op) {
                    escapes_dom = true;
                }
            });
            if escapes_dom {
                break;
            }
        }
        if escapes_dom {
            continue;
        }

        // Clone `bb` into `bb2` with ZERO block parameters on `bb2` (`bb` is `bb2`'s sole
        // predecessor, so mapping `params[i] -> back_args[i]` directly eliminates ALL
        // cross-iteration `ParallelCopy` overhead between iter 1 and iter 2!).
        let bb2 = func.new_block();
        func.blocks[bb2.index()].loop_depth = func.blocks[bb.index()].loop_depth;
        func.blocks[bb2.index()].is_cold = false;
        let mut map2: HashMap<ValueId, ValueId> = HashMap::default();
        for (&p, &ba) in params.iter().zip(&back_args) {
            map2.insert(p, ba);
        }
        for &iv in &live_insts {
            let cloned = clone_inst_into_block(func, bb2, iv, &map2);
            map2.insert(iv, cloned);
        }
        let cond2 = *map2.get(&cond).unwrap_or(&cond);
        let back_args2: Vec<ValueId> = back_args
            .iter()
            .map(|&a| *map2.get(&a).unwrap_or(&a))
            .collect();
        let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
        let exit_args2 = if exit_args_orig.is_empty() {
            RangeU32::EMPTY
        } else {
            let mapped: Vec<ValueId> = exit_args_orig
                .iter()
                .map(|&a| *map2.get(&a).unwrap_or(&a))
                .collect();
            func.push_edge_args(&mapped)
        };
        let bb2_back = JumpTarget {
            block: bb,
            args: func.push_edge_args(&back_args2),
        };
        let bb2_exit = JumpTarget {
            block: exit_t.block,
            args: exit_args2,
        };
        func.blocks[bb2.index()].term = if back_is_then {
            Terminator::Branch {
                cond: cond2,
                then_target: bb2_back,
                else_target: bb2_exit,
            }
        } else {
            Terminator::Branch {
                cond: cond2,
                then_target: bb2_exit,
                else_target: bb2_back,
            }
        };
        let bb_to_bb2 = JumpTarget {
            block: bb2,
            args: RangeU32::EMPTY,
        };
        func.blocks[bb.index()].term = if back_is_then {
            Terminator::Branch {
                cond,
                then_target: bb_to_bb2,
                else_target: exit_t,
            }
        } else {
            Terminator::Branch {
                cond,
                then_target: exit_t,
                else_target: bb_to_bb2,
            }
        };
        stats.loops_unrolled += 1;
    }
}

fn check_term_operands(func: &Function, bb: BlockId, mut f: impl FnMut(ValueId)) {
    match &func.blocks[bb.index()].term {
        Terminator::Goto(t) => {
            for &a in func.edge_arg_slice(t.args) {
                f(a);
            }
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            f(*cond);
            for &a in func.edge_arg_slice(then_target.args) {
                f(a);
            }
            for &a in func.edge_arg_slice(else_target.args) {
                f(a);
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            f(*discriminant);
            for &(_, t) in cases {
                for &a in func.edge_arg_slice(t.args) {
                    f(a);
                }
            }
            for &a in func.edge_arg_slice(otherwise.args) {
                f(a);
            }
        }
        Terminator::Return(Some(rv)) => f(*rv),
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
}

fn remap_block_operands(func: &mut Function, bb: BlockId, map: &HashMap<ValueId, ValueId>) {
    let sub = |raw: u32| -> u32 {
        map.get(&ValueId(raw)).map_or(raw, |nv| nv.0)
    };
    let insts = func.blocks[bb.index()].insts.clone();
    for v in insts {
        let rec = func.insts[v.index()];
        if rec.is_dead() {
            continue;
        }
        if rec.op.uses_extra_slice() {
            let start = rec.a as usize;
            let end = start + rec.b as usize;
            for slot in &mut func.extra[start..end] {
                *slot = sub(*slot);
            }
        } else {
            let r = &mut func.insts[v.index()];
            match r.op {
                Opcode::Select => {
                    r.aux = sub(r.aux);
                    r.a = sub(r.a);
                    r.b = sub(r.b);
                }
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::UpdateField
                | Opcode::MakeSlice
                | Opcode::PackWords
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::HeapAlloc
                | Opcode::HeapFree => {
                    r.a = sub(r.a);
                    r.b = sub(r.b);
                }
                Opcode::Copy
                | Opcode::Opaque
                | Opcode::Cast
                | Opcode::UnaryOp
                | Opcode::Field
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::SlicePtr
                | Opcode::SliceLen
                | Opcode::FieldAddr
                | Opcode::Load
                | Opcode::ExtractWord
                | Opcode::Assume
                | Opcode::Escape => {
                    r.a = sub(r.a);
                }
                _ => {}
            }
        }
    }
    let remap_range = |func: &mut Function, range: RangeU32| {
        let start = range.start as usize;
        let end = start + range.len as usize;
        for slot in &mut func.edge_args[start..end] {
            if let Some(&nv) = map.get(slot) {
                *slot = nv;
            }
        }
    };
    let term = func.blocks[bb.index()].term.clone();
    match term {
        Terminator::Goto(t) => remap_range(func, t.args),
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if let Some(&nc) = map.get(&cond)
                && let Terminator::Branch { cond: c_mut, .. } =
                    &mut func.blocks[bb.index()].term
            {
                *c_mut = nc;
            }
            remap_range(func, then_target.args);
            remap_range(func, else_target.args);
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            if let Some(&nd) = map.get(&discriminant)
                && let Terminator::Switch {
                    discriminant: d_mut,
                    ..
                } = &mut func.blocks[bb.index()].term
            {
                *d_mut = nd;
            }
            for &(_, t) in &cases {
                remap_range(func, t.args);
            }
            remap_range(func, otherwise.args);
        }
        Terminator::Return(Some(rv)) => {
            if let Some(&nrv) = map.get(&rv) {
                func.blocks[bb.index()].term = Terminator::Return(Some(nrv));
            }
        }
        _ => {}
    }
}

fn clone_inst_into_block(
    func: &mut Function,
    dst_bb: BlockId,
    src_v: ValueId,
    map: &HashMap<ValueId, ValueId>,
) -> ValueId {
    let sub = |raw: u32| -> u32 {
        map.get(&ValueId(raw)).map_or(raw, |nv| nv.0)
    };
    let mut rec = func.inst(src_v);
    rec.flags &= !crate::ir::inst_flags::DEAD;
    let ty = func.ty(src_v);
    let fact = func.fact(src_v);
    if rec.op.uses_extra_slice() {
        let mapped: Vec<u32> = func
            .extra_slice(rec.a, rec.b)
            .iter()
            .map(|&raw| sub(raw))
            .collect();
        let (s, l) = func.push_extra(&mapped);
        rec.a = s;
        rec.b = l;
    } else {
        match rec.op {
            Opcode::Select => {
                rec.aux = sub(rec.aux);
                rec.a = sub(rec.a);
                rec.b = sub(rec.b);
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::PackWords
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::HeapFree => {
                rec.a = sub(rec.a);
                rec.b = sub(rec.b);
            }
            Opcode::Copy
            | Opcode::Opaque
            | Opcode::Cast
            | Opcode::UnaryOp
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::VariantPayload
            | Opcode::SlicePtr
            | Opcode::SliceLen
            | Opcode::FieldAddr
            | Opcode::Load
            | Opcode::ExtractWord
            | Opcode::Assume
            | Opcode::Escape => {
                rec.a = sub(rec.a);
            }
            _ => {}
        }
    }
    // Fold chained `FieldAddr` offsets into `FieldAddr`/`Load`/`Store` when unrolling
    // pointer-IV loops (`p1 = p0 + 1; load(p1)` -> `load.+1(p0)`), eliminating N-1 `leaq`s!
    if matches!(rec.op, Opcode::FieldAddr | Opcode::Load | Opcode::Store) {
        let mut cur_ptr = ValueId(rec.a);
        let mut extra_off = rec.aux;
        let mut folded = false;
        for _ in 0..4 {
            let mut peeled = cur_ptr;
            for _ in 0..4 {
                let pr = func.inst(peeled);
                if pr.op == Opcode::Copy
                    || (pr.op == Opcode::Cast
                        && matches!(
                            crate::ir::decode_cast(pr.aux),
                            kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                        ))
                {
                    peeled = ValueId(pr.a);
                } else {
                    break;
                }
            }
            let pr = func.inst(peeled);
            if pr.op == Opcode::FieldAddr
                && let Some(sum) = extra_off.checked_add(pr.aux)
                && sum <= i32::MAX as u32
            {
                cur_ptr = ValueId(pr.a);
                extra_off = sum;
                folded = true;
            } else {
                break;
            }
        }
        if folded {
            rec.a = cur_ptr.0;
            rec.aux = extra_off;
        }
    }
    func.append_inst(dst_bb, rec, ty, fact)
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

/// Wave E4.1: Guardless SSE2 128-bit Loop Auto-Vectorization (`psadbw` byte-sum reductions
/// and guardless `Unique`/`Frozen` contiguous elementwise maps).
///
/// Transforms hot single-block `do-while` loops into a 16-byte/iter `Opcode::Simd128` vector
/// loop with a dedicated `Goto` preheader (so `LoopXmmPlan` automatically pins vector
/// accumulators & splats in `xmm8..=xmm15`!) and falls through to the original scalar tail
/// loop for the remaining `< lanes` elements. Zero runtime alias guards are emitted because
/// Rust's `AliasDomain` (`Unique` vs `Frozen`/`Unique`) proves strict disjointness statically.
fn run_guardless_simd_autovec(
    func: &mut Function,
    _initial_dom: &DomTree,
    vectorized_headers: &mut HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 100 {
        return;
    }
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = func.types.intern(
        TypeShape::Bool,
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    // 16-byte SIMD vector type (non-`u128` so `legalize_i128` never splits `LoadXmm128`/`StoreXmm128`!).
    let vec16_ty = func.types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 16,
        },
        Some(kfrc_body::SizeAlign { size: 16, align: 1 }),
    );

    for _pass in 0..4 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut vec_any = false;
        let candidates: Vec<BlockId> = dom.rpo.clone();

        for bb in candidates {
            if bb == BlockId(0)
                || vectorized_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
            {
                continue;
            }
            let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => (cond, then_target, else_target),
                _ => continue,
            };
            let (back_t, exit_t, back_is_then) = if then_t.block == bb && else_t.block != bb {
                (then_t, else_t, true)
            } else if else_t.block == bb && then_t.block != bb {
                (else_t, then_t, false)
            } else {
                continue;
            };

            let outside_preds: Vec<BlockId> = preds[bb.index()]
                .iter()
                .copied()
                .filter(|&p| p != bb && dom.rpo_pos[p.index()] != u32::MAX)
                .collect();
            if outside_preds.len() != 1 {
                continue;
            }
            let preheader = outside_preds[0];
            let pre_init_args = match func.blocks[preheader.index()].term {
                Terminator::Goto(t) if t.block == bb => func.edge_arg_slice(t.args).to_vec(),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if then_target.block == bb && else_target.block != bb => {
                    func.edge_arg_slice(then_target.args).to_vec()
                }
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if else_target.block == bb && then_target.block != bb => {
                    func.edge_arg_slice(else_target.args).to_vec()
                }
                _ => continue,
            };

            let live_insts: Vec<ValueId> = func.blocks[bb.index()]
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if live_insts.is_empty() || live_insts.len() > 20 {
                continue;
            }
            let has_forbidden = live_insts.iter().any(|&v| {
                matches!(
                    func.inst(v).op,
                    Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::HeapAlloc
                        | Opcode::HeapFree
                        | Opcode::Fence
                        | Opcode::SlotAddr
                        | Opcode::CopyBytes
                        | Opcode::Simd128
                        | Opcode::SimdWide
                        | Opcode::BoundsCheck
                )
            });
            if has_forbidden {
                continue;
            }

            let params = func.blocks[bb.index()].params.clone();
            let back_args = func.edge_arg_slice(back_t.args).to_vec();
            if back_args.len() != params.len()
                || pre_init_args.len() != params.len()
                || params.is_empty()
                || params.len() > 2
            {
                continue;
            }

            let mut bb_defs: HashSet<ValueId> = HashSet::default();
            for &p in &params {
                bb_defs.insert(p);
            }
            for &iv in &live_insts {
                bb_defs.insert(iv);
            }

            // Collect LCSSA live-outs (must all be dominated by single-pred `exit_t.block`).
            let mut live_out_order: Vec<ValueId> = Vec::new();
            let mut live_out_seen: HashSet<ValueId> = HashSet::default();
            let mut escapes_non_exit = false;
            let exit_sole_pred_is_bb = preds[exit_t.block.index()]
                .iter()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .all(|&p| p == bb);
            for (bi, blk) in func.blocks.iter().enumerate() {
                let ob = BlockId(bi as u32);
                if ob == bb || bi >= dom.rpo_pos.len() || dom.rpo_pos[bi] == u32::MAX {
                    continue;
                }
                let ob_dom_by_exit = exit_sole_pred_is_bb && dom.dominates(exit_t.block, ob);
                let mut record_use = |op: ValueId| {
                    if bb_defs.contains(&op) {
                        if !ob_dom_by_exit {
                            escapes_non_exit = true;
                        } else if live_out_seen.insert(op) {
                            live_out_order.push(op);
                        }
                    }
                };
                for &iv in &blk.insts {
                    if func.inst(iv).is_dead() {
                        continue;
                    }
                    func.for_each_operand(iv, &mut record_use);
                }
                check_term_operands(func, ob, &mut record_use);
                if escapes_non_exit {
                    break;
                }
            }
            if escapes_non_exit {
                continue;
            }

            // Match counted/pointer induction (`iv_next = iv + 1`, `iv_next < limit` / `!= limit` / `== limit`).
            let crec = func.inst(cond);
            if crec.op != Opcode::BinOp || crec.is_signed() {
                continue;
            }
            let cmp_op = decode_binop(crec.aux);
            let valid_cmp = (back_is_then && matches!(cmp_op, BinaryOp::Lt | BinaryOp::Ne))
                || (!back_is_then && cmp_op == BinaryOp::Eq);
            if !valid_cmp {
                continue;
            }
            let is_8b_addr_or_u64 = |ty: kfrc_body::TyId| -> bool {
                func.scalar_int_info(ty) == Some((64, false))
                    || (func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                        && !matches!(func.types.shape(ty), TypeShape::Float { .. }))
            };
            let try_pair = |cand_next: ValueId, cand_lim: ValueId| -> Option<(usize, ValueId, u64)> {
                if bb_defs.contains(&cand_lim) {
                    return None;
                }
                if !is_8b_addr_or_u64(func.ty(cand_next)) || !is_8b_addr_or_u64(func.ty(cand_lim)) {
                    return None;
                }
                let p_next = peel_ptr_copy(func, cand_next);
                let iv_idx = back_args
                    .iter()
                    .position(|&a| peel_ptr_copy(func, a) == p_next)?;
                let step = match_iv_step(func, cand_next, params[iv_idx])?;
                if step != 1 {
                    return None;
                }
                Some((iv_idx, cand_lim, step))
            };
            let matched = try_pair(ValueId(crec.a), ValueId(crec.b)).or_else(|| {
                if matches!(cmp_op, BinaryOp::Eq | BinaryOp::Ne) {
                    try_pair(ValueId(crec.b), ValueId(crec.a))
                } else {
                    None
                }
            });
            let Some((iv_idx, limit, _step)) = matched else {
                continue;
            };
            let iv_param = params[iv_idx];
            let iv_next_v = back_args[iv_idx];

            // Helper: classify address as either direct `iv_param` (pointer-stepping) or
            // `IndexAddr(inv_base, iv_param, stride)` with constant offset 0.
            enum AddrForm {
                PtrStepping,
                Indexed { base: ValueId },
            }
            let match_elem_addr = |addr_v: ValueId, off: u32, expected_stride: u32| -> Option<AddrForm> {
                if off != 0 {
                    return None;
                }
                let p = peel_ptr_copy(func, addr_v);
                if p == iv_param && expected_stride == 1 {
                    return Some(AddrForm::PtrStepping);
                }
                let r = func.inst(p);
                if r.op == Opcode::IndexAddr
                    && r.aux == expected_stride
                    && peel_ptr_copy(func, ValueId(r.b)) == iv_param
                    && !bb_defs.contains(&ValueId(r.a))
                {
                    return Some(AddrForm::Indexed {
                        base: ValueId(r.a),
                    });
                }
                None
            };

            let loads: Vec<ValueId> = live_insts
                .iter()
                .copied()
                .filter(|&v| func.inst(v).op == Opcode::Load)
                .collect();
            let stores: Vec<ValueId> = live_insts
                .iter()
                .copied()
                .filter(|&v| func.inst(v).op == Opcode::Store)
                .collect();

            // Helper to emit `(u64)v` cast only when `v` isn't already `u64`.
            let as_u64 = |func: &mut Function, dst_bb: BlockId, v: ValueId| -> ValueId {
                if func.scalar_int_info(func.ty(v)) == Some((64, false)) {
                    v
                } else {
                    func.append_inst(
                        dst_bb,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            v.0,
                            0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                }
            };

            // =================================================================
            // Pattern 1: Contiguous `u8` Byte-Sum Reduction (`psadbw` + `paddq`)
            // =================================================================
            if stores.is_empty() && loads.len() == 1 && params.len() == 2 {
                let acc_idx = 1 - iv_idx;
                let acc_param = params[acc_idx];
                let acc_next = back_args[acc_idx];
                let ld_v = loads[0];
                let ld_rec = func.inst(ld_v);
                let is_u8_load = func.scalar_int_info(func.ty(ld_v)) == Some((8, false));
                let is_64b_acc = func
                    .scalar_int_info(func.ty(acc_param))
                    .is_some_and(|(b, _)| b == 64);
                let addr_form = match_elem_addr(ValueId(ld_rec.a), ld_rec.aux, 1);

                // Verify `acc_next = Add(acc_param, zext_u8_to_64(ld_v))`!
                let acc_rec = func.inst(peel_ptr_copy(func, acc_next));
                let matches_u8_zext = |cand: ValueId| -> bool {
                    let c = peel_ptr_copy(func, cand);
                    let r = func.inst(c);
                    r.op == Opcode::Cast
                        && crate::ir::decode_cast(r.aux) == kfrc_body::CastKind::IntToInt
                        && peel_ptr_copy(func, ValueId(r.a)) == ld_v
                };
                let is_byte_sum = is_u8_load
                    && is_64b_acc
                    && addr_form.is_some()
                    && acc_rec.op == Opcode::BinOp
                    && matches!(
                        decode_binop(acc_rec.aux),
                        BinaryOp::Add | BinaryOp::AddUnchecked
                    )
                    && ((peel_ptr_copy(func, ValueId(acc_rec.a)) == acc_param
                        && matches_u8_zext(ValueId(acc_rec.b)))
                        || (peel_ptr_copy(func, ValueId(acc_rec.b)) == acc_param
                            && matches_u8_zext(ValueId(acc_rec.a))));

                // Verify exit args / live-outs ONLY depend on `acc_next`, `iv_next`, or loop-invariants!
                let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
                let exit_ok = exit_args_orig
                    .iter()
                    .chain(live_out_order.iter())
                    .all(|&v| !bb_defs.contains(&v) || v == acc_next || v == iv_next_v);

                if is_byte_sum && exit_ok {
                    let addr_form = addr_form.unwrap();
                    let load_alias = ld_rec.alias;
                    let iv_ty = func.ty(iv_param);
                    let acc_ty = func.ty(acc_param);

                    // Lift LCSSA live-outs onto `exit_t.block` if needed.
                    let mut exit_t = exit_t;
                    if !live_out_order.is_empty() {
                        let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
                        let mut new_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
                        for &lv in &live_out_order {
                            let ep = func.add_block_param(exit_t.block, func.ty(lv));
                            lcssa_map.insert(lv, ep);
                            new_exit_args.push(lv);
                        }
                        exit_t.args = func.push_edge_args(&new_exit_args);
                        func.blocks[bb.index()].term = if back_is_then {
                            Terminator::Branch {
                                cond,
                                then_target: back_t,
                                else_target: exit_t,
                            }
                        } else {
                            Terminator::Branch {
                                cond,
                                then_target: exit_t,
                                else_target: back_t,
                            }
                        };
                        for bi in 0..func.blocks.len() {
                            let ob = BlockId(bi as u32);
                            if ob != bb {
                                remap_block_operands(func, ob, &lcssa_map);
                            }
                        }
                    }

                    // Build `vec_pre_bb` (dedicated `Goto` preheader so `LoopXmmPlan` pins `v_acc` + `zero_v`!),
                    // `vec_bb` (16B `LoadXmm128` + `PsadBw` + `Add64`), and `vec_exit_bb`.
                    let vec_pre_bb = func.new_block();
                    let vec_bb = func.new_block();
                    let vec_exit_bb = func.new_block();
                    let outer_depth = func.blocks[bb.index()].loop_depth.saturating_sub(1);
                    func.blocks[vec_pre_bb.index()].loop_depth = outer_depth;
                    func.blocks[vec_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
                    func.blocks[vec_exit_bb.index()].loop_depth = outer_depth;

                    let iv0 = pre_init_args[iv_idx];
                    let acc0 = pre_init_args[acc_idx];

                    // `vec_pre_bb`: build `zero_v = Simd128(Splat64, 0)` and jump to `vec_bb(iv0, zero_v)`.
                    let zcid = func.add_const(ConstData::Scalar(0));
                    let zero_s = func.append_inst(
                        vec_pre_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, zcid.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(0),
                    );
                    let (zs, zl) = func.push_extra(&[zero_s.0]);
                    let zero_v = func.append_inst(
                        vec_pre_bb,
                        InstRec::new(
                            Opcode::Simd128,
                            AliasDomain::NONE,
                            crate::ir::encode_simd128(kfrc_body::Simd128Op::Splat64),
                            zs,
                            zl,
                        ),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let vpre_args = func.push_edge_args(&[iv0, zero_v]);
                    func.blocks[vec_pre_bb.index()].term = Terminator::Goto(JumpTarget {
                        block: vec_bb,
                        args: vpre_args,
                    });

                    // `vec_bb(v_iv, v_acc)`:
                    let v_iv = func.add_block_param(vec_bb, iv_ty);
                    let v_acc = func.add_block_param(vec_bb, vec16_ty);
                    let load_ptr = match addr_form {
                        AddrForm::PtrStepping => v_iv,
                        AddrForm::Indexed { base } => func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, base.0, v_iv.0),
                            func.ty(ValueId(ld_rec.a)),
                            ValueFact::Unknown,
                        ),
                    };
                    let chunk = func.append_inst(
                        vec_bb,
                        InstRec::new(Opcode::Load, load_alias, 0, load_ptr.0, 0),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let (ps, pl) = func.push_extra(&[chunk.0, zero_v.0]);
                    let psad = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::Simd128,
                            AliasDomain::NONE,
                            crate::ir::encode_simd128(kfrc_body::Simd128Op::PsadBw),
                            ps,
                            pl,
                        ),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let (as_, al) = func.push_extra(&[v_acc.0, psad.0]);
                    let v_acc_next = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::Simd128,
                            AliasDomain::NONE,
                            crate::ir::encode_simd128(kfrc_body::Simd128Op::Add64),
                            as_,
                            al,
                        ),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let v_iv_next = match addr_form {
                        AddrForm::PtrStepping => func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 16, v_iv.0, 0),
                            iv_ty,
                            ValueFact::Unknown,
                        ),
                        AddrForm::Indexed { .. } => {
                            let c16 = func.add_const(ConstData::Scalar(16));
                            let c16v = func.append_inst(
                                vec_bb,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0),
                                iv_ty,
                                ValueFact::Const(16),
                            );
                            func.append_inst(
                                vec_bb,
                                InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    crate::ir::encode_binop(BinaryOp::Add),
                                    v_iv.0,
                                    c16v.0,
                                ),
                                iv_ty,
                                ValueFact::Unknown,
                            )
                        }
                    };
                    let lim_u64_v = as_u64(func, vec_bb, limit);
                    let iv_next_u64_v = as_u64(func, vec_bb, v_iv_next);
                    let rem_v = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Sub),
                            lim_u64_v.0,
                            iv_next_u64_v.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    );
                    let c16_id = func.add_const(ConstData::Scalar(16));
                    let c16_cmp = func.append_inst(
                        vec_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(16),
                    );
                    let again16 = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Ge),
                            rem_v.0,
                            c16_cmp.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let vback_args = func.push_edge_args(&[v_iv_next, v_acc_next]);
                    let vexit_args = func.push_edge_args(&[v_iv_next, v_acc_next]);
                    func.blocks[vec_bb.index()].term = Terminator::Branch {
                        cond: again16,
                        then_target: JumpTarget {
                            block: vec_bb,
                            args: vback_args,
                        },
                        else_target: JumpTarget {
                            block: vec_exit_bb,
                            args: vexit_args,
                        },
                    };

                    // `vec_exit_bb(fin_iv, fin_vacc)`: horizontal sum + tail check.
                    let fin_iv = func.add_block_param(vec_exit_bb, iv_ty);
                    let fin_vacc = func.add_block_param(vec_exit_bb, vec16_ty);
                    let lo64 = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, fin_vacc.0, 0),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let hi64 = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, fin_vacc.0, 0),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let hsum = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Add),
                            lo64.0,
                            hi64.0,
                        ),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let acc_after = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Add),
                            acc0.0,
                            hsum.0,
                        ),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let fin_iv_u64 = as_u64(func, vec_exit_bb, fin_iv);
                    let lim_u64_ex = as_u64(func, vec_exit_bb, limit);
                    let need_tail = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Lt),
                            fin_iv_u64.0,
                            lim_u64_ex.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let mut tail_in = vec![ValueId::NONE; 2];
                    tail_in[iv_idx] = fin_iv;
                    tail_in[acc_idx] = acc_after;
                    let tail_args = func.push_edge_args(&tail_in);
                    let exit_args_now = func.edge_arg_slice(exit_t.args).to_vec();
                    let vec_exit_mapped = if exit_args_now.is_empty() {
                        RangeU32::EMPTY
                    } else {
                        let mapped: Vec<ValueId> = exit_args_now
                            .iter()
                            .map(|&a| {
                                if a == acc_next {
                                    acc_after
                                } else if a == iv_next_v {
                                    fin_iv
                                } else {
                                    a
                                }
                            })
                            .collect();
                        func.push_edge_args(&mapped)
                    };
                    func.blocks[vec_exit_bb.index()].term = Terminator::Branch {
                        cond: need_tail,
                        then_target: JumpTarget {
                            block: bb,
                            args: tail_args,
                        },
                        else_target: JumpTarget {
                            block: exit_t.block,
                            args: vec_exit_mapped,
                        },
                    };

                    // Patch `preheader` -> `guard_bb`: `if iv0 < limit && (limit - iv0) >= 16 { goto vec_pre_bb } else { goto bb(init) }`.
                    let guard_bb = match func.blocks[preheader.index()].term {
                        Terminator::Goto(_) => preheader,
                        Terminator::Branch {
                            cond: pcond,
                            then_target,
                            else_target,
                        } => {
                            let g = func.new_block();
                            func.blocks[g.index()].loop_depth =
                                func.blocks[preheader.index()].loop_depth;
                            let gt = JumpTarget {
                                block: g,
                                args: RangeU32::EMPTY,
                            };
                            func.blocks[preheader.index()].term = if then_target.block == bb {
                                Terminator::Branch {
                                    cond: pcond,
                                    then_target: gt,
                                    else_target,
                                }
                            } else {
                                Terminator::Branch {
                                    cond: pcond,
                                    then_target,
                                    else_target: gt,
                                }
                            };
                            g
                        }
                        _ => unreachable!(),
                    };
                    let iv0_u64 = as_u64(func, guard_bb, iv0);
                    let lim_u64_g = as_u64(func, guard_bb, limit);
                    let c16_g = func.append_inst(
                        guard_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(16),
                    );
                    let lt0 = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Lt),
                            iv0_u64.0,
                            lim_u64_g.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let diff0 = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Sub),
                            lim_u64_g.0,
                            iv0_u64.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    );
                    let ge16 = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::Ge),
                            diff0.0,
                            c16_g.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let enter_vec = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            crate::ir::encode_binop(BinaryOp::BitAnd),
                            lt0.0,
                            ge16.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let scalar_init_args = func.push_edge_args(&pre_init_args);
                    func.blocks[guard_bb.index()].term = Terminator::Branch {
                        cond: enter_vec,
                        then_target: JumpTarget {
                            block: vec_pre_bb,
                            args: RangeU32::EMPTY,
                        },
                        else_target: JumpTarget {
                            block: bb,
                            args: scalar_init_args,
                        },
                    };

                    vectorized_headers.insert(bb);
                    vectorized_headers.insert(vec_bb);
                    stats.loops_vectorized += 1;
                    stats.guardless_vectorizable_loops += 1;
                    vec_any = true;
                    break;
                }
            }

            // =================================================================
            // Pattern 2: Guardless Contiguous Elementwise Map
            // `dst[i] = src[i] op k` OR `dst[i] = a[i] op b[i]` (`u8`/`u32`/`u64`)
            // =================================================================
            if stores.len() == 1
                && (loads.len() == 1 || loads.len() == 2)
                && params.len() == 1
                && live_out_order.is_empty()
                && func.edge_arg_slice(exit_t.args).is_empty()
            {
                let st_v = stores[0];
                let st_rec = func.inst(st_v);
                let dst_alias = st_rec.alias;
                let loop_escape = func.blocks[bb.index()].escape_in.merge(func.blocks[bb.index()].escape_out);
                let elem_bytes = crate::summary::mem_access_bytes(func, func.ty(ValueId(st_rec.b)));
                if !matches!(elem_bytes, 1 | 4 | 8) {
                    continue;
                }
                // Guardless Alias Proof: `dst_alias` must be strictly disjoint from EVERY load domain!
                let all_disjoint = loads.iter().all(|&lv| {
                    let lr = func.inst(lv);
                    !write_may_clobber_read(dst_alias, lr.alias, loop_escape)
                        && crate::summary::mem_access_bytes(func, func.ty(lv)) == elem_bytes
                });
                if !all_disjoint {
                    continue;
                }
                let Some(AddrForm::Indexed { base: dst_base }) =
                    match_elem_addr(ValueId(st_rec.a), st_rec.aux, elem_bytes)
                else {
                    continue;
                };
                let val_v = peel_ptr_copy(func, ValueId(st_rec.b));
                let vrec = func.inst(val_v);
                if vrec.op != Opcode::BinOp {
                    continue;
                }
                let bop = decode_binop(vrec.aux);
                let simd_op = match (bop, elem_bytes) {
                    (BinaryOp::Add | BinaryOp::AddUnchecked, 1) => kfrc_body::Simd128Op::Add8,
                    (BinaryOp::Add | BinaryOp::AddUnchecked, 4) => kfrc_body::Simd128Op::Add32,
                    (BinaryOp::Add | BinaryOp::AddUnchecked, 8) => kfrc_body::Simd128Op::Add64,
                    (BinaryOp::Sub | BinaryOp::SubUnchecked, 1) => kfrc_body::Simd128Op::Sub8,
                    (BinaryOp::Sub | BinaryOp::SubUnchecked, 4) => kfrc_body::Simd128Op::Sub32,
                    (BinaryOp::Sub | BinaryOp::SubUnchecked, 8) => kfrc_body::Simd128Op::Sub64,
                    (BinaryOp::BitXor, _) => kfrc_body::Simd128Op::BitXor,
                    (BinaryOp::BitAnd, _) => kfrc_body::Simd128Op::BitAnd,
                    (BinaryOp::BitOr | BinaryOp::BitOrDisjoint, _) => kfrc_body::Simd128Op::BitOr,
                    _ => continue,
                };
                let splat_op = match elem_bytes {
                    1 => kfrc_body::Simd128Op::Splat8,
                    4 => kfrc_body::Simd128Op::Splat32,
                    _ => kfrc_body::Simd128Op::Splat64,
                };
                let lhs_op = peel_ptr_copy(func, ValueId(vrec.a));
                let rhs_op = peel_ptr_copy(func, ValueId(vrec.b));

                enum MapOperand {
                    Load { base: ValueId, alias: AliasDomain, ptr_ty: kfrc_body::TyId },
                    InvScalar(ValueId),
                }
                let classify_op = |op_v: ValueId| -> Option<MapOperand> {
                    if !bb_defs.contains(&op_v) {
                        return Some(MapOperand::InvScalar(op_v));
                    }
                    if loads.contains(&op_v) {
                        let lr = func.inst(op_v);
                        if let Some(AddrForm::Indexed { base }) =
                            match_elem_addr(ValueId(lr.a), lr.aux, elem_bytes)
                        {
                            return Some(MapOperand::Load {
                                base,
                                alias: lr.alias,
                                ptr_ty: func.ty(ValueId(lr.a)),
                            });
                        }
                    }
                    None
                };
                let (Some(op_a), Some(op_b)) = (classify_op(lhs_op), classify_op(rhs_op)) else {
                    continue;
                };
                let lanes = (16 / elem_bytes) as u64;
                let iv_ty = func.ty(iv_param);
                let dst_ptr_ty = func.ty(ValueId(st_rec.a));
                let iv0 = pre_init_args[0];

                let vec_pre_bb = func.new_block();
                let vec_bb = func.new_block();
                let vec_exit_bb = func.new_block();
                let outer_depth = func.blocks[bb.index()].loop_depth.saturating_sub(1);
                func.blocks[vec_pre_bb.index()].loop_depth = outer_depth;
                func.blocks[vec_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
                func.blocks[vec_exit_bb.index()].loop_depth = outer_depth;

                let splat_a = match op_a {
                    MapOperand::InvScalar(sv) => {
                        let (s, l) = func.push_extra(&[sv.0]);
                        Some(func.append_inst(
                            vec_pre_bb,
                            InstRec::new(
                                Opcode::Simd128,
                                AliasDomain::NONE,
                                crate::ir::encode_simd128(splat_op),
                                s,
                                l,
                            ),
                            vec16_ty,
                            ValueFact::Unknown,
                        ))
                    }
                    _ => None,
                };
                let splat_b = match op_b {
                    MapOperand::InvScalar(sv) => {
                        let (s, l) = func.push_extra(&[sv.0]);
                        Some(func.append_inst(
                            vec_pre_bb,
                            InstRec::new(
                                Opcode::Simd128,
                                AliasDomain::NONE,
                                crate::ir::encode_simd128(splat_op),
                                s,
                                l,
                            ),
                            vec16_ty,
                            ValueFact::Unknown,
                        ))
                    }
                    _ => None,
                };
                let vpre_args = func.push_edge_args(&[iv0]);
                func.blocks[vec_pre_bb.index()].term = Terminator::Goto(JumpTarget {
                    block: vec_bb,
                    args: vpre_args,
                });

                let v_iv = func.add_block_param(vec_bb, iv_ty);
                let va = match op_a {
                    MapOperand::Load { base, alias, ptr_ty } => {
                        let p = func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, base.0, v_iv.0),
                            ptr_ty,
                            ValueFact::Unknown,
                        );
                        func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::Load, alias, 0, p.0, 0),
                            vec16_ty,
                            ValueFact::Unknown,
                        )
                    }
                    MapOperand::InvScalar(_) => splat_a.unwrap(),
                };
                let vb = match op_b {
                    MapOperand::Load { base, alias, ptr_ty } => {
                        let p = func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, base.0, v_iv.0),
                            ptr_ty,
                            ValueFact::Unknown,
                        );
                        func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::Load, alias, 0, p.0, 0),
                            vec16_ty,
                            ValueFact::Unknown,
                        )
                    }
                    MapOperand::InvScalar(_) => splat_b.unwrap(),
                };
                let (vs, vl) = func.push_extra(&[va.0, vb.0]);
                let vres = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::Simd128,
                        AliasDomain::NONE,
                        crate::ir::encode_simd128(simd_op),
                        vs,
                        vl,
                    ),
                    vec16_ty,
                    ValueFact::Unknown,
                );
                let dst_p = func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, dst_base.0, v_iv.0),
                    dst_ptr_ty,
                    ValueFact::Unknown,
                );
                let unit_ty = func.types.intern(
                    TypeShape::Unit,
                    Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
                );
                func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::Store, dst_alias, 0, dst_p.0, vres.0),
                    unit_ty,
                    ValueFact::Unknown,
                );
                let cl_id = func.add_const(ConstData::Scalar(u128::from(lanes)));
                let cl_iv = func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cl_id.0, 0, 0),
                    iv_ty,
                    ValueFact::Const(lanes),
                );
                let v_iv_next = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Add),
                        v_iv.0,
                        cl_iv.0,
                    ),
                    iv_ty,
                    ValueFact::Unknown,
                );
                let lim_u64_v = as_u64(func, vec_bb, limit);
                let iv_next_u64_v = as_u64(func, vec_bb, v_iv_next);
                let rem_v = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Sub),
                        lim_u64_v.0,
                        iv_next_u64_v.0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                let cl_cmp = func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cl_id.0, 0, 0),
                    u64_ty,
                    ValueFact::Const(lanes),
                );
                let again_v = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Ge),
                        rem_v.0,
                        cl_cmp.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let vback_args = func.push_edge_args(&[v_iv_next]);
                let vexit_args = func.push_edge_args(&[v_iv_next]);
                func.blocks[vec_bb.index()].term = Terminator::Branch {
                    cond: again_v,
                    then_target: JumpTarget {
                        block: vec_bb,
                        args: vback_args,
                    },
                    else_target: JumpTarget {
                        block: vec_exit_bb,
                        args: vexit_args,
                    },
                };

                let fin_iv = func.add_block_param(vec_exit_bb, iv_ty);
                let fin_iv_u64 = as_u64(func, vec_exit_bb, fin_iv);
                let lim_u64_ex = as_u64(func, vec_exit_bb, limit);
                let need_tail = func.append_inst(
                    vec_exit_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Lt),
                        fin_iv_u64.0,
                        lim_u64_ex.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let tail_args = func.push_edge_args(&[fin_iv]);
                func.blocks[vec_exit_bb.index()].term = Terminator::Branch {
                    cond: need_tail,
                    then_target: JumpTarget {
                        block: bb,
                        args: tail_args,
                    },
                    else_target: exit_t,
                };

                let guard_bb = match func.blocks[preheader.index()].term {
                    Terminator::Goto(_) => preheader,
                    Terminator::Branch {
                        cond: pcond,
                        then_target,
                        else_target,
                    } => {
                        let g = func.new_block();
                        func.blocks[g.index()].loop_depth =
                            func.blocks[preheader.index()].loop_depth;
                        let gt = JumpTarget {
                            block: g,
                            args: RangeU32::EMPTY,
                        };
                        func.blocks[preheader.index()].term = if then_target.block == bb {
                            Terminator::Branch {
                                cond: pcond,
                                then_target: gt,
                                else_target,
                            }
                        } else {
                            Terminator::Branch {
                                cond: pcond,
                                then_target,
                                else_target: gt,
                            }
                        };
                        g
                    }
                    _ => unreachable!(),
                };
                let iv0_u64 = as_u64(func, guard_bb, iv0);
                let lim_u64_g = as_u64(func, guard_bb, limit);
                let cl_g = func.append_inst(
                    guard_bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cl_id.0, 0, 0),
                    u64_ty,
                    ValueFact::Const(lanes),
                );
                let lt0 = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Lt),
                        iv0_u64.0,
                        lim_u64_g.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let diff0 = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Sub),
                        lim_u64_g.0,
                        iv0_u64.0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                let ge_l = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::Ge),
                        diff0.0,
                        cl_g.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let enter_vec = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        crate::ir::encode_binop(BinaryOp::BitAnd),
                        lt0.0,
                        ge_l.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let scalar_init_args = func.push_edge_args(&pre_init_args);
                func.blocks[guard_bb.index()].term = Terminator::Branch {
                    cond: enter_vec,
                    then_target: JumpTarget {
                        block: vec_pre_bb,
                        args: RangeU32::EMPTY,
                    },
                    else_target: JumpTarget {
                        block: bb,
                        args: scalar_init_args,
                    },
                };

                vectorized_headers.insert(bb);
                vectorized_headers.insert(vec_bb);
                stats.loops_vectorized += 1;
                stats.guardless_vectorizable_loops += 1;
                vec_any = true;
                break;
            }
        }
        if !vec_any {
            break;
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
    let sz_ok = func
        .types
        .size_align(ty)
        .is_some_and(|sa| matches!(sa.size, 1 | 2 | 4 | 8));
    sz_ok
        && matches!(
            func.types.shape(ty),
            TypeShape::Bool
                | TypeShape::Char
                | TypeShape::Int { .. }
                | TypeShape::Float { .. }
                | TypeShape::RawPointer { .. }
                | TypeShape::Reference { .. }
                | TypeShape::PlaceAddress { .. }
                | TypeShape::Adt { .. }
                | TypeShape::Tuple(_)
        )
}

/// Returns true if `Load` instruction `v` is provably in-bounds / non-faulting even when
/// hoisted speculatively to a loop preheader, using `Function::deref_args` (`&T`/`&mut T`/
/// `sret`/`PassMode::Indirect`) or local `StackSlot` size.
pub(crate) fn load_is_proven_deref_safe(func: &Function, v: ValueId) -> bool {
    let rec = func.inst(v);
    if rec.op != Opcode::Load {
        return false;
    }
    let Some(load_sz) = func.types.size_align(func.ty(v)).map(|sa| sa.size) else {
        return false;
    };
    if load_sz == 0 {
        return true;
    }
    let mut ptr = ValueId(rec.a);
    let mut total_off = u64::from(rec.aux);
    for _ in 0..8 {
        let prec = func.inst(ptr);
        match prec.op {
            Opcode::Copy => ptr = ValueId(prec.a),
            Opcode::Cast if crate::ir::decode_cast(prec.aux) == kfrc_body::CastKind::PtrToPtr => {
                ptr = ValueId(prec.a);
            }
            Opcode::FieldAddr => {
                total_off = match total_off.checked_add(u64::from(prec.aux)) {
                    Some(o) => o,
                    None => return false,
                };
                ptr = ValueId(prec.a);
            }
            Opcode::SlotAddr => {
                let slot = &func.slots[prec.aux as usize];
                return total_off.saturating_add(load_sz) <= u64::from(slot.size);
            }
            Opcode::Param => {
                let pi = prec.aux as usize;
                let deref = func.deref_args.get(pi).copied().unwrap_or(0);
                return total_off.saturating_add(load_sz) <= u64::from(deref);
            }
            _ => return false,
        }
    }
    false
}

/// Trace a pointer value `(ptr, extra_off)` through `Copy` / `PtrToPtr` / `FieldAddr`
/// to a canonical `(root_base, total_offset)`.
fn canonicalize_ptr_offset(func: &Function, mut ptr: ValueId, extra_off: u32) -> Option<(ValueId, u64)> {
    let mut total = u64::from(extra_off);
    for _ in 0..8 {
        if !ptr.is_valid() || ptr.index() >= func.insts.len() {
            return None;
        }
        let rec = func.inst(ptr);
        match rec.op {
            Opcode::Copy => ptr = ValueId(rec.a),
            Opcode::Cast if crate::ir::decode_cast(rec.aux) == kfrc_body::CastKind::PtrToPtr => {
                ptr = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                total = total.checked_add(u64::from(rec.aux))?;
                ptr = ValueId(rec.a);
            }
            _ => break,
        }
    }
    Some((ptr, total))
}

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
fn run_loop_scalar_promote(
    func: &mut Function,
    _initial_dom: &DomTree,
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

        // Collect natural loop blocks.
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds.clone();
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        let h_depth = func.blocks[header.index()].loop_depth;
        if !is_natural
            || loop_blocks.len() > 16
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
                            if (raw as usize) < func.insts.len() {
                                bad_domains.insert(func.inst(ValueId(raw)).alias);
                            }
                        }
                    }
                    Opcode::CallIndirect | Opcode::Fence => {
                        loop_has_write_call_or_fence = true;
                        loop_has_trap_or_call = true;
                    }
                    Opcode::BoundsCheck => {
                        loop_has_trap_or_call = true;
                    }
                    Opcode::CopyBytes | Opcode::SimdWide => {
                        bad_domains.insert(rec.alias);
                        for &raw in func.extra_slice(rec.a, rec.b) {
                            if (raw as usize) < func.insts.len() {
                                bad_domains.insert(func.inst(ValueId(raw)).alias);
                            }
                        }
                    }
                    Opcode::Load | Opcode::Store => {
                        let is_store = rec.op == Opcode::Store;
                        let dom_tag = rec.alias;
                        let ptr_v = ValueId(rec.a);
                        let ptr_dom = func.inst(ptr_v).alias;
                        // Only promote unescaped `Local` or `Unique` domains.
                        let valid_dom = !dom_tag.is_none()
                            && (dom_tag.is_local() || dom_tag.unique_index().is_some())
                            && (ptr_dom.is_none() || ptr_dom == dom_tag);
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
                        let is_scalar = func.scalar_int_info(val_ty).is_some_and(|(b, _)| b <= 64)
                            || is_float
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
                        if !is_scalar
                            || !matches!(sz, 1 | 2 | 4 | 8)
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
                            let same_repr = existing.ty == val_ty
                                || (existing.size == sz
                                    && !is_float
                                    && !existing_is_float
                                    && (sz == 8
                                        || func.scalar_int_info(existing.ty)
                                            == func.scalar_int_info(val_ty)));
                            if !same_repr || existing.size != sz {
                                bad_domains.insert(dom_tag);
                            } else {
                                if existing.ty != val_ty && sz == 8 {
                                    // Widen mixed 8B types (e.g. `&T` + `usize`/`Option<&T>`) to
                                    // neutral `u64` so preheader loads never fabricate `NonNull`!
                                    existing.ty = func.types.intern(
                                        TypeShape::Int {
                                            width: kfrc_body::IntegerWidth::W64,
                                            signed: false,
                                        },
                                        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                                    );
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
            let fact = crate::opt::forward::type_value_fact(func, cand.ty);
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
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, init_v.0, 0);
                        } else {
                            let mut crec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                init_v.0,
                                0,
                            );
                            if func.scalar_int_info(func.ty(v)).is_some_and(|(_, s)| s) {
                                crec.flags |= crate::ir::inst_flags::SIGNED;
                            }
                            func.insts[v.index()] = crec;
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
            let fact = crate::opt::forward::type_value_fact(func, cand.ty);
            let init_v = func.append_inst(
                preheader,
                InstRec::new(Opcode::Load, cand.domain, cand.offset as u32, cand.root.0, 0),
                cand.ty,
                fact,
            );
            let bp = func.add_block_param(header, cand.ty);
            if fact != ValueFact::Unknown {
                func.facts[bp.index()] = fact;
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
                        func.insts[v.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                    } else {
                        let mut crec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            cv.0,
                            0,
                        );
                        if func.scalar_int_info(func.ty(v)).is_some_and(|(_, s)| s) {
                            crec.flags |= crate::ir::inst_flags::SIGNED;
                        }
                        func.insts[v.index()] = crec;
                    }
                } else {
                    let sv = ValueId(rec.b);
                    let cand_ty = to_promote[ci].0.ty;
                    if func.ty(sv) == cand_ty {
                        after_writer[ci] = sv;
                        func.insts[v.index()].mark_dead();
                    } else {
                        let mut crec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            sv.0,
                            0,
                        );
                        if func.scalar_int_info(cand_ty).is_some_and(|(_, s)| s) {
                            crec.flags |= crate::ir::inst_flags::SIGNED;
                        }
                        func.insts[v.index()] = crec;
                        func.tys[v.index()] = cand_ty;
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
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                        } else {
                            let mut crec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                cv.0,
                                0,
                            );
                            if func.scalar_int_info(func.ty(v)).is_some_and(|(_, s)| s) {
                                crec.flags |= crate::ir::inst_flags::SIGNED;
                            }
                            func.insts[v.index()] = crec;
                        }
                    } else {
                        let sv = ValueId(rec.b);
                        let cand_ty = to_promote[ci].0.ty;
                        if func.ty(sv) == cand_ty {
                            after_writer[ci] = sv;
                            func.insts[v.index()].mark_dead();
                        } else {
                            let mut crec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                                sv.0,
                                0,
                            );
                            if func.scalar_int_info(cand_ty).is_some_and(|(_, s)| s) {
                                crec.flags |= crate::ir::inst_flags::SIGNED;
                            }
                            func.insts[v.index()] = crec;
                            func.tys[v.index()] = cand_ty;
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
                        func.insts[v.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cv.0, 0);
                    } else {
                        let mut crec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            cv.0,
                            0,
                        );
                        if func.scalar_int_info(func.ty(v)).is_some_and(|(_, s)| s) {
                            crec.flags |= crate::ir::inst_flags::SIGNED;
                        }
                        func.insts[v.index()] = crec;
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

/// Helper: peel `Copy` / `Cast(PtrToPtr | Transmute)` to find the underlying SSA value.
fn peel_ptr_copy(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..4 {
        if !v.is_valid() || v.index() >= func.insts.len() {
            break;
        }
        let r = func.inst(v);
        if r.op == Opcode::Copy
            || (r.op == Opcode::Cast
                && matches!(
                    crate::ir::decode_cast(r.aux),
                    kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                ))
        {
            v = ValueId(r.a);
        } else {
            break;
        }
    }
    v
}

/// Helper: match a constant-step induction update `iv_next = iv_param + step` via `Add`,
/// `AddUnchecked`, `FieldAddr`, or `IndexAddr(iv_param, Const(k))` (peeling copies/transmutes).
fn match_iv_step(func: &Function, iv_next: ValueId, iv_param: ValueId) -> Option<u64> {
    let base_next = peel_ptr_copy(func, iv_next);
    let irec = func.inst(base_next);
    match irec.op {
        Opcode::BinOp
            if matches!(
                decode_binop(irec.aux),
                BinaryOp::Add | BinaryOp::AddUnchecked
            ) =>
        {
            if peel_ptr_copy(func, ValueId(irec.a)) == iv_param {
                const_u64(func, ValueId(irec.b))
            } else if peel_ptr_copy(func, ValueId(irec.b)) == iv_param {
                const_u64(func, ValueId(irec.a))
            } else {
                None
            }
        }
        Opcode::FieldAddr if peel_ptr_copy(func, ValueId(irec.a)) == iv_param => {
            Some(u64::from(irec.aux))
        }
        Opcode::IndexAddr if peel_ptr_copy(func, ValueId(irec.a)) == iv_param => {
            let cnt = const_u64(func, ValueId(irec.b))?;
            cnt.checked_mul(u64::from(irec.aux))
        }
        _ => None,
    }
}

/// Helper: match a signed constant-step induction update `iv_next = iv_param +/- step`
/// via `Add`/`AddUnchecked`/`Sub`/`SubUnchecked`/`FieldAddr`/`IndexAddr`.
fn match_iv_step_signed(func: &Function, iv_next: ValueId, iv_param: ValueId) -> Option<i64> {
    if let Some(pos) = match_iv_step(func, iv_next, iv_param) {
        return i64::try_from(pos).ok().filter(|&s| s > 0);
    }
    let base_next = peel_ptr_copy(func, iv_next);
    let irec = func.inst(base_next);
    if irec.op == Opcode::BinOp
        && matches!(
            decode_binop(irec.aux),
            BinaryOp::Sub | BinaryOp::SubUnchecked
        )
        && peel_ptr_copy(func, ValueId(irec.a)) == iv_param
        && let Some(step) = const_u64(func, ValueId(irec.b))
        && step > 0
    {
        return i64::try_from(step).ok().and_then(|s| s.checked_neg());
    }
    None
}

/// Evaluate an unsigned comparison `lhs <op> rhs` (optionally flipped when `!back_is_then`).
fn eval_unsigned_loop_cond(
    lhs: u64,
    rhs: u64,
    cmp_op: BinaryOp,
    back_is_then: bool,
) -> bool {
    let raw = match cmp_op {
        BinaryOp::Lt => lhs < rhs,
        BinaryOp::Le => lhs <= rhs,
        BinaryOp::Gt => lhs > rhs,
        BinaryOp::Ge => lhs >= rhs,
        BinaryOp::Eq => lhs == rhs,
        BinaryOp::Ne => lhs != rhs,
        _ => return false,
    };
    if back_is_then { raw } else { !raw }
}

/// Simulate up to `max_trips` iterations of an unsigned constant-step loop to compute
/// the exact static trip count without any off-by-one ambiguity across `< / <= / > / >= / == / !=`.
fn simulate_const_trip_count(
    init: u64,
    step: i64,
    limit: u64,
    cmp_op: BinaryOp,
    back_is_then: bool,
    iv_on_lhs: bool,
    top_tested: bool,
    max_trips: u64,
) -> Option<u64> {
    if step == 0 {
        return None;
    }
    let step_val = |cur: u64| -> Option<u64> {
        if step > 0 {
            cur.checked_add(step as u64)
        } else {
            cur.checked_sub(step.unsigned_abs())
        }
    };
    let cond_cont = |val: u64| -> bool {
        let (l, r) = if iv_on_lhs { (val, limit) } else { (limit, val) };
        eval_unsigned_loop_cond(l, r, cmp_op, back_is_then)
    };
    let mut cur = init;
    if top_tested {
        let mut trips = 0u64;
        while cond_cont(cur) {
            cur = step_val(cur)?;
            trips += 1;
            if trips > max_trips {
                return None;
            }
        }
        if trips >= 2 { Some(trips) } else { None }
    } else {
        for trips in 1..=max_trips {
            cur = step_val(cur)?;
            if !cond_cont(cur) {
                return if trips >= 2 { Some(trips) } else { None };
            }
        }
        None
    }
}

/// Linear cold-trap spine representation: a single-entry linear chain of blocks
/// `spine[0] -> spine[1] -> ... -> spine[k]` where every intermediate `spine[i]` (`i < k`)
/// branches between `spine[i+1]` and a diverging cold trap block `cold_bb` (e.g. bounds checks!).
struct ColdTrapSpine {
    /// Ordered hot blocks from first body block to latch.
    spine: Vec<BlockId>,
    /// For each `i < spine.len() - 1`: `(cond_val, cold_bb, next_is_then)`.
    side_exits: Vec<(ValueId, BlockId, bool)>,
    /// Live instructions for each spine block.
    spine_insts: Vec<Vec<ValueId>>,
    /// Live instructions for each side cold block.
    cold_insts: Vec<Vec<ValueId>>,
    /// Total live instruction count across `spine`.
    total_spine_insts: usize,
    /// True if any spine block has a cold-trap branch or explicit `BoundsCheck`.
    has_bounds_guard: bool,
}

fn is_diverging_cold_trap_block(func: &Function, preds: &[Vec<BlockId>], bb: BlockId, parent: BlockId) -> bool {
    let blk = &func.blocks[bb.index()];
    if !blk.is_cold || !blk.params.is_empty() || preds[bb.index()].len() != 1 || preds[bb.index()][0] != parent {
        return false;
    }
    if !matches!(blk.term, Terminator::Trap { .. } | Terminator::Unreachable) {
        return false;
    }
    let live_cnt = blk.insts.iter().filter(|&&v| !func.inst(v).is_dead()).count();
    live_cnt <= 8
}

/// Walk a linear cold-trap spine starting at `first_bb` until reaching the latch block whose
/// terminator jumps back to `header`. Returns `None` if the loop has non-trivial internal control flow.
fn collect_cold_trap_spine(
    func: &Function,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    first_bb: BlockId,
    header: BlockId,
    max_spine_blocks: usize,
) -> Option<ColdTrapSpine> {
    let mut spine = Vec::new();
    let mut side_exits = Vec::new();
    let mut spine_insts = Vec::new();
    let mut cold_insts = Vec::new();
    let mut seen: HashSet<BlockId> = HashSet::default();
    let mut total_spine_insts = 0usize;
    let mut has_bounds_guard = false;
    let mut cur = first_bb;

    loop {
        if spine.len() >= max_spine_blocks
            || !seen.insert(cur)
            || func.blocks[cur.index()].is_cold
            || !dom.dominates(header, cur)
        {
            return None;
        }
        if cur != first_bb {
            let rpreds: Vec<BlockId> = preds[cur.index()]
                .iter()
                .copied()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .collect();
            if rpreds.len() != 1 || !func.blocks[cur.index()].params.is_empty() {
                return None;
            }
        }
        let live: Vec<ValueId> = func.blocks[cur.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        for &v in &live {
            let op = func.inst(v).op;
            if op == Opcode::BoundsCheck {
                has_bounds_guard = true;
            }
            if matches!(
                op,
                Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::Fence
                    | Opcode::SlotAddr
                    | Opcode::CopyBytes
                    | Opcode::SimdWide
            ) {
                return None;
            }
        }
        total_spine_insts += live.len();
        spine.push(cur);
        spine_insts.push(live);

        match func.blocks[cur.index()].term {
            Terminator::Goto(t) if t.block == header => {
                // Reached latch of a top-tested loop!
                break;
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                if then_target.block == header || else_target.block == header {
                    // Reached latch of a bottom-tested `do-while` loop!
                    break;
                }
                if then_target.args.is_empty()
                    && else_target.args.is_empty()
                    && is_diverging_cold_trap_block(func, preds, else_target.block, cur)
                {
                    let clive: Vec<ValueId> = func.blocks[else_target.block.index()]
                        .insts
                        .iter()
                        .copied()
                        .filter(|&v| !func.inst(v).is_dead())
                        .collect();
                    side_exits.push((cond, else_target.block, true));
                    cold_insts.push(clive);
                    has_bounds_guard = true;
                    cur = then_target.block;
                } else if then_target.args.is_empty()
                    && else_target.args.is_empty()
                    && is_diverging_cold_trap_block(func, preds, then_target.block, cur)
                {
                    let clive: Vec<ValueId> = func.blocks[then_target.block.index()]
                        .insts
                        .iter()
                        .copied()
                        .filter(|&v| !func.inst(v).is_dead())
                        .collect();
                    side_exits.push((cond, then_target.block, false));
                    cold_insts.push(clive);
                    has_bounds_guard = true;
                    cur = else_target.block;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    Some(ColdTrapSpine {
        spine,
        side_exits,
        spine_insts,
        cold_insts,
        total_spine_insts,
        has_bounds_guard,
    })
}

/// Clone one iteration of a `ColdTrapSpine` starting in `entry_bb`, chaining through fresh
/// blocks + cloned diverging cold-trap side-exits, returning the final latch `BlockId` and
/// the value map after this iteration.
fn clone_spine_iteration(
    func: &mut Function,
    cs: &ColdTrapSpine,
    entry_bb: BlockId,
    skip_latch_inst: Option<ValueId>,
    mut map: HashMap<ValueId, ValueId>,
) -> (BlockId, HashMap<ValueId, ValueId>) {
    let mut cur_bb = entry_bb;
    let last_idx = cs.spine.len() - 1;
    for si in 0..cs.spine.len() {
        let orig_bb = cs.spine[si];
        let depth = func.blocks[orig_bb.index()].loop_depth.saturating_sub(1);
        for &iv in &cs.spine_insts[si] {
            if si == last_idx && skip_latch_inst == Some(iv) {
                continue;
            }
            let cloned = clone_inst_into_block(func, cur_bb, iv, &map);
            map.insert(iv, cloned);
        }
        if si < last_idx {
            let (side_cond, orig_cold_bb, next_is_then) = cs.side_exits[si];
            let next_bb = func.new_block();
            func.blocks[next_bb.index()].loop_depth = depth;
            func.blocks[next_bb.index()].is_cold = false;
            let new_cold = func.new_block();
            func.blocks[new_cold.index()].loop_depth = 0;
            func.blocks[new_cold.index()].is_cold = true;
            let mut cold_map = map.clone();
            for &civ in &cs.cold_insts[si] {
                let cloned = clone_inst_into_block(func, new_cold, civ, &cold_map);
                cold_map.insert(civ, cloned);
            }
            func.blocks[new_cold.index()].term = func.blocks[orig_cold_bb.index()].term.clone();
            let mapped_cond = *map.get(&side_cond).unwrap_or(&side_cond);
            let next_t = JumpTarget {
                block: next_bb,
                args: RangeU32::EMPTY,
            };
            let cold_t = JumpTarget {
                block: new_cold,
                args: RangeU32::EMPTY,
            };
            func.blocks[cur_bb.index()].term = if next_is_then {
                Terminator::Branch {
                    cond: mapped_cond,
                    then_target: next_t,
                    else_target: cold_t,
                }
            } else {
                Terminator::Branch {
                    cond: mapped_cond,
                    then_target: cold_t,
                    else_target: next_t,
                }
            };
            cur_bb = next_bb;
        }
    }
    (cur_bb, map)
}

/// Constant-Trip Full Loop Unrolling (Phase D + Wave F1):
/// Fully unrolls small single-block OR linear cold-trap spine loops (both incrementing and
/// decrementing, both top-tested and bottom-tested) whose exact trip count `2 <= N <= 16`
/// is statically known from constant integer bounds (`0..16`, `(1..4).rev()`) OR pointer-range
/// bounds (`end == ptr0 + 16`, e.g. `slice::chunks_exact(16)` in `adler2`!) with ZERO loop branches!
/// Allows bounds-check cold traps inside small `trip_count <= 8` loops so constant-folded indices
/// eliminate all bounds checks in `post_loops_cleanup` and unlock `run_store_merge`!
fn run_const_trip_full_unroll(
    func: &mut Function,
    _initial_dom: &DomTree,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 140 {
        return;
    }
    for _pass in 0..6 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut unrolled_any = false;

        let resolve_single_pred_val = |func: &Function, mut v: ValueId| -> ValueId {
            for _ in 0..6 {
                v = peel_ptr_copy(func, v);
                if !v.is_valid() || v.index() >= func.insts.len() {
                    break;
                }
                if func.inst(v).op == Opcode::BlockParam {
                    let mut found = None;
                    for (bi, blk) in func.blocks.iter().enumerate() {
                        if let Some(pi) = blk.params.iter().position(|&p| p == v) {
                            found = Some((bi, pi));
                            break;
                        }
                    }
                    if let Some((bi, pi)) = found {
                        let rpreds: Vec<BlockId> = preds[bi]
                            .iter()
                            .copied()
                            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                            .collect();
                        if rpreds.len() == 1 {
                            let pbb = rpreds[0];
                            let mut edge_arg = None;
                            func.blocks[pbb.index()].term.for_each_target(|t| {
                                if t.block == BlockId(bi as u32)
                                    && let Some(&a) = func.edge_arg_slice(t.args).get(pi)
                                {
                                    edge_arg = Some(a);
                                }
                            });
                            if let Some(a) = edge_arg {
                                v = a;
                                continue;
                            }
                        }
                    }
                }
                break;
            }
            peel_ptr_copy(func, v)
        };

        for header in dom.rpo.clone() {
            if header == BlockId(0) || func.blocks[header.index()].is_cold {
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
            let pre_init_args = match func.blocks[preheader.index()].term {
                Terminator::Goto(t) if t.block == header => func.edge_arg_slice(t.args).to_vec(),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if then_target.block == header && else_target.block != header => {
                    func.edge_arg_slice(then_target.args).to_vec()
                }
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if else_target.block == header && then_target.block != header => {
                    func.edge_arg_slice(else_target.args).to_vec()
                }
                _ => continue,
            };
            let params = func.blocks[header.index()].params.clone();
            if pre_init_args.len() != params.len() || params.is_empty() {
                continue;
            }

            // Detect either:
            // (A) Bottom-tested `do-while` spine starting at `header` -> ... -> `latch(Branch -> header | exit)`
            // (B) Top-tested `while` spine: `header(Branch -> body0 | exit)` -> ... -> `latch(Goto -> header)`
            let mut top_tested = false;
            let (cond, back_t, exit_t, back_is_then, cs, header_live) =
                if let Some(cs) = collect_cold_trap_spine(func, &dom, &preds, header, header, 8)
                    && let Some(&latch) = cs.spine.last()
                    && let Terminator::Branch {
                        cond,
                        then_target,
                        else_target,
                    } = func.blocks[latch.index()].term
                    && (then_target.block == header || else_target.block == header)
                    && then_target.block != else_target.block
                {
                    let (bt, et, bit) = if then_target.block == header {
                        (then_target, else_target, true)
                    } else {
                        (else_target, then_target, false)
                    };
                    (cond, bt, et, bit, cs, Vec::new())
                } else if let Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } = func.blocks[header.index()].term
                    && then_target.block != else_target.block
                {
                    let h_live: Vec<ValueId> = func.blocks[header.index()]
                        .insts
                        .iter()
                        .copied()
                        .filter(|&v| !func.inst(v).is_dead())
                        .collect();
                    if h_live.len() > 6
                        || !h_live.iter().all(|&v| {
                            let r = func.inst(v);
                            (r.op.is_pure_for_gvn() || r.op == Opcode::Copy) && !r.is_pinned()
                        })
                    {
                        continue;
                    }
                    let try_arm = |body_t: JumpTarget, exit_t: JumpTarget, bit: bool| {
                        if !body_t.args.is_empty() || !func.blocks[body_t.block.index()].params.is_empty() {
                            return None;
                        }
                        let rpreds: Vec<BlockId> = preds[body_t.block.index()]
                            .iter()
                            .copied()
                            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                            .collect();
                        if rpreds.len() != 1 || rpreds[0] != header {
                            return None;
                        }
                        let cs = collect_cold_trap_spine(func, &dom, &preds, body_t.block, header, 8)?;
                        let &latch = cs.spine.last()?;
                        let Terminator::Goto(bt) = func.blocks[latch.index()].term else {
                            return None;
                        };
                        if bt.block != header {
                            return None;
                        }
                        Some((cond, bt, exit_t, bit, cs, h_live.clone()))
                    };
                    if let Some(res) = try_arm(then_target, else_target, true)
                        .or_else(|| try_arm(else_target, then_target, false))
                    {
                        top_tested = true;
                        res
                    } else {
                        continue;
                    }
                } else {
                    continue;
                };

            let real_spine_insts: usize = cs
                .spine_insts
                .iter()
                .flatten()
                .filter(|&&v| {
                    let r = func.inst(v);
                    !matches!(r.op, Opcode::Copy | Opcode::Assume | Opcode::Escape)
                        && !(r.op == Opcode::Cast
                            && matches!(
                                crate::ir::decode_cast(r.aux),
                                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                            ))
                })
                .count();
            let max_insts_per_iter = if cs.spine.len() == 1 { 24 } else { 64 };
            if cs.total_spine_insts == 0 || real_spine_insts > max_insts_per_iter {
                continue;
            }
            let back_args = func.edge_arg_slice(back_t.args).to_vec();
            if back_args.len() != params.len() {
                continue;
            }

            let mut loop_blocks: HashSet<BlockId> = HashSet::default();
            loop_blocks.insert(header);
            for &sb in &cs.spine {
                loop_blocks.insert(sb);
            }
            for &(_, cb, _) in &cs.side_exits {
                loop_blocks.insert(cb);
            }
            let mut loop_defs: HashSet<ValueId> = HashSet::default();
            for &p in &params {
                loop_defs.insert(p);
            }
            for &hv in &header_live {
                loop_defs.insert(hv);
            }
            for list in &cs.spine_insts {
                for &iv in list {
                    loop_defs.insert(iv);
                }
            }

            // Match loop-back condition (unsigned `<, <=, >, >=, ==, !=` in either operand order!).
            let crec = func.inst(cond);
            if crec.op != Opcode::BinOp || crec.is_signed() {
                continue;
            }
            let cmp_op = decode_binop(crec.aux);
            if !matches!(
                cmp_op,
                BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::Eq
                    | BinaryOp::Ne
            ) {
                continue;
            }
            let lhs_v = ValueId(crec.a);
            let rhs_v = ValueId(crec.b);
            let try_pair =
                |cand_iv: ValueId, cand_lim: ValueId, iv_on_lhs: bool| -> Option<(usize, ValueId, i64, bool)> {
                    if loop_defs.contains(&cand_lim) {
                        return None;
                    }
                    let p_iv = peel_ptr_copy(func, cand_iv);
                    let iv_idx = if top_tested {
                        params.iter().position(|&p| p == p_iv)?
                    } else {
                        back_args
                            .iter()
                            .position(|&a| peel_ptr_copy(func, a) == p_iv)?
                    };
                    let step = match_iv_step_signed(func, back_args[iv_idx], params[iv_idx])?;
                    if step == 0 || step.unsigned_abs() > 64 {
                        return None;
                    }
                    Some((iv_idx, cand_lim, step, iv_on_lhs))
                };
            let matched = try_pair(lhs_v, rhs_v, true)
                .or_else(|| try_pair(rhs_v, lhs_v, false));
            let Some((iv_idx, limit, step, iv_on_lhs)) = matched else {
                continue;
            };

            // Determine exact constant trip count `N`!
            let init_root = resolve_single_pred_val(func, pre_init_args[iv_idx]);
            let lim_root = resolve_single_pred_val(func, limit);
            let max_trips: u64 = if cs.has_bounds_guard || cs.spine.len() > 1 {
                8
            } else {
                16
            };
            let trip_count = if let (Some(c0), Some(c1)) =
                (const_u64(func, init_root), const_u64(func, lim_root))
            {
                simulate_const_trip_count(
                    c0,
                    step,
                    c1,
                    cmp_op,
                    back_is_then,
                    iv_on_lhs,
                    top_tested,
                    max_trips,
                )
            } else if step > 0 && !top_tested && iv_on_lhs {
                // Pointer-range `chunks_exact(N)`: `lim_root == init_root + delta`!
                let valid_ptr_cmp = (back_is_then && matches!(cmp_op, BinaryOp::Lt | BinaryOp::Ne))
                    || (!back_is_then && cmp_op == BinaryOp::Eq);
                if valid_ptr_cmp
                    && let Some(delta) = match_iv_step(func, lim_root, init_root)
                    && delta > 0
                    && delta % (step as u64) == 0
                {
                    let t = delta / (step as u64);
                    if (2..=max_trips).contains(&t) {
                        Some(t)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let Some(trip_count) = trip_count else {
                continue;
            };
            let budget = if cs.has_bounds_guard { 260 } else { 160 };
            if real_spine_insts * (trip_count as usize) > budget {
                continue;
            }

            // Full unroll starting directly in `header`!
            let orig_n_blocks = func.blocks.len();
            let old_header_insts = std::mem::take(&mut func.blocks[header.index()].insts);
            let mut cur_in: Vec<ValueId> = params.clone();
            let mut cur_entry_bb = header;
            let mut last_map: HashMap<ValueId, ValueId> = HashMap::default();
            // Clone `cond` as well (post-loops DCE eliminates it immediately if unused) so any
            // secondary use of `cond` in the spine or after the loop stays live and remapped.
            let skip_latch_cond: Option<ValueId> = None;

            for iter in 0..trip_count {
                let mut map: HashMap<ValueId, ValueId> = HashMap::default();
                for (&p, &val) in params.iter().zip(&cur_in) {
                    map.insert(p, val);
                }
                if top_tested {
                    // `header` is not in `cs.spine` for top-tested loops, so clone any pure
                    // `header_live` instructions into `cur_entry_bb` before cloning the body!
                    for &hv in &header_live {
                        let cloned = clone_inst_into_block(func, cur_entry_bb, hv, &map);
                        map.insert(hv, cloned);
                    }
                }
                let (latch_bb, iter_map) =
                    clone_spine_iteration(func, &cs, cur_entry_bb, skip_latch_cond, map);
                cur_in = back_args
                    .iter()
                    .map(|&a| *iter_map.get(&a).unwrap_or(&a))
                    .collect();
                last_map = iter_map;
                if iter + 1 < trip_count {
                    if cs.spine.len() == 1 {
                        // Single-block spine: keep appending directly into `header`!
                        cur_entry_bb = latch_bb;
                    } else {
                        let next_iter_bb = func.new_block();
                        func.blocks[next_iter_bb.index()].loop_depth =
                            func.blocks[header.index()].loop_depth.saturating_sub(1);
                        func.blocks[next_iter_bb.index()].is_cold = false;
                        func.blocks[latch_bb.index()].term = Terminator::Goto(JumpTarget {
                            block: next_iter_bb,
                            args: RangeU32::EMPTY,
                        });
                        cur_entry_bb = next_iter_bb;
                    }
                } else {
                    cur_entry_bb = latch_bb;
                }
            }

            // Build exit remap BEFORE marking `old_header_insts` dead (so `header_live` clones are live):
            // - For top-tested loops, external uses of `header.params[i]` receive `cur_in[i]`,
            //   and any `header_live` used after loop exit needs a final evaluation on `cur_in`!
            // - For bottom-tested loops, external uses of body defs receive `last_map[v]`!
            let mut exit_remap = last_map;
            if top_tested {
                for (&p, &final_v) in params.iter().zip(&cur_in) {
                    exit_remap.insert(p, final_v);
                }
                for &hv in &header_live {
                    let cloned = clone_inst_into_block(func, cur_entry_bb, hv, &exit_remap);
                    exit_remap.insert(hv, cloned);
                }
            }

            // Mark original header & old spine instructions dead (old spine blocks become unreachable).
            for ov in old_header_insts {
                func.insts[ov.index()].mark_dead();
            }
            for &sb in &cs.spine {
                if sb != header {
                    for &ov in &func.blocks[sb.index()].insts {
                        func.insts[ov.index()].mark_dead();
                    }
                    func.blocks[sb.index()].insts.clear();
                    func.blocks[sb.index()].term = Terminator::Unreachable;
                }
            }
            for &(_, cb, _) in &cs.side_exits {
                for &ov in &func.blocks[cb.index()].insts {
                    func.insts[ov.index()].mark_dead();
                }
                func.blocks[cb.index()].insts.clear();
                func.blocks[cb.index()].term = Terminator::Unreachable;
            }
            let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
            let new_exit_args = if exit_args_orig.is_empty() {
                RangeU32::EMPTY
            } else {
                let mapped: Vec<ValueId> = exit_args_orig
                    .iter()
                    .map(|&a| *exit_remap.get(&a).unwrap_or(&a))
                    .collect();
                func.push_edge_args(&mapped)
            };
            func.blocks[cur_entry_bb.index()].term = Terminator::Goto(JumpTarget {
                block: exit_t.block,
                args: new_exit_args,
            });
            for bi in 0..orig_n_blocks {
                let ob = BlockId(bi as u32);
                if !loop_blocks.contains(&ob) && ob != cur_entry_bb {
                    remap_block_operands(func, ob, &exit_remap);
                }
            }
            stats.loops_unrolled += 1;
            unrolled_any = true;
            break;
        }
        if !unrolled_any {
            break;
        }
    }
}

/// Wave F3: Logarithmic Bounded-Trip Loop Unrolling/Peeling for unsigned `Div(r, Const(D))`
/// or `Shr(r, Const(S))` loops (e.g. `itoa::u64::fmt` `while remain > 999 { offset -= 4; remain /= 10000; }`).
///
/// Only triggers when:
/// 1. Simulating `cur_max = cur_max / D` (starting from the unsigned type's max or `ValueFact::UnsignedRange`)
///    proves a tight upper bound `2 <= max_iters <= 5`;
/// 2. The loop contains bounds-check cold traps (`cs.has_bounds_guard`) AND has a constant-initialized
///    auxiliary `BlockParam` (like `offset = 20`) whose peeling folds all bounds checks to constants!
///
/// Emits `max_iters` peeled copies preserving early-exit checks (`br cond_t ? body_t : exit`),
/// and replaces the final iteration's back-edge with an unconditional `Goto(exit)`, eliminating
/// the loop, all bounds checks, and unlocking 16-bit/32-bit `run_store_merge`!
fn run_bounded_div_loop_unroll(
    func: &mut Function,
    _initial_dom: &DomTree,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 140 {
        return;
    }
    for _pass in 0..4 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut unrolled_any = false;

        for header in dom.rpo.clone() {
            if header == BlockId(0) || func.blocks[header.index()].is_cold {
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
            let pre_init_args = match func.blocks[preheader.index()].term {
                Terminator::Goto(t) if t.block == header => func.edge_arg_slice(t.args).to_vec(),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if then_target.block == header && else_target.block != header => {
                    func.edge_arg_slice(then_target.args).to_vec()
                }
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if else_target.block == header && then_target.block != header => {
                    func.edge_arg_slice(else_target.args).to_vec()
                }
                _ => continue,
            };
            let params = func.blocks[header.index()].params.clone();
            if pre_init_args.len() != params.len() || params.len() < 2 {
                continue;
            }
            // Match top-tested `header(cond) -> body_0 -> ... -> latch(Goto(header))`.
            let Terminator::Branch {
                cond,
                then_target,
                else_target,
            } = func.blocks[header.index()].term
            else {
                continue;
            };
            if then_target.block == else_target.block {
                continue;
            }
            let h_live: Vec<ValueId> = func.blocks[header.index()]
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if h_live.len() > 6
                || !h_live.iter().all(|&v| {
                    let r = func.inst(v);
                    (r.op.is_pure_for_gvn() || r.op == Opcode::Copy) && !r.is_pinned()
                })
            {
                continue;
            }
            let try_arm = |body_t: JumpTarget, exit_t: JumpTarget, bit: bool| {
                if !body_t.args.is_empty() || !func.blocks[body_t.block.index()].params.is_empty() {
                    return None;
                }
                let rpreds: Vec<BlockId> = preds[body_t.block.index()]
                    .iter()
                    .copied()
                    .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                    .collect();
                if rpreds.len() != 1 || rpreds[0] != header {
                    return None;
                }
                let cs = collect_cold_trap_spine(func, &dom, &preds, body_t.block, header, 8)?;
                let &latch = cs.spine.last()?;
                let Terminator::Goto(bt) = func.blocks[latch.index()].term else {
                    return None;
                };
                if bt.block != header {
                    return None;
                }
                Some((bt, exit_t, bit, cs))
            };
            let Some((back_t, mut exit_t, back_is_then, cs)) =
                try_arm(then_target, else_target, true)
                    .or_else(|| try_arm(else_target, then_target, false))
            else {
                continue;
            };
            if !cs.has_bounds_guard || cs.total_spine_insts == 0 || cs.total_spine_insts > 48 {
                continue;
            }
            let back_args = func.edge_arg_slice(back_t.args).to_vec();
            if back_args.len() != params.len() {
                continue;
            }

            // Match unsigned `cond` comparing `params[div_idx]` against a constant `limit`,
            // where `back_args[div_idx] = Div(params[div_idx], Const(D))` or `Shr(..., Const(S))`!
            let crec = func.inst(cond);
            if crec.op != Opcode::BinOp || crec.is_signed() {
                continue;
            }
            let cmp_op = decode_binop(crec.aux);
            if !matches!(
                cmp_op,
                BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Ne | BinaryOp::Eq
            ) {
                continue;
            }
            let find_div_iv = |cand_iv: ValueId, cand_lim: ValueId, iv_on_lhs: bool| {
                let p_iv = peel_ptr_copy(func, cand_iv);
                let div_idx = params.iter().position(|&p| p == p_iv)?;
                let lim_c = const_u64(func, cand_lim)?;
                let (bits, signed) = func.scalar_int_info(func.ty(params[div_idx]))?;
                if signed || bits == 0 || bits > 64 {
                    return None;
                }
                let next_rec = func.inst(peel_ptr_copy(func, back_args[div_idx]));
                if next_rec.op != Opcode::BinOp || next_rec.is_signed() {
                    return None;
                }
                if peel_ptr_copy(func, ValueId(next_rec.a)) != params[div_idx] {
                    return None;
                }
                let step_c = const_u64(func, ValueId(next_rec.b))?;
                let is_shr = match decode_binop(next_rec.aux) {
                    BinaryOp::Div if step_c >= 2 => false,
                    BinaryOp::Shr if step_c >= 1 && step_c < u64::from(bits) => true,
                    _ => return None,
                };
                let max_init = match func.fact(pre_init_args[div_idx]) {
                    ValueFact::Const(c) => c,
                    ValueFact::UnsignedRange { max, .. } => max,
                    _ => {
                        if bits == 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        }
                    }
                };
                // Simulate worst-case maximum iterations!
                let mut cur_max = max_init;
                let mut max_iters = 0u64;
                loop {
                    let (l, r) = if iv_on_lhs { (cur_max, lim_c) } else { (lim_c, cur_max) };
                    if !eval_unsigned_loop_cond(l, r, cmp_op, back_is_then) {
                        break;
                    }
                    cur_max = if is_shr { cur_max >> step_c } else { cur_max / step_c };
                    max_iters += 1;
                    if max_iters > 5 {
                        return None;
                    }
                }
                // Verify monotonicity: `eval(0, lim)` must be false so smaller values can't loop longer!
                let (l0, r0) = if iv_on_lhs { (0, lim_c) } else { (lim_c, 0) };
                if eval_unsigned_loop_cond(l0, r0, cmp_op, back_is_then) {
                    return None;
                }
                if (2..=5).contains(&max_iters) {
                    Some((div_idx, max_iters))
                } else {
                    None
                }
            };
            let Some((div_idx, max_iters)) =
                find_div_iv(ValueId(crec.a), ValueId(crec.b), true)
                    .or_else(|| find_div_iv(ValueId(crec.b), ValueId(crec.a), false))
            else {
                continue;
            };
            if cs.total_spine_insts * (max_iters as usize) > 240 {
                continue;
            }
            // Require at least one other `BlockParam` (e.g. `offset = 20`) to have a constant
            // initial value so peeling actually folds bounds checks to constants!
            let has_const_aux = params.iter().enumerate().any(|(pi, _)| {
                pi != div_idx && const_u64(func, pre_init_args[pi]).is_some()
            });
            if !has_const_aux {
                continue;
            }

            // Collect loop blocks and verify SSA / LCSSA safety for `exit_t.block`!
            let mut loop_blocks: HashSet<BlockId> = HashSet::default();
            loop_blocks.insert(header);
            for &sb in &cs.spine {
                loop_blocks.insert(sb);
            }
            for &(_, cb, _) in &cs.side_exits {
                loop_blocks.insert(cb);
            }
            let h_param_set: HashSet<ValueId> = params.iter().copied().collect();
            let mut body_and_h_insts: HashSet<ValueId> = HashSet::default();
            for &hv in &h_live {
                body_and_h_insts.insert(hv);
            }
            for list in &cs.spine_insts {
                for &iv in list {
                    body_and_h_insts.insert(iv);
                }
            }
            let exit_sole_pred_is_header = preds[exit_t.block.index()]
                .iter()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .all(|&p| p == header);
            let mut ssa_safe = true;
            let mut lcssa_hps: Vec<ValueId> = Vec::new();
            for (bi, blk) in func.blocks.iter().enumerate() {
                let ob = BlockId(bi as u32);
                if loop_blocks.contains(&ob) {
                    continue;
                }
                let dom_by_exit = exit_sole_pred_is_header
                    && bi < dom.rpo_pos.len()
                    && dom.rpo_pos[bi] != u32::MAX
                    && dom.dominates(exit_t.block, ob);
                let mut check_op = |op: ValueId| {
                    if body_and_h_insts.contains(&op) {
                        ssa_safe = false;
                    } else if h_param_set.contains(&op) {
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
                    if !func.inst(iv).is_dead() {
                        func.for_each_operand(iv, &mut check_op);
                    }
                }
                check_term_operands(func, ob, &mut check_op);
                if !ssa_safe {
                    break;
                }
            }
            if !ssa_safe {
                continue;
            }
            // Lift any externally-used `header.params` into `exit_t.block` BlockParams (LCSSA)!
            if !lcssa_hps.is_empty() {
                let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
                let mut new_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
                for &hp in &lcssa_hps {
                    let ep = func.add_block_param(exit_t.block, func.ty(hp));
                    func.facts[ep.index()] = func.fact(hp);
                    lcssa_map.insert(hp, ep);
                    new_exit_args.push(hp);
                }
                exit_t.args = func.push_edge_args(&new_exit_args);
                for bi in 0..func.blocks.len() {
                    let ob = BlockId(bi as u32);
                    if !loop_blocks.contains(&ob) {
                        remap_block_operands(func, ob, &lcssa_map);
                    }
                }
            }

            // Unroll `max_iters` peeled copies:
            //   hdr_0 (== header): br cond_0 ? body_0 : exit(args_0)
            //   body_0 -> ... -> latch_0 -> hdr_1
            //   ...
            //   hdr_{k-1}: br cond_{k-1} ? body_{k-1} : exit(args_{k-1})
            //   body_{k-1} -> ... -> latch_{k-1} -> Goto(exit(args_k))
            let orig_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
            let old_header_insts = std::mem::take(&mut func.blocks[header.index()].insts);
            let outer_depth = func.blocks[header.index()].loop_depth.saturating_sub(1);
            let mut cur_in: Vec<ValueId> = params.clone();
            let mut cur_hdr_bb = header;

            for iter in 0..max_iters {
                let mut hdr_map: HashMap<ValueId, ValueId> = HashMap::default();
                for (&p, &val) in params.iter().zip(&cur_in) {
                    hdr_map.insert(p, val);
                }
                for &hv in &h_live {
                    let cloned = clone_inst_into_block(func, cur_hdr_bb, hv, &hdr_map);
                    hdr_map.insert(hv, cloned);
                }
                let iter_cond = *hdr_map.get(&cond).unwrap_or(&cond);
                let body_entry = func.new_block();
                func.blocks[body_entry.index()].loop_depth = outer_depth;
                func.blocks[body_entry.index()].is_cold = false;
                let iter_exit_args = if orig_exit_args.is_empty() {
                    RangeU32::EMPTY
                } else {
                    let mapped: Vec<ValueId> = orig_exit_args
                        .iter()
                        .map(|&a| *hdr_map.get(&a).unwrap_or(&a))
                        .collect();
                    func.push_edge_args(&mapped)
                };
                let body_t = JumpTarget {
                    block: body_entry,
                    args: RangeU32::EMPTY,
                };
                let iter_exit_t = JumpTarget {
                    block: exit_t.block,
                    args: iter_exit_args,
                };
                func.blocks[cur_hdr_bb.index()].term = if back_is_then {
                    Terminator::Branch {
                        cond: iter_cond,
                        then_target: body_t,
                        else_target: iter_exit_t,
                    }
                } else {
                    Terminator::Branch {
                        cond: iter_cond,
                        then_target: iter_exit_t,
                        else_target: body_t,
                    }
                };

                let (latch_bb, body_map) =
                    clone_spine_iteration(func, &cs, body_entry, None, hdr_map);
                cur_in = back_args
                    .iter()
                    .map(|&a| *body_map.get(&a).unwrap_or(&a))
                    .collect();

                if iter + 1 < max_iters {
                    let next_hdr = func.new_block();
                    func.blocks[next_hdr.index()].loop_depth = outer_depth;
                    func.blocks[next_hdr.index()].is_cold = false;
                    func.blocks[latch_bb.index()].term = Terminator::Goto(JumpTarget {
                        block: next_hdr,
                        args: RangeU32::EMPTY,
                    });
                    cur_hdr_bb = next_hdr;
                } else {
                    // Final iteration: `cur_max` proved loop condition CANNOT hold again -> exit unconditionally!
                    let mut final_map: HashMap<ValueId, ValueId> = HashMap::default();
                    for (&p, &val) in params.iter().zip(&cur_in) {
                        final_map.insert(p, val);
                    }
                    let final_exit_args = if orig_exit_args.is_empty() {
                        RangeU32::EMPTY
                    } else {
                        let mapped: Vec<ValueId> = orig_exit_args
                            .iter()
                            .map(|&a| *final_map.get(&a).unwrap_or(&a))
                            .collect();
                        func.push_edge_args(&mapped)
                    };
                    func.blocks[latch_bb.index()].term = Terminator::Goto(JumpTarget {
                        block: exit_t.block,
                        args: final_exit_args,
                    });
                }
            }

            // Clean up original loop blocks (all now unreachable).
            for ov in old_header_insts {
                func.insts[ov.index()].mark_dead();
            }
            for &sb in &cs.spine {
                for &ov in &func.blocks[sb.index()].insts {
                    func.insts[ov.index()].mark_dead();
                }
                func.blocks[sb.index()].insts.clear();
                func.blocks[sb.index()].term = Terminator::Unreachable;
            }
            for &(_, cb, _) in &cs.side_exits {
                for &ov in &func.blocks[cb.index()].insts {
                    func.insts[ov.index()].mark_dead();
                }
                func.blocks[cb.index()].insts.clear();
                func.blocks[cb.index()].term = Terminator::Unreachable;
            }

            stats.loops_unrolled += 1;
            unrolled_any = true;
            break;
        }
        if !unrolled_any {
            break;
        }
    }
}

/// 4× Guarded Runtime Loop Unrolling (inspired by `forge-opt/src/runroll.rs`).
///
/// Matches counted/pointer-range single-block `do-while` self-loops (`iv_next = iv + step`,
/// `iv_next < limit` unsigned or `iv_next != limit` for `step == 1`) and emits a branchless
/// 4× fast loop guarded by `iv < limit && (limit - iv) >= 4 * step`, feeding the original
/// scalar tail loop for the remaining `0..3` iterations. Eliminates 3/4 of loop branches and
/// exposes `[base + iv + k*step]` addressing-mode displacement folding & 4-wide ILP!
fn run_runtime_unroll_4x(
    func: &mut Function,
    _initial_dom: &DomTree,
    runrolled_headers: &mut HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 100 {
        return;
    }
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = func.types.intern(
        TypeShape::Bool,
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );

    // Recompute DomTree/predecessors after each unrolled loop so newly inserted `fast_bb`
    // blocks never cause stale `dom.rpo_pos` indexing on a subsequent loop in the same function!
    for _pass in 0..4 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut unrolled_any = false;
        let candidates: Vec<BlockId> = dom.rpo.clone();
        for bb in candidates {
            if bb == BlockId(0)
                || runrolled_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
            {
                continue;
            }
        let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let (back_t, exit_t, back_is_then) = if then_t.block == bb && else_t.block != bb {
            (then_t, else_t, true)
        } else if else_t.block == bb && then_t.block != bb {
            (else_t, then_t, false)
        } else {
            continue;
        };

        // Require unique outside preheader with `Goto(bb)` so guard insertion is zero-phi clean.
        let outside_preds: Vec<BlockId> = preds[bb.index()]
            .iter()
            .copied()
            .filter(|&p| p != bb && dom.rpo_pos[p.index()] != u32::MAX)
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        let pre_init_args = match func.blocks[preheader.index()].term {
            Terminator::Goto(t) if t.block == bb => func.edge_arg_slice(t.args).to_vec(),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } if then_target.block == bb && else_target.block != bb => {
                func.edge_arg_slice(then_target.args).to_vec()
            }
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } if else_target.block == bb && then_target.block != bb => {
                func.edge_arg_slice(else_target.args).to_vec()
            }
            _ => continue,
        };

        let live_insts: Vec<ValueId> = func.blocks[bb.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        let is_zero_cost_noop = |v: ValueId| -> bool {
            let r = func.inst(v);
            r.op == Opcode::Copy
                || (r.op == Opcode::Cast
                    && matches!(
                        crate::ir::decode_cast(r.aux),
                        kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                    ))
        };
        let has_simd128 = live_insts
            .iter()
            .any(|&v| func.inst(v).op == Opcode::Simd128);
        let non_noop_len = live_insts
            .iter()
            .filter(|&&v| !is_zero_cost_noop(v))
            .count();
        let unroll_factor: u64 = if has_simd128 { 2 } else { 4 };
        if live_insts.is_empty()
            || (has_simd128 && (non_noop_len > 18 || live_insts.len() > 48))
            || (!has_simd128 && live_insts.len() > 22)
        {
            continue;
        }
        // Only unroll loops that access memory, had memory accesses promoted to scalars,
        // or have non-trivial bodies (`>= 8` insts) — tiny pure-arithmetic loops like `sum(0..n)`
        // are dependency-chain bound and would only bloat `.text` with a 3-block guard+tail!
        let has_mem_op = live_insts
            .iter()
            .any(|&v| matches!(func.inst(v).op, Opcode::Load | Opcode::Store));
        if !has_mem_op && !has_simd128 && stats.scalars_promoted == 0 && live_insts.len() < 8 {
            continue;
        }
        let all_unrollable = live_insts.iter().all(|&v| {
            !matches!(
                func.inst(v).op,
                Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::Fence
                    | Opcode::SlotAddr
                    | Opcode::CopyBytes
                    | Opcode::SimdWide
                    | Opcode::BoundsCheck
            )
        });
        if !all_unrollable {
            continue;
        }

        let params = func.blocks[bb.index()].params.clone();
        let back_args = func.edge_arg_slice(back_t.args).to_vec();
        if back_args.len() != params.len() || pre_init_args.len() != params.len() {
            continue;
        }

        // Collect all defs inside `bb` and find any live-out `bb_defs` used in blocks outside `bb`.
        // If `exit_t.block` has `bb` as its sole predecessor and dominates all external uses
        // (standard LCSSA condition for single-exit loops!), we lift those live-outs into
        // `BlockParam`s on `exit_t.block` so both `fast_bb` and scalar tail `bb` merge cleanly!
        let mut bb_defs: HashSet<ValueId> = HashSet::default();
        for &p in &params {
            bb_defs.insert(p);
        }
        for &iv in &live_insts {
            bb_defs.insert(iv);
        }
        let mut live_out_order: Vec<ValueId> = Vec::new();
        let mut live_out_seen: HashSet<ValueId> = HashSet::default();
        let mut escapes_non_exit = false;
        let exit_sole_pred_is_bb = preds[exit_t.block.index()]
            .iter()
            .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
            .all(|&p| p == bb);
        for (bi, blk) in func.blocks.iter().enumerate() {
            let ob = BlockId(bi as u32);
            if ob == bb || bi >= dom.rpo_pos.len() || dom.rpo_pos[bi] == u32::MAX {
                continue;
            }
            let ob_dom_by_exit = exit_sole_pred_is_bb && dom.dominates(exit_t.block, ob);
            let mut record_use = |op: ValueId| {
                if bb_defs.contains(&op) {
                    if !ob_dom_by_exit {
                        escapes_non_exit = true;
                    } else if live_out_seen.insert(op) {
                        live_out_order.push(op);
                    }
                }
            };
            for &iv in &blk.insts {
                if func.inst(iv).is_dead() {
                    continue;
                }
                func.for_each_operand(iv, &mut record_use);
            }
            check_term_operands(func, ob, &mut record_use);
            if escapes_non_exit {
                break;
            }
        }
        if escapes_non_exit {
            continue;
        }

        // Pattern-match counted/pointer induction:
        // - `back_is_then`: `(iv_next < limit)` unsigned 64-bit, or `(iv_next != limit)` with `step == 1`
        // - `!back_is_then`: `(iv_next == limit)` with `step == 1` (e.g. `slice::Iter::next`)
        let crec = func.inst(cond);
        if crec.op != Opcode::BinOp || crec.is_signed() {
            continue;
        }
        let cmp_op = decode_binop(crec.aux);
        let valid_cmp = (back_is_then && matches!(cmp_op, BinaryOp::Lt | BinaryOp::Ne))
            || (!back_is_then && cmp_op == BinaryOp::Eq);
        if !valid_cmp {
            continue;
        }
        let is_8b_addr_or_u64 = |ty: kfrc_body::TyId| -> bool {
            func.scalar_int_info(ty) == Some((64, false))
                || (func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                    && !matches!(func.types.shape(ty), TypeShape::Float { .. }))
        };
        let lhs_v = ValueId(crec.a);
        let rhs_v = ValueId(crec.b);
        let try_pair = |cand_next: ValueId, cand_lim: ValueId| -> Option<(usize, ValueId, u64)> {
            if bb_defs.contains(&cand_lim) {
                return None;
            }
            if !is_8b_addr_or_u64(func.ty(cand_next)) || !is_8b_addr_or_u64(func.ty(cand_lim)) {
                return None;
            }
            let p_next = peel_ptr_copy(func, cand_next);
            let iv_idx = back_args
                .iter()
                .position(|&a| peel_ptr_copy(func, a) == p_next)?;
            let step = match_iv_step(func, cand_next, params[iv_idx])?;
            if step == 0 || step > 64 || (matches!(cmp_op, BinaryOp::Ne | BinaryOp::Eq) && step != 1) {
                return None;
            }
            Some((iv_idx, cand_lim, step))
        };
        let matched = try_pair(lhs_v, rhs_v).or_else(|| {
            if matches!(cmp_op, BinaryOp::Eq | BinaryOp::Ne) {
                try_pair(rhs_v, lhs_v)
            } else {
                None
            }
        });
        let Some((iv_idx, limit, step)) = matched else {
            continue;
        };
        let step_k = step * unroll_factor;

        // If any live-out `bb_defs` were used outside `bb` (under LCSSA dominance of `exit_t.block`),
        // lift them into `BlockParam`s on `exit_t.block` now!
        let mut exit_t = exit_t;
        if !live_out_order.is_empty() {
            let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
            let mut new_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
            for &lv in &live_out_order {
                let ep = func.add_block_param(exit_t.block, func.ty(lv));
                lcssa_map.insert(lv, ep);
                new_exit_args.push(lv);
            }
            exit_t.args = func.push_edge_args(&new_exit_args);
            func.blocks[bb.index()].term = if back_is_then {
                Terminator::Branch {
                    cond,
                    then_target: back_t,
                    else_target: exit_t,
                }
            } else {
                Terminator::Branch {
                    cond,
                    then_target: exit_t,
                    else_target: back_t,
                }
            };
            for bi in 0..func.blocks.len() {
                let ob = BlockId(bi as u32);
                if ob != bb {
                    remap_block_operands(func, ob, &lcssa_map);
                }
            }
        }

        // Helper: transmute 8-byte pointer/u64 to `u64` inside `dst_bb`.
        let as_u64 = |func: &mut Function, dst_bb: BlockId, v: ValueId| -> ValueId {
            if func.scalar_int_info(func.ty(v)) == Some((64, false)) {
                v
            } else {
                func.append_inst(
                    dst_bb,
                    InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        crate::ir::encode_cast(kfrc_body::CastKind::Transmute),
                        v.0,
                        0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                )
            }
        };

        // Patch `preheader` (or a fresh `guard_bb` when `preheader` is a rotated `Branch` guard)
        // FIRST so `limit_fast = (u64)limit - step_k` dominates `fast_bb` with zero per-iter `sub`!
        let guard_bb = match func.blocks[preheader.index()].term {
            Terminator::Goto(_) => preheader,
            Terminator::Branch {
                cond: pcond,
                then_target,
                else_target,
            } => {
                let g = func.new_block();
                func.blocks[g.index()].loop_depth = func.blocks[preheader.index()].loop_depth;
                func.blocks[g.index()].is_cold = false;
                let g_target = JumpTarget {
                    block: g,
                    args: RangeU32::EMPTY,
                };
                func.blocks[preheader.index()].term = if then_target.block == bb {
                    Terminator::Branch {
                        cond: pcond,
                        then_target: g_target,
                        else_target,
                    }
                } else {
                    Terminator::Branch {
                        cond: pcond,
                        then_target,
                        else_target: g_target,
                    }
                };
                g
            }
            _ => unreachable!(),
        };
        let iv0 = pre_init_args[iv_idx];
        let iv0_u64 = as_u64(func, guard_bb, iv0);
        let lim_u64_pre = as_u64(func, guard_bb, limit);
        let ck_id = func.add_const(ConstData::Scalar(u128::from(step_k)));
        let ck_pre = func.append_inst(
            guard_bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, ck_id.0, 0, 0),
            u64_ty,
            ValueFact::Const(step_k),
        );
        let lt0 = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::Lt),
                iv0_u64.0,
                lim_u64_pre.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let rem0 = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::Sub),
                lim_u64_pre.0,
                iv0_u64.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let ge_k = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::Ge),
                rem0.0,
                ck_pre.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let enter_fast = func.append_inst(
            guard_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::BitAnd),
                lt0.0,
                ge_k.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );

        // Dedicated `fast_pre_bb` (`Goto(fast_bb)`) when `has_simd128` so `LoopXmmPlan` pins XMMs,
        // AND hosts `limit_fast = lim_u64_pre - step_k` (proven non-underflowing on the fast path!).
        let fast_pre_bb = func.new_block();
        func.blocks[fast_pre_bb.index()].loop_depth = func.blocks[guard_bb.index()].loop_depth;
        func.blocks[fast_pre_bb.index()].is_cold = false;
        let limit_fast = func.append_inst(
            fast_pre_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::Sub),
                lim_u64_pre.0,
                ck_pre.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );

        // Build `fast_bb` (`unroll_factor`x branchless unrolled loop) and `check_tail_bb`!
        let fast_bb = func.new_block();
        func.blocks[fast_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
        func.blocks[fast_bb.index()].is_cold = false;
        let mut fast_params = Vec::with_capacity(params.len());
        for &p in &params {
            fast_params.push(func.add_block_param(fast_bb, func.ty(p)));
        }

        // Unroll `unroll_factor` copies of `live_insts` (skipping the dead intermediate `cond` comparisons!).
        let mut cur_in: Vec<ValueId> = fast_params.clone();
        let mut iter_cur_in: Vec<Vec<ValueId>> = Vec::with_capacity(unroll_factor as usize + 1);
        iter_cur_in.push(cur_in.clone());
        let mut last_map: HashMap<ValueId, ValueId> = HashMap::default();
        for _iter in 0..unroll_factor {
            let mut map: HashMap<ValueId, ValueId> = HashMap::default();
            for (&p, &val) in params.iter().zip(&cur_in) {
                map.insert(p, val);
            }
            for &iv in &live_insts {
                if iv == cond {
                    continue;
                }
                let cloned = clone_inst_into_block(func, fast_bb, iv, &map);
                map.insert(iv, cloned);
            }
            cur_in = back_args
                .iter()
                .map(|&a| *map.get(&a).unwrap_or(&a))
                .collect();
            iter_cur_in.push(cur_in.clone());
            last_map = map;
        }

        // Wave F3: Reassociate 4-way wrapping `Add` reduction chains (`(((acc + x0) + x1) + x2) + x3`
        // -> `acc + ((x0 + x1) + (x2 + x3))`) to cut the loop-carried latency chain from 4 cycles to 1!
        if unroll_factor == 4 {
            for (pi, &acc_bp) in fast_params.iter().enumerate() {
                if pi == iv_idx {
                    continue;
                }
                let a1 = iter_cur_in[1][pi];
                let a2 = iter_cur_in[2][pi];
                let a3 = iter_cur_in[3][pi];
                let a4 = iter_cur_in[4][pi];
                let extract_add_rhs = |f: &Function, v: ValueId, prev: ValueId| -> Option<ValueId> {
                    let r = f.inst(v);
                    if r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Add {
                        if ValueId(r.a) == prev {
                            Some(ValueId(r.b))
                        } else if ValueId(r.b) == prev {
                            Some(ValueId(r.a))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let (Some(x0), Some(x1), Some(x2), Some(x3)) = (
                    extract_add_rhs(func, a1, acc_bp),
                    extract_add_rhs(func, a2, a1),
                    extract_add_rhs(func, a3, a2),
                    extract_add_rhs(func, a4, a3),
                ) && ![x0, x1, x2, x3].contains(&a1)
                    && ![x0, x1, x2, x3].contains(&a2)
                    && ![x0, x1, x2, x3].contains(&a3)
                    && func.scalar_int_info(func.ty(acc_bp)).is_some()
                {
                    // Ensure `a1, a2, a3` are ONLY used by the chain `a1 -> a2 -> a3 -> a4`.
                    let mut chain_only = true;
                    for &fv in &func.blocks[fast_bb.index()].insts {
                        if fv == a2 || fv == a3 || fv == a4 || func.inst(fv).is_dead() {
                            continue;
                        }
                        func.for_each_operand(fv, |op| {
                            if op == a1 || op == a2 || op == a3 {
                                chain_only = false;
                            }
                        });
                    }
                    if chain_only {
                        let acc_ty = func.ty(acc_bp);
                        let add_aux = crate::ir::encode_binop(BinaryOp::Add);
                        let s01 = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, x0.0, x1.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        let s23 = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, x2.0, x3.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        let s0123 = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, s01.0, s23.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        let a4_new = func.append_inst(
                            fast_bb,
                            InstRec::new(Opcode::BinOp, AliasDomain::NONE, add_aux, acc_bp.0, s0123.0),
                            acc_ty,
                            ValueFact::Unknown,
                        );
                        func.insts[a1.index()].mark_dead();
                        func.insts[a2.index()].mark_dead();
                        func.insts[a3.index()].mark_dead();
                        func.insts[a4.index()].mark_dead();
                        cur_in[pi] = a4_new;
                        for v_mut in last_map.values_mut() {
                            if *v_mut == a4 {
                                *v_mut = a4_new;
                            }
                        }
                    }
                }
            }
        }

        // At end of `fast_bb`: check `(u64)iv_k <= limit_fast` (single `cmp + jbe`, zero `sub`!).
        let iv4 = cur_in[iv_idx];
        let iv4_u64_fast = as_u64(func, fast_bb, iv4);
        let again4 = func.append_inst(
            fast_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::Le),
                iv4_u64_fast.0,
                limit_fast.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );

        // `check_tail_bb` (sole pred = `fast_bb`): pass `cur_in` via `BlockParam`s on `check_tail_bb`
        // so `fast_bb`'s exit edge carries all 16B SIMD accumulators as explicit exit-edge args,
        // enabling `LoopXmmPlan` to sink cross-domain `movq`/`movhlps` unpacks completely out of `fast_bb`!
        let check_tail_bb = func.new_block();
        func.blocks[check_tail_bb.index()].loop_depth =
            func.blocks[bb.index()].loop_depth.saturating_sub(1);
        func.blocks[check_tail_bb.index()].is_cold = false;
        let mut check_tail_params = Vec::with_capacity(cur_in.len());
        let mut tail_val_map: HashMap<ValueId, ValueId> = HashMap::default();
        for &cv in &cur_in {
            let tp = func.add_block_param(check_tail_bb, func.ty(cv));
            check_tail_params.push(tp);
            tail_val_map.insert(cv, tp);
        }
        let iv4_tail_param = check_tail_params[iv_idx];
        let iv4_u64_tail = as_u64(func, check_tail_bb, iv4_tail_param);
        let lim_u64_tail = as_u64(func, check_tail_bb, limit);
        let need_tail = func.append_inst(
            check_tail_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                crate::ir::encode_binop(BinaryOp::Lt),
                iv4_u64_tail.0,
                lim_u64_tail.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let tail_args = func.push_edge_args(&check_tail_params);
        let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
        let exit_args3 = if exit_args_orig.is_empty() {
            RangeU32::EMPTY
        } else {
            let mapped: Vec<ValueId> = exit_args_orig
                .iter()
                .map(|&a| {
                    let from_fast = *last_map.get(&a).unwrap_or(&a);
                    *tail_val_map.get(&from_fast).unwrap_or(&from_fast)
                })
                .collect();
            func.push_edge_args(&mapped)
        };
        func.blocks[check_tail_bb.index()].term = Terminator::Branch {
            cond: need_tail,
            then_target: JumpTarget {
                block: bb,
                args: tail_args,
            },
            else_target: JumpTarget {
                block: exit_t.block,
                args: exit_args3,
            },
        };

        let fast_back_args = func.push_edge_args(&cur_in);
        let fast_exit_args = func.push_edge_args(&cur_in);
        func.blocks[fast_bb.index()].term = Terminator::Branch {
            cond: again4,
            then_target: JumpTarget {
                block: fast_bb,
                args: fast_back_args,
            },
            else_target: JumpTarget {
                block: check_tail_bb,
                args: fast_exit_args,
            },
        };

        let pre_fast_args = func.push_edge_args(&pre_init_args);
        let pre_tail_args = func.push_edge_args(&pre_init_args);
        func.blocks[fast_pre_bb.index()].term = Terminator::Goto(JumpTarget {
            block: fast_bb,
            args: pre_fast_args,
        });
        func.blocks[guard_bb.index()].term = Terminator::Branch {
            cond: enter_fast,
            then_target: JumpTarget {
                block: fast_pre_bb,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb,
                args: pre_tail_args,
            },
        };

        runrolled_headers.insert(bb);
        runrolled_headers.insert(fast_bb);
        stats.loops_runrolled += 1;
        unrolled_any = true;
        break;
        }
        if !unrolled_any {
            break;
        }
    }
}

/// Stage 2 ④ (Blueprint §4.4 ③): Minimal `LoopIdiomRecognize` core (`memcpy`/`CopyBytes` & `memset`).
///
/// Recognizes single-block rotated counted loops `for i in 0..limit`:
/// 1. Disjoint element-copy (`dst[i] = src[i]` where `!write_may_clobber_read(dst, src)`)
///    -> lowered directly to `Opcode::CopyBytes(dst, src, limit, elem_sz)`.
/// 2. Dynamic byte-fill (`dst[i] = val_u8` where `val_u8` is loop-invariant and `limit` is not
///    a tiny constant `<= 32`) -> lowered to `Call("memset", [dst, zext(val_u8), limit])`.
fn run_loop_idiom_recognize(func: &mut Function, stats: &mut LoopOptStats) {
    let n_blocks = func.blocks.len();
    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n_blocks];
    for (bi, b) in func.blocks.iter().enumerate() {
        let src = BlockId(bi as u32);
        b.term.for_each_target(|t| {
            let ti = t.block.index();
            if ti < n_blocks && !preds[ti].contains(&src) {
                preds[ti].push(src);
            }
        });
    }
    for bi in 0..n_blocks {
        let bb = BlockId(bi as u32);
        let blk = &func.blocks[bi];
        if blk.loop_depth == 0 || blk.is_cold || blk.params.len() != 1 || preds[bi].len() != 2 {
            continue;
        }
        let iv = blk.params[0];
        let Some(pre_bb) = preds[bi].iter().copied().find(|&p| p != bb) else {
            continue;
        };
        if !preds[bi].contains(&bb) {
            continue;
        }
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = blk.term
        else {
            continue;
        };
        let (back_target, exit_target, cont_on_true) = if then_target.block == bb
            && else_target.block != bb
        {
            (then_target, else_target, true)
        } else if else_target.block == bb && then_target.block != bb {
            (else_target, then_target, false)
        } else {
            continue;
        };
        if !exit_target.args.is_empty() {
            continue;
        }
        let back_args = func.edge_arg_slice(back_target.args);
        if back_args.len() != 1 {
            continue;
        }
        let iv_next = back_args[0];
        // Preheader must initialize `iv` to `0`.
        let mut init_zero = false;
        func.blocks[pre_bb.index()].term.for_each_target(|t| {
            if t.block == bb {
                let args = func.edge_arg_slice(t.args);
                if args.len() == 1 && const_u64(func, args[0]) == Some(0) {
                    init_zero = true;
                }
            }
        });
        if !init_zero {
            continue;
        }
        // Check `iv_next = iv + 1` (unsigned step +1).
        let iv_next_rec = func.inst(iv_next);
        if iv_next_rec.is_dead()
            || iv_next_rec.op != Opcode::BinOp
            || decode_binop(iv_next_rec.aux) != BinaryOp::Add
        {
            continue;
        }
        let step_ok = (ValueId(iv_next_rec.a) == iv && const_u64(func, ValueId(iv_next_rec.b)) == Some(1))
            || (ValueId(iv_next_rec.b) == iv && const_u64(func, ValueId(iv_next_rec.a)) == Some(1));
        if !step_ok {
            continue;
        }
        // Check exit condition: `iv_next < limit` or `iv_next != limit` (continuing on true),
        // or `iv_next >= limit` / `iv_next == limit` (continuing on false).
        let cond_rec = func.inst(cond);
        if cond_rec.is_dead() || cond_rec.op != Opcode::BinOp || cond_rec.is_signed() {
            continue;
        }
        let cond_op = decode_binop(cond_rec.aux);
        let limit = match (cont_on_true, cond_op) {
            (true, BinaryOp::Lt | BinaryOp::Ne) if ValueId(cond_rec.a) == iv_next => {
                ValueId(cond_rec.b)
            }
            (true, BinaryOp::Gt | BinaryOp::Ne) if ValueId(cond_rec.b) == iv_next => {
                ValueId(cond_rec.a)
            }
            (false, BinaryOp::Ge | BinaryOp::Eq) if ValueId(cond_rec.a) == iv_next => {
                ValueId(cond_rec.b)
            }
            (false, BinaryOp::Le | BinaryOp::Eq) if ValueId(cond_rec.b) == iv_next => {
                ValueId(cond_rec.a)
            }
            _ => continue,
        };
        let mut defined_in_loop: HashSet<ValueId> = HashSet::default();
        defined_in_loop.insert(iv);
        for &v in &func.blocks[bi].insts {
            if !func.inst(v).is_dead() {
                defined_in_loop.insert(v);
            }
        }
        if defined_in_loop.contains(&limit) {
            continue;
        }
        // Soundness check: rotated `do-while` executes `>= 1` iteration, so `limit >= 1` MUST be
        // guaranteed on entry (either via `ValueFact` or preheader `Branch` guard `limit > 0` / `!= 0`).
        let limit_positive = match func.fact(limit) {
            ValueFact::Const(c) => c >= 1,
            ValueFact::UnsignedRange { min, .. } => min >= 1,
            ValueFact::NonNull => true,
            _ => {
                if let Terminator::Branch {
                    cond: pcond,
                    then_target: pthen,
                    else_target: pelse,
                } = func.blocks[pre_bb.index()].term
                {
                    let prec = func.inst(pcond);
                    if !prec.is_dead() && prec.op == Opcode::BinOp && !prec.is_signed() {
                        let pop = decode_binop(prec.aux);
                        let enters_on_true = pthen.block == bb && pelse.block != bb;
                        let enters_on_false = pelse.block == bb && pthen.block != bb;
                        let pa = ValueId(prec.a);
                        let pb = ValueId(prec.b);
                        (enters_on_true
                            && ((matches!(pop, BinaryOp::Gt | BinaryOp::Ne)
                                && pa == limit
                                && const_u64(func, pb) == Some(0))
                                || (matches!(pop, BinaryOp::Lt | BinaryOp::Ne)
                                    && pb == limit
                                    && const_u64(func, pa) == Some(0))))
                            || (enters_on_false
                                && matches!(pop, BinaryOp::Eq)
                                && ((pa == limit && const_u64(func, pb) == Some(0))
                                    || (pb == limit && const_u64(func, pa) == Some(0))))
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        if !limit_positive {
            continue;
        }
        // Ensure NO value defined in `bb` is used outside `bb`.
        let mut live_out = false;
        for (obi, oblk) in func.blocks.iter().enumerate() {
            if obi == bi {
                continue;
            }
            for &ov in &oblk.insts {
                if func.inst(ov).is_dead() {
                    continue;
                }
                func.for_each_operand(ov, |op| {
                    if defined_in_loop.contains(&op) {
                        live_out = true;
                    }
                });
                if live_out {
                    break;
                }
            }
            if live_out {
                break;
            }
            match &oblk.term {
                Terminator::Return(Some(rv)) if defined_in_loop.contains(rv) => live_out = true,
                Terminator::Branch { cond: c, .. } if defined_in_loop.contains(c) => {
                    live_out = true;
                }
                Terminator::Switch { discriminant: d, .. } if defined_in_loop.contains(d) => {
                    live_out = true;
                }
                _ => {}
            }
            oblk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if defined_in_loop.contains(&a) {
                        live_out = true;
                    }
                }
            });
            if live_out {
                break;
            }
        }
        if live_out {
            continue;
        }

        // Scan loop body: allow ONLY `{iv_next, cond, IndexAddr, Const, Copy, PtrToPtr}`
        // plus either `(1 Load + 1 Store)` (CopyBytes) or `(0 Load + 1 Store)` (memset)!
        let mut loads: Vec<ValueId> = Vec::new();
        let mut stores: Vec<ValueId> = Vec::new();
        let mut pure_ok = true;
        for &v in &func.blocks[bi].insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Load => loads.push(v),
                Opcode::Store => stores.push(v),
                Opcode::Const | Opcode::Copy | Opcode::IndexAddr | Opcode::Assume => {}
                Opcode::Cast
                    if matches!(
                        crate::ir::decode_cast(r.aux),
                        kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                    ) => {}
                Opcode::BinOp if v == iv_next || v == cond => {}
                _ => {
                    pure_ok = false;
                    break;
                }
            }
        }
        if !pure_ok || stores.len() != 1 || loads.len() > 1 {
            continue;
        }

        let trace_indexed_iv =
            |f: &Function, mut ptr: ValueId, expected_stride: u32| -> Option<ValueId> {
                for _ in 0..4 {
                    let r = f.inst(ptr);
                    match r.op {
                        Opcode::Copy => ptr = ValueId(r.a),
                        Opcode::Cast
                            if matches!(
                                crate::ir::decode_cast(r.aux),
                                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                            ) =>
                        {
                            ptr = ValueId(r.a);
                        }
                        Opcode::IndexAddr if r.aux == expected_stride && ValueId(r.b) == iv => {
                            let base = ValueId(r.a);
                            if !defined_in_loop.contains(&base) {
                                return Some(base);
                            }
                            return None;
                        }
                        _ => return None,
                    }
                }
                None
            };

        let st_v = stores[0];
        let st_rec = func.inst(st_v);
        if st_rec.aux != 0 {
            continue;
        }
        let st_val = ValueId(st_rec.b);
        let elem_sz = crate::summary::mem_access_bytes(func, func.ty(st_val));
        if !matches!(elem_sz, 1 | 2 | 4 | 8) {
            continue;
        }
        let Some(dst_base) = trace_indexed_iv(func, ValueId(st_rec.a), elem_sz as u32) else {
            continue;
        };

        let unit_ty = func.types.intern(
            TypeShape::Unit,
            Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
        );

        // Pattern A: Element Copy (`dst[i] = src[i]`, disjoint AliasDomains -> `CopyBytes`).
        if loads.len() == 1 {
            let ld_v = loads[0];
            let ld_rec = func.inst(ld_v);
            if ld_rec.aux != 0 || st_val != ld_v {
                continue;
            }
            let Some(src_base) = trace_indexed_iv(func, ValueId(ld_rec.a), elem_sz as u32) else {
                continue;
            };
            if src_base == dst_base {
                continue;
            }
            let esc = func.blocks[bi].escape_out;
            if write_may_clobber_read(st_rec.alias, ld_rec.alias, esc) {
                continue;
            }
            for &v in &func.blocks[bi].insts {
                func.insts[v.index()].mark_dead();
            }
            func.insts[iv.index()].mark_dead();
            func.blocks[bi].params.clear();
            func.blocks[bi].insts.clear();
            let (es, el) = func.push_extra(&[dst_base.0, src_base.0, limit.0]);
            func.append_inst(
                bb,
                InstRec::new(Opcode::CopyBytes, st_rec.alias, elem_sz as u32, es, el),
                unit_ty,
                ValueFact::Unknown,
            );
            func.blocks[bi].term = Terminator::Goto(exit_target);
            func.blocks[pre_bb.index()].term.for_each_target_mut(|t| {
                if t.block == bb {
                    t.args = RangeU32::EMPTY;
                }
            });
            stats.loops_idiom_lowered += 1;
            continue;
        }

        // Pattern B: Dynamic Byte Fill (`dst[i] = val_u8` -> `Call("memset", [dst, zext(val), limit])`).
        // Leave small compile-time constants `<= 32` to `run_const_trip_full_unroll` + `Store-Merge`!
        if loads.is_empty()
            && elem_sz == 1
            && !defined_in_loop.contains(&st_val)
            && const_u64(func, limit).is_none_or(|c| c > 32)
        {
            let u32_ty = func.types.intern(
                TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W32,
                    signed: false,
                },
                Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
            );
            let dst_ty = func.ty(dst_base);
            for &v in &func.blocks[bi].insts {
                func.insts[v.index()].mark_dead();
            }
            func.insts[iv.index()].mark_dead();
            func.blocks[bi].params.clear();
            func.blocks[bi].insts.clear();
            let val_u32 = func.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    crate::ir::encode_cast(kfrc_body::CastKind::IntToInt),
                    st_val.0,
                    0,
                ),
                u32_ty,
                ValueFact::UnsignedRange { min: 0, max: 255 },
            );
            let callee_id = func.add_callee(crate::ir::CalleeDecl {
                symbol: "memset".to_owned(),
                abi: kfrc_body::FunctionAbi {
                    args: vec![
                        kfrc_body::PassMode::Direct,
                        kfrc_body::PassMode::Direct,
                        kfrc_body::PassMode::Direct,
                    ],
                    ret: kfrc_body::PassMode::Direct,
                    c_variadic: false,
                },
                calling_conv: crate::ir::CallingConv::SysV,
                atomic_kind: None,
            });
            let (es, el) = func.push_extra(&[dst_base.0, val_u32.0, limit.0]);
            func.append_inst(
                bb,
                InstRec::new(Opcode::Call, st_rec.alias, callee_id.0, es, el),
                dst_ty,
                ValueFact::Unknown,
            );
            func.blocks[bi].term = Terminator::Goto(exit_target);
            func.blocks[pre_bb.index()].term.for_each_target_mut(|t| {
                if t.block == bb {
                    t.args = RangeU32::EMPTY;
                }
            });
            stats.loops_idiom_lowered += 1;
        }
    }
}
