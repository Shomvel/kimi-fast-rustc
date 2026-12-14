//! Optimization pipeline for `kfrc-cfg`.
//!
//! Structured around Issue #24:
//! - Phase 1: Unified Combined Optimistic Lattice + Double-Buffered Fused Forward Reducer
//!   (On-the-fly Partial Evaluation Inlining + Aggregate/Variant/Slice Folding + Scoped GVN +
//!   Alias-Domain Store->Load Forwarding + Cold TailMerge + Linear DCE).
//! - Phase 2: Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless
//!   Vectorization Proof, Ownership Heap-to-Stack Elision + Perceus In-Place Heap Reuse).

#![forbid(unsafe_code)]

pub mod algebra;
pub mod devirt;
pub mod forward;
pub mod fsched;
pub mod idioms;
pub mod lattice;
pub mod legalize;
mod wide_int;
pub mod loop_ext;
pub mod loops;
pub mod lowering;
pub mod memcpyopt;
pub mod module_opt;
pub mod phase;
pub mod policy;
pub mod reducers;
mod result_forward;
pub mod scalar_ext;
pub mod semantic;
pub mod slp;
pub(crate) mod util;

pub use kfrc_cfg_ir::PassEnv;

use kfrc_cfg_ir::analysis::AnalysisCache;
use kfrc_cfg_ir::ir::{CompileTier, FuncFlags, Function, Opcode, Terminator, ValueId};
use crate::forward::{
    CalleeProvider, ForwardStats, fused_forward_reduce, fused_forward_reduce_with_semantic,
};
use crate::idioms::{IdiomStats, run_endian_combine};
use crate::lattice::solve_combined_lattice;
use crate::legalize::LegalizeStats;
use crate::loops::{LoopOptStats, optimize_loops_and_heap_with_semantic};
use crate::memcpyopt::{MemcpyOptStats, run_memcpyopt_stage_with_semantic};
use crate::semantic::{DomRelationTable, SemanticAnalysis};
use kfrc_cfg_ir::summary::FuncTier;

/// Pipeline-scoped analysis cache combining IR structural epoch caches (`AnalysisCache`) with
/// the `(graph_id, cfg_epoch, def_epoch)`-keyed [`SemanticAnalysis`] (`SemanticVal` lattice +
/// lazily constructed `DomRelationTable`).
#[derive(Clone, Debug, Default)]
pub struct OptCache {
    pub ir: AnalysisCache,
    semantic: Option<((u64, u32, u32), SemanticAnalysis)>,
}

impl OptCache {
    pub fn new(func: &Function) -> Self {
        Self {
            ir: AnalysisCache::new(func),
            semantic: None,
        }
    }

    /// Return cached [`SemanticAnalysis`] when `(graph_id, cfg_epoch, def_epoch)` matches
    /// (lazily building `DomRelationTable` if requested and function is non-trivial);
    /// otherwise solve `solve_combined_lattice` once and cache.
    pub fn semantic(&mut self, func: &mut Function, build_dom_rel: bool) -> &SemanticAnalysis {
        let key = (func.graph_id, func.cfg_epoch, func.def_epoch);
        let hit = self.semantic.as_ref().is_some_and(|(k, _)| *k == key);
        if hit {
            self.ir.skipped += 1;
            let need_dom = build_dom_rel
                && self.semantic.as_ref().unwrap().1.dom_rel.is_none()
                && !DomRelationTable::should_skip(func);
            if need_dom {
                let dom = self.ir.dom(func);
                self.semantic.as_mut().unwrap().1.ensure_dom_rel(func, dom);
            }
            return &self.semantic.as_ref().unwrap().1;
        }
        let lat = solve_combined_lattice(func);
        self.ir.mark_lattice_fresh(func);
        let dom = if build_dom_rel && !DomRelationTable::should_skip(func) {
            Some(self.ir.dom(func).clone())
        } else {
            None
        };
        let sem = SemanticAnalysis::from_lattice(func, dom.as_ref(), lat, build_dom_rel);
        self.semantic = Some((key, sem));
        &self.semantic.as_ref().unwrap().1
    }

