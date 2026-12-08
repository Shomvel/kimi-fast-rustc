//! Optimization pipeline for `kfrc-cfg`.
//!
//! Structured around Issue #24:
//! - Phase 1: Unified Combined Optimistic Lattice + Double-Buffered Fused Forward Reducer
//!   (On-the-fly Partial Evaluation Inlining + Aggregate/Variant/Slice Folding + Scoped GVN +
//!   Alias-Domain Store->Load Forwarding + Cold TailMerge + Linear DCE).
//! - Phase 2: Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless
//!   Vectorization Proof, Ownership Heap-to-Stack Elision + Perceus In-Place Heap Reuse).

pub mod algebra;
pub mod forward;
pub mod idioms;
pub mod lattice;
pub mod legalize;
pub mod loops;
pub mod memcpyopt;

use std::sync::OnceLock;

use kfrc_body::fx_hash::HashSet;

use crate::ir::{FuncFlags, Function};
use crate::opt::forward::{CalleeProvider, ForwardStats, fused_forward_reduce};
use crate::opt::idioms::{IdiomStats, run_endian_combine};
use crate::opt::lattice::solve_combined_lattice;
use crate::opt::legalize::{LegalizeStats, legalize_i128};
use crate::opt::loops::{LoopOptStats, optimize_loops_and_heap_with_callees};
use crate::opt::memcpyopt::{MemcpyOptStats, run_memcpyopt};
use crate::summary::FuncTier;

/// Process-wide diagnostic / verification / bisection switches (inspired by `forge-opt`):
/// - `KFRC_VERIFY=1`: verify IR at key pipeline boundaries.
/// - `KFRC_VERIFY_EACH_PASS=1`: run `verify_function_strict` (SSA dominance + CFG/has_loops/table
///   consistency) after EVERY individual optimization pass.
/// - `KFRC_OPT_DISABLE=pass1,pass2`: skip named passes (e.g. `lattice`, `forward`, `perceus`,
///   `heap2stack`, `rotate`, `bce`, `licm`, `promote`, `runroll`, `unroll`, `memcpyopt`, `legalize`).
/// - `KFRC_PRINT_AFTER=<pass>`: print dumped IR to stderr right after the named pass.
#[derive(Debug)]
pub struct PassEnv {
    pub verify: bool,
    pub verify_each_pass: bool,
    pub disabled: HashSet<String>,
    pub print_after: Option<String>,
}

impl PassEnv {
    pub fn get() -> &'static Self {
        static ENV: OnceLock<PassEnv> = OnceLock::new();
        ENV.get_or_init(|| {
            let verify = std::env::var_os("KFRC_VERIFY").is_some();
            let verify_each_pass = std::env::var_os("KFRC_VERIFY_EACH_PASS").is_some();
            let mut disabled = HashSet::default();
            if let Ok(raw) = std::env::var("KFRC_OPT_DISABLE") {
                for tok in raw.split(',') {
                    let t = tok.trim();
                    if !t.is_empty() {
                        disabled.insert(t.to_ascii_lowercase());
                    }
                }
            }
            let print_after = std::env::var("KFRC_PRINT_AFTER")
                .ok()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            PassEnv {
                verify,
                verify_each_pass,
                disabled,
                print_after,
            }
        })
    }

    #[inline]
    pub fn is_disabled(&self, pass: &str) -> bool {
        !self.disabled.is_empty() && self.disabled.contains(pass)
    }

    /// Run per-pass verification and optional IR dump right after `pass_name`.
    #[inline]
    pub fn post_pass(&self, func: &Function, pass_name: &str) {
        if self.verify_each_pass {
            if let Err(e) = crate::verify::verify_function_strict(func) {
                panic!(
                    "KFRC_VERIFY_EACH_PASS failed after `{pass_name}` in `{}`: {e}",
                    func.symbol
                );
            }
        }
        if self.print_after.as_deref() == Some(pass_name) {
            eprintln!("=== KFRC_PRINT_AFTER={pass_name} `{}` ===\n{}", func.symbol, crate::dump::dump_function(func));
        }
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
}

