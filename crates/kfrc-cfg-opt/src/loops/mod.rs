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

mod autovec;
mod carried_load;
pub mod bump;
pub mod cloner;
pub mod heap_opt;
mod idiom;
mod pointer_fill;
mod licm_bce;
pub mod peel;
mod promote;
pub mod scev;
pub(crate) mod scaled_iv;
mod unroll;
pub mod vplan;

pub use self::autovec::count_guardless_vectorizable_loops;
pub use self::cloner::FullUnrollBudget;
pub use self::unroll::{run_full_unroll, run_runtime_unroll};
use self::autovec::run_guardless_simd_autovec;
use self::idiom::run_loop_idiom_recognize;
use self::licm_bce::{run_alias_licm, run_loop_rotate, run_semantic_bce};
use self::promote::run_loop_scalar_promote;
use self::unroll::{match_iv_step, peel_ptr_copy};

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};

use kfrc_cfg_ir::alias::{AliasDomain, write_may_clobber_read};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, FuncFlags, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, ValueId, decode_binop,
};
use crate::PassEnv;
use crate::forward::CalleeProvider;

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
    pub loop_perceus_hoisted: u32,
}

/// Callee-aware hot-loop and heap-elision passes using interprocedural `fnattr`
/// (`no_write` / `nocapture`) and `PassEnv` per-pass disable/verify hooks.
pub fn optimize_loops_and_heap_with_callees(
    func: &mut Function,
    callees: &dyn CalleeProvider,
) -> LoopOptStats {
    optimize_loops_and_heap_with_semantic(func, callees, None)
}