    /// Borrow cached [`SemanticAnalysis`] only if already fresh for `func`'s current epochs.
    #[inline]
    pub fn semantic_if_fresh(&self, func: &Function) -> Option<&SemanticAnalysis> {
        let key = (func.graph_id, func.cfg_epoch, func.def_epoch);
        self.semantic
            .as_ref()
            .and_then(|(k, s)| (*k == key).then_some(s))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptStats {
    pub tier: Option<FuncTier>,
    pub flags: FuncFlags,
    pub lattice_rounds: u32,
    pub forward: ForwardStats,
    pub idioms: IdiomStats,
    pub memcpyopt: MemcpyOptStats,
    pub loops: LoopOptStats,
    pub legalize: LegalizeStats,
    pub scalar_ext: scalar_ext::ScalarExtStats,
    pub loop_ext: loop_ext::LoopExtStats,
    pub slp: slp::SlpStats,
    pub fsched: fsched::FschedStats,
    pub pea: reducers::PeaStats,
    pub devirt: devirt::DevirtStats,
    /// Number of redundant pass invocations skipped by multi-dimensional `OptEpochs`.
    pub epochs_skipped: u32,
}

/// Heuristic recognizing standard Rust cold panic / failure / error-formatting symbols.
///
/// Intentionally excludes `drop_in_place` and `Display::fmt` because both sit on hot paths
/// across `Vec`/`String`/`Box` destruction and formatting crates (`percent-encoding`, `semver`).
pub fn is_cold_symbol_name(symbol: &str) -> bool {
    symbol.contains("panicking")
        || symbol.contains("unwrap_failed")
        || symbol.contains("expect_failed")
        || symbol.contains("slice_index")
        || symbol.contains("fmt5Debug")
        || symbol.contains("Debug3fmt")
        || symbol.contains("panic_bounds_check")
        || symbol.contains("panic_const")
        || symbol.contains("capacity_overflow")
        || symbol.contains("handle_alloc_error")
}

/// Core `alloc::raw_vec` allocation/growth/deallocation symbols that Rust's stdlib marks
/// `#[cold]` solely for branch-layout outlining out of `Vec::push` fast loops, NOT for `-O0`
/// stack-spilling codegen (`fast_lower_cold`). Keeping them in `Tier1Warm` avoids heavy
/// regression on allocation-intensive workloads (`percent-encoding`, `shlex`, `serde_json`).
pub fn is_alloc_fast_symbol(symbol: &str) -> bool {
    symbol.contains("raw_vec")
        || symbol.contains("RawVecInner")
        || symbol.contains("grow_amortized")
        || symbol.contains("grow_exact")
        || symbol.contains("finish_grow")
        || symbol.contains("try_allocate_in")
        || symbol.contains("do_reserve_and_handle")
}

/// Classify a single function into its physical Backend v3 [`CompileTier`].
///
/// Honors pre-seeded `CompileTier::Tier0Cold` (from Pillar 1 `LazyMonoGraph::is_cold_only`,
/// `#[cold]`, or `ProgramGraph` cold-contagion) and `CompileTier::Tier2Hot` (from hot-loop
/// propagation or non-baseline `#[target_feature]`).
pub fn classify_compile_tier(func: &Function, flags: FuncFlags) -> CompileTier {
    let has_hot_loop = func.has_loops && func.blocks.iter().any(|b| b.loop_depth > 0 && !b.is_cold);
    let alloc_fast = is_alloc_fast_symbol(&func.symbol);
    if func.compile_tier == CompileTier::Tier0Cold && !has_hot_loop && !alloc_fast {
        return CompileTier::Tier0Cold;
    }
    if func.compile_tier == CompileTier::Tier2Hot
        || has_hot_loop
        || func.target_features.has_non_baseline()
        || flags.has_any(FuncFlags::HAS_I128 | FuncFlags::HAS_SIMD)
    {
        return CompileTier::Tier2Hot;
    }
    if !alloc_fast
        && (func.blocks.first().is_some_and(|b| b.is_cold)
            || (is_cold_symbol_name(&func.symbol) && !func.has_loops))
    {
        return CompileTier::Tier0Cold;
    }
    CompileTier::Tier1Warm
}

/// Tier 0 (`ColdGlue`) O(N) anti-bloat single-pass cleanup (`tiered-pipeline.md` §3.1):
///
/// 1. Resolves type-preserving `Opcode::Copy` chains so redundant MIR temporaries never
///    materialize into `[rbp - off]` stack slots in `fast_lower_cold`.
/// 2. Recomputes use counts and deletes unused pure instructions in one linear scan.
///
/// Skips all expensive mid-end analyses (`early_sroa`, `solve_combined_lattice`,
/// `CopyingPhase`, `devirt`, `memcpyopt`, `loops`, `idioms`, `slp`).
pub fn tier0_cold_cleanup(func: &mut Function) {
    let n = func.num_insts();
    let mut copy_root: Vec<ValueId> = (0..n as u32).map(ValueId).collect();
    for v_idx in 0..n {
        let v = ValueId(v_idx as u32);
        let rec = func.inst(v);
        if !rec.is_dead() && rec.op == Opcode::Copy {
            let mut cur = ValueId(rec.a);
            let dst_ty = func.ty(v);
            let mut steps = 0u8;
            while cur.index() < n && steps < 16 {
                let crec = func.inst(cur);
                if !crec.is_dead() && crec.op == Opcode::Copy && func.ty(ValueId(crec.a)) == dst_ty
                {
                    cur = ValueId(crec.a);
                    steps += 1;
                } else {
                    break;
                }
            }
            if cur.index() < n && func.ty(cur) == dst_ty {
                copy_root[v_idx] = cur;
            }
        }
    }

    let resolve = |raw: u32| -> u32 {
        let idx = raw as usize;
        if idx < copy_root.len() {
            copy_root[idx].0
        } else {
            raw
        }
    };

    // Rewrite value operands across instructions, extra slices, and terminators in O(N).
    let n_blocks = func.blocks.len();
    for bi in 0..n_blocks {
        let insts_len = func.blocks[bi].insts.len();
        for ii in 0..insts_len {
            let v = func.blocks[bi].insts[ii];
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Const
                | Opcode::Param
                | Opcode::BlockParam
                | Opcode::SlotAddr
                | Opcode::SymbolAddr
                | Opcode::TlsAddr => {}
                Opcode::Select => {
                    let r = func.inst_mut(v);
                    r.aux = resolve(r.aux);
                    r.a = resolve(r.a);
                    r.b = resolve(r.b);
                }
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::MakeSlice
                | Opcode::PackWords
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::HeapAlloc
                | Opcode::VecBinOp => {
                    let r = func.inst_mut(v);
                    r.a = resolve(r.a);
                    r.b = resolve(r.b);
                }
                Opcode::Copy
                | Opcode::Opaque
                | Opcode::Cast
                | Opcode::UnaryOp
                | Opcode::Field
                | Opcode::FieldAddr
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::SlicePtr
                | Opcode::SliceLen
                | Opcode::Load
                | Opcode::ExtractWord
                | Opcode::Assume
                | Opcode::Escape
                | Opcode::VecUnary => {
                    let r = func.inst_mut(v);
                    r.a = resolve(r.a);
                }
                Opcode::UpdateField => {
                    let r = func.inst_mut(v);
                    r.a = resolve(r.a);
                    r.b = resolve(r.b);
                }
                op if op.uses_extra_slice() => {
                    let start = rec.a as usize;
                    let end = start + rec.b as usize;
                    if end <= func.extra.len() {
                        for slot in &mut func.extra[start..end] {
                            *slot = resolve(*slot);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut edge_ranges = Vec::new();
        match &mut func.blocks[bi].term {
            Terminator::Goto(t) => edge_ranges.push(t.args),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                *cond = ValueId(resolve(cond.0));
                edge_ranges.push(then_target.args);
                edge_ranges.push(else_target.args);
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                *discriminant = ValueId(resolve(discriminant.0));
                for &(_, t) in cases.iter() {
                    edge_ranges.push(t.args);
                }
                edge_ranges.push(otherwise.args);
            }
            Terminator::Return(Some(rv)) => {
                *rv = ValueId(resolve(rv.0));
            }
            Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        for range in edge_ranges {
            let r = range.as_usize_range();
            if r.end <= func.edge_args.len() {
                for arg in &mut func.edge_args[r] {
                    *arg = ValueId(resolve(arg.0));
                }
            }
        }
    }

    func.recompute_uses();
    for bi in 0..n_blocks {
        let mut kept = Vec::with_capacity(func.blocks[bi].insts.len());
        let old = std::mem::take(&mut func.blocks[bi].insts);
        for v in old {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let is_side_effecting = rec.is_pinned()
                || matches!(
                    rec.op,
                    Opcode::Store
                        | Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::CopyBytes
                        | Opcode::HeapAlloc
                        | Opcode::HeapFree
                        | Opcode::BoundsCheck
                        | Opcode::InlineAsm
                        | Opcode::StorageLive
                        | Opcode::StorageDead
                        | Opcode::Assume
                        | Opcode::Escape
                );
            if rec.uses == 0 && !is_side_effecting {
                func.inst_mut(v).mark_dead();
                continue;
            }
            kept.push(v);
        }
        func.blocks[bi].insts = kept;
    }
    func.recompute_uses();
}

#[derive(Clone, Copy, Debug)]
pub struct OptConfig {
    pub optimize: bool,
    pub inline: bool,
    /// Run Phase 2 hot-loop passes (`rotate`/`bce`/`licm`/`promote`/`unroll`).
    /// Disabled during lightweight `pre_opt_fast` callee preparation so callees stay compact.
    pub run_loops: bool,
    /// Maximum follow-up fused forward rounds after round 0 (default 4; `pre_opt_fast` uses 2).
    pub max_forward_rounds: u8,
}

impl Default for OptConfig {
    fn default() -> Self {
        Self {
            optimize: true,
            inline: true,
            run_loops: true,
            max_forward_rounds: 4,
        }
    }
}

impl OptConfig {
    /// Lightweight callee preparation config: runs constant folding, SROA, Mem2Reg, and DCE
    /// to expose true compact helper sizes without prematurely unrolling loops.
    pub const fn pre_opt_fast() -> Self {
        Self {
            optimize: true,
            inline: false,
            run_loops: false,
            max_forward_rounds: 2,
        }
    }

    /// Pre-inlining CGSCC config: collapses helper call chains while keeping loops un-unrolled
    /// until final Phase 2a lowering.
    pub const fn pre_inline_fast() -> Self {
        Self {
            optimize: true,
            inline: true,
            run_loops: false,
            max_forward_rounds: 3,
        }
    }
}

/// Declarative pass invalidation contract (C4 / P2.2):
/// Tracks which analyses remain valid across passes so CFG- or memory-mutating passes
/// (`tagsplit`, `peel`, `loops`, `heapfwd`, etc.) can never leave stale `blocks[bi].escape_out`
/// or stale `AnalysisCache` epochs for downstream DSE / SLP passes.
#[derive(Clone, Copy, Debug)]
struct PreservedAnalyses {
    cfg: bool,
    mem: bool,
    defs: bool,
}

impl PreservedAnalyses {
    const CFG_AND_MEM: Self = Self {
        cfg: true,
        mem: true,
        defs: false,
    };
    const CFG_ONLY: Self = Self {
        cfg: true,
        mem: false,
        defs: false,
    };
    const NONE: Self = Self {
        cfg: false,
        mem: false,
        defs: false,
    };
}

struct PassState<'a> {
    env: &'a PassEnv,
    escapes_valid: bool,
}

impl<'a> PassState<'a> {
    fn new(env: &'a PassEnv) -> Self {
        Self {
            env,
            escapes_valid: true,
        }
    }

    fn record(&mut self, func: &mut Function, name: &str, preserved: PreservedAnalyses) {
        if !preserved.cfg {
            func.bump_cfg_epoch();
            self.escapes_valid = false;
        }
        if !preserved.mem {
            func.bump_mem_epoch();
            self.escapes_valid = false;
        }
        if !preserved.defs {
            func.bump_def_epoch();
        }
        self.env.post_pass(func, name);
    }

    fn ensure_escapes(&mut self, func: &mut Function) {
        if !self.escapes_valid {
            func.analyze_cfg_and_escapes();
            self.escapes_valid = true;
        }
    }
}

fn trivial_lattice(func: &Function) -> bool {
    func.blocks.len() == 1
        && func.num_insts() <= 24
        && !matches!(
            func.blocks[0].term,
            kfrc_cfg_ir::ir::Terminator::Switch { .. }
        )
        && !func.blocks[0].insts.iter().any(|&v| {
            let r = func.inst(v);
            !r.is_dead() && matches!(r.op, kfrc_cfg_ir::ir::Opcode::Discriminant)
        })
}

/// Revisit a prepared body when new module facts are the only reason to
/// optimize it. Do not reopen inlining, loop work, or iterative cleanup.
pub fn simplify_after_ipa(mut func: Function, callees: &dyn CalleeProvider) -> Function {
    let env = PassEnv::get();
    let lattice = (!env.is_disabled("lattice") && !trivial_lattice(&func))
        .then(|| solve_combined_lattice(&mut func));
    let (reduced, _) = forward::fused_forward_reduce(func, lattice.as_ref(), callees, false);
    env.post_pass(&reduced, "ipa_revisit");
    reduced
}

/// Run the full `kfrc-cfg` optimization pipeline on `func`, returning the optimized
/// function and measured telemetry.
pub fn optimize_function(
    func: Function,
    callees: &dyn CalleeProvider,
    cfg: OptConfig,
) -> (Function, OptStats) {
    optimize_function_with_cha(func, callees, cfg, None)
}

/// Run the full `kfrc-cfg` optimization pipeline with an optional Pillar 7 [`ClosedChaTable`]
/// (`Backend v3` M3).
pub fn optimize_function_with_cha(
    mut func: Function,
    callees: &dyn CalleeProvider,
    cfg: OptConfig,
    cha: Option<&kfrc_cfg_ir::ClosedChaTable>,
) -> (Function, OptStats) {
    let env = PassEnv::get();
    let mut stats = OptStats::default();
    if !cfg.optimize {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
        stats.flags = func.compute_flags();
        stats.tier = Some(if func.has_loops {
            FuncTier::HotLoop
        } else {
            FuncTier::FastScalar
        });
        return (func, stats);
    }

    func.analyze_cfg_and_escapes();
    stats.flags = func.compute_flags();
    let tier = if func.has_loops {
        FuncTier::HotLoop
    } else {
        FuncTier::FastScalar
    };
    stats.tier = Some(tier);

    if (env.verify || env.verify_each_pass)
        && let Err(e) = kfrc_cfg_ir::verify::verify_function(&func)
    {
        panic!("verify pre-opt `{}` failed: {e}", func.symbol);
    }

    // Phase 1a: Physical 3-Tier dispatch (`CompileTier::{Tier0Cold, Tier1Warm, Tier2Hot}`).
    let compile_tier = classify_compile_tier(&func, stats.flags);
    func.compile_tier = compile_tier;
    if compile_tier == CompileTier::Tier0Cold && !env.is_disabled("tier0_bypass") {
        tier0_cold_cleanup(&mut func);
        stats.flags = func.compute_flags();
        if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&func) {
            panic!("verify post-tier0 `{}` failed: {e}", func.symbol);
        }
        env.post_pass(&func, "tier0_cold_cleanup");
        return (func, stats);
    }

    if cfg.inline && stats.flags.has(FuncFlags::HAS_COPY_BYTES)
        && stats.flags.has(FuncFlags::HAS_CALLS) && !env.is_disabled("forward")
        && !env.is_disabled("result_forward")
    {
        let forwarded = result_forward::run(&mut func, callees);
        if forwarded != 0 {
            stats.forward.calls_inlined += forwarded;
            stats.flags = func.compute_flags();
            env.post_pass(&func, "result_forward");
        }
    }

    let is_tf_caller = callees.caller_has_target_features(&func.symbol);
    let max_rounds = if is_tf_caller {
        cfg.max_forward_rounds.max(6)
    } else {
        match compile_tier {
            CompileTier::Tier0Cold => cfg.max_forward_rounds.min(1),
            CompileTier::Tier1Warm => cfg.max_forward_rounds.min(3),
            CompileTier::Tier2Hot => cfg.max_forward_rounds,
        }
    };
    let mut cache = OptCache::new(&func);

    // Stage 4 Early-SROA: lift unescaped local stack slots into SSA values BEFORE `CopyingPhase`
    // so `InliningReducer` sees clean `Const` / `KnownVariant` arguments immediately!
    if !func.slots.is_empty() && !env.is_disabled("forward") {
        let mut early_stats = ForwardStats::default();
        forward::promote_local_slots(&mut func, &mut early_stats);
        if early_stats.loads_forwarded > 0 {
            forward::compact_live_slots(&mut func);
            func.analyze_cfg_and_escapes();
            func.bump_mem_epoch();
            func.bump_def_epoch();
            stats.forward.loads_forwarded += early_stats.loads_forwarded;
            env.post_pass(&func, "early_sroa");
        }
    }

    let sem_opt = if env.is_disabled("lattice") || trivial_lattice(&func) {
        None
    } else {
        let s = cache.semantic(&mut func, false);
        stats.lattice_rounds = s.iterations;
        env.post_pass(&func, "lattice");
        Some(s)
    };

    // Phase 1b: Double-Buffered Turboshaft CopyingPhase (immediate terminator folding + live-slot compaction).
    let mut reduced = if env.is_disabled("forward") {
        func
    } else {
        let (r, fstats) = fused_forward_reduce_with_semantic(func, sem_opt, callees, cfg.inline);
        if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&r) {
            panic!("verify post-round0 `{}` failed: {e}", r.symbol);
        }
        env.post_pass(&r, "forward");
        stats.forward += fstats;
        r
    };

    // Phase 1b.5: Intra-function join/vtable + Pillar 7 CHA devirtualization (`devirt`) before
    // follow-up rounds so newly devirtualized direct calls can immediately inline in round 1!
    if !env.is_disabled("devirt")
        && reduced.compute_flags().has(FuncFlags::HAS_CALLS)
    {
        let dv = devirt::run_devirt_with_cha(&mut reduced, None, cha);
        if dv.calls_devirtualized > 0
            || dv.calls_pruned_uninhabited > 0
            || dv.calls_speculated > 0
            || dv.vtable_loads_folded > 0
            || dv.uniform_params_replaced > 0
        {
            stats.devirt.calls_devirtualized += dv.calls_devirtualized;
            stats.devirt.calls_pruned_uninhabited += dv.calls_pruned_uninhabited;
            stats.devirt.calls_speculated += dv.calls_speculated;
            stats.devirt.vtable_loads_folded += dv.vtable_loads_folded;
            stats.devirt.uniform_params_replaced += dv.uniform_params_replaced;
            stats.forward.calls_devirtualized += dv.calls_devirtualized + dv.calls_speculated;
            reduced.bump_def_epoch();
            if dv.calls_pruned_uninhabited > 0 || dv.calls_speculated > 0 {
                reduced.bump_cfg_epoch();
            }
            env.post_pass(&reduced, "devirt");
        }
    }

    // Phase 1c: Rust `memcpyopt` (Copy Forwarding + Dead-Slot DSE + Build-in-Place + Narrow Copies).
    if !env.is_disabled("memcpyopt")
        && (reduced.compute_flags().has(FuncFlags::HAS_COPY_BYTES)
            || reduced.slots.iter().any(|s| s.size >= 16))
    {
        let sem_mc = cache.semantic_if_fresh(&reduced).cloned();
        let mc = run_memcpyopt_stage_with_semantic(&mut reduced, cfg.inline, sem_mc.as_ref());
        let mc_progress = mc.copies_forwarded > 0
            || mc.narrow_or_inplace_copies > 0
            || mc.dead_slot_writes_removed > 0
            || mc.tags_threaded > 0;
        stats.memcpyopt += mc;
        if mc_progress {
            reduced.bump_mem_epoch();
            reduced.bump_def_epoch();
            if mc.tags_threaded > 0 {
                reduced.bump_cfg_epoch();
            }
            env.post_pass(&reduced, "memcpyopt");
        }
        cache.ir.mark_memcpyopt_fresh(&reduced);
    }

    // Phase 1c.5: Backend v3 M4 Two-Phase Partial Escape Analysis (PEA) & Allocation Sinking.
    // Runs right after round-0 inlining + memcpyopt and BEFORE follow-up forward/SROA rounds so
    // scalarized or stack-promoted `Box<T>` allocations collapse into pure SSA registers!
    if !env.is_disabled("pea") && reduced.compute_flags().has(FuncFlags::HAS_HEAP_OPS) {
        let pea_st = reducers::run_partial_escape_analysis(&mut reduced, callees);
        let pea_progress = pea_st.scalarized > 0
            || pea_st.stack_promoted > 0
            || pea_st.sunk_allocs > 0
            || pea_st.loads_forwarded > 0;
        stats.pea += pea_st;
        if pea_progress {
            if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&reduced) {
                panic!("verify post-pea `{}` failed: {e}", reduced.symbol);
            }
            env.post_pass(&reduced, "pea");
        }
    }

    // Follow-up fused rounds: fold newly exposed GVN / Mem2Reg / nested wrappers.
    let mut prev_progress = (cfg.inline && stats.forward.calls_inlined > 0)
        || stats.forward.calls_devirtualized > 0
        || stats.forward.branches_folded > 0
        || stats.forward.loads_forwarded > 0
        || stats.memcpyopt.copies_forwarded > 0
        || stats.memcpyopt.narrow_or_inplace_copies > 0
        || stats.memcpyopt.dead_slot_writes_removed > 0
        || stats.pea.scalarized > 0
        || stats.pea.stack_promoted > 0
        || stats.pea.sunk_allocs > 0;
    let mut prev_inlined = cfg.inline && stats.forward.calls_inlined > 0;
    if !env.is_disabled("forward") {
        for _round in 0..max_rounds {
            // Wave 2-B: Lift the outer round-loop cutoff from 3600 -> 5600 so `InlinePolicy`'s
            // bounded micro-inline bypass (`<= 24` inst leaf/reader helpers) can still eliminate
            // reader call boundaries inside large parsers (`serde_json`, `semver`, `httparse`),
            // while `InlinePolicy::caller_hard_cap` continues to block all larger callees > 3600!
            let hard_stop = reduced.live_inst_count() > if is_tf_caller { 6000 } else { 5600 };
            if !prev_progress || (hard_stop && !prev_inlined) {
                break;
            }
            let allow_inline = cfg.inline && !hard_stop;
            let skip_mid_lat = reduced.blocks.len() == 1
                && reduced.num_insts() <= 24
                && !matches!(reduced.blocks[0].term, kfrc_cfg_ir::ir::Terminator::Switch { .. });
            let sem_mid = if env.is_disabled("lattice") || skip_mid_lat {
                None
            } else {
                Some(cache.semantic(&mut reduced, false))
            };
            let (mut reduced2, f2) =
                fused_forward_reduce_with_semantic(reduced, sem_mid, callees, allow_inline);
            if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&reduced2) {
                panic!(
                    "verify post-round{} `{}` failed: {e}",
                    _round + 1,
                    reduced2.symbol
                );
            }
            env.post_pass(&reduced2, "forward");
            let mut mc_changed = false;
            if !env.is_disabled("pea") && reduced2.compute_flags().has(FuncFlags::HAS_HEAP_OPS) {
                let pea2 = reducers::run_partial_escape_analysis(&mut reduced2, callees);
                if pea2.scalarized > 0
                    || pea2.stack_promoted > 0
                    || pea2.sunk_allocs > 0
                    || pea2.loads_forwarded > 0
                {
                    stats.pea += pea2;
                    mc_changed = true;
                    if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&reduced2) {
                        panic!(
                            "verify post-pea-round{} `{}` failed: {e}",
                            _round + 1,
                            reduced2.symbol
                        );
                    }
                    env.post_pass(&reduced2, "pea");
                }
            }
            if !env.is_disabled("memcpyopt")
                && (reduced2.compute_flags().has(FuncFlags::HAS_COPY_BYTES)
                    || reduced2.slots.iter().any(|s| s.size >= 16))
            {
                if cache.ir.is_memcpyopt_fresh(&reduced2) {
                    cache.ir.skipped += 1;
                } else {
                    let sem_mc2 = cache.semantic_if_fresh(&reduced2).cloned();
                    let mc2 = run_memcpyopt_stage_with_semantic(
                        &mut reduced2,
                        cfg.inline,
                        sem_mc2.as_ref(),
                    );
                    mc_changed = mc2.copies_forwarded > 0
                        || mc2.narrow_or_inplace_copies > 0
                        || mc2.dead_slot_writes_removed > 0
                        || mc2.tags_threaded > 0;
                    stats.memcpyopt += mc2;
                    if mc_changed {
                        reduced2.bump_mem_epoch();
                        reduced2.bump_def_epoch();
                        if mc2.tags_threaded > 0 {
                            reduced2.bump_cfg_epoch();
                        }
                        env.post_pass(&reduced2, "memcpyopt");
                    }
                    cache.ir.mark_memcpyopt_fresh(&reduced2);
                }
            }
            prev_inlined = allow_inline && f2.calls_inlined > 0;
            prev_progress = prev_inlined
                || f2.calls_devirtualized > 0
                || f2.branches_folded > 0
                || f2.loads_forwarded > 0
                || mc_changed;
            stats.forward += f2;
            reduced = reduced2;
            if hard_stop {
                break;
            }
        }
        // Wave 20 (`inline_post_hardstop_clean`): If the final round inlined new callees
        // (either hitting `max_rounds` or crossing `hard_stop` mid-round), always run one
        // final `allow_inline = false` forward/SROA/const-fold/memcpyopt cleanup pass!
        if prev_inlined && !env.is_disabled("inline_post_hardstop_clean") {
            let skip_clean_lat = reduced.blocks.len() == 1
                && reduced.num_insts() <= 24
                && !matches!(
                    reduced.blocks[0].term,
                    kfrc_cfg_ir::ir::Terminator::Switch { .. }
                );
            let sem_clean = if env.is_disabled("lattice") || skip_clean_lat {
                None
            } else {
                Some(cache.semantic(&mut reduced, false))
            };
            let (mut cleaned, fc) =
                fused_forward_reduce_with_semantic(reduced, sem_clean, callees, false);
            if env.verify
                && let Err(e) = kfrc_cfg_ir::verify::verify_function(&cleaned)
            {
                panic!(
                    "verify post-final-inline-clean `{}` failed: {e}",
                    cleaned.symbol
                );
            }
            env.post_pass(&cleaned, "forward");
            if !env.is_disabled("memcpyopt")
                && (cleaned.compute_flags().has(FuncFlags::HAS_COPY_BYTES)
                    || cleaned.slots.iter().any(|s| s.size >= 16))
            {
                let sem_mc = cache.semantic_if_fresh(&cleaned).cloned();
                let mc = run_memcpyopt_stage_with_semantic(&mut cleaned, cfg.inline, sem_mc.as_ref());
                let mc_changed = mc.copies_forwarded > 0
                    || mc.narrow_or_inplace_copies > 0
                    || mc.dead_slot_writes_removed > 0
                    || mc.tags_threaded > 0;
                stats.memcpyopt += mc;
                if mc_changed {
                    cleaned.bump_mem_epoch();
                    cleaned.bump_def_epoch();
                    if mc.tags_threaded > 0 {
                        cleaned.bump_cfg_epoch();
                    }
                    env.post_pass(&cleaned, "memcpyopt");
                }
            }
            stats.forward += fc;
            reduced = cleaned;
        }
    }