/// Static 3-Tier compilation budget (Tier 0 Cold/Glue, Tier 1 Standard, Tier 2 Hot Compute).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptTier {
    ColdGlue,
    Standard,
    HotCompute,
}

fn classify_opt_tier(func: &Function, flags: FuncFlags) -> OptTier {
    if func.has_loops
        || flags.has_any(FuncFlags::HAS_I128 | FuncFlags::HAS_SIMD)
    {
        OptTier::HotCompute
    } else if func.blocks.first().is_some_and(|b| b.is_cold)
        || (func.blocks.len() <= 2 && func.insts.len() <= 24)
    {
        OptTier::ColdGlue
    } else {
        OptTier::Standard
    }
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

/// Run the full `kfrc-cfg` optimization pipeline on `func`, returning the optimized
/// function and measured telemetry.
pub fn optimize_function(
    mut func: Function,
    callees: &dyn CalleeProvider,
    cfg: OptConfig,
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
        && let Err(e) = crate::verify::verify_function(&func)
    {
        panic!("verify pre-opt `{}` failed: {e}", func.symbol);
    }

    // Phase 1a: Unified Combined Optimistic Lattice (SCCP + Range + KnownBits + Enum Mask).
    // Fast skip for tiny single-block straight-line leaf functions with no `Switch`/`Discriminant`
    // (already fully covered by `fused_forward_reduce` without allocating a lattice worklist).
    let opt_tier = classify_opt_tier(&func, stats.flags);
    let is_tf_caller = callees.caller_has_target_features(&func.symbol);
    let max_rounds = if is_tf_caller {
        cfg.max_forward_rounds.max(6)
    } else {
        match opt_tier {
            OptTier::ColdGlue => cfg.max_forward_rounds.min(1),
            OptTier::Standard => cfg.max_forward_rounds.min(3),
            OptTier::HotCompute => cfg.max_forward_rounds,
        }
    };
    let skip_trivial_lattice = func.blocks.len() == 1
        && func.insts.len() <= 24
        && !matches!(func.blocks[0].term, crate::ir::Terminator::Switch { .. })
        && !func.blocks[0].insts.iter().any(|&v| {
            let r = func.inst(v);
            !r.is_dead() && matches!(r.op, crate::ir::Opcode::Discriminant)
        });
    let lat = if env.is_disabled("lattice") || skip_trivial_lattice {
        None
    } else {
        let l = solve_combined_lattice(&mut func);
        stats.lattice_rounds = l.iterations;
        env.post_pass(&func, "lattice");
        Some(l)
    };

    // Phase 1b: Double-Buffered Turboshaft Fused Forward Reducer (with on-the-fly inlining).
    let mut reduced = if env.is_disabled("forward") {
        func
    } else {
        let (r, fstats) = fused_forward_reduce(func, lat.as_ref(), callees, cfg.inline);
        if env.verify && let Err(e) = crate::verify::verify_function(&r) {
            panic!("verify post-round0 `{}` failed: {e}", r.symbol);
        }
        env.post_pass(&r, "forward");
        stats.forward = fstats;
        r
    };

    // Phase 1c: Rust `memcpyopt` (Splat Store Coalescing + Copy Forwarding + Build-in-Place + Narrow Copies).
    if !env.is_disabled("memcpyopt")
        && (reduced.compute_flags().has(FuncFlags::HAS_COPY_BYTES)
            || reduced.slots.iter().any(|s| s.size >= 16))
    {
        let mc = run_memcpyopt(&mut reduced);
        let mc_progress = mc.copies_forwarded > 0
            || mc.narrow_or_inplace_copies > 0
            || mc.dead_slot_writes_removed > 0;
        stats.memcpyopt.copies_forwarded += mc.copies_forwarded;
        stats.memcpyopt.narrow_or_inplace_copies += mc.narrow_or_inplace_copies;
        stats.memcpyopt.dead_slot_writes_removed += mc.dead_slot_writes_removed;
        if mc_progress {
            env.post_pass(&reduced, "memcpyopt");
        }
    }

    // Follow-up fused rounds: fold newly exposed GVN / Mem2Reg / nested wrappers.
    let mut prev_progress = (cfg.inline && stats.forward.calls_inlined > 0)
        || stats.forward.calls_devirtualized > 0
        || stats.forward.branches_folded > 0
        || stats.forward.loads_forwarded > 0
        || stats.memcpyopt.copies_forwarded > 0
        || stats.memcpyopt.narrow_or_inplace_copies > 0
        || stats.memcpyopt.dead_slot_writes_removed > 0;
    let mut prev_inlined = cfg.inline && stats.forward.calls_inlined > 0;
    if !env.is_disabled("forward") {
        for _round in 0..max_rounds {
            let too_big = reduced.live_inst_count() > if is_tf_caller { 6000 } else { 3600 };
            if !prev_progress || (too_big && !prev_inlined) {
                break;
            }
            let allow_inline = cfg.inline && !too_big;
            let skip_mid_lat = reduced.blocks.len() == 1
                && reduced.insts.len() <= 24
                && !matches!(reduced.blocks[0].term, crate::ir::Terminator::Switch { .. });
            let lat_mid = if env.is_disabled("lattice") || skip_mid_lat {
                None
            } else {
                Some(solve_combined_lattice(&mut reduced))
            };
            let (mut reduced2, f2) =
                fused_forward_reduce(reduced, lat_mid.as_ref(), callees, allow_inline);
            if env.verify && let Err(e) = crate::verify::verify_function(&reduced2) {
                panic!(
                    "verify post-round{} `{}` failed: {e}",
                    _round + 1,
                    reduced2.symbol
                );
            }
            env.post_pass(&reduced2, "forward");
            let mut mc_changed = false;
            if !env.is_disabled("memcpyopt")
                && (reduced2.compute_flags().has(FuncFlags::HAS_COPY_BYTES)
                    || reduced2.slots.iter().any(|s| s.size >= 16))
            {
                let mc2 = run_memcpyopt(&mut reduced2);
                mc_changed = mc2.copies_forwarded > 0
                    || mc2.narrow_or_inplace_copies > 0
                    || mc2.dead_slot_writes_removed > 0;
                stats.memcpyopt.copies_forwarded += mc2.copies_forwarded;
                stats.memcpyopt.narrow_or_inplace_copies += mc2.narrow_or_inplace_copies;
                stats.memcpyopt.dead_slot_writes_removed += mc2.dead_slot_writes_removed;
                if mc_changed {
                    env.post_pass(&reduced2, "memcpyopt");
                }
            }
            prev_inlined = allow_inline && f2.calls_inlined > 0;
            prev_progress = prev_inlined
                || f2.calls_devirtualized > 0
                || f2.branches_folded > 0
                || f2.loads_forwarded > 0
                || mc_changed;
            stats.forward.calls_inlined += f2.calls_inlined;
            stats.forward.calls_devirtualized += f2.calls_devirtualized;
            stats.forward.dead_callee_blocks_skipped += f2.dead_callee_blocks_skipped;
            stats.forward.constants_folded += f2.constants_folded;
            stats.forward.aggregates_folded += f2.aggregates_folded;
            stats.forward.variants_folded += f2.variants_folded;
            stats.forward.gvn_hits += f2.gvn_hits;
            stats.forward.loads_forwarded += f2.loads_forwarded;
            stats.forward.branches_folded += f2.branches_folded;
            stats.forward.cold_tails_merged += f2.cold_tails_merged;
            stats.forward.dead_insts_removed += f2.dead_insts_removed;
            reduced = reduced2;
            if too_big {
                break;
            }
        }
    }

    // Recompute 16-bit FuncFlags after inlining/forwarding to zero-cost-gate Phase 2!
    let flags = reduced.compute_flags();
    stats.flags = flags;

    // Phase 2: Perceus/Heap Elision + Hot-Loop Passes (gated by `cfg.run_loops` & `FuncFlags`).
    if cfg.run_loops && flags.has_any(FuncFlags::HAS_LOOPS | FuncFlags::HAS_HEAP_OPS) {
        let lstats = optimize_loops_and_heap_with_callees(&mut reduced, callees);
        stats.loops = lstats;
    }

    // Phase 2.2: Single-use `DemandedBits`, Straight-Line Full-Overwrite DSE, Endian Combine,
    // and Adjacent Narrow Constant/Copy Store-Merging.
    if cfg.run_loops {
        if !env.is_disabled("demanded_bits") {
            let db = idioms::run_demanded_bits(&mut reduced);
            if db > 0 {
                stats.idioms.demanded_bits_simplified += db;
                env.post_pass(&reduced, "demanded_bits");
            }
        }
        if !env.is_disabled("dse") {
            let dse = memcpyopt::run_straight_line_overwrite_dse(&mut reduced);
            if dse > 0 {
                stats.memcpyopt.dead_slot_writes_removed += dse;
                env.post_pass(&reduced, "straight_line_dse");
            }
        }
        if !env.is_disabled("memcpyopt") {
            let id = run_endian_combine(&mut reduced);
            if id.endian_loads_combined > 0 || id.endian_stores_combined > 0 {
                stats.idioms.endian_loads_combined += id.endian_loads_combined;
                stats.idioms.endian_stores_combined += id.endian_stores_combined;
                env.post_pass(&reduced, "endian_combine");
            }
            let merged = crate::opt::memcpyopt::run_store_merge(&mut reduced);
            if merged > 0 {
                stats.memcpyopt.narrow_or_inplace_copies += merged;
                env.post_pass(&reduced, "store_merge");
            }
        }
    }

    // Phase 2.5: Standalone 128-bit Integer Legalization (gated by `cfg.run_loops` & `FuncFlags::HAS_I128`).
    // Keep 128-bit ops un-legalized during `pre_opt_fast` so callees remain compact before inlining!
    if cfg.run_loops && flags.has(FuncFlags::HAS_I128) && !env.is_disabled("legalize") {
        let leg = legalize_i128(&mut reduced);
        stats.legalize = leg;
        if stats.legalize.ops_legalized > 0 {
            env.post_pass(&reduced, "legalize");
        }
    }

    // Cleanup sweep if Phase 2 / 2.5 unlocked new folding/forwarding/DCE opportunities.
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
            || stats.legalize.ops_legalized > 0)
    {
        if env.verify && let Err(e) = crate::verify::verify_function(&reduced) {
            panic!("verify post-loops `{}` failed: {e}", reduced.symbol);
        }
        let lat2 = if env.is_disabled("lattice") {
            None
        } else {
            Some(solve_combined_lattice(&mut reduced))
        };
        let (cleaned, f2) = fused_forward_reduce(reduced, lat2.as_ref(), callees, false);
        if env.verify && let Err(e) = crate::verify::verify_function(&cleaned) {
            panic!("verify post-loops-cleanup `{}` failed: {e}", cleaned.symbol);
        }
        env.post_pass(&cleaned, "post_loops_cleanup");
        stats.forward.constants_folded += f2.constants_folded;
        stats.forward.aggregates_folded += f2.aggregates_folded;
        stats.forward.variants_folded += f2.variants_folded;
        stats.forward.gvn_hits += f2.gvn_hits;
        stats.forward.loads_forwarded += f2.loads_forwarded;
        stats.forward.branches_folded += f2.branches_folded;
        stats.forward.cold_tails_merged += f2.cold_tails_merged;
        stats.forward.dead_insts_removed += f2.dead_insts_removed;
        reduced = cleaned;
        // Wave F1: Re-run `run_store_merge` after `post_loops_cleanup` so newly unrolled,
        // BCE-eliminated, GVN-deduplicated straight-line blocks merge contiguous LUT/copy pairs!
        if cfg.run_loops && !env.is_disabled("memcpyopt") {
            let merged2 = crate::opt::memcpyopt::run_store_merge(&mut reduced);
            if merged2 > 0 {
                stats.memcpyopt.narrow_or_inplace_copies += merged2;
                env.post_pass(&reduced, "store_merge_post");
            }
        }
    }

    stats.flags = reduced.compute_flags();
    (reduced, stats)
}
