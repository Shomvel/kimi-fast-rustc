//! Optimization pipeline for `kfrc-cfg`.
//!
//! Structured around Issue #24:
//! - Phase 1: Unified Combined Optimistic Lattice + Double-Buffered Fused Forward Reducer
//!   (On-the-fly Partial Evaluation Inlining + Aggregate/Variant/Slice Folding + Scoped GVN +
//!   Alias-Domain Store->Load Forwarding + Cold TailMerge + Linear DCE).
//! - Phase 2: Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless
//!   Vectorization Proof, Ownership Heap-to-Stack Elision + Perceus In-Place Heap Reuse).

pub mod algebra;
pub mod devirt;
pub mod forward;
pub mod fsched;
pub mod idioms;
pub mod lattice;
pub mod legalize;
pub mod loop_ext;
pub mod loops;
pub mod memcpyopt;
pub mod module_opt;
pub mod scalar_ext;
pub mod slp;

pub use kfrc_cfg_ir::PassEnv;

use kfrc_cfg_ir::ir::{FuncFlags, Function};
use crate::forward::{CalleeProvider, ForwardStats, fused_forward_reduce};
use crate::idioms::{IdiomStats, run_endian_combine};
use crate::lattice::solve_combined_lattice;
use crate::legalize::{LegalizeStats, legalize_i128};
use crate::loops::{LoopOptStats, optimize_loops_and_heap_with_callees};
use crate::memcpyopt::{MemcpyOptStats, run_memcpyopt};
use kfrc_cfg_ir::summary::FuncTier;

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
    pub devirt: devirt::DevirtStats,
    /// Number of redundant pass invocations skipped by multi-dimensional `OptEpochs`.
    pub epochs_skipped: u32,
}

/// Forge-inspired multi-dimensional dirty-epoch tracker for `optimize_function`.
///
/// Tracks independent modification epochs across CFG structure, memory/slot state, heap ops,
/// and non-DCE value changes so follow-up passes (`memcpyopt`, `lattice`, `dse`, `store_merge`,
/// `post_loops_cleanup`) skip in O(1) whenever their relevant dimension has not changed!
#[derive(Clone, Debug)]
struct OptEpochs {
    cfg_epoch: u32,
    mem_epoch: u32,
    slot_epoch: u32,
    heap_epoch: u32,
    non_dce_epoch: u32,
    lattice_clean_non_dce: u32,
    memcpyopt_clean_mem: u32,
    dse_clean_mem: u32,
    store_merge_clean_mem: u32,
    skipped: u32,
}

impl Default for OptEpochs {
    fn default() -> Self {
        Self {
            cfg_epoch: 0,
            mem_epoch: 0,
            slot_epoch: 0,
            heap_epoch: 0,
            non_dce_epoch: 0,
            lattice_clean_non_dce: u32::MAX,
            memcpyopt_clean_mem: u32::MAX,
            dse_clean_mem: u32::MAX,
            store_merge_clean_mem: u32::MAX,
            skipped: 0,
        }
    }
}

impl OptEpochs {
    fn bump_cfg(&mut self) {
        self.cfg_epoch = self.cfg_epoch.wrapping_add(1);
        self.non_dce_epoch = self.non_dce_epoch.wrapping_add(1);
    }

    fn bump_mem(&mut self) {
        self.mem_epoch = self.mem_epoch.wrapping_add(1);
        self.slot_epoch = self.slot_epoch.wrapping_add(1);
        self.non_dce_epoch = self.non_dce_epoch.wrapping_add(1);
    }

    fn bump_all(&mut self) {
        self.cfg_epoch = self.cfg_epoch.wrapping_add(1);
        self.mem_epoch = self.mem_epoch.wrapping_add(1);
        self.slot_epoch = self.slot_epoch.wrapping_add(1);
        self.heap_epoch = self.heap_epoch.wrapping_add(1);
        self.non_dce_epoch = self.non_dce_epoch.wrapping_add(1);
    }