    // Stage 4 `pre_opt_fast` tight constant-trip unroll (`max_trip=8, max_unrolled_insts=48, total<=64`):
    // unrolls tiny call-free/slot-free constant-trip loops BEFORE summary computation so
    // `summary.has_loops` clears to `false` without breaching the 80-inst Thin-Import threshold!
    if !cfg.run_loops && reduced.has_loops && !env.is_disabled("unroll") {
        let prev_u = stats.loops.loops_unrolled;
        loops::run_full_unroll(
            &mut reduced,
            loops::FullUnrollBudget::PRE_OPT_FAST,
            false,
            &mut stats.loops,
        );
        if stats.loops.loops_unrolled > prev_u {
            reduced.analyze_cfg_and_escapes();
            env.post_pass(&reduced, "pre_opt_unroll");
            if !env.is_disabled("forward") {
                let lat_u = if env.is_disabled("lattice") {
                    None
                } else {
                    Some(solve_combined_lattice(&mut reduced))
                };
                let (cleaned_u, fu) = fused_forward_reduce(reduced, lat_u.as_ref(), callees, false);
                stats.forward += fu;
                reduced = cleaned_u;
                reduced.analyze_cfg_and_escapes();
                env.post_pass(&reduced, "pre_opt_unroll_cleanup");
            }
        }
    }