/// Callee-aware hot-loop and heap-elision passes wired to the pipeline [`crate::OptCache`]
/// (`SemanticAnalysis` + `DomRelationTable` epoch cache).
pub fn optimize_loops_and_heap_with_semantic(
    func: &mut Function,
    callees: &dyn CalleeProvider,
    mut opt_cache: Option<&mut crate::OptCache>,
) -> LoopOptStats {
    let env = PassEnv::get();
    let flags = func.compute_flags();
    let mut stats = LoopOptStats::default();
    let sem_wiring = !env.is_disabled("semantic_query_wiring");

    // Always run Perceus in-place reuse & non-escaping heap-to-stack promotion when heap ops exist.
    if flags.has(FuncFlags::HAS_HEAP_OPS) {
        if !env.is_disabled("perceus") {
            let prev = stats.perceus_reuses;
            run_perceus_heap_reuse(func, &mut stats);
            if stats.perceus_reuses > prev {
                func.bump_mem_epoch();
                func.bump_def_epoch();
            }
            env.post_pass(func, "perceus");
        }
        if !env.is_disabled("heap2stack") {
            let prev = stats.heap_elided_to_stack;
            run_heap_to_stack_elision(func, &mut stats);
            if stats.heap_elided_to_stack > prev {
                func.bump_mem_epoch();
                func.bump_def_epoch();
            }
            env.post_pass(func, "heap2stack");
        }
        if func.has_loops && !env.is_disabled("loop_perceus") {
            let lp = heap_opt::run_loop_carried_perceus(func, callees);
            if lp > 0 {
                stats.loop_perceus_hoisted += lp;
                func.bump_cfg_epoch();
                func.bump_mem_epoch();
                func.bump_def_epoch();
                if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(func) {
                    panic!("verify post-loop_perceus `{}` failed: {e}", func.symbol);
                }
                env.post_pass(func, "loop_perceus");
            }
        }
    }

    if !func.has_loops {
        if flags.has(FuncFlags::HAS_BOUNDS_CHECK) && !env.is_disabled("bce") {
            let dom = DomTree::build(func);
            let sem_snap = if sem_wiring && !env.is_disabled("lattice") {
                opt_cache
                    .as_deref_mut()
                    .map(|c| c.semantic(func, true).clone())
            } else {
                None
            };
            run_semantic_bce(func, &dom, sem_snap.as_ref(), &mut stats);
            env.post_pass(func, "bce");
        }
        return stats;
    }

    // Build `DomTree` lazily once and only rebuild when a sub-pass actually mutates the CFG!
    let mut dom = DomTree::build(func);
    let mut dom_dirty = false;

    // Run SCEV-powered BCE BEFORE loop rotation so affine `i < n` / `i + k < n` / countdown
    // `i - 1 < n` checks (both `Opcode::BoundsCheck` and real rustc MIR `Branch` checks)
    // vanish while the header guard is still intact, unlocking cleaner rotation and VPlan!
    if !env.is_disabled("bce") {
        let sem_snap = if sem_wiring
            && !env.is_disabled("lattice")
            && !env.is_disabled("scev_semantic_bounds")
        {
            opt_cache
                .as_deref_mut()
                .map(|c| c.semantic(func, true).clone())
        } else if sem_wiring && !env.is_disabled("lattice") {
            opt_cache
                .as_deref()
                .and_then(|c| c.semantic_if_fresh(func))
                .cloned()
        } else {
            None
        };
        if scev::run_scev_bce(func, &dom, sem_snap.as_ref(), &mut stats) {
            func.analyze_cfg_and_escapes();
            func.recompute_uses();
            func.bump_cfg_epoch();
            func.bump_def_epoch();
            dom_dirty = true;
        }
        env.post_pass(func, "scev_bce");
    }

    if dom_dirty {
        dom = DomTree::build(func);
        dom_dirty = false;
    }

    if !env.is_disabled("rotate") {
        let prev_rot = stats.loops_rotated;
        run_loop_rotate(func, &dom, &mut stats);
        if stats.loops_rotated > prev_rot {
            func.analyze_cfg_and_escapes();
            func.bump_cfg_epoch();
            func.bump_def_epoch();
            dom_dirty = true;
        }
        env.post_pass(func, "rotate");
    }

    if dom_dirty {
        dom = DomTree::build(func);
        dom_dirty = false;
    }
    if !env.is_disabled("bce") {
        let sem_snap = if flags.has(FuncFlags::HAS_BOUNDS_CHECK)
            && sem_wiring
            && !env.is_disabled("lattice")
        {
            opt_cache
                .as_deref_mut()
                .map(|c| c.semantic(func, true).clone())
        } else if sem_wiring && !env.is_disabled("lattice") {
            opt_cache
                .as_deref()
                .and_then(|c| c.semantic_if_fresh(func))
                .cloned()
        } else {
            None
        };
        if flags.has(FuncFlags::HAS_BOUNDS_CHECK) {
            run_semantic_bce(func, &dom, sem_snap.as_ref(), &mut stats);
        }
        if scev::run_scev_bce(func, &dom, sem_snap.as_ref(), &mut stats) {
            func.analyze_cfg_and_escapes();
            func.recompute_uses();
            func.bump_cfg_epoch();
            func.bump_def_epoch();
            dom_dirty = true;
        }
        env.post_pass(func, "bce");
    }
    if dom_dirty {
        dom = DomTree::build(func);
        dom_dirty = false;
    }
    if !env.is_disabled("licm") {
        let sem_vals = if sem_wiring {
            opt_cache
                .as_deref()
                .and_then(|c| c.semantic_if_fresh(func))
                .map(|s| s.vals.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        run_alias_licm(func, &dom, callees, &sem_vals, &mut stats);
        env.post_pass(func, "licm");
    }
    if !env.is_disabled("promote") {
        run_loop_scalar_promote(func, callees, &mut stats);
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
        pointer_fill::run(func, &mut stats);
        run_loop_idiom_recognize(func, &mut stats);
        if stats.loops_idiom_lowered > prev_id {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "loop_idiom");
    }
    if !env.is_disabled("vplan") {
        let prev_v = stats.loops_vectorized;
        let allow_cpuid_mv = !env.is_disabled("cpuid_mv");
        vplan::run_vplan_vectorize(func, &mut runrolled_headers, allow_cpuid_mv, &mut stats);
        if stats.loops_vectorized > prev_v {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
            if env.verify
                && let Err(e) = kfrc_cfg_ir::verify::verify_function(func)
            {
                panic!("verify post-vplan `{}` failed: {e}", func.symbol);
            }
        }
        env.post_pass(func, "vplan");
    }
    if !env.is_disabled("autovec") {
        let prev_v = stats.loops_vectorized;
        run_guardless_simd_autovec(func, &mut runrolled_headers, &mut stats);
        if stats.loops_vectorized > prev_v {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "autovec");
    }
    if !env.is_disabled("unroll") {
        let prev_u = stats.loops_unrolled;
        run_full_unroll(func, FullUnrollBudget::HOT_LOOP, true, &mut stats);
        if stats.loops_unrolled > prev_u {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        env.post_pass(func, "full_unroll");
    }
    let do_runroll_4x = !env.is_disabled("runroll");
    let do_tiny_unroll = !env.is_disabled("unroll");
    if do_runroll_4x || do_tiny_unroll {
        if dom_dirty {
            dom = DomTree::build(func);
            dom_dirty = false;
        }
        let prev_r = stats.loops_runrolled;
        let prev_u = stats.loops_unrolled;
        run_runtime_unroll(
            func,
            &dom,
            do_runroll_4x,
            do_tiny_unroll,
            &mut runrolled_headers,
            &mut stats,
        );
        if stats.loops_runrolled > prev_r || stats.loops_unrolled > prev_u {
            func.analyze_cfg_and_escapes();
            dom_dirty = true;
        }
        if do_runroll_4x {
            env.post_pass(func, "runroll");
        }
        if do_tiny_unroll {
            env.post_pass(func, "unroll");
        }
    }
    let _ = dom_dirty;
    func.recompute_uses();
    stats
}

/// Check if `ptr` transitively derives from an entry parameter marked in `func.owned_move_params`.
fn is_owned_move_param_ptr(func: &Function, mut ptr: ValueId) -> bool {
    if func.owned_move_params == 0 {
        return false;
    }
    for _ in 0..8 {
        if !ptr.is_valid() || ptr.index() >= func.num_insts() {
            return false;
        }
        let rec = func.inst(ptr);
        match rec.op {
            Opcode::Param => {
                let pi = rec.aux as usize;
                return pi < 64 && (func.owned_move_params & (1u64 << pi)) != 0;
            }
            Opcode::Copy => ptr = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    kfrc_cfg_ir::ir::decode_cast(rec.aux),
                    kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                ) =>
            {
                ptr = ValueId(rec.a);
            }
            Opcode::Field
                if func
                    .types
                    .size_align(func.ty(ptr))
                    .is_some_and(|sa| sa.size == 8)
                    && func
                        .types
                        .aggregate(func.ty(ValueId(rec.a)))
                        .and_then(|agg| agg.fields.get(rec.aux as usize))
                        .is_some_and(|f| f.offset == 0) =>
            {
                ptr = ValueId(rec.a);
            }
            _ => return false,
        }
    }
    false
}

/// Perceus In-Place Heap Slot Reuse (Koka / Lean 4, Issue #24 P1.4 + Backend v3 M4):
/// Within a basic block, if `HeapFree([ptr, size, align])` is followed by
/// `HeapAlloc(same_size, same_align)` (non-zeroed, L46!) with no intervening use of `ptr`
/// or fence/call (or across non-touching calls in a `nounwind` function when `ptr` comes
/// from an exclusively owned `owned_move_params` argument!), reuse `ptr` in place and mark
/// both dead (replacing `HeapAlloc` with `Copy(ptr)`).
fn run_perceus_heap_reuse(func: &mut Function, stats: &mut LoopOptStats) {
    for bi in 0..func.blocks.len() {
        let insts = func.blocks[bi].insts.clone();
        // Map exact `(size, align)` -> `(free_inst_id, freed_ptr_val, is_owned_param)`.
        let mut available_freed: HashMap<(u64, u64), (ValueId, ValueId, bool)> = HashMap::default();

        for &v in &insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::HeapFree => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let ptr = ValueId(args[0]);
                        let size_val = ValueId(args[1]);
                        let align_val = ValueId(args[2]);
                        if let (Some(sz), Some(al)) =
                            (const_u64(func, size_val), const_u64(func, align_val))
                        {
                            let is_owned = is_owned_move_param_ptr(func, ptr);
                            available_freed.insert((sz, al), (v, ptr, is_owned));
                        }
                    }
                }
                Opcode::HeapAlloc => {
                    // L46 + Backend v3 M4: Never reuse dirty freed memory for zeroed allocations
                    // or non-elidable custom allocators!
                    let decl = func.heap_alloc_decl(rec.aux);
                    if decl.zeroed || !decl.elidable_std_alloc {
                        continue;
                    }
                    let size_val = ValueId(rec.a);
                    let align_val = ValueId(rec.b);
                    if let (Some(sz), Some(al)) =
                        (const_u64(func, size_val), const_u64(func, align_val))
                        && let Some((free_id, ptr, _)) = available_freed.remove(&(sz, al))
                    {
                        // Reuse `ptr` in place! Zero malloc/free calls!
                        func.inst_mut(free_id).mark_dead();
                        let alias = func.value_ptr_alias(ptr);
                        *func.inst_mut(v) = InstRec::new(Opcode::Copy, alias, 0, ptr.0, 0);
                        func.set_fact(v, func.fact(ptr));
                        stats.perceus_reuses += 1;
                    }
                }
                Opcode::Call => {
                    // Under `nounwind`, an exclusively owned `owned_move_params` buffer whose
                    // `HeapFree` is being elided cannot be aliased by a call that does not take
                    // `ptr` as an argument!
                    if func.is_nounwind && !available_freed.is_empty() {
                        let call_args = func.extra_slice(rec.a, rec.b);
                        available_freed.retain(|_, &mut (_, ptr, is_owned)| {
                            is_owned && !call_args.iter().any(|&raw| ValueId(raw) == ptr)
                        });
                    } else {
                        available_freed.clear();
                    }
                }
                Opcode::CallIndirect | Opcode::InlineAsm => {
                    available_freed.clear();
                }
                _ => {
                    // If any intervening instruction touches a freed pointer, invalidate it.
                    if !available_freed.is_empty() {
                        func.for_each_operand(v, |op| {
                            available_freed.retain(|_, &mut (_, ptr, _)| ptr != op);
                        });
                    }
                }
            }
        }
    }
}

