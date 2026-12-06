//! Optimization pipeline for `kfrc-cfg`.
//!
//! Structured around Issue #24:
//! - Phase 1: Unified Combined Optimistic Lattice + Double-Buffered Fused Forward Reducer
//!   (On-the-fly Partial Evaluation Inlining + Aggregate/Variant/Slice Folding + Scoped GVN +
//!   Alias-Domain Store->Load Forwarding + Cold TailMerge + Linear DCE).
//! - Phase 2: Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless
//!   Vectorization Proof, Ownership Heap-to-Stack Elision + Perceus In-Place Heap Reuse).

pub mod forward;
pub mod lattice;
pub mod loops;

use crate::ir::Function;
use crate::opt::forward::{CalleeProvider, ForwardStats, fused_forward_reduce};
use crate::opt::lattice::solve_combined_lattice;
use crate::opt::loops::{LoopOptStats, optimize_loops_and_heap};
use crate::summary::FuncTier;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptStats {
    pub tier: Option<FuncTier>,
    pub lattice_rounds: u32,
    pub forward: ForwardStats,
    pub loops: LoopOptStats,
}

#[derive(Clone, Copy, Debug)]
pub struct OptConfig {
    pub optimize: bool,
    pub inline: bool,
}

impl Default for OptConfig {
    fn default() -> Self {
        Self {
            optimize: true,
            inline: true,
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
    let mut stats = OptStats::default();
    if !cfg.optimize {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
        stats.tier = Some(if func.has_loops {
            FuncTier::HotLoop
        } else {
            FuncTier::FastScalar
        });
        return (func, stats);
    }

    func.analyze_cfg_and_escapes();
    let tier = if func.has_loops {
        FuncTier::HotLoop
    } else {
        FuncTier::FastScalar
    };
    stats.tier = Some(tier);

    // Phase 1a: Unified Combined Optimistic Lattice (SCCP + Range + KnownBits + Enum Mask).
    let lat = solve_combined_lattice(&mut func);
    stats.lattice_rounds = lat.iterations;

    // Phase 1b: Double-Buffered Turboshaft Fused Forward Reducer (with on-the-fly inlining).
    let (mut reduced, fstats) = fused_forward_reduce(&func, Some(&lat), callees, cfg.inline);
    stats.forward = fstats;

    // If round 1 inlined wrappers or folded branches, run 1 follow-up fused pass to
    // fold newly exposed straight-line GVN / store->load / nested small closures.
    if ((cfg.inline && stats.forward.calls_inlined > 0) || stats.forward.branches_folded > 0)
        && reduced.live_inst_count() <= 640
    {
        let lat_mid = solve_combined_lattice(&mut reduced);
        let (reduced2, f2) = fused_forward_reduce(&reduced, Some(&lat_mid), callees, cfg.inline);
        stats.forward.calls_inlined += f2.calls_inlined;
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
    }

    // Phase 2: Perceus/Heap Elision + Hot-Loop Quartet (BCE, Alias LICM, Guardless SIMD Proof).
    let lstats = optimize_loops_and_heap(&mut reduced);
    stats.loops = lstats;

    // If Phase 2 unlocked new constant/dead opportunities (e.g. Perceus Copy or eliminated BCE),
    // run one ultra-fast cleanup sweep without re-inlining!
    if stats.loops.perceus_reuses > 0
        || stats.loops.heap_elided_to_stack > 0
        || stats.loops.bounds_checks_eliminated > 0
    {
        let lat2 = solve_combined_lattice(&mut reduced);
        let (cleaned, f2) = fused_forward_reduce(&reduced, Some(&lat2), callees, false);
        stats.forward.constants_folded += f2.constants_folded;
        stats.forward.aggregates_folded += f2.aggregates_folded;
        stats.forward.variants_folded += f2.variants_folded;
        stats.forward.gvn_hits += f2.gvn_hits;
        stats.forward.loads_forwarded += f2.loads_forwarded;
        stats.forward.branches_folded += f2.branches_folded;
        stats.forward.cold_tails_merged += f2.cold_tails_merged;
        stats.forward.dead_insts_removed += f2.dead_insts_removed;
        reduced = cleaned;
    }

    (reduced, stats)
}