    // Recompute 16-bit FuncFlags after inlining/forwarding to zero-cost-gate Phase 2!
    let flags = reduced.compute_flags();
    stats.flags = flags;

    // Phase 2: Perceus/Heap Elision + Hot-Loop Passes (gated by `cfg.run_loops` & `FuncFlags`).
    let mut pass_state = PassState::new(env);
    if cfg.run_loops && flags.has(FuncFlags::HAS_HEAP_OPS) && !env.is_disabled("heapfwd") {
        let hf = scalar_ext::run_heapfwd(&mut reduced);
        if hf > 0 {
            stats.scalar_ext.heap_copies_forwarded += hf;
            pass_state.record(&mut reduced, "heapfwd", PreservedAnalyses::CFG_ONLY);
        }
    }
    if cfg.run_loops && reduced.blocks.len() >= 3 && !env.is_disabled("tagsplit") {
        let ts = scalar_ext::run_tagsplit(&mut reduced);
        if ts > 0 {
            stats.scalar_ext.tag_regions_split += ts;
            pass_state.record(&mut reduced, "tagsplit", PreservedAnalyses::NONE);
        }
    }
    if cfg.run_loops
        && flags.has(FuncFlags::HAS_LOOPS)
        && !reduced.data_objects.is_empty()
        && !env.is_disabled("peel")
    {
        let pl = loop_ext::run_peel(&mut reduced);
        if pl > 0 {
            stats.loop_ext.rodata_loops_peeled += pl;
            pass_state.record(&mut reduced, "peel", PreservedAnalyses::NONE);
        }
    }
    if cfg.run_loops
        && flags.has_any(FuncFlags::HAS_LOOPS | FuncFlags::HAS_HEAP_OPS | FuncFlags::HAS_BOUNDS_CHECK)
    {
        let lstats = optimize_loops_and_heap_with_semantic(&mut reduced, callees, Some(&mut cache));
        let loops_mutated = lstats.perceus_reuses > 0
            || lstats.heap_elided_to_stack > 0
            || lstats.bounds_checks_eliminated > 0
            || lstats.loops_rotated > 0
            || lstats.scalars_promoted > 0
            || lstats.loops_runrolled > 0
            || lstats.loops_unrolled > 0
            || lstats.loops_idiom_lowered > 0
            || lstats.loops_vectorized > 0
            || lstats.licm_hoisted > 0;
        stats.loops = lstats;
        if loops_mutated {
            pass_state.record(&mut reduced, "loops", PreservedAnalyses::NONE);
        }
    }