/// Ownership-Driven Heap-to-Stack Elision (Issue #24 P1.4):
/// If a `HeapAlloc(const_size, const_align)` (non-zeroed) with `size <= 4096` never escapes
/// (not returned, not stored into another memory location, not passed to an escaping call,
/// no `Escape` marker — including through derived `FieldAddr`/`IndexAddr`/`Cast(PtrToPtr)`),
/// promote it directly into a local `StackSlot` (`SlotAddr`) and eliminate matching `HeapFree`s!
fn run_heap_to_stack_elision(func: &mut Function, stats: &mut LoopOptStats) {
    let mut allocs: Vec<(BlockId, ValueId, u32, u32)> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for &v in &block.insts {
            let rec = func.inst(v);
            // L46 + B2 + Backend v3 M4 S1: Check `HeapAllocDecl` (`elidable_std_alloc && !zeroed`)
            // and cap heap-to-stack promotion to small constant sizes (`<= 256B`) and valid
            // alignments (`<= 64`, power of two) to prevent stack overflow!
            let decl = if rec.op == Opcode::HeapAlloc {
                Some(func.heap_alloc_decl(rec.aux))
            } else {
                None
            };
            if !rec.is_dead()
                && decl.is_some_and(|d| d.elidable_std_alloc && !d.zeroed)
                && let (Some(sz), Some(al)) =
                    (const_u64(func, ValueId(rec.a)), const_u64(func, ValueId(rec.b)))
                && sz > 0
                && sz <= 256
                && al >= 1
                && al <= 64
                && al.is_power_of_two()
            {
                allocs.push((BlockId(bi as u32), v, sz as u32, al as u32));
            }
        }
    }
    if allocs.is_empty() {
        return;
    }

    for (_bb, alloc_v, size, align) in allocs {
        // Soundness fix: collect `alloc_v` AND ALL transitive derived pointers
        // (`Copy`, `FieldAddr`, `IndexAddr`, `Cast(PtrToPtr)`) so escaping a derived pointer
        // is NEVER missed!
        let mut ptr_set: HashSet<ValueId> = HashSet::default();
        ptr_set.insert(alloc_v);
        let mut grew = true;
        while grew {
            grew = false;
            for block in &func.blocks {
                for &v in &block.insts {
                    let rec = func.inst(v);
                    if rec.is_dead() {
                        continue;
                    }
                    let derives = matches!(
                        rec.op,
                        Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr
                    ) || (rec.op == Opcode::Cast
                        && kfrc_cfg_ir::ir::decode_cast(rec.aux) == kfrc_body::CastKind::PtrToPtr);
                    if derives && ptr_set.contains(&ValueId(rec.a)) && ptr_set.insert(v) {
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
                    Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr
                        if ptr_set.contains(&v) => {}
                    Opcode::Cast
                        if kfrc_cfg_ir::ir::decode_cast(rec.aux)
                            == kfrc_body::CastKind::PtrToPtr
                            && ptr_set.contains(&v) => {}
                    Opcode::HeapFree => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if !args.is_empty() && ptr_set.contains(&ValueId(args[0])) {
                            frees.push(v);
                        } else if args.iter().any(|&raw| ptr_set.contains(&ValueId(raw))) {
                            escapes = true;
                            break;
                        }
                    }
                    Opcode::Load if ptr_set.contains(&ValueId(rec.a)) => {}
                    Opcode::Store
                        if ptr_set.contains(&ValueId(rec.a))
                            && !ptr_set.contains(&ValueId(rec.b)) => {}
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
        });
        *func.inst_mut(alloc_v) = InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0);
        func.set_fact(alloc_v, ValueFact::NonNull);
        for f in frees {
            func.inst_mut(f).mark_dead();
        }
        // Update Copy/Load/Store/FieldAddr/IndexAddr/Cast(PtrToPtr) referencing `ptr_set` to the new Local alias!
        for i in 0..func.num_insts() {
            let vi = ValueId(i as u32);
            let rec = func.inst(vi);
            if !rec.is_dead()
                && (matches!(
                    rec.op,
                    Opcode::Copy
                        | Opcode::Load
                        | Opcode::Store
                        | Opcode::FieldAddr
                        | Opcode::IndexAddr
                ) || (rec.op == Opcode::Cast
                    && kfrc_cfg_ir::ir::decode_cast(rec.aux) == kfrc_body::CastKind::PtrToPtr))
                && ptr_set.contains(&ValueId(rec.a))
            {
                func.inst_mut(vi).alias = alias;
            }
        }
        stats.heap_elided_to_stack += 1;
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
    let sub = |v: ValueId| map.get(&v).copied().unwrap_or(v);
    let insts = func.blocks[bb.index()].insts.clone();
    for v in insts {
        if !func.insts()[v.index()].is_dead() {
            func.remap_inst_operands(v, sub);
        }
    }
    func.remap_term_operands(bb, sub);
}

