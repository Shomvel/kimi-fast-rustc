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

mod byte_demand;
#[cfg(test)]
mod byte_equality_tests;
mod block_param_opt;
mod cfg_simplify;
mod join_snapshot;
mod niche_join;
mod inline;
mod path_mem;
mod reduce;
mod repeated_guard;
mod sroa;
mod tag_path;

pub use self::cfg_simplify::{cleanup_layout_cfg, merge_linear_blocks};
pub use self::sroa::promote_local_slots;
pub(crate) use self::block_param_opt::filter_edge_args;
use self::block_param_opt::*;
use self::cfg_simplify::*;
use self::inline::*;
use self::path_mem::*;
use self::reduce::*;

use kfrc_body::fx_hash::HashMap;
use std::collections::hash_map::Entry;
use kfrc_body::{
    BinaryOp, CastKind, TyId, TypeOracle, TypeShape, UnaryOp,
};

use kfrc_cfg_ir::alias::{AliasDomain, EscapeState, write_may_clobber_read};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    TrapKind, ValueFact, ValueId, decode_binop, decode_cast, decode_unop, encode_binop,
};
use crate::lattice::LatticeResult;
use crate::policy::inline::{
    InlineDecision, InlinePolicy, InlineSiteContext, count_real_live_insts, is_counted_inst,
    projected_insts,
};
use kfrc_cfg_ir::PassEnv;
use kfrc_cfg_ir::summary::FunctionSummary;

/// Direct call edges into a function in the reachable module graph.
#[derive(Clone, Copy, Debug, Default)]
pub struct IncomingCalls {
    pub sites: usize,
    pub distinct_callers: usize,
    pub in_hot_loop: bool,
    pub private: bool,
}