    // Phase 2.2: Single-use `DemandedBits`, Straight-Line Full-Overwrite DSE, Endian Combine,
    // and Adjacent Narrow Constant/Copy Store-Merging.
    if cfg.run_loops {
        if !env.is_disabled("demanded_bits") {
            let db = idioms::run_demanded_bits(&mut reduced);
            if db > 0 {
                stats.idioms.demanded_bits_simplified += db;
                pass_state.record(&mut reduced, "demanded_bits", PreservedAnalyses::CFG_AND_MEM);
            }
        }
        // C4: Guarantee fresh `blocks[bi].escape_out` after any CFG/memory-mutating Phase 2 pass
        // before running `straight_line_overwrite_dse` or `slp`!
        pass_state.ensure_escapes(&mut reduced);
        // Stage 4 ordering invariant: `dse` (`dead_slot_dse` + `straight_line_overwrite_dse`)
        // ALWAYS runs BEFORE `store_coalesce` (`endian_combine` / `store_merge`).
        if !env.is_disabled("dse") && !env.is_disabled("straight_line_dse") {
            if cache.ir.is_dse_fresh(&reduced) {
                cache.ir.skipped += 1;
            } else {
                let dse_slots = memcpyopt::run_dead_slot_dse(&mut reduced);
                let dse_sl = memcpyopt::run_straight_line_overwrite_dse(&mut reduced);
                let dse = dse_slots + dse_sl;
                if dse > 0 {
                    stats.memcpyopt.dead_slot_writes_removed += dse;
                    pass_state.record(&mut reduced, "straight_line_dse", PreservedAnalyses::CFG_ONLY);
                }
                cache.ir.mark_dse_fresh(&reduced);
            }
        }
        if !env.is_disabled("memcpyopt") && !env.is_disabled("endian_combine") {
            let id = run_endian_combine(&mut reduced);
            if id.endian_loads_combined > 0 || id.endian_stores_combined > 0 {
                stats.idioms.endian_loads_combined += id.endian_loads_combined;
                stats.idioms.endian_stores_combined += id.endian_stores_combined;
                pass_state.record(&mut reduced, "endian_combine", PreservedAnalyses::CFG_ONLY);
            }
        }
        if !env.is_disabled("memcpyopt") && !env.is_disabled("store_merge") {
            if cache.ir.is_store_coalesce_fresh(&reduced) {
                cache.ir.skipped += 1;
            } else {
                let merged = crate::memcpyopt::run_store_merge(&mut reduced);
                if merged > 0 {
                    stats.memcpyopt.narrow_or_inplace_copies += merged;
                    pass_state.record(&mut reduced, "store_merge", PreservedAnalyses::CFG_ONLY);
                }
                cache.ir.mark_store_coalesce_fresh(&reduced);
            }
        }
        if !env.is_disabled("slp") {
            pass_state.ensure_escapes(&mut reduced);
            let slp_st = slp::run_slp(&mut reduced);
            if slp_st.store_packs_vectorized > 0 {
                stats.slp.store_packs_vectorized += slp_st.store_packs_vectorized;
                pass_state.record(&mut reduced, "slp", PreservedAnalyses::CFG_ONLY);
            }
        }
    }