fn clone_inst_into_block(
    func: &mut Function,
    dst_bb: BlockId,
    src_v: ValueId,
    map: &HashMap<ValueId, ValueId>,
) -> ValueId {
    let mut rec = func.inst(src_v);
    rec.flags &= !kfrc_cfg_ir::ir::inst_flags::DEAD;
    let ty = func.ty(src_v);
    let fact = func.fact(src_v);
    if rec.op.uses_extra_slice() {
        let mapped: Vec<u32> = func
            .extra_slice(rec.a, rec.b)
            .iter()
            .map(|&raw| map.get(&ValueId(raw)).map_or(raw, |nv| nv.0))
            .collect();
        let (s, l) = func.push_extra(&mapped);
        rec.a = s;
        rec.b = l;
    }
    let new_v = func.append_inst(dst_bb, rec, ty, fact);
    if !rec.op.uses_extra_slice() {
        func.remap_inst_operands(new_v, |v| map.get(&v).copied().unwrap_or(v));
    }
    // Fold chained `FieldAddr` offsets into `FieldAddr`/`Load`/`Store` when unrolling
    // pointer-IV loops (`p1 = p0 + 1; load(p1)` -> `load.+1(p0)`), eliminating N-1 `leaq`s!
    let mut rec = func.inst(new_v);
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
                            kfrc_cfg_ir::ir::decode_cast(pr.aux),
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
            func.insts_mut()[new_v.index()] = rec;
        }
    }
    new_v
}