    fn bump_non_dce(&mut self) {
        self.non_dce_epoch = self.non_dce_epoch.wrapping_add(1);
    }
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
        && let Err(e) = kfrc_cfg_ir::verify::verify_function(&func)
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
    let mut epochs = OptEpochs::default();

    let skip_trivial_lattice = func.blocks.len() == 1
        && func.insts.len() <= 24
        && !matches!(func.blocks[0].term, kfrc_cfg_ir::ir::Terminator::Switch { .. })
        && !func.blocks[0].insts.iter().any(|&v| {
            let r = func.inst(v);
            !r.is_dead() && matches!(r.op, kfrc_cfg_ir::ir::Opcode::Discriminant)
        });
    let lat = if env.is_disabled("lattice") || skip_trivial_lattice {
        None
    } else {
        let l = solve_combined_lattice(&mut func);
        stats.lattice_rounds = l.iterations;
        epochs.lattice_clean_non_dce = epochs.non_dce_epoch;
        env.post_pass(&func, "lattice");
        Some(l)
    };

    // Phase 1b: Double-Buffered Turboshaft Fused Forward Reducer (with on-the-fly inlining).
    let mut reduced = if env.is_disabled("forward") {
        func
    } else {
        let (r, fstats) = fused_forward_reduce(func, lat.as_ref(), callees, cfg.inline);
        if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&r) {
            panic!("verify post-round0 `{}` failed: {e}", r.symbol);
        }
        if fstats.calls_inlined > 0 {
            epochs.bump_all();
        } else {
            if fstats.branches_folded > 0 || fstats.cold_tails_merged > 0 {
                epochs.bump_cfg();
            }
            if fstats.loads_forwarded > 0 {
                epochs.bump_mem();
            }
            if fstats.constants_folded > 0
                || fstats.aggregates_folded > 0
                || fstats.variants_folded > 0
                || fstats.gvn_hits > 0
                || fstats.calls_devirtualized > 0
            {
                epochs.bump_non_dce();
            }
        }
        env.post_pass(&r, "forward");
        stats.forward = fstats;
        r
    };

    // Phase 1b.5: Intra-function join/vtable devirtualization (`devirt`) before follow-up rounds
    // so newly devirtualized direct calls can immediately inline in round 1!
    if !env.is_disabled("devirt")
        && reduced.compute_flags().has(FuncFlags::HAS_CALLS)
    {
        let dv = devirt::run_devirt(&mut reduced, None);
        if dv.calls_devirtualized > 0 || dv.vtable_loads_folded > 0 || dv.uniform_params_replaced > 0 {
            stats.devirt.calls_devirtualized += dv.calls_devirtualized;
            stats.devirt.vtable_loads_folded += dv.vtable_loads_folded;
            stats.devirt.uniform_params_replaced += dv.uniform_params_replaced;
            stats.forward.calls_devirtualized += dv.calls_devirtualized;
            epochs.bump_non_dce();
            env.post_pass(&reduced, "devirt");
        }
    }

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
            epochs.bump_mem();
            env.post_pass(&reduced, "memcpyopt");
        }
        epochs.memcpyopt_clean_mem = epochs.mem_epoch;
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
                && !matches!(reduced.blocks[0].term, kfrc_cfg_ir::ir::Terminator::Switch { .. });
            let lat_mid = if env.is_disabled("lattice") || skip_mid_lat {
                None
            } else if epochs.lattice_clean_non_dce == epochs.non_dce_epoch {
                epochs.skipped += 1;
                None
            } else {
                let l = solve_combined_lattice(&mut reduced);
                epochs.lattice_clean_non_dce = epochs.non_dce_epoch;
                Some(l)
            };
            let (mut reduced2, f2) =
                fused_forward_reduce(reduced, lat_mid.as_ref(), callees, allow_inline);
            if env.verify && let Err(e) = kfrc_cfg_ir::verify::verify_function(&reduced2) {
                panic!(
                    "verify post-round{} `{}` failed: {e}",
                    _round + 1,
                    reduced2.symbol
                );
            }
            if f2.calls_inlined > 0 {
                epochs.bump_all();
            } else {
                if f2.branches_folded > 0 || f2.cold_tails_merged > 0 {
                    epochs.bump_cfg();
                }
                if f2.loads_forwarded > 0 {
                    epochs.bump_mem();
                }
                if f2.constants_folded > 0
                    || f2.aggregates_folded > 0
                    || f2.variants_folded > 0
                    || f2.gvn_hits > 0
                    || f2.calls_devirtualized > 0
                {
                    epochs.bump_non_dce();
                }
            }
            env.post_pass(&reduced2, "forward");
            let mut mc_changed = false;
            if !env.is_disabled("memcpyopt")
                && (reduced2.compute_flags().has(FuncFlags::HAS_COPY_BYTES)
                    || reduced2.slots.iter().any(|s| s.size >= 16))
            {
                if epochs.memcpyopt_clean_mem == epochs.mem_epoch {
                    epochs.skipped += 1;
                } else {
                    let mc2 = run_memcpyopt(&mut reduced2);
                    mc_changed = mc2.copies_forwarded > 0
                        || mc2.narrow_or_inplace_copies > 0
                        || mc2.dead_slot_writes_removed > 0;
                    stats.memcpyopt.copies_forwarded += mc2.copies_forwarded;
                    stats.memcpyopt.narrow_or_inplace_copies += mc2.narrow_or_inplace_copies;
                    stats.memcpyopt.dead_slot_writes_removed += mc2.dead_slot_writes_removed;
                    if mc_changed {
                        epochs.bump_mem();
                        env.post_pass(&reduced2, "memcpyopt");
                    }
                    epochs.memcpyopt_clean_mem = epochs.mem_epoch;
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
    if cfg.run_loops && flags.has(FuncFlags::HAS_HEAP_OPS) && !env.is_disabled("heapfwd") {
        let hf = scalar_ext::run_heapfwd(&mut reduced);
        if hf > 0 {
            stats.scalar_ext.heap_copies_forwarded += hf;
            env.post_pass(&reduced, "heapfwd");
        }
    }
    if cfg.run_loops && reduced.blocks.len() >= 3 && !env.is_disabled("tagsplit") {
        let ts = scalar_ext::run_tagsplit(&mut reduced);
        if ts > 0 {
            stats.scalar_ext.tag_regions_split += ts;
            env.post_pass(&reduced, "tagsplit");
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
            env.post_pass(&reduced, "peel");
        }
    }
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
            if epochs.dse_clean_mem == epochs.mem_epoch {
                epochs.skipped += 1;
            } else {
                let dse = memcpyopt::run_straight_line_overwrite_dse(&mut reduced);
                if dse > 0 {
                    stats.memcpyopt.dead_slot_writes_removed += dse;
                    epochs.bump_mem();
                    env.post_pass(&reduced, "straight_line_dse");
                }
                epochs.dse_clean_mem = epochs.mem_epoch;
            }
        }
        if !env.is_disabled("memcpyopt") {
            let id = run_endian_combine(&mut reduced);
            if id.endian_loads_combined > 0 || id.endian_stores_combined > 0 {
                stats.idioms.endian_loads_combined += id.endian_loads_combined;
                stats.idioms.endian_stores_combined += id.endian_stores_combined;
                epochs.bump_mem();
                env.post_pass(&reduced, "endian_combine");
            }
            if epochs.store_merge_clean_mem == epochs.mem_epoch {
                epochs.skipped += 1;
            } else {
                let merged = crate::memcpyopt::run_store_merge(&mut reduced);
                if merged > 0 {
                    stats.memcpyopt.narrow_or_inplace_copies += merged;
                    epochs.bump_mem();
                    env.post_pass(&reduced, "store_merge");
                }
                epochs.store_merge_clean_mem = epochs.mem_epoch;
            }
        }
        if !env.is_disabled("slp") {
            let slp_st = slp::run_slp(&mut reduced);
            if slp_st.store_packs_vectorized > 0 {
                stats.slp.store_packs_vectorized += slp_st.store_packs_vectorized;
                epochs.bump_mem();
                env.post_pass(&reduced, "slp");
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
        stats.forward.constants_folded += f2.constants_folded;
        stats.forward.aggregates_folded += f2.aggregates_folded;
        stats.forward.variants_folded += f2.variants_folded;
        stats.forward.gvn_hits += f2.gvn_hits;
        stats.forward.loads_forwarded += f2.loads_forwarded;
        stats.forward.branches_folded += f2.branches_folded;
        stats.forward.cold_tails_merged += f2.cold_tails_merged;
        stats.forward.dead_insts_removed += f2.dead_insts_removed;
        reduced = cleaned;
        // Wave F1: Re-run `run_store_merge` after `post_loops_cleanup` only when memory changed!
        if f2.loads_forwarded > 0 || f2.branches_folded > 0 {
            epochs.bump_mem();
        }
        if cfg.run_loops && !env.is_disabled("memcpyopt") {
            if epochs.store_merge_clean_mem == epochs.mem_epoch {
                epochs.skipped += 1;
            } else {
                let merged2 = crate::memcpyopt::run_store_merge(&mut reduced);
                if merged2 > 0 {
                    stats.memcpyopt.narrow_or_inplace_copies += merged2;
                    epochs.bump_mem();
                    env.post_pass(&reduced, "store_merge_post");
                }
                epochs.store_merge_clean_mem = epochs.mem_epoch;
            }
        }
    }

    // Late Forge-inspired lowering passes (run once after cleanup so they never inflate
    // pre-inlining callees or obscure loop shapes): `switch_lut`, `slice_cmp`, `smallcopy`.
    if cfg.run_loops {
        let late_flags = reduced.compute_flags();
        if late_flags.has(FuncFlags::HAS_SWITCH) && !env.is_disabled("switch_lut") {
            let lut = scalar_ext::run_switch_lut(&mut reduced);
            if lut > 0 {
                stats.scalar_ext.switches_lut_lowered += lut;
                env.post_pass(&reduced, "switch_lut");
            }
        }
        if late_flags.has(FuncFlags::HAS_CALLS) && !env.is_disabled("slice_cmp") {
            let scmp = scalar_ext::run_slice_cmp(&mut reduced);
            if scmp > 0 {
                stats.scalar_ext.slice_cmps_inlined += scmp;
                env.post_pass(&reduced, "slice_cmp");
            }
        }
        if late_flags.has(FuncFlags::HAS_COPY_BYTES) && !env.is_disabled("smallcopy") {
            let sc = scalar_ext::run_smallcopy(&mut reduced);
            if sc > 0 {
                stats.scalar_ext.smallcopies_inlined += sc;
                env.post_pass(&reduced, "smallcopy");
            }
        }
        if late_flags.has(FuncFlags::HAS_LOOPS) && !env.is_disabled("bump") {
            let bp = loop_ext::run_bump(&mut reduced);
            if bp > 0 {
                stats.loop_ext.bump_rewrites += bp;
                env.post_pass(&reduced, "bump");
            }
        }
        if !env.is_disabled("fsched") {
            let fs = fsched::run_fsched(&mut reduced);
            if fs.constants_sunk > 0 || fs.increments_sunk > 0 || fs.blocks_scheduled > 0 {
                stats.fsched = fs;
                env.post_pass(&reduced, "fsched");
            }
        }
    }

    stats.epochs_skipped = epochs.skipped;
    stats.flags = reduced.compute_flags();
    (reduced, stats)
}