    // Stage 3: `legalize_i128` now runs at the S-IR → L-IR lowering boundary (`lowering::lower_sir_to_lir`),
    // followed by 3-step `post_lir` (`lir_cleanup` + `cleanup_layout_cfg` + `fsched`).

    // Cleanup sweep if Phase 2 unlocked new folding/forwarding/DCE opportunities.
    if !env.is_disabled("forward")
        && (stats.loops.perceus_reuses > 0
            || stats.loops.heap_elided_to_stack > 0
            || stats.loops.bounds_checks_eliminated > 0
            || stats.loops.loops_rotated > 0
            || stats.loops.scalars_promoted > 0
            || stats.loops.loops_runrolled > 0
            || stats.loops.loops_unrolled > 0
            || stats.loops.loops_idiom_lowered > 0
            || stats.loops.loops_vectorized > 0
            || stats.loops.licm_hoisted > 0
            || stats.idioms.endian_loads_combined > 0
            || stats.idioms.endian_stores_combined > 0
            || stats.idioms.demanded_bits_simplified > 0
            || stats.memcpyopt.dead_slot_writes_removed > 0
            || stats.legalize.ops_legalized > 0
            || stats.scalar_ext.heap_copies_forwarded > 0
            || stats.scalar_ext.tag_regions_split > 0
            || stats.loop_ext.rodata_loops_peeled > 0
            || stats.slp.store_packs_vectorized > 0)
    {
        if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&reduced) {
            panic!("verify post-loops `{}` failed: {e}", reduced.symbol);
        }
        let lat2 = if env.is_disabled("lattice") {
            None
        } else {
            Some(solve_combined_lattice(&mut reduced))
        };
        let (cleaned, f2) = fused_forward_reduce(reduced, lat2.as_ref(), callees, false);
        if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&cleaned) {
            panic!("verify post-loops-cleanup `{}` failed: {e}", cleaned.symbol);
        }
        env.post_pass(&cleaned, "post_loops_cleanup");
        // Wave F1: Preserve post-cleanup `store_coalesce` after `post_loops_cleanup`!
        stats.forward += f2;
        reduced = cleaned;
        if cfg.run_loops && !env.is_disabled("memcpyopt") && !env.is_disabled("store_merge") {
            if cache.ir.is_store_coalesce_fresh(&reduced) {
                cache.ir.skipped += 1;
            } else {
                let merged2 = crate::memcpyopt::run_store_merge(&mut reduced);
                if merged2 > 0 {
                    stats.memcpyopt.narrow_or_inplace_copies += merged2;
                    reduced.bump_mem_epoch();
                    reduced.bump_def_epoch();
                    env.post_pass(&reduced, "store_merge_post");
                }
                cache.ir.mark_store_coalesce_fresh(&reduced);
            }
        }
    }

    // Phase 3: Static Turboshaft CopyingPhase Late Lowering Stack (`CopyChain` + `SmallCopy` +
    // `SliceCmp` + `SwitchLut`) in one single-pass RPO double-buffered sweep (zero `rewrite_val_everywhere`),
    // followed by `bump` loop rewrite when loops remain.
    if cfg.run_loops {
        let late_flags = reduced.compute_flags();
        let (post_late, late_stats) = phase::run_phase3_late_lower(
            reduced,
            late_flags,
            !env.is_disabled("switch_lut"),
            !env.is_disabled("slice_cmp"),
            !env.is_disabled("smallcopy"),
        );
        reduced = post_late;
        if late_stats.switches_lut_lowered > 0
            || late_stats.slice_cmps_inlined > 0
            || late_stats.smallcopies_inlined > 0
        {
            stats.scalar_ext.switches_lut_lowered += late_stats.switches_lut_lowered;
            stats.scalar_ext.slice_cmps_inlined += late_stats.slice_cmps_inlined;
            stats.scalar_ext.smallcopies_inlined += late_stats.smallcopies_inlined;
            env.post_pass(&reduced, "phase3_late_lower");
        }
        if late_flags.has(FuncFlags::HAS_LOOPS) && !env.is_disabled("bump") {
            let bp = loop_ext::run_bump(&mut reduced);
            if bp > 0 {
                stats.loop_ext.bump_rewrites += bp;
                env.post_pass(&reduced, "bump");
            }
        }
    }

    stats.epochs_skipped = cache.ir.skipped;
    stats.flags = reduced.compute_flags();
    (reduced, stats)
}