fn const_u64(func: &Function, v: ValueId) -> Option<u64> {
    crate::util::const_scalar_of(func, v)
}

/// Returns true if `Load` instruction `v` in block `bb` is provably in-bounds, non-faulting,
/// and race-free when hoisted speculatively to a loop preheader, delegating directly to
/// [`crate::semantic::SemanticQuery::is_licm_speculatable_load`].
pub(crate) fn load_is_proven_deref_safe(
    func: &Function,
    bb: BlockId,
    v: ValueId,
    sem_vals: &[crate::semantic::SemanticVal],
    loop_is_read_only: bool,
) -> bool {
    if !PassEnv::get().is_disabled("semantic_query_wiring") {
        return crate::semantic::SemanticQuery::new(func, sem_vals, None)
            .is_licm_speculatable_load(bb, v, loop_is_read_only);
    }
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
            Opcode::Cast
                if kfrc_cfg_ir::ir::decode_cast(prec.aux) == kfrc_body::CastKind::PtrToPtr =>
            {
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
                if total_off.saturating_add(load_sz) <= u64::from(deref) {
                    return true;
                }
                if let kfrc_body::TypeShape::Reference {
                    pointee,
                    mutability: kfrc_body::Mutability::Not,
                } = func.types.shape(func.ty(ptr))
                    && let Some(sa) = func.types.size_align(*pointee)
                {
                    return total_off.saturating_add(load_sz) <= sa.size;
                }
                return false;
            }
            Opcode::SymbolAddr => {
                if let Some(sym) = func.symbols.get(prec.aux as usize)
                    && let Some(obj) = func
                        .data_objects
                        .iter()
                        .find(|o| o.symbol == *sym && !o.writable && !o.thread_local)
                {
                    return total_off.saturating_add(load_sz) <= obj.bytes.len() as u64;
                }
                return false;
            }
            _ => {
                if rec.alias.is_frozen_or_const()
                    && let kfrc_body::TypeShape::Reference {
                        pointee,
                        mutability: kfrc_body::Mutability::Not,
                    } = func.types.shape(func.ty(ptr))
                    && let Some(sa) = func.types.size_align(*pointee)
                {
                    return total_off.saturating_add(load_sz) <= sa.size;
                }
                return false;
            }
        }
    }
    false
}

/// Trace a pointer value `(ptr, extra_off)` through `Copy` / `PtrToPtr` / `FieldAddr`
/// to a canonical `(root_base, total_offset)`.
fn canonicalize_ptr_offset(func: &Function, mut ptr: ValueId, extra_off: u32) -> Option<(ValueId, u64)> {
    let mut total = u64::from(extra_off);
    for _ in 0..8 {
        if !ptr.is_valid() || ptr.index() >= func.num_insts() {
            return None;
        }
        let rec = func.inst(ptr);
        match rec.op {
            Opcode::Copy => ptr = ValueId(rec.a),
            Opcode::Cast if kfrc_cfg_ir::ir::decode_cast(rec.aux) == kfrc_body::CastKind::PtrToPtr => {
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