/// Program-level callee provider for on-the-fly partial-evaluation inlining.
pub trait CalleeProvider {
    fn get_body(&self, symbol: &str) -> Option<&Function>;
    fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary>;
    /// True if `symbol` is crate-internal, non-address-taken, and has exactly one call site.
    fn is_sole_call_site(&self, _symbol: &str) -> bool {
        false
    }
    /// True if the callee is marked `#[inline(never)]` or `#[cold]` in Rust source.
    fn is_no_inline(&self, _symbol: &str) -> bool {
        false
    }
    /// True if the callee is marked `#[inline(always)]` in Rust source.
    fn is_always_inline(&self, _symbol: &str) -> bool {
        false
    }
    /// True if the callee is marked `#[inline]` (`InlineAttr::Hint`) in Rust source.
    fn is_hint_inline(&self, _symbol: &str) -> bool {
        false
    }
    /// True if `callee`'s required `#[target_feature]` set is a subset of `caller`'s features
    /// (LLVM `TTI::areInlineCompatible` safety boundary).
    fn are_target_features_compatible(&self, _caller: &str, _callee: &str) -> bool {
        true
    }
    /// True if `caller` carries explicit non-baseline `#[target_feature]` attributes
    /// (e.g. `avx2`, `ssse3`, `sse4.2`), indicating a SIMD dispatch entry that should absorb
    /// `#[inline(always)]` generic SIMD helpers.
    fn caller_has_target_features(&self, _caller: &str) -> bool {
        false
    }
    /// Reachable direct uses from the current module graph, if available.
    fn incoming_calls(&self, _symbol: &str) -> Option<IncomingCalls> {
        None
    }
    /// True if `symbol` has internal (crate-local, non-exported, non-address-taken) linkage.
    fn is_internal_callee(&self, _symbol: &str) -> bool {
        false
    }
    /// True if `symbol` carries a `cold_preserve_most` hint and must stay out-of-line.
    fn is_cold_preserve_most(&self, _symbol: &str) -> bool {
        false
    }
    /// True if `symbol` is an exported sole-wrapper protected from being absorbed.
    fn protect_exported_sole_wrappers(&self, _symbol: &str) -> bool {
        false
    }
    /// Fast pre-check: true if `symbol` has a body available and is not forbidden from inlining.
    fn may_inline(&self, symbol: &str) -> bool {
        !self.is_no_inline(symbol) && self.get_body(symbol).is_some()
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
    pub no_inline: Option<&'a kfrc_body::fx_hash::HashSet<String>>,
    pub always_inline: Option<&'a kfrc_body::fx_hash::HashSet<String>>,
    pub hint_inline: Option<&'a kfrc_body::fx_hash::HashSet<String>>,
    pub target_features: Option<&'a HashMap<String, kfrc_cfg_ir::TargetFeatureSet>>,
    pub incoming: Option<&'a HashMap<String, IncomingCalls>>,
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
    fn is_no_inline(&self, symbol: &str) -> bool {
        self.no_inline.is_some_and(|set| set.contains(symbol))
    }
    fn is_always_inline(&self, symbol: &str) -> bool {
        self.always_inline.is_some_and(|set| set.contains(symbol))
    }
    fn is_hint_inline(&self, symbol: &str) -> bool {
        self.hint_inline.is_some_and(|set| set.contains(symbol))
    }
    fn are_target_features_compatible(&self, caller: &str, callee: &str) -> bool {
        let Some(map) = self.target_features else {
            return true;
        };
        let Some(callee_f) = map.get(callee) else {
            return true;
        };
        if callee_f.is_baseline() {
            return true;
        }
        map.get(caller)
            .is_some_and(|caller_f| callee_f.is_subset_of(caller_f))
    }
    fn caller_has_target_features(&self, caller: &str) -> bool {
        self.target_features
            .is_some_and(|map| map.get(caller).is_some_and(|tf| tf.has_non_baseline()))
    }
    fn incoming_calls(&self, symbol: &str) -> Option<IncomingCalls> {
        self.incoming?.get(symbol).copied()
    }
    fn is_internal_callee(&self, symbol: &str) -> bool {
        self.is_sole_call_site(symbol)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForwardStats {
    pub calls_inlined: u32,
    pub calls_devirtualized: u32,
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

impl std::ops::AddAssign for ForwardStats {
    fn add_assign(&mut self, rhs: Self) {
        self.calls_inlined += rhs.calls_inlined;
        self.calls_devirtualized += rhs.calls_devirtualized;
        self.dead_callee_blocks_skipped += rhs.dead_callee_blocks_skipped;
        self.constants_folded += rhs.constants_folded;
        self.aggregates_folded += rhs.aggregates_folded;
        self.variants_folded += rhs.variants_folded;
        self.gvn_hits += rhs.gvn_hits;
        self.loads_forwarded += rhs.loads_forwarded;
        self.branches_folded += rhs.branches_folded;
        self.cold_tails_merged += rhs.cold_tails_merged;
        self.dead_insts_removed += rhs.dead_insts_removed;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GvnKey {
    op: u8,
    flags: u8,
    aux: u32,
    a: u32,
    b: u32,
    c: u32,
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

/// A read-only call can still capture arguments. Conversely, a nocapture
/// callee can overwrite them. Treat both effects independently, even after
/// inlining (where the cloned instructions have already tracked escapes).
fn apply_call_effects(
    out: &Function,
    args: impl Iterator<Item = ValueId>,
    cache: &mut HashMap<MemLocKey, CachedMemVal>,
    escape: &mut EscapeState,
    no_write: bool,
    nocapture: Option<u64>,
    wide_ret: bool,
) {
    if no_write && nocapture.is_none() {
        return;
    }
    let ipa = !PassEnv::get().is_disabled("ipa_fnattr");
    let mut writers = Vec::new();
    for (i, arg) in args.enumerate() {
        let domain = out.value_ptr_alias(arg);
        if domain.is_none() {
            continue;
        }
        let frozen = ipa && out.is_freeze_shared_ref_val(arg);
        if !no_write && !frozen && !cache.is_empty() {
            writers.push(domain);
        }
        // Wide returns store the result locally; the sret pointer is never passed.
        if let Some(mask) = nocapture
            && !(wide_ret && i == 0)
            && (i >= 64 || mask & (1 << i) == 0)
        {
            if frozen {
                escape.mark_ro_escaped(domain);
            } else {
                escape.mark_escaped(domain);
            }
        }
    }
    if !no_write {
        cache.retain(|_, cached| {
            !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, cached.domain, *escape)
                && !writers
                    .iter()
                    .any(|&w| write_may_clobber_read(w, cached.domain, *escape))
        });
    }
}

/// Run one double-buffered Turboshaft-style fused forward pass (consuming `input` by value
/// so `TypeTable`, `slots`, `symbols`, and `data_objects` are moved into `out` with zero cloning!).
pub fn fused_forward_reduce(
    input: Function,
    lattice: Option<&LatticeResult>,
    callees: &dyn CalleeProvider,
    enable_inline: bool,
) -> (Function, ForwardStats) {
    fused_forward_reduce_impl(
        input,
        lattice.map(|l| l.values.as_slice()),
        lattice.map(|l| l.reachable_blocks.as_slice()),
        callees,
        enable_inline,
    )
}

/// Run one fused forward pass consuming a cached [`crate::semantic::SemanticAnalysis`].
pub fn fused_forward_reduce_with_semantic(
    input: Function,
    semantic: Option<&crate::semantic::SemanticAnalysis>,
    callees: &dyn CalleeProvider,
    enable_inline: bool,
) -> (Function, ForwardStats) {
    fused_forward_reduce_impl(
        input,
        semantic.map(|s| s.vals.as_slice()),
        semantic.map(|s| s.reachable_blocks.as_slice()),
        callees,
        enable_inline,
    )
}

fn fused_forward_reduce_impl(
    mut input: Function,
    lat_values: Option<&[crate::semantic::SemanticVal]>,
    lat_reachable: Option<&[bool]>,
    callees: &dyn CalleeProvider,
    enable_inline: bool,
) -> (Function, ForwardStats) {
    let mut stats = ForwardStats::default();
    let (dom, input_preds) = DomTree::build_with_predecessors(&input);
    let inline_cfg = PassEnv::get();
    // Stage B: Intra-function hot-priority prescan (`policy::InlinePolicy`).
    let mut reservations = if enable_inline {
        InlinePolicy::prescan_call_priorities(&input, &dom, callees, inline_cfg)
    } else {
        None
    };

    let abi_empty = kfrc_body::FunctionAbi {
        args: Vec::new(),
        ret: kfrc_body::PassMode::Ignore,
        c_variadic: false,
    };
    let mut out = Function::new(
        std::mem::take(&mut input.symbol),
        std::mem::replace(&mut input.abi, abi_empty),
        input.return_ty,
        std::mem::replace(&mut input.types, kfrc_body::RecordedTypes::new()),
    );
    // Each sweep copies most surviving definitions into the new graph.
    out.inst_table.reserve(input.num_insts());
    out.blocks.reserve(dom.rpo.len());
    out.consts.reserve(input.consts.len());
    out.calling_conv = input.calling_conv;
    out.compile_tier = input.compile_tier;
    out.is_nounwind = input.is_nounwind;
    out.slots = std::mem::take(&mut input.slots);
    out.retired_slots = std::mem::take(&mut input.retired_slots);
    out.symbols = std::mem::take(&mut input.symbols);
    out.indirect_abis = std::mem::take(&mut input.indirect_abis);
    out.inline_asms = std::mem::take(&mut input.inline_asms);
    out.heap_allocs = std::mem::take(&mut input.heap_allocs);
    out.owned_move_params = input.owned_move_params;
    out.frozen_ref_params = input.frozen_ref_params;
    out.container_elem_info = input.container_elem_info;
    out.intrinsics = std::mem::take(&mut input.intrinsics);
    out.data_objects = std::mem::take(&mut input.data_objects);
    out.deref_args = std::mem::take(&mut input.deref_args);
    out.protected_unique_mask = input.protected_unique_mask;
    out.protected_frozen_mask = input.protected_frozen_mask;
    out.target_features = std::mem::take(&mut input.target_features);
    out.weak_extern_symbols = std::mem::take(&mut input.weak_extern_symbols);
    let input = &input;

    // Map old ValueId -> new ValueId in `out`.
    let mut val_map: Vec<ValueId> = vec![ValueId::NONE; input.num_insts()];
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
        if let Some(reach) = lat_reachable
            && !reach[old_bb.index()]
        {
            continue;
        }
        let new_bb = out.new_block();
        out.blocks[new_bb.index()].loop_depth = input.blocks[old_bb.index()].loop_depth;
        out.blocks[new_bb.index()].is_cold = input.blocks[old_bb.index()].is_cold;
        out.blocks[new_bb.index()].returns_err = input.blocks[old_bb.index()].returns_err;
        out.blocks[new_bb.index()].cold_path_hint = input.blocks[old_bb.index()].cold_path_hint;
        out.blocks[new_bb.index()].required_features =
            input.blocks[old_bb.index()].required_features;
        out.blocks[new_bb.index()].is_feature_guard = input.blocks[old_bb.index()].is_feature_guard;
        block_map[old_bb.index()] = Some(new_bb);
        for &old_bp in &input.blocks[old_bb.index()].params {
            let new_bp = out.add_block_param(new_bb, input.ty(old_bp));
            out.facts_mut()[new_bp.index()] = input.fact(old_bp);
            val_map[old_bp.index()] = new_bp;
        }
    }

    // Walk blocks in RPO, maintaining dominator-scoped GVN, path-sensitive facts, and mem_cache.
    let mut gvn_by_block: Vec<HashMap<GvnKey, ValueId>> = vec![HashMap::default(); out.blocks.len()];
    let mut mem_by_block: Vec<HashMap<MemLocKey, CachedMemVal>> =
        vec![HashMap::default(); out.blocks.len()];
    let mut escape_by_block: Vec<EscapeState> = vec![EscapeState::EMPTY; out.blocks.len()];
    let mut path_by_block: Vec<PathFacts> = vec![PathFacts::default(); out.blocks.len()];
    // Track canonical shared cold trap blocks for Cold TailMerge (Issue #24 P1.5).
    let mut cold_trap_blocks: HashMap<TrapKind, BlockId> = HashMap::default();
    // Dynamic reachability & live incoming forward edges for immediate terminator folding:
    // dead successor blocks of folded branches are NEVER visited and NEVER trigger inlining!
    let mut reachable = vec![false; input.blocks.len()];
    if !reachable.is_empty() {
        reachable[0] = true;
    }
    let mut live_fwd_preds: Vec<Vec<BlockId>> = vec![Vec::new(); input.blocks.len()];
    // Tracks the actual exit block for each old block (changes if inlining splits the block!).
    let mut block_tail: Vec<Option<BlockId>> = block_map.clone();
    // Tracks old blocks aborted by statically-false `Assume(0)` so dominated successors
    // never read unmapped `ValueId`s from an aborted block!
    let mut aborted_old_block = vec![false; input.blocks.len()];
    // Identify single-predecessor arms of wide dispatches (at least four cases)
    // so parsers / state machines (`ParserI::parse_with_comments`, `sparse::find_fwd_imp`) do not
    // explode `.text` by absorbing shared helpers into every rare arm.
    let mut rare_blocks = Vec::new();
    if enable_inline {
        for &bb in &dom.rpo {
            if let Terminator::Switch {
                cases, otherwise, ..
            } = &input.blocks[bb.index()].term
                && cases.len() >= 4
            {
                if rare_blocks.is_empty() {
                    rare_blocks.resize(input.blocks.len(), false);
                }
                for &(_, t) in cases {
                    rare_blocks[t.block.index()] = true;
                }
                rare_blocks[otherwise.block.index()] = true;
            }
        }
    }
    let caller_has_wide_switch = !rare_blocks.is_empty();
    let mut inlined_per_callee: HashMap<String, u32> = HashMap::default();
    let mut hot_growth_used = 0u32;
    let mut ord_growth_used = 0u32;
    // Stage C exact projected-size accounting (`middle-end-reducers.md` §4.3):
    // `projected_insts = input_live_insts.saturating_add_signed(net_added_so_far)`.
    // Measured ONCE at the top-level RPO sweep (never double-counted inside recursive inlining).
    let input_live_insts = count_real_live_insts(input);
    let mut net_added_so_far: i32 = 0;

    let mut reachable_preds = Vec::new();
    let mut pred_news = Vec::new();
    for &old_bb in &dom.rpo {
        let Some(start_bb) = block_map[old_bb.index()] else {
            continue;
        };
        // In a multiple-entry loop, a predecessor later in RPO may be the
        // first live path into this block. A natural backedge cannot be:
        // reaching its source already requires passing through this header.
        let my_rpo = dom.rpo_pos[old_bb.index()];
        let can_still_reach = !reachable[old_bb.index()]
            && input_preds[old_bb.index()].iter().any(|&p| {
                block_map[p.index()].is_some()
                    && dom.rpo_pos[p.index()] > my_rpo
                    && !dom.dominates(old_bb, p)
            });
        if (!reachable[old_bb.index()] && !can_still_reach)
            || (old_bb != BlockId(0)
                && dom.idom[old_bb.index()].is_valid()
                && aborted_old_block[dom.idom[old_bb.index()].index()])
        {
            // Deduct pruned dead-block real instructions so `projected_insts` reflects pruning!
            let skipped = input.blocks[old_bb.index()]
                .insts
                .iter()
                .filter(|&&v| {
                    let r = input.inst(v);
                    !r.is_dead() && is_counted_inst(r.op)
                })
                .count();
            net_added_so_far = net_added_so_far.saturating_sub(skipped as i32);
            aborted_old_block[old_bb.index()] = true;
            out.blocks[start_bb.index()].params.clear();
            out.blocks[start_bb.index()].term = Terminator::Unreachable;
            continue;
        }
        let mut cur_bb = start_bb;

        // Inherit GVN map and dominator-scoped PathFacts from immediate dominator.
        let parent = dom.idom[old_bb.index()];
        let (mut gvn, mut path_facts) = if parent.is_valid()
            && let Some(dom_new) = block_map[parent.index()]
        {
            // Children are recorded and visited in input RPO. The final
            // child owns the snapshot; skipped siblings only forgo a move.
            // Memory, in contrast, can still be read by a later CFG join.
            let gvn = &mut gvn_by_block[dom_new.index()];
            let path = &mut path_by_block[dom_new.index()];
            if dom.children[parent.index()].last() == Some(&old_bb) {
                (std::mem::take(gvn), std::mem::take(path))
            } else {
                (gvn.clone(), path.clone())
            }
        } else {
            (HashMap::default(), PathFacts::default())
        };

        // Cross-block alias-domain memory cache & single-predecessor edge refinement!
        // Forward predecessors must have emitted a live folded edge to `old_bb`; back-edges
        // (not yet visited in RPO) are conservatively kept live.
        let preds = &input_preds[old_bb.index()];
        let in_rare_arm = caller_has_wide_switch
            && rare_blocks[old_bb.index()]
            && preds
                .iter()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .take(2)
                .count()
                == 1;
        reachable_preds.clear();
        reachable_preds.extend(preds.iter().copied().filter(|&p| {
            block_map[p.index()].is_some()
                && (dom.rpo_pos[p.index()] >= my_rpo || live_fwd_preds[old_bb.index()].contains(&p))
        }));
        let mut mem_cache: HashMap<MemLocKey, CachedMemVal> = if reachable_preds.len() == 1
            && dom.rpo_pos[reachable_preds[0].index()] < my_rpo
            && let Some(p_new) = block_map[reachable_preds[0].index()]
            && p_new.index() < mem_by_block.len()
        {
            // Refine path_facts from the unique incoming Branch or Switch edge!
            let pred_old = reachable_preds[0];
            refine_path_facts_from_edge(input, &out, &val_map, pred_old, old_bb, &mut path_facts);
            mem_by_block[p_new.index()].clone()
        } else if reachable_preds.len() >= 2
            && reachable_preds.len() <= 8
            && reachable_preds.iter().all(|&p| {
                dom.rpo_pos[p.index()] < dom.rpo_pos[old_bb.index()]
                    && block_map[p.index()].is_some_and(|pn| pn.index() < mem_by_block.len())
            })
        {
            // Intersect `mem_cache` across all visited predecessors of a non-loop join block:
            // any location holding the exact same SSA value on every incoming path dominates `old_bb`
            // and eliminates redundant reloads after diamond `if`/`match` chains (e.g. `semver`).
            pred_news.clear();
            pred_news.extend(
                reachable_preds
                    .iter()
                    .filter_map(|p| block_map[p.index()].map(|pn| pn.index())),
            );
            let smallest_idx = pred_news
                .iter()
                .copied()
                .min_by_key(|&pi| mem_by_block[pi].len())
                .unwrap_or(0);
            let mut inter = mem_by_block[smallest_idx].clone();
            if !inter.is_empty() {
                inter.retain(|k, cv| {
                    pred_news.iter().all(|&pi| {
                        pi == smallest_idx
                            || mem_by_block[pi]
                                .get(k)
                                .is_some_and(|ov| ov.val == cv.val)
                    })
                });
            }
            inter
        } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("merge_load_pre")
            && dom.idom[old_bb.index()].is_valid()
            && let Some(idom_new) = block_map[dom.idom[old_bb.index()].index()]
            && idom_new.index() < mem_by_block.len()
        {
            // L2 (`merge_load_pre`): Loop headers and high-fan-in merges safely inherit
            // strictly read-only (`Frozen` / `READONLY_CONST`) cached loads from `idom`!
            mem_by_block[idom_new.index()]
                .iter()
                .filter(|(_, cv)| cv.domain.is_frozen_or_const())
                .map(|(k, cv)| (*k, *cv))
                .collect()
        } else {
            HashMap::default()
        };
        let mut cur_escape = input.blocks[old_bb.index()].escape_in;
        for &p_old in &reachable_preds {
            if let Some(p_new) = block_map[p_old.index()]
                && p_new.index() < escape_by_block.len()
            {
                cur_escape = cur_escape.merge(escape_by_block[p_new.index()]);
            }
        }
        let mut aborted_unreachable = false;

        for (inst_pos, &old_v) in input.blocks[old_bb.index()].insts.iter().enumerate() {
            let rec = input.inst(old_v);
            if rec.is_dead() {
                continue;
            }
            let ty = input.ty(old_v);
            let old_counted: i32 = i32::from(is_counted_inst(rec.op));
            let before_out_len = out.num_insts();

            // 0. Statically false `Assume(0)` -> immediate `Unreachable`!
            //    Eliminates Rust `core::ub_checks::precondition_check` blocks when UB checks are off.
            if rec.op == Opcode::Assume {
                let cond = resolve_val(&val_map, ValueId(rec.a));
                let cond = path_facts.subst_const(&mut out, cur_bb, cond, &mut gvn);
                if const_scalar_of(&out, cond) == Some(0)
                    || path_facts.known_bool_of(cond) == Some(false)
                {
                    let tail_skipped = input.blocks[old_bb.index()].insts[inst_pos + 1..]
                        .iter()
                        .filter(|&&v| {
                            let r = input.inst(v);
                            !r.is_dead() && is_counted_inst(r.op)
                        })
                        .count();
                    net_added_so_far = net_added_so_far.saturating_sub(tail_skipped as i32);
                    aborted_unreachable = true;
                    stats.branches_folded += 1;
                    break;
                }
                // Record `Assume(cond)` as a dominated true fact for subsequent instructions!
                path_facts.record_assume_true(&out, cond);
            }

            // 1. Check if the combined optimistic lattice already proved this pure inst a constant!
            if !rec.is_pinned()
                && !matches!(rec.op, Opcode::Const | Opcode::Param | Opcode::BlockParam)
                && let Some(vals) = lat_values
                && let Some(c) = vals[old_v.index()].as_const()
                && out.word_int_info(ty).is_some()
            {
                let new_v = emit_const_scalar(&mut out, cur_bb, c, ty, &mut gvn);
                let emitted = out.insts()[before_out_len..]
                    .iter()
                    .filter(|r| !r.is_dead() && is_counted_inst(r.op))
                    .count() as i32;
                net_added_so_far = net_added_so_far.saturating_add(emitted - old_counted);
                val_map[old_v.index()] = new_v;
                stats.constants_folded += 1;
                continue;
            }

            // 2. On-the-fly Partial-Evaluation Inlining governed by 3-stage `policy::InlinePolicy`!
            //    Also devirtualizes `CallIndirect(SymbolAddr(sym), args)` on the fly so closures
            //    (e.g. `hashbrown` key-equality) inline in the VERY SAME pass!
            let direct_callee_sym: Option<(String, Vec<ValueId>)> = if !enable_inline {
                None
            } else if rec.op == Opcode::Call
                && input.callees[rec.aux as usize].atomic_kind.is_none()
            {
                let sym = input.callees[rec.aux as usize].symbol.clone();
                let args = input
                    .extra_slice(rec.a, rec.b)
                    .iter()
                    .map(|&raw| resolve_val(&val_map, ValueId(raw)))
                    .collect();
                Some((sym, args))
            } else if rec.op == Opcode::CallIndirect {
                let slice = input.extra_slice(rec.a, rec.b);
                if let Some(&fn_raw) = slice.first() {
                    let fn_v = resolve_val(&val_map, ValueId(fn_raw));
                    resolve_static_callee_symbol(&out, fn_v).map(|sym| {
                        let args = slice[1..]
                            .iter()
                            .map(|&raw| resolve_val(&val_map, ValueId(raw)))
                            .collect();
                        (sym, args)
                    })
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((callee_sym, args)) = direct_callee_sym
                && let Some(callee_fn) = callees.get_body(&callee_sym)
            {
                let mut arg_const_mask = 0u8;
                let mut arg_slot_mask = 0u8;
                let mut arg_fn_mask = 0u8;
                for (ai, &a) in args.iter().take(8).enumerate() {
                    let bit = 1u8 << ai;
                    let mut cur = a;
                    let mut has_const_slice_len = false;
                    for _ in 0..4 {
                        let arec = out.inst(cur);
                        match arec.op {
                            Opcode::Copy => cur = ValueId(arec.a),
                            Opcode::Cast
                                if matches!(
                                    decode_cast(arec.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                ) =>
                            {
                                cur = ValueId(arec.a);
                            }
                            Opcode::MakeSlice | Opcode::PackWords => {
                                has_const_slice_len =
                                    const_scalar_of(&out, ValueId(arec.b)).is_some();
                                break;
                            }
                            _ => break,
                        }
                    }
                    if matches!(
                        out.fact(a),
                        ValueFact::Const(_) | ValueFact::KnownVariant(_)
                    ) || has_const_slice_len
                    {
                        arg_const_mask |= bit;
                    }
                    if out.inst(a).op == Opcode::SlotAddr || out.value_ptr_alias(a).is_local() {
                        arg_slot_mask |= bit;
                    }
                    if arg_has_static_fn_or_vtable(&out, a) {
                        arg_fn_mask |= bit;
                    }
                }
                let in_loop = input.blocks[old_bb.index()].loop_depth > 0;
                let in_cold = input.blocks[old_bb.index()].infrequent();
                let owned_summary;
                let summary = if let Some(s) = callees.get_summary(&callee_sym) {
                    s
                } else {
                    owned_summary = FunctionSummary::compute(callee_fn);
                    &owned_summary
                };
                let cur_projected = projected_insts(input_live_insts, net_added_so_far);
                let repeat_count = inlined_per_callee.get(&callee_sym).copied().unwrap_or(0);
                let reserved_growth = reservations.as_mut().map_or(0, |r| r.visit(old_v, in_loop));

                // First evaluate without dry-run preview; if rejected purely by CostExceedsBenefit
                // and arguments have constants/variants, run the lightweight dry-run preview!
                let mut site_ctx = InlineSiteContext {
                    caller: &out,
                    callee_sym: &callee_sym,
                    callee_fn,
                    summary,
                    args: &args,
                    arg_const_mask,
                    arg_slot_mask,
                    arg_fn_mask,
                    in_loop,
                    in_cold,
                    in_rare_arm,
                    caller_has_wide_switch,
                    inline_depth: 0,
                    repeat_count,
                    projected_insts: cur_projected,
                    hot_growth_used,
                    ord_growth_used,
                    reserved_growth,
                    pruned_residual_preview: None,
                };
                let mut decision = InlinePolicy::evaluate(&site_ctx, callees, inline_cfg);
                let allow_loop_preview =
                    !kfrc_cfg_ir::PassEnv::get().is_disabled("inline_const_prune_wide");
                if matches!(
                    decision,
                    InlineDecision::Reject(
                        crate::policy::inline::InlineRejectReason::CostExceedsBenefit
                            | crate::policy::inline::InlineRejectReason::ColdSlowpathBarrier
                    )
                ) || (allow_loop_preview
                    && matches!(
                        decision,
                        InlineDecision::Reject(
                            crate::policy::inline::InlineRejectReason::LoopProfileDisallowed
                        )
                    ))
                {
                    if arg_const_mask != 0
                        && let Some(pruned_res) =
                            preview_const_pruned_residual_cost(callee_fn, &out, &args)
                    {
                        site_ctx.pruned_residual_preview = Some(pruned_res);
                        decision = InlinePolicy::evaluate(&site_ctx, callees, inline_cfg);
                    }
                }

                if inline_cfg.inline_stats {
                    eprintln!(
                        "inline_eval caller={} callee={} in_loop={} in_cold={} proj={} decision={:?}",
                        out.symbol, callee_sym, in_loop, in_cold, cur_projected, decision
                    );
                }

                if let InlineDecision::Inline {
                    is_free,
                    is_sole,
                    net_growth,
                    ..
                } = decision
                    && let Some((cont_bb, ret_val)) = {
                        let mut ancestors = vec![out.symbol.clone()];
                        inline_callee_partial_eval(
                            &mut out,
                            cur_bb,
                            callee_fn,
                            &args,
                            ty,
                            &mut gvn,
                            &mut cur_escape,
                            callees,
                            0,
                            &mut ancestors,
                            &mut stats,
                        )
                    }
                {
                    let emitted = out.insts()[before_out_len..]
                        .iter()
                        .filter(|r| !r.is_dead() && is_counted_inst(r.op))
                        .count() as i32;
                    net_added_so_far = net_added_so_far.saturating_add(emitted - old_counted);
                    *inlined_per_callee.entry(callee_sym.clone()).or_insert(0) += 1;
                    if !is_free && !is_sole && !in_cold {
                        if in_loop {
                            hot_growth_used = hot_growth_used.saturating_add(net_growth);
                        } else {
                            ord_growth_used = ord_growth_used.saturating_add(net_growth);
                        }
                    }
                    cur_bb = cont_bb;
                    apply_call_effects(
                        &out,
                        args.iter().copied(),
                        &mut mem_cache,
                        &mut cur_escape,
                        summary.no_write,
                        None,
                        false,
                    );
                    val_map[old_v.index()] = ret_val;
                    if rec.op == Opcode::CallIndirect {
                        stats.calls_devirtualized += 1;
                    }
                    stats.calls_inlined += 1;
                    continue;
                }
            }

            // 3. Single-instruction fused reduction (semantic fold + algebraic + GVN + alias mem + path BCE).
            let new_v = reduce_single_inst(
                input,
                &mut out,
                cur_bb,
                old_v,
                ty,
                None,
                &val_map,
                &mut gvn,
                &path_facts,
                &mut mem_cache,
                &mut cur_escape,
                callees,
                &mut stats,
            );
            let emitted = out.insts()[before_out_len..]
                .iter()
                .filter(|r| !r.is_dead() && is_counted_inst(r.op))
                .count() as i32;
            net_added_so_far = net_added_so_far.saturating_add(emitted - old_counted);
            if new_v.index() < out.num_insts()
                && out.inst(new_v).op == Opcode::BoundsCheck
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("assume_dom_bce")
            {
                let bcr = out.inst(new_v);
                path_facts.record_bounds_check(&out, ValueId(bcr.a), ValueId(bcr.b));
            }
            let nocapture_mask = if new_v.index() < out.num_insts()
                && out.inst(new_v).op == Opcode::Call
            {
                let cid = out.inst(new_v).aux as usize;
                let cdecl = &out.callees[cid];
                if cdecl.atomic_kind.is_none() {
                    callees
                        .get_summary(&cdecl.symbol)
                        .map_or(0, |s| s.nocapture_mask)
                } else {
                    0
                }
            } else {
                0
            };
            out.mark_inst_escapes_with_nocapture(new_v, &mut cur_escape, nocapture_mask);
            val_map[old_v.index()] = new_v;
        }

        // Only start_bb is used as a key. Inlining can create new tail
        // blocks, but they have no corresponding input dominator node.
        if !dom.children[old_bb.index()].is_empty() {
            gvn_by_block[start_bb.index()] = gvn;
        }
        path_by_block[start_bb.index()] = path_facts;
        mem_by_block[start_bb.index()] = mem_cache;
        escape_by_block[start_bb.index()] = cur_escape;
        block_tail[old_bb.index()] = Some(cur_bb);
        if aborted_unreachable {
            aborted_old_block[old_bb.index()] = true;
            out.blocks[cur_bb.index()].term = Terminator::Unreachable;
            continue;
        }

        // Immediate terminator folding & Cold TailMerge at block end (Stage 4 CopyingPhase):
        // folds constant/path-known branches immediately and marks ONLY live targets reachable
        // so folded dead arms are skipped without triggering inlining!
        let map_and_mark = |out: &mut Function,
                            t: JumpTarget,
                            merge_trap: bool,
                            cold_trap_blocks: &mut HashMap<TrapKind, BlockId>,
                            reachable: &mut [bool],
                            live_fwd_preds: &mut [Vec<BlockId>],
                            stats: &mut ForwardStats|
         -> JumpTarget {
            let dst = block_map[t.block.index()].expect("live target block mapped");
            let old_args = input.edge_arg_slice(t.args);
            let mapped_t = if old_args.is_empty() || out.blocks[dst.index()].params.is_empty() {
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
            };
            let final_t = if merge_trap {
                maybe_merge_cold_trap_input(
                    input,
                    out,
                    t.block,
                    mapped_t,
                    cold_trap_blocks,
                    stats,
                )
            } else {
                mapped_t
            };
            if final_t.block == dst {
                reachable[t.block.index()] = true;
                if dom.rpo_pos[old_bb.index()] < dom.rpo_pos[t.block.index()] {
                    live_fwd_preds[t.block.index()].push(old_bb);
                }
            }
            final_t
        };

        let new_term = match &input.blocks[old_bb.index()].term {
            Terminator::Goto(t) => {
                if block_map[t.block.index()].is_some() {
                    Terminator::Goto(map_and_mark(
                        &mut out,
                        *t,
                        false,
                        &mut cold_trap_blocks,
                        &mut reachable,
                        &mut live_fwd_preds,
                        &mut stats,
                    ))
                } else {
                    Terminator::Unreachable
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                let c = resolve_val(&val_map, *cond);
                let path_known = path_by_block
                    .get(start_bb.index())
                    .and_then(|pf| pf.known_bool_of(c))
                    .map(u64::from);
                let t_live = block_map[then_target.block.index()].is_some();
                let e_live = block_map[else_target.block.index()].is_some();
                if let Some(cv) = const_scalar_of(&out, c).or(path_known) {
                    stats.branches_folded += 1;
                    let chosen = if cv != 0 { *then_target } else { *else_target };
                    if block_map[chosen.block.index()].is_some() {
                        Terminator::Goto(map_and_mark(
                            &mut out,
                            chosen,
                            false,
                            &mut cold_trap_blocks,
                            &mut reachable,
                            &mut live_fwd_preds,
                            &mut stats,
                        ))
                    } else {
                        Terminator::Unreachable
                    }
                } else if t_live && !e_live {
                    stats.branches_folded += 1;
                    Terminator::Goto(map_and_mark(
                        &mut out,
                        *then_target,
                        false,
                        &mut cold_trap_blocks,
                        &mut reachable,
                        &mut live_fwd_preds,
                        &mut stats,
                    ))
                } else if !t_live && e_live {
                    stats.branches_folded += 1;
                    Terminator::Goto(map_and_mark(
                        &mut out,
                        *else_target,
                        false,
                        &mut cold_trap_blocks,
                        &mut reachable,
                        &mut live_fwd_preds,
                        &mut stats,
                    ))
                } else if !t_live && !e_live {
                    stats.branches_folded += 1;
                    Terminator::Unreachable
                } else if then_target.block == else_target.block
                    && input.edge_arg_slice(then_target.args)
                        == input.edge_arg_slice(else_target.args)
                {
                    stats.branches_folded += 1;
                    Terminator::Goto(map_and_mark(
                        &mut out,
                        *then_target,
                        false,
                        &mut cold_trap_blocks,
                        &mut reachable,
                        &mut live_fwd_preds,
                        &mut stats,
                    ))
                } else {
                    let tt = map_and_mark(
                        &mut out,
                        *then_target,
                        true,
                        &mut cold_trap_blocks,
                        &mut reachable,
                        &mut live_fwd_preds,
                        &mut stats,
                    );
                    let et = map_and_mark(
                        &mut out,
                        *else_target,
                        true,
                        &mut cold_trap_blocks,
                        &mut reachable,
                        &mut live_fwd_preds,
                        &mut stats,
                    );
                    // 1) Unwrap widening `Cast(IntToInt, inner)` (e.g. `bool -> isize/u8/u64`):
                    let c_unwrapped = if out.inst(c).op == Opcode::Cast
                        && decode_cast(out.inst(c).aux) == CastKind::IntToInt
                    {
                        let inner = ValueId(out.inst(c).a);
                        if let (Some((sbits, _)), Some((dbits, _))) = (
                            out.scalar_int_info(out.ty(inner)),
                            out.scalar_int_info(out.ty(c)),
                        ) && sbits <= dbits
                            && dbits <= 64
                        {
                            inner
                        } else {
                            c
                        }
                    } else {
                        c
                    };
                    // 2) `Branch(unwrap_three_way_cmp(a, b) != 0)` == `Branch(Ne(a, b))`!
                    let three_way_branch = if !kfrc_cfg_ir::PassEnv::get()
                        .is_disabled("three_way_cmp_switch")
                    {
                        reduce::unwrap_three_way_cmp(&out, c_unwrapped)
                            .map(|(ca, cb, csigned, _)| (ca, cb, csigned))
                    } else if out.inst(c_unwrapped).op == Opcode::BinOp
                        && decode_binop(out.inst(c_unwrapped).aux) == BinaryOp::Cmp
                    {
                        let crec = out.inst(c_unwrapped);
                        Some((ValueId(crec.a), ValueId(crec.b), crec.is_signed()))
                    } else {
                        None
                    };
                    let final_cond = if let Some((ca, cb, csigned)) = three_way_branch {
                        let bool_ty = out.types.intern(
                            kfrc_body::TypeShape::Bool,
                            Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                        );
                        let mut nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Ne),
                            ca.0,
                            cb.0,
                        );
                        if csigned {
                            nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                        }
                        stats.constants_folded += 1;
                        out.append_inst(cur_bb, nrec, bool_ty, ValueFact::Unknown)
                    } else {
                        c_unwrapped
                    };
                    Terminator::Branch {
                        cond: final_cond,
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
                let path_dv = path_by_block
                    .get(start_bb.index())
                    .and_then(|pf| pf.known_const_of(d));
                if let Some(dv) = const_scalar_of(&out, d).or(path_dv) {
                    stats.branches_folded += 1;
                    let chosen = cases
                        .iter()
                        .find(|&&(k, _)| k == dv)
                        .map_or(*otherwise, |&(_, t)| t);
                    if block_map[chosen.block.index()].is_some() {
                        Terminator::Goto(map_and_mark(
                            &mut out,
                            chosen,
                            false,
                            &mut cold_trap_blocks,
                            &mut reachable,
                            &mut live_fwd_preds,
                            &mut stats,
                        ))
                    } else {
                        Terminator::Unreachable
                    }
                } else {
                    let start_pf = path_by_block.get(start_bb.index());
                    let allow_3way =
                        !kfrc_cfg_ir::PassEnv::get().is_disabled("three_way_cmp_switch");
                    let d_cmp = if allow_3way {
                        reduce::unwrap_three_way_cmp(&out, d)
                    } else {
                        None
                    };
                    let d_bits = out.scalar_int_info(out.ty(d)).map_or(8u8, |(b, _)| b);
                    let d_is_three_way_cmp = d_cmp.is_some() || {
                        let mut cur = d;
                        let mut found = false;
                        for _ in 0..4 {
                            let r = out.inst(cur);
                            match r.op {
                                Opcode::BinOp if decode_binop(r.aux) == BinaryOp::Cmp => {
                                    found = true;
                                    break;
                                }
                                Opcode::Copy => cur = ValueId(r.a),
                                Opcode::Cast if decode_cast(r.aux) == CastKind::IntToInt => {
                                    if out.scalar_int_info(out.ty(cur)).is_some_and(|(b, _)| b >= 8)
                                    {
                                        cur = ValueId(r.a);
                                    } else {
                                        break;
                                    }
                                }
                                Opcode::BinOp if decode_binop(r.aux) == BinaryOp::BitAnd => {
                                    if const_scalar_of(&out, ValueId(r.b)) == Some(0xff) {
                                        cur = ValueId(r.a);
                                    } else if const_scalar_of(&out, ValueId(r.a)) == Some(0xff) {
                                        cur = ValueId(r.b);
                                    } else {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                        found
                    };
                    let mut mapped_cases: Vec<(u64, JumpTarget)> = cases
                        .iter()
                        .filter(|&&(k, t)| {
                            let valid_3way = if let Some((_, _, _, rep)) = d_cmp {
                                k == 0 || k == 1 || reduce::three_way_is_neg1(k, rep, d_bits)
                            } else {
                                !d_is_three_way_cmp
                                    || matches!(k, 0 | 1 | 0xff | 0xffff | 0xffff_ffff | u64::MAX)
                            };
                            block_map[t.block.index()].is_some()
                                && start_pf.is_none_or(|pf| !pf.is_not_eq_const(d, k))
                                && valid_3way
                        })
                        .map(|&(k, t)| {
                            (
                                k,
                                map_and_mark(
                                    &mut out,
                                    t,
                                    true,
                                    &mut cold_trap_blocks,
                                    &mut reachable,
                                    &mut live_fwd_preds,
                                    &mut stats,
                                ),
                            )
                        })
                        .collect();
                    let otherwise_live = block_map[otherwise.block.index()].is_some();
                    let otherwise_unreachable = !otherwise_live || {
                        let ob = &input.blocks[otherwise.block.index()];
                        matches!(ob.term, Terminator::Unreachable)
                            && ob.insts.iter().all(|&v| input.inst(v).is_dead())
                    };
                    let range_covered = if let Some((_, _, _, rep)) = d_cmp {
                        let has_eq = mapped_cases.iter().any(|&(k, _)| k == 0)
                            || start_pf.is_some_and(|pf| pf.is_not_eq_const(d, 0));
                        let has_gt = mapped_cases.iter().any(|&(k, _)| k == 1)
                            || start_pf.is_some_and(|pf| pf.is_not_eq_const(d, 1));
                        let has_lt = mapped_cases
                            .iter()
                            .any(|&(k, _)| reduce::three_way_is_neg1(k, rep, d_bits));
                        has_eq && has_gt && has_lt
                    } else if is_zero_or_one_val(&out, d) {
                        (0..=1u64).all(|val| {
                            mapped_cases.iter().any(|&(k, _)| k == val)
                                || start_pf.is_some_and(|pf| pf.is_not_eq_const(d, val))
                        })
                    } else if let Some((rmin, rmax)) = match out.fact(d) {
                        ValueFact::UnsignedRange { min, max } if max >= min && max - min <= 16 => {
                            Some((min, max))
                        }
                        _ => start_pf
                            .and_then(|pf| pf.max_u_of(&out, d, 3))
                            .filter(|&m| m <= 16)
                            .map(|m| (0u64, m)),
                    } {
                        (rmin..=rmax).all(|val| {
                            mapped_cases.iter().any(|&(k, _)| k == val)
                                || start_pf.is_some_and(|pf| pf.is_not_eq_const(d, val))
                        })
                    } else {
                        false
                    };
                    let mut mo = if otherwise_live && !(otherwise_unreachable || range_covered) {
                        map_and_mark(
                            &mut out,
                            *otherwise,
                            true,
                            &mut cold_trap_blocks,
                            &mut reachable,
                            &mut live_fwd_preds,
                            &mut stats,
                        )
                    } else if let Some((_, last_t)) = mapped_cases.pop() {
                        stats.branches_folded += 1;
                        last_t
                    } else if otherwise_live {
                        map_and_mark(
                            &mut out,
                            *otherwise,
                            true,
                            &mut cold_trap_blocks,
                            &mut reachable,
                            &mut live_fwd_preds,
                            &mut stats,
                        )
                    } else {
                        out.blocks[cur_bb.index()].term = Terminator::Unreachable;
                        continue;
                    };

                    // Drop any case whose target is identical to `otherwise`!
                    let mo_args = out.edge_arg_slice(mo.args).to_vec();
                    mapped_cases.retain(|&(_, t)| {
                        !(t.block == mo.block && out.edge_arg_slice(t.args) == mo_args.as_slice())
                    });

                    let direct_3way_branch = if mapped_cases.len() == 1 {
                        if let Some((ca, cb, csigned, rep)) = d_cmp {
                            let k = mapped_cases[0].0;
                            let cmp_op = if k == 0 {
                                Some(BinaryOp::Eq)
                            } else if k == 1 {
                                Some(BinaryOp::Gt)
                            } else if reduce::three_way_is_neg1(k, rep, d_bits) {
                                Some(BinaryOp::Lt)
                            } else {
                                None
                            };
                            cmp_op.map(|op| (op, ca, cb, csigned, mapped_cases[0].1))
                        } else if out.inst(d).op == Opcode::BinOp
                            && decode_binop(out.inst(d).aux) == BinaryOp::Cmp
                        {
                            let crec = out.inst(d);
                            let cmp_op = match mapped_cases[0].0 {
                                0 => Some(BinaryOp::Eq),
                                1 => Some(BinaryOp::Gt),
                                0xff | u64::MAX => Some(BinaryOp::Lt),
                                _ => None,
                            };
                            cmp_op.map(|op| {
                                (
                                    op,
                                    ValueId(crec.a),
                                    ValueId(crec.b),
                                    crec.is_signed(),
                                    mapped_cases[0].1,
                                )
                            })
                        } else {
                            None
                        }
                    } else if mapped_cases.len() == 2
                        && let Some((ca, cb, csigned, rep)) = d_cmp
                        && mapped_cases[0].1.block == mapped_cases[1].1.block
                        && out.edge_arg_slice(mapped_cases[0].1.args)
                            == out.edge_arg_slice(mapped_cases[1].1.args)
                    {
                        let (k0, k1) = (mapped_cases[0].0, mapped_cases[1].0);
                        let has_eq = k0 == 0 || k1 == 0;
                        let has_gt = k0 == 1 || k1 == 1;
                        let has_lt = reduce::three_way_is_neg1(k0, rep, d_bits)
                            || reduce::three_way_is_neg1(k1, rep, d_bits);
                        let cmp_op = match (has_lt, has_eq, has_gt) {
                            (false, true, true) => Some(BinaryOp::Ge),
                            (true, true, false) => Some(BinaryOp::Le),
                            (true, false, true) => Some(BinaryOp::Ne),
                            _ => None,
                        };
                        cmp_op.map(|op| (op, ca, cb, csigned, mapped_cases[0].1))
                    } else {
                        None
                    };

                    if mapped_cases.is_empty() {
                        stats.branches_folded += 1;
                        Terminator::Goto(mo)
                    } else if let Some((cmp_op, ca, cb, csigned, then_t)) = direct_3way_branch {
                        let bool_ty = out.types.intern(
                            kfrc_body::TypeShape::Bool,
                            Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                        );
                        let mut nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(cmp_op),
                            ca.0,
                            cb.0,
                        );
                        if csigned {
                            nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                        }
                        let cond_v = out.append_inst(cur_bb, nrec, bool_ty, ValueFact::Unknown);
                        stats.branches_folded += 1;
                        Terminator::Branch {
                            cond: cond_v,
                            then_target: then_t,
                            else_target: mo,
                        }
                    } else if let Some(cmp) = d_cmp
                        && let Some(term) = reduce::split_ordering_switch(
                            &mut out, cur_bb, cmp, d_bits, &mapped_cases, mo,
                        )
                    {
                        stats.branches_folded += 1;
                        term
                    } else if mapped_cases.len() == 1 && mapped_cases[0].0 == 0 {
                        stats.branches_folded += 1;
                        Terminator::Branch {
                            cond: d,
                            then_target: mo,
                            else_target: mapped_cases[0].1,
                        }
                    } else if mapped_cases.len() == 1
                        && mapped_cases[0].0 == 1
                        && is_zero_or_one_val(&out, d)
                    {
                        stats.branches_folded += 1;
                        Terminator::Branch {
                            cond: d,
                            then_target: mapped_cases[0].1,
                            else_target: mo,
                        }
                    } else {
                        let _ = &mut mo;
                        Terminator::Switch {
                            discriminant: d,
                            cases: mapped_cases,
                            otherwise: mo,
                        }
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
    let rpo_out = out.compute_rpo();
    out.recompute_uses_in(&rpo_out);
    let mut has_checked_binop = false;
    let mut ops = Vec::new();
    for &bb in rpo_out.iter().rev() {
        let mut insts = std::mem::take(&mut out.blocks[bb.index()].insts);
        let mut kept_start = insts.len();
        for index in (0..insts.len()).rev() {
            let v = insts[index];
            let rec = out.inst(v);
            let is_safe_dead_local_load = rec.op == Opcode::Load
                && rec.uses == 0
                && {
                    let mut cur = ValueId(rec.a);
                    let mut off = rec.aux;
                    for _ in 0..4 {
                        let crec = out.inst(cur);
                        if crec.op == Opcode::Copy {
                            cur = ValueId(crec.a);
                        } else if crec.op == Opcode::FieldAddr
                            && let Some(no) = off.checked_add(crec.aux)
                        {
                            off = no;
                            cur = ValueId(crec.a);
                        } else {
                            break;
                        }
                    }
                    let crec = out.inst(cur);
                    if crec.op == Opcode::SlotAddr && (crec.aux as usize) < out.slots.len() {
                        let sz = out
                            .types
                            .size_align(out.ty(v))
                            .map_or(8, |sa| sa.size.max(1) as u32);
                        off.saturating_add(sz) <= out.slots[crec.aux as usize].size
                    } else {
                        false
                    }
                };
            if (!rec.is_pinned() || is_safe_dead_local_load)
                && rec.uses == 0
                && rec.op != Opcode::Param
                && rec.op != Opcode::BlockParam
            {
                out.insts_mut()[v.index()].mark_dead();
                // Decrement operand refcounts so cascading dead chains vanish in ONE sweep!
                out.for_each_operand(v, |op| ops.push(op));
                for op in ops.drain(..) {
                    if op.is_valid() && op.index() < out.num_insts() {
                        out.insts_mut()[op.index()].dec_use();
                    }
                }
                stats.dead_insts_removed += 1;
            } else {
                has_checked_binop |= rec.op == Opcode::CheckedBinOp;
                kept_start -= 1;
                insts[kept_start] = v;
            }
        }
        insts.drain(..kept_start);
        out.blocks[bb.index()].insts = insts;
    }

    let check_sub = PassEnv::get().verify_each_pass;
    let chk = |f: &Function, stage: &str| {
        if check_sub && let Err(e) = kfrc_cfg_ir::verify::verify_function(f) {
            panic!("verify after {stage} in `{}` failed: {e}", f.symbol);
        }
    };
    chk(&out, "dce");

    // 4.2. Downgrade `CheckedBinOp` whose overflow flag is dead to plain wrapping `BinOp`!
    if has_checked_binop {
        // DCE removed only instructions, so the traversal is still valid.
        downgrade_dead_overflow_binops(&mut out, &rpo_out, &mut stats);
    }
    chk(&out, "downgrade_dead_overflow");

    // 4.5. Prune Branch/Switch arms targeting pure `Unreachable` blocks (e.g. truncated `Assume(0)`
    //      UB-check blocks) so `NonZero::new_unchecked`, `get_unchecked`, `ptr::add` collapse to 0 checks!
    prune_unreachable_targets(&mut out, &mut stats);
    chk(&out, "prune_unreachable");

    // 5. Jump-thread empty `Goto`-forwarding blocks, empty `Branch(bp)` blocks, AND
    //    variant-discriminant join blocks (`Option`/`Result`/`ControlFlow` `?` cascades)!
    thread_empty_goto_blocks(&mut out);
    chk(&out, "thread_empty_goto");
    thread_empty_branch_blocks(&mut out, &mut stats);
    chk(&out, "thread_empty_branch");
    thread_variant_branch_blocks(&mut out, &mut stats);
    chk(&out, "thread_variant_branch");
    thread_three_way_cmp_joins(&mut out, &mut stats);
    chk(&out, "thread_three_way_cmp");
    repeated_guard::thread(&mut out, &mut stats);
    chk(&out, "thread_repeated_guard");

    // 5.5. Narrow discriminant-only enum BlockParams (drops dead `Result::Err`/`Option::Some`
    //      payloads in `.is_ok()`/`.is_some()`) and fold constant-arg join comparisons (`Ordering`).
    narrow_discriminant_only_block_params(&mut out, &mut stats);
    chk(&out, "narrow_disc_bp");
    fold_const_block_param_cmps(&mut out, &mut stats);
    chk(&out, "fold_const_bp_cmp");

    // 6. Diamond `Branch -> Select/Copy` folding (collapses branch-to-const diamonds into
    //    branchless `Select` / `cmov` or `Copy(cond)`!) and unsigned range-check folding
    //    (`x >= lo && x <= hi` -> `x.wrapping_sub(lo) <= hi - lo`).
    simplify_diamond_branches(&mut out, &mut stats);
    chk(&out, "simplify_diamond");
    fold_unsigned_range_branches(&mut out, &mut stats);
    chk(&out, "fold_unsigned_range");
    run_switchify(&mut out, &mut stats);
    chk(&out, "switchify");

    // 7. Redundant & dead `BlockParam` elimination (drops unused params & identical-edge params).
    eliminate_redundant_block_params(&mut out);
    chk(&out, "elim_redundant_bp");

    // 8. Linear Block Coalescing: merge `bbA -> Goto(bbB(args))` whenever `bbB`
    //    has a single predecessor (`bbA`), turning folded branch/inlined chains into straight-line blocks!
    merge_linear_blocks(&mut out);
    chk(&out, "merge_linear");

    // 9. General Unescaped `Local`-Slot Promotion (Field-Level SROA + Multi-Store Mem2Reg + Dead-Slot DSE)!
    promote_local_slots(&mut out, &mut stats);
    chk(&out, "promote_local_slots");

    // 10. L42/L48 Live-Slot Compaction: compact genuinely retired slots while preserving
    //     live addressable ZSTs (e.g. `#[repr(align(64))]`) and rewriting `SlotAddr`,
    //     `StackSlotDecl.alias`, and instruction `AliasDomain::Local(k)` with one unified map!
    compact_live_slots(&mut out);
    chk(&out, "compact_live_slots");

    out.analyze_cfg_and_uses();
    (out, stats)
}

/// Compact genuinely retired stack slots while keeping all live non-retired slots (including
/// addressable ZSTs with `size == 0`, L48) and rewriting `SlotAddr`, `StackSlotDecl.alias`,
/// and every instruction's `AliasDomain::Local(k)` through one consistent remap (L42).
pub fn compact_live_slots(func: &mut Function) {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }
    let any_retired = (0..n_slots).any(|i| func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(i as u32)));
    if !any_retired {
        return;
    }
    // Keep any slot that is NOT retired, OR is `is_indirect_ret`, OR is still referenced by a live `SlotAddr`.
    let mut keep = vec![false; n_slots];
    for i in 0..n_slots {
        let sid = kfrc_cfg_ir::ir::SlotId(i as u32);
        if !func.is_slot_retired(sid) || func.slots[i].is_indirect_ret {
            keep[i] = true;
        }
    }
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::SlotAddr && (r.aux as usize) < n_slots {
                keep[r.aux as usize] = true;
            }
        }
    }
    if keep.iter().all(|&k| k) {
        return;
    }

    let mut old_to_new: Vec<Option<u32>> = vec![None; n_slots];
    let mut new_slots = Vec::with_capacity(n_slots);
    let mut new_retired = Vec::with_capacity(n_slots);
    for (old_i, slot) in func.slots.drain(..).enumerate() {
        if keep[old_i] {
            let new_i = new_slots.len() as u32;
            let mut s = slot;
            s.alias = AliasDomain::local(new_i);
            old_to_new[old_i] = Some(new_i);
            new_slots.push(s);
            new_retired.push(func.retired_slots.get(old_i).copied().unwrap_or(false));
        }
    }
    func.slots = new_slots;
    func.retired_slots = new_retired;
    func.bump_slot_epoch();

    // Rewrite every instruction's `SlotAddr.aux` AND `AliasDomain::Local(k)` with the same map!
    for v_idx in 0..func.num_insts() {
        let mut rec = func.insts()[v_idx];
        if rec.is_dead() {
            continue;
        }
        let mut changed = false;
        if matches!(
            rec.op,
            Opcode::SlotAddr | Opcode::StorageLive | Opcode::StorageDead
        ) && (rec.aux as usize) < old_to_new.len()
        {
            match old_to_new[rec.aux as usize] {
                Some(new_i) if rec.aux != new_i => {
                    rec.aux = new_i;
                    changed = true;
                }
                None if matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) => {
                    rec.mark_dead();
                    changed = true;
                }
                _ => {}
            }
        }
        if let Some(old_loc) = rec.alias.local_index()
            && (old_loc as usize) < old_to_new.len()
        {
            let new_dom = match old_to_new[old_loc as usize] {
                Some(new_i) => AliasDomain::local(new_i),
                None => AliasDomain::SHARED_UNKNOWN,
            };
            if rec.alias != new_dom {
                rec.alias = new_dom;
                changed = true;
            }
        }
        if changed {
            func.insts_mut()[v_idx] = rec;
        }
    }
}

fn maybe_merge_cold_trap_input(
    input: &Function,
    out: &mut Function,
    old_target: BlockId,
    target: JumpTarget,
    canonical: &mut HashMap<TrapKind, BlockId>,
    stats: &mut ForwardStats,
) -> JumpTarget {
    if !target.args.is_empty() {
        return target;
    }
    let old_b = &input.blocks[old_target.index()];
    if old_b.params.is_empty()
        && old_b.insts.iter().all(|&v| input.inst(v).is_dead())
        && let Terminator::Trap { reason } = old_b.term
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
            out.blocks[target.block.index()].term = Terminator::Trap { reason };
            canonical.insert(reason, target.block);
        }
    }
    target
}


fn resolve_val(map: &[ValueId], v: ValueId) -> ValueId {
    if v.is_valid() && v.index() < map.len() && map[v.index()].is_valid() {
        map[v.index()]
    } else {
        v
    }
}

fn is_zero_or_one_val(func: &Function, v: ValueId) -> bool {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return false;
    }
    if matches!(func.types.shape(func.ty(v)), TypeShape::Bool) {
        return true;
    }
    if matches!(func.fact(v), ValueFact::UnsignedRange { max, .. } if max <= 1) {
        return true;
    }
    let rec = func.inst(v);
    rec.op == Opcode::BinOp
        && decode_binop(rec.aux) == BinaryOp::BitAnd
        && const_scalar_of(func, ValueId(rec.b)) == Some(1)
}

pub(crate) fn const_scalar_of(func: &Function, v: ValueId) -> Option<u64> {
    crate::util::const_scalar_of(func, v)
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
        c: 0,
        ty: ty.0,
    };
    *gvn.entry(key).or_insert_with(|| out.append_inst(bb, rec, ty, ValueFact::Const(val)))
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
    if rec.is_pinned() {
        return out.append_inst(bb, rec, ty, fact);
    }
    // Only an unconstrained definition can be weakened later. A value
    // fact on an unchecked result may rely on its precondition.
    let aux = if rec.op == Opcode::BinOp
        && fact == ValueFact::Unknown
        && let Some(base) = decode_binop(rec.aux).without_precondition()
        && matches!(out.types.shape(ty), TypeShape::Int { .. })
    {
        encode_binop(base)
    } else {
        rec.aux
    };
    let key = GvnKey {
        op: rec.op as u8,
        flags: rec.flags,
        aux,
        a: rec.a,
        b: rec.b,
        c: 0,
        ty: ty.0,
    };
    match gvn.entry(key) {
        Entry::Occupied(entry) => {
            let existing = *entry.get();
            // Preserve the stronger instruction until a wrapping use
            // actually appears. Never give that use a new precondition.
            if rec.op == Opcode::BinOp && rec.aux == aux && out.inst(existing).aux != aux {
                debug_assert_eq!(out.fact(existing), ValueFact::Unknown);
                out.inst_mut(existing).aux = aux;
            }
            stats.gvn_hits += 1;
            existing
        }
        Entry::Vacant(entry) => *entry.insert(out.append_inst(bb, rec, ty, fact)),
    }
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


/// Trace a function pointer value back to a static symbol name if it comes directly from
/// `Opcode::SymbolAddr` or `ConstData::SymbolAddress { addend: 0 }` (through `Copy` / `Cast`).
fn resolve_static_callee_symbol(func: &Function, v: ValueId) -> Option<String> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    let (sym, off) = crate::module_opt::symbol_addr_of(func, v)?;
    (off == 0).then_some(sym)
}

/// Returns `true` if `v` is a statically known function pointer OR a fat pointer
/// (`MakeSlice`/`PackWords`/`MakeAggregate`) whose metadata/vtable word is a static symbol
/// (e.g. `&mut dyn FnMut` passed to `hashbrown::RawTableInner::find_inner`).
fn arg_has_static_fn_or_vtable(func: &Function, mut v: ValueId) -> bool {
    if resolve_static_callee_symbol(func, v).is_some() {
        return true;
    }
    for _ in 0..4 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            return false;
        }
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::MakeSlice | Opcode::PackWords => {
                return resolve_static_callee_symbol(func, ValueId(rec.b)).is_some()
                    || resolve_static_callee_symbol(func, ValueId(rec.a)).is_some();
            }
            Opcode::MakeAggregate if rec.b >= 1 && rec.b <= 4 => {
                return func
                    .extra_slice(rec.a, rec.b)
                    .iter()
                    .any(|&raw| resolve_static_callee_symbol(func, ValueId(raw)).is_some());
            }
            _ => return false,
        }
    }
    false
}

/// Derive an intrinsic `ValueFact` from a Rust type (used on `Load` and promoted `BlockParam`s).
pub(crate) fn type_value_fact(func: &Function, ty: TyId) -> ValueFact {
    if func.types.is_thin_non_null(ty) {
        ValueFact::NonNull
    } else if matches!(func.types.shape(ty), TypeShape::Bool) {
        ValueFact::UnsignedRange { min: 0, max: 1 }
    } else {
        ValueFact::Unknown
    }
}


/// Evaluate whether caller argument `ValueFact`s statically prove a callee's `FastExitRule`
/// condition holds unconditionally (allowing zero-cost call elision).
fn eval_fast_exit_proven(
    out: &Function,
    mapped_args: &[u32],
    rule: kfrc_cfg_ir::summary::FastExitRule,
) -> bool {
    use kfrc_cfg_ir::summary::{FastExitCmp, FastExitRhs};

    let resolve_arg_word = |idx: u8, word: Option<u8>| -> Option<ValueId> {
        let mut v = ValueId(*mapped_args.get(idx as usize)?);
        let Some(w) = word else {
            return Some(v);
        };
        for _ in 0..4 {
            if !v.is_valid() || v.index() >= out.num_insts() {
                return None;
            }
            let r = out.inst(v);
            match r.op {
                Opcode::Copy => v = ValueId(r.a),
                Opcode::PackWords => {
                    return Some(if w == 0 { ValueId(r.a) } else { ValueId(r.b) });
                }
                Opcode::MakeAggregate => {
                    let fields = out.extra_slice(r.a, r.b);
                    return fields.get(w as usize).map(|&raw| ValueId(raw));
                }
                _ => return None,
            }
        }
        None
    };

    let unsigned_range = |v: ValueId| -> Option<(u64, u64)> {
        if let Some(c) = const_scalar_of(out, v) {
            return Some((c, c));
        }
        match out.fact(v) {
            ValueFact::Const(c) => Some((c, c)),
            ValueFact::UnsignedRange { min, max } => Some((min, max)),
            ValueFact::NonNull => Some((1, u64::MAX)),
            _ => None,
        }
    };

    let Some(lhs_v) = resolve_arg_word(rule.lhs_param, rule.lhs_word) else {
        return false;
    };
    // L5: Never evaluate integer FastExitRule on float arguments; sign-extend narrow signed ints.
    if matches!(out.types.shape(out.ty(lhs_v)), TypeShape::Float { .. }) {
        return false;
    }
    let norm_signed = |val: u64, v: ValueId| -> Option<u64> {
        if !rule.signed {
            return Some(val);
        }
        let (bits, _) = out.scalar_int_info(out.ty(v))?;
        if bits < 64 {
            let sh = 64 - bits;
            Some((((val as i64) << sh) >> sh) as u64)
        } else {
            Some(val)
        }
    };

    match rule.rhs {
        FastExitRhs::Const(c) => {
            if let Some(a) = const_scalar_of(out, lhs_v) {
                let Some(an) = norm_signed(a, lhs_v) else {
                    return false;
                };
                return rule.op.eval(an, c, rule.signed);
            }
            if !rule.signed
                && let Some((lo, hi)) = unsigned_range(lhs_v)
            {
                return match rule.op {
                    FastExitCmp::Eq => lo == c && hi == c,
                    FastExitCmp::Ne => hi < c || lo > c,
                    FastExitCmp::Lt => hi < c,
                    FastExitCmp::Le => hi <= c,
                    FastExitCmp::Gt => lo > c,
                    FastExitCmp::Ge => lo >= c,
                };
            }
            false
        }
        FastExitRhs::Param { idx, word } => {
            let Some(rhs_v) = resolve_arg_word(idx, word) else {
                return false;
            };
            if matches!(out.types.shape(out.ty(rhs_v)), TypeShape::Float { .. }) {
                return false;
            }
            if lhs_v == rhs_v {
                return matches!(rule.op, FastExitCmp::Eq | FastExitCmp::Le | FastExitCmp::Ge);
            }
            if let (Some(a), Some(b)) = (const_scalar_of(out, lhs_v), const_scalar_of(out, rhs_v)) {
                let (Some(an), Some(bn)) = (norm_signed(a, lhs_v), norm_signed(b, rhs_v)) else {
                    return false;
                };
                return rule.op.eval(an, bn, rule.signed);
            }
            if !rule.signed
                && let (Some((lo1, hi1)), Some((lo2, hi2))) =
                    (unsigned_range(lhs_v), unsigned_range(rhs_v))
            {
                return match rule.op {
                    FastExitCmp::Eq => lo1 == hi1 && lo2 == hi2 && lo1 == lo2,
                    FastExitCmp::Ne => hi1 < lo2 || hi2 < lo1,
                    FastExitCmp::Lt => hi1 < lo2,
                    FastExitCmp::Le => hi1 <= lo2,
                    FastExitCmp::Gt => lo1 > hi2,
                    FastExitCmp::Ge => lo1 >= hi2,
                };
            }
            false
        }
    }
}