/// Known allocation operations only. Ordinary user symbols (including wrappers
/// around the exchange_malloc lang item) require a real effect summary.
fn is_allocation(func: &Function, v: ValueId) -> bool {
    let rec = func.inst(v);
    if rec.op == Opcode::HeapAlloc {
        return true;
    }
    if rec.op != Opcode::Call {
        return false;
    }
    let Some(callee) = func.callees.get(rec.aux as usize) else {
        return false;
    };
    is_allocator_call(func, callee, func.extra_slice(rec.a, rec.b), func.ty(v))
}

fn is_allocator_call(
    func: &Function,
    callee: &kfrc_cfg_ir::ir::CalleeDecl,
    args: &[u32],
    ret: kfrc_body::TyId,
) -> bool {
    use kfrc_body::{PassMode, TypeShape};
    use kfrc_cfg_ir::ir::CallingConv;

    let arity = match callee.symbol.as_str() {
        "malloc" => 1,
        "calloc" | "__rust_alloc" | "__rust_alloc_zeroed" => 2,
        _ => return false,
    };
    callee.atomic_kind.is_none()
        && callee.calling_conv == CallingConv::SysV
        && !callee.abi.c_variadic
        && callee.abi.ret == PassMode::Direct
        && matches!(func.types.shape(ret), TypeShape::RawPointer { .. })
        && func.scalar_int_info(ret) == Some((64, false))
        && args.len() == arity
        && callee.abi.args.len() == arity
        && callee.abi.args.iter().all(|m| *m == PassMode::Direct)
        && args.iter().all(|&arg| {
            let ty = func.ty(ValueId(arg));
            matches!(func.types.shape(ty), TypeShape::Int { .. })
                && func.scalar_int_info(ty) == Some((64, false))
        })
}
