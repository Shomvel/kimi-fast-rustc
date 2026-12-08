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
    AggregateLayout, BinaryOp, CastKind, FieldLayout, TyId, TypeOracle, TypeShape, UnaryOp,
};

use kfrc_cfg_ir::alias::{AliasDomain, EscapeState, write_may_clobber_read};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    TrapKind, ValueFact, ValueId, decode_binop, decode_cast, decode_unop, encode_binop,
};
use crate::lattice::LatticeResult;
use kfrc_cfg_ir::summary::{FunctionSummary, LoopProfile};

#[derive(Clone, Copy, Debug)]
struct InlineBudgetConfig {
    base_ord: u32,
    base_hot: u32,
    hot_total: u32,
    ord_total: u32,
    stats_enabled: bool,
}

impl InlineBudgetConfig {
    fn get() -> &'static Self {
        static CFG: std::sync::OnceLock<InlineBudgetConfig> = std::sync::OnceLock::new();
        CFG.get_or_init(|| {
            let env_u32 = |name: &str, default: u32| -> u32 {
                std::env::var(name)
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(default)
            };
            Self {
                base_ord: env_u32("KFRC_INLINE_ORDINARY", 8),
                base_hot: env_u32("KFRC_INLINE_HOT", 68),
                hot_total: env_u32("KFRC_INLINE_HOT_TOTAL", 360),
                ord_total: env_u32("KFRC_INLINE_ORD_TOTAL", 64),
                stats_enabled: std::env::var("KFRC_INLINE_STATS").as_deref() == Ok("1"),
            }
        })
    }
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
    /// Number of reachable call sites targeting `symbol` in the crate (1 if unknown).
    fn caller_count(&self, _symbol: &str) -> usize {
        1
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
    pub target_features: Option<&'a HashMap<String, u32>>,
    pub caller_counts: Option<&'a HashMap<String, usize>>,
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
        let caller_f = map.get(caller).copied().unwrap_or(0);
        let callee_f = map.get(callee).copied().unwrap_or(0);
        (callee_f & !caller_f) == 0
    }
    fn caller_has_target_features(&self, caller: &str) -> bool {
        self.target_features
            .is_some_and(|map| map.get(caller).copied().unwrap_or(0) != 0)
    }
    fn caller_count(&self, symbol: &str) -> usize {
        self.caller_counts
            .and_then(|m| m.get(symbol).copied())
            .unwrap_or(1)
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

/// Run one double-buffered Turboshaft-style fused forward pass (consuming `input` by value
/// so `TypeTable`, `slots`, `symbols`, and `data_objects` are moved into `out` with zero cloning!).
pub fn fused_forward_reduce(
    mut input: Function,
    lattice: Option<&LatticeResult>,
    callees: &dyn CalleeProvider,
    enable_inline: bool,
) -> (Function, ForwardStats) {
    let mut stats = ForwardStats::default();
    let dom = DomTree::build(&input);
    let input_preds = input.predecessors();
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
    out.stage = input.stage;
    out.calling_conv = input.calling_conv;
    out.slots = std::mem::take(&mut input.slots);
    out.symbols = std::mem::take(&mut input.symbols);
    out.indirect_abis = std::mem::take(&mut input.indirect_abis);
    out.intrinsics = std::mem::take(&mut input.intrinsics);
    out.data_objects = std::mem::take(&mut input.data_objects);
    out.deref_args = std::mem::take(&mut input.deref_args);
    let input = &input;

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

    // Walk blocks in RPO, maintaining dominator-scoped GVN, path-sensitive facts, and mem_cache.
    let mut gvn_by_block: Vec<HashMap<GvnKey, ValueId>> = vec![HashMap::default(); out.blocks.len()];
    let mut mem_by_block: Vec<HashMap<MemLocKey, CachedMemVal>> =
        vec![HashMap::default(); out.blocks.len()];
    let mut escape_by_block: Vec<EscapeState> = vec![EscapeState::EMPTY; out.blocks.len()];
    let mut path_by_block: Vec<PathFacts> = vec![PathFacts::default(); out.blocks.len()];
    // Track canonical shared cold trap blocks for Cold TailMerge (Issue #24 P1.5).
    let mut cold_trap_blocks: HashMap<TrapKind, BlockId> = HashMap::default();
    // Deferred terminators (wired after all block params and inlined continuations exist).
    let mut deferred_terms: Vec<(BlockId, BlockId)> = Vec::new();
    // Tracks the actual exit block for each old block (changes if inlining splits the block!).
    let mut block_tail: Vec<Option<BlockId>> = block_map.clone();
    // Tracks old blocks aborted by statically-false `Assume(0)` so dominated successors
    // never read unmapped `ValueId`s from an aborted block!
    let mut aborted_old_block = vec![false; input.blocks.len()];
    let inline_cfg = InlineBudgetConfig::get();
    // Intra-function callsite priority pre-pass: when a caller has multiple non-free direct
    // calls, reserve shared hot/ordinary growth budgets in strict `Priority` order so hot-loop
    // and high-SROA/const-discount calls never starve behind earlier ordinary calls!
    let priority_budget_allowed: Option<kfrc_body::fx_hash::HashSet<u32>> = if enable_inline {
        let mut cands: Vec<(u64, u32, u32, bool)> = Vec::new(); // (priority, old_v, net_growth, in_loop)
        for &old_bb in &dom.rpo {
            let blk = &input.blocks[old_bb.index()];
            if blk.is_cold {
                continue;
            }
            let in_loop = blk.loop_depth > 0;
            for &old_v in &blk.insts {
                let rec = input.inst(old_v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let sym = &input.callees[rec.aux as usize].symbol;
                if sym == &out.symbol
                    || callees.is_no_inline(sym)
                    || !callees.are_target_features_compatible(&out.symbol, sym)
                {
                    continue;
                }
                let Some(sum) = callees.get_summary(sym) else {
                    continue;
                };
                if callees.is_sole_call_site(sym) {
                    continue;
                }
                let raw_args = input.extra_slice(rec.a, rec.b);
                let mut cmask = 0u8;
                let mut smask = 0u8;
                let mut fmask = 0u8;
                for (ai, &raw) in raw_args.iter().take(8).enumerate() {
                    let av = ValueId(raw);
                    if matches!(input.fact(av), ValueFact::Const(_) | ValueFact::KnownVariant(_)) {
                        cmask |= 1u8 << ai;
                    }
                    let arec = input.inst(av);
                    if arec.op == Opcode::SlotAddr || arec.alias.is_local() {
                        smask |= 1u8 << ai;
                    }
                    if arec.op == Opcode::SymbolAddr {
                        fmask |= 1u8 << ai;
                    }
                }
                let (ng, sav) = sum.call_site_net_growth(cmask, smask, fmask, in_loop);
                if ng == 0 {
                    continue;
                }
                let temp_w: u64 = if in_loop {
                    8u64 << blk.loop_depth.min(3)
                } else {
                    1
                };
                let attr_boost: u64 = if callees.is_always_inline(sym) {
                    4
                } else if callees.is_hint_inline(sym) {
                    2
                } else {
                    1
                };
                let prio = (temp_w * attr_boost * u64::from(sav + 1) * 16) / u64::from(ng + 4);
                cands.push((prio, old_v.0, ng, in_loop));
            }
        }
        if cands.len() >= 2 {
            cands.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            let mut hot_used = 0u32;
            let mut ord_used = 0u32;
            let mut approved = kfrc_body::fx_hash::HashSet::default();
            for &(_, raw_v, ng, in_loop) in &cands {
                if in_loop {
                    if hot_used + ng <= inline_cfg.hot_total {
                        hot_used += ng;
                        approved.insert(raw_v);
                    }
                } else if ord_used + ng <= inline_cfg.ord_total {
                    ord_used += ng;
                    approved.insert(raw_v);
                }
            }
            Some(approved)
        } else {
            None
        }
    } else {
        None
    };
    let mut hot_growth_used = 0u32;
    let mut ord_growth_used = 0u32;

    for &old_bb in &dom.rpo {
        let Some(start_bb) = block_map[old_bb.index()] else {
            continue;
        };
        if old_bb != BlockId(0)
            && dom.idom[old_bb.index()].is_valid()
            && aborted_old_block[dom.idom[old_bb.index()].index()]
        {
            aborted_old_block[old_bb.index()] = true;
            out.blocks[start_bb.index()].params.clear();
            out.blocks[start_bb.index()].term = Terminator::Unreachable;
            continue;
        }
        let mut cur_bb = start_bb;

        // Inherit GVN map and dominator-scoped PathFacts from immediate dominator.
        let (mut gvn, mut path_facts) = if dom.idom[old_bb.index()].is_valid()
            && let Some(dom_new) = block_map[dom.idom[old_bb.index()].index()]
        {
            (
                gvn_by_block[dom_new.index()].clone(),
                path_by_block[dom_new.index()].clone(),
            )
        } else {
            (HashMap::default(), PathFacts::default())
        };

        // Cross-block alias-domain memory cache & single-predecessor edge refinement!
        let reachable_preds: Vec<BlockId> = input_preds[old_bb.index()]
            .iter()
            .copied()
            .filter(|p| block_map[p.index()].is_some())
            .collect();
        let mut mem_cache: HashMap<MemLocKey, CachedMemVal> = if reachable_preds.len() == 1
            && let Some(p_new) = block_map[reachable_preds[0].index()]
            && p_new.index() < mem_by_block.len()
        {
            // Refine path_facts from the unique incoming Branch or Switch edge!
            let pred_old = reachable_preds[0];
            refine_path_facts_from_edge(input, &out, &val_map, pred_old, old_bb, &mut path_facts);
            mem_by_block[p_new.index()].clone()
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

        for &old_v in &input.blocks[old_bb.index()].insts {
            let rec = input.inst(old_v);
            if rec.is_dead() {
                continue;
            }
            let ty = input.ty(old_v);

            // 0. Statically false `Assume(0)` -> immediate `Unreachable`!
            //    Eliminates Rust `core::ub_checks::precondition_check` blocks when UB checks are off.
            if rec.op == Opcode::Assume {
                let cond = resolve_val(&val_map, ValueId(rec.a));
                let cond = path_facts.subst_const(&mut out, cur_bb, cond, &mut gvn);
                if const_scalar_of(&out, cond) == Some(0)
                    || path_facts.known_bool_of(cond) == Some(false)
                {
                    aborted_unreachable = true;
                    stats.branches_folded += 1;
                    break;
                }
                // Record `Assume(cond)` as a dominated true fact for subsequent instructions!
                path_facts.record_true(&out, cond);
            }

            // 1. Check if the combined optimistic lattice already proved this pure inst a constant!
            if !rec.is_pinned()
                && !matches!(rec.op, Opcode::Const | Opcode::Param | Opcode::BlockParam)
                && let Some(lat) = lattice
                && let Some(c) = lat.values[old_v.index()].as_const()
                && out.scalar_int_info(ty).is_some()
            {
                let new_v = emit_const_scalar(&mut out, cur_bb, c, ty, &mut gvn);
                val_map[old_v.index()] = new_v;
                stats.constants_folded += 1;
                continue;
            }

            // 2. On-the-fly Partial-Evaluation Inlining (Issue #24 P0.3)!
            //    Also devirtualizes `CallIndirect(SymbolAddr(sym), args)` on the fly so closures
            //    (e.g. `hashbrown` key-equality) inline in the VERY SAME pass!
            let direct_callee_sym: Option<(String, Vec<ValueId>)> = if !enable_inline {
                None
            } else if rec.op == Opcode::Call {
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
            if let Some((callee_sym, args)) = direct_callee_sym {
                if callee_sym != out.symbol
                    && !callees.is_no_inline(&callee_sym)
                    && callees.are_target_features_compatible(&out.symbol, &callee_sym)
                    && let Some(callee_fn) = callees.get_body(&callee_sym)
                {
                    let mut arg_const_mask = 0u8;
                    let mut arg_slot_mask = 0u8;
                    let mut arg_fn_mask = 0u8;
                    for (ai, &a) in args.iter().take(8).enumerate() {
                        let bit = 1u8 << ai;
                        if matches!(
                            out.fact(a),
                            ValueFact::Const(_) | ValueFact::KnownVariant(_)
                        ) {
                            arg_const_mask |= bit;
                        }
                        if out.inst(a).op == Opcode::SlotAddr
                            || out.value_ptr_alias(a).is_local()
                        {
                            arg_slot_mask |= bit;
                        }
                        if resolve_static_callee_symbol(&out, a).is_some() {
                            arg_fn_mask |= bit;
                        }
                    }
                    let has_const_or_variant = arg_const_mask != 0;
                    let in_loop = input.blocks[old_bb.index()].loop_depth > 0;
                    let in_cold = input.blocks[old_bb.index()].is_cold;
                    let summary = callees
                        .get_summary(&callee_sym)
                        .cloned()
                        .unwrap_or_else(|| FunctionSummary::compute(callee_fn));

                    let is_always_inline = callees.is_always_inline(&callee_sym);
                    let is_hint_inline = callees.is_hint_inline(&callee_sym);
                    let caller_has_tf = callees.caller_has_target_features(&out.symbol);
                    let is_tf_always_inline = caller_has_tf && is_always_inline && !in_cold;
                    let is_tiny_always_inline = is_always_inline
                        && !summary.has_loops
                        && !summary.is_cold_heavy_slowpath
                        && summary.live_insts <= 48
                        && summary.block_count <= 4;
                    let is_sole = callees.is_sole_call_site(&callee_sym);
                    let call_sites_total = callees.caller_count(&callee_sym);
                    let (mut net_growth, _savings) = summary.call_site_net_growth(
                        arg_const_mask,
                        arg_slot_mask,
                        arg_fn_mask,
                        in_loop,
                    );

                    // Stage S2: Cold/slow-path barrier — forbid absorbing cold-heavy slow paths
                    // (`OnceLock`/`Arc`/`RawVec::grow_one`, panic/error formatters) across hot->cold boundaries!
                    let slowpath_blocked = summary.is_cold_heavy_slowpath
                        && !is_sole
                        && !in_cold
                        && !is_always_inline;
                    // Stage S2: Multi-caller generic parser throttle (e.g. `bitflags` 10x `from_str_radix`,
                    // `mime::parse`) — require heavy const-pruning when called at >= 3 sites!
                    let multi_caller_heavy = !is_sole
                        && !is_tf_always_inline
                        && !is_tiny_always_inline
                        && call_sites_total >= 3
                        && (summary.has_loops || summary.residual_hot_cost > 28);

                    // Four-tier temperature & loop-profile `NetBenefitInliner` policy!
                    let loop_allowed = !slowpath_blocked
                        && match summary.loop_profile {
                            LoopProfile::None => true,
                            LoopProfile::SingleSmallLoop { body_insts, is_simd } => {
                                if in_cold {
                                    false
                                } else if is_sole || is_tf_always_inline {
                                    true
                                } else if in_loop {
                                    is_simd || body_insts <= 32
                                } else {
                                    (is_always_inline && (is_simd || body_insts <= 40))
                                        || net_growth == 0
                                }
                            }
                            LoopProfile::MultiOrLargeLoop => {
                                !in_cold
                                    && (is_sole
                                        || (is_tf_always_inline && summary.live_insts <= 600)
                                        || (is_always_inline && summary.live_insts <= 180))
                            }
                        };

                    let mut site_threshold: u32 = if in_cold {
                        6
                    } else if is_sole {
                        450
                    } else if is_tf_always_inline {
                        600
                    } else if is_tiny_always_inline {
                        64
                    } else if in_loop {
                        inline_cfg.base_hot
                            + if is_always_inline {
                                80
                            } else if is_hint_inline {
                                32
                            } else {
                                0
                            }
                    } else {
                        inline_cfg.base_ord
                            + if is_always_inline {
                                20
                            } else if is_hint_inline {
                                6
                            } else {
                                0
                            }
                            // Wave F1: Eliminating a >= 16B `sret` ABI stack round-trip at
                            // rare call sites (e.g. `div_rem_1e16` in `itoa::u128::fmt`) removes
                            // 24B+ stack writes/reads and enables full register allocation.
                            + if summary.sret_bytes >= 16
                                && !summary.has_loops
                                && !summary.is_cold_heavy_slowpath
                                && call_sites_total <= 2
                                && summary.block_count <= 8
                            {
                                32
                            } else {
                                0
                            }
                    };
                    if multi_caller_heavy {
                        if in_loop {
                            if !is_always_inline && summary.has_loops {
                                site_threshold = site_threshold.min(28);
                            }
                        } else {
                            // Non-loop multi-caller heavy callee: only inline if const-pruning
                            // collapses it down to near-zero growth!
                            site_threshold = site_threshold.min(if is_always_inline { 12 } else { 4 });
                        }
                    }

                    // Lightweight zero-allocation Dry-Run preview in the grey zone
                    // (`threshold < net_growth <= 2 * threshold`, or multi-caller const-specialized)!
                    if loop_allowed
                        && !is_sole
                        && has_const_or_variant
                        && net_growth > site_threshold
                        && (net_growth <= site_threshold.saturating_mul(2)
                            || (multi_caller_heavy && net_growth <= 64))
                        && let Some(pruned_res) =
                            preview_const_pruned_residual_cost(callee_fn, &out, &args)
                    {
                        let pruned_growth = pruned_res.saturating_sub(_savings);
                        if pruned_growth < net_growth {
                            net_growth = pruned_growth;
                        }
                    }

                    let is_tiny_leaf = !summary.calls_external
                        && summary.atomic_or_leaf_dispatcher
                        && !summary.has_loops
                        && !summary.is_cold_heavy_slowpath
                        && summary.live_insts <= 10
                        && summary.block_count <= 4
                        && summary.residual_cold_cost <= 8;
                    let is_free_site = (net_growth <= 4 && summary.residual_cold_cost <= 12)
                        || (summary.passthrough_param.is_some() && summary.live_insts <= 6)
                        || is_tiny_always_inline
                        || is_tiny_leaf;
                    let caller_hard_cap = if is_tf_always_inline
                        || (caller_has_tf && is_tiny_leaf)
                    {
                        4800
                    } else if is_sole || is_free_site {
                        2800
                    } else if in_loop {
                        3200
                    } else {
                        1000
                    };

                    let budget_ok = if is_free_site || is_sole || is_tf_always_inline {
                        true
                    } else if in_cold {
                        true
                    } else if let Some(ref approved) = priority_budget_allowed {
                        // Prefer priority-reserved sites, while also allowing newly exposed or
                        // grey-zone-discounted sites if shared budget remains!
                        approved.contains(&old_v.0)
                            || (if in_loop {
                                hot_growth_used + net_growth <= inline_cfg.hot_total
                            } else {
                                ord_growth_used + net_growth <= inline_cfg.ord_total
                            })
                    } else if in_loop {
                        hot_growth_used + net_growth <= inline_cfg.hot_total
                    } else {
                        ord_growth_used + net_growth <= inline_cfg.ord_total
                    };

                    let profitable = loop_allowed
                        && out.insts.len() <= caller_hard_cap
                        && if is_free_site {
                            true
                        } else if in_cold {
                            (is_sole && summary.live_insts <= 50 && summary.block_count <= 10)
                                || (has_const_or_variant
                                    && summary.switches_on_param
                                    && !summary.has_loops
                                    && summary.block_count <= 28
                                    && net_growth <= 48)
                                || (summary.is_pure
                                    && !summary.has_loops
                                    && summary.hot_insts <= 26
                                    && summary.block_count <= 7)
                                || net_growth <= site_threshold
                        } else if is_sole {
                            summary.live_insts <= 450
                                && summary.block_count <= 90
                                && (in_loop
                                    || out.insts.len() <= 140
                                    || summary.live_insts <= 140)
                        } else {
                            net_growth <= site_threshold && budget_ok
                        };
                    if inline_cfg.stats_enabled {
                        eprintln!(
                            "inline_eval caller={} callee={} in_loop={} in_cold={} sole={} ng={} thresh={} ok={}",
                            out.symbol,
                            callee_sym,
                            in_loop,
                            in_cold,
                            is_sole,
                            net_growth,
                            site_threshold,
                            profitable
                        );
                    }
                    if profitable
                        && let Some((cont_bb, ret_val)) = inline_callee_partial_eval(
                            &mut out,
                            cur_bb,
                            callee_fn,
                            &args,
                            ty,
                            &mut gvn,
                            &mut cur_escape,
                            &mut stats,
                        )
                    {
                        if !is_free_site && !is_sole && !in_cold {
                            if in_loop {
                                hot_growth_used = hot_growth_used.saturating_add(net_growth);
                            } else {
                                ord_growth_used = ord_growth_used.saturating_add(net_growth);
                            }
                        }
                        cur_bb = cont_bb;
                        // Resize gvn_by_block if inlining added new blocks.
                        if gvn_by_block.len() < out.blocks.len() {
                            gvn_by_block.resize_with(out.blocks.len(), HashMap::default);
                        }
                        if summary.may_write_memory {
                            // Asymmetric Opt #1: Never drop `Frozen`/`ReadOnlyConst` or unescaped
                            // non-argument `Local`/`Unique` loads across inlined calls!
                            mem_cache.retain(|_, cached| {
                                cached.domain.is_frozen_or_const()
                                    || (!cached.domain.is_escaped(cur_escape)
                                        && (cached.domain.is_local()
                                            || cached.domain.unique_index().is_some())
                                        && !args
                                            .iter()
                                            .any(|&a| out.value_ptr_alias(a) == cached.domain))
                            });
                        } else {
                            mem_cache.retain(|_, cached| {
                                !write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    cached.domain,
                                    cur_escape,
                                )
                            });
                        }
                        val_map[old_v.index()] = ret_val;
                        if rec.op == Opcode::CallIndirect {
                            stats.calls_devirtualized += 1;
                        }
                        stats.calls_inlined += 1;
                        continue;
                    }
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
            let nocapture_mask = if new_v.index() < out.insts.len()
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

        if cur_bb.index() >= gvn_by_block.len() {
            gvn_by_block.resize_with(cur_bb.index() + 1, HashMap::default);
        }
        if start_bb.index() >= path_by_block.len() {
            path_by_block.resize_with(start_bb.index() + 1, PathFacts::default);
        }
        if start_bb.index() >= mem_by_block.len() {
            mem_by_block.resize_with(start_bb.index() + 1, HashMap::default);
        }
        if start_bb.index() >= escape_by_block.len() {
            escape_by_block.resize_with(start_bb.index() + 1, || EscapeState::EMPTY);
        }
        gvn_by_block[start_bb.index()] = gvn;
        path_by_block[start_bb.index()] = path_facts;
        mem_by_block[start_bb.index()] = mem_cache;
        escape_by_block[start_bb.index()] = cur_escape;
        block_tail[old_bb.index()] = Some(cur_bb);
        if aborted_unreachable {
            aborted_old_block[old_bb.index()] = true;
            out.blocks[cur_bb.index()].term = Terminator::Unreachable;
        } else {
            deferred_terms.push((old_bb, cur_bb));
        }
    }

    // Wire terminators with constant-branch folding and Cold TailMerge!
    for (old_bb, cur_bb) in deferred_terms {
        let map_target = |out: &mut Function, t: JumpTarget| -> JumpTarget {
            let dst = block_map[t.block.index()].expect("live target block mapped");
            let old_args = input.edge_arg_slice(t.args);
            if old_args.is_empty() || out.blocks[dst.index()].params.is_empty() {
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
            Terminator::Goto(t) => {
                if block_map[t.block.index()].is_some() {
                    Terminator::Goto(map_target(&mut out, *t))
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
                let start_bb = block_map[old_bb.index()].unwrap();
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
                        Terminator::Goto(map_target(&mut out, chosen))
                    } else {
                        Terminator::Unreachable
                    }
                } else if t_live && !e_live {
                    stats.branches_folded += 1;
                    Terminator::Goto(map_target(&mut out, *then_target))
                } else if !t_live && e_live {
                    stats.branches_folded += 1;
                    Terminator::Goto(map_target(&mut out, *else_target))
                } else if !t_live && !e_live {
                    stats.branches_folded += 1;
                    Terminator::Unreachable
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
                    // 1) Unwrap widening `Cast(IntToInt, inner)` (e.g. `bool -> isize/u8/u64`):
                    //    `x != 0` iff `zext/sext(x) != 0`! Eliminates `setne + movzx + test` on
                    //    every Rust `Option`/`Result`/iterator branch!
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
                    // 2) `Branch(Cmp(a, b) != 0)` == `Branch(Ne(a, b))`! Eliminates 27B of
                    // `Ordering` materialization (`seta/setb/sub/and/test`) in `binary_search`!
                    let final_cond = if out.inst(c_unwrapped).op == Opcode::BinOp
                        && decode_binop(out.inst(c_unwrapped).aux) == BinaryOp::Cmp
                    {
                        let crec = out.inst(c_unwrapped);
                        let bool_ty = out.types.intern(
                            kfrc_body::TypeShape::Bool,
                            Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                        );
                        let mut nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Ne),
                            crec.a,
                            crec.b,
                        );
                        if crec.is_signed() {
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
                let start_bb = block_map[old_bb.index()].unwrap();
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
                        Terminator::Goto(map_target(&mut out, chosen))
                    } else {
                        Terminator::Unreachable
                    }
                } else {
                    let start_pf = path_by_block.get(start_bb.index());
                    // `BinaryOp::Cmp` (`Ordering`) only yields `{-1 (0xff), 0, 1}` — prune
                    // impossible niche switch cases (e.g. `Option<Ordering>::None == 2`)!
                    let d_is_three_way_cmp = {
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
                                    if out.scalar_int_info(out.ty(cur)).is_some_and(|(b, _)| b >= 8) {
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
                            block_map[t.block.index()].is_some()
                                && start_pf.is_none_or(|pf| !pf.is_not_eq_const(d, k))
                                && (!d_is_three_way_cmp
                                    || matches!(k, 0 | 1 | 0xff | 0xffff | 0xffff_ffff | u64::MAX))
                        })
                        .map(|&(k, t)| {
                            let mt = map_target(&mut out, t);
                            (
                                k,
                                maybe_merge_cold_trap(&mut out, mt, &mut cold_trap_blocks, &mut stats),
                            )
                        })
                        .collect();
                    let otherwise_live = block_map[otherwise.block.index()].is_some();
                    let otherwise_unreachable = !otherwise_live || {
                        let ob = &input.blocks[otherwise.block.index()];
                        matches!(ob.term, Terminator::Unreachable)
                            && ob.insts.iter().all(|&v| input.inst(v).is_dead())
                    };
                    let mut mo = if otherwise_live {
                        let m = map_target(&mut out, *otherwise);
                        maybe_merge_cold_trap(&mut out, m, &mut cold_trap_blocks, &mut stats)
                    } else if let Some((_, last_t)) = mapped_cases.pop() {
                        stats.branches_folded += 1;
                        last_t
                    } else {
                        // All targets proven unreachable by lattice!
                        out.blocks[cur_bb.index()].term = Terminator::Unreachable;
                        continue;
                    };

                    // Exhaustive Switch simplification:
                    // If `otherwise` is an empty `Unreachable` block, OR if `mapped_cases` covers
                    // the entire known `[min, max]` range of `d` (e.g. `bool`/`[0,1]`, `x & 3`, enums),
                    // promote the last case to `otherwise` so the impossible default disappears!
                    let range_covered = if is_zero_or_one_val(&out, d) {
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
                    if otherwise_live && (otherwise_unreachable || range_covered) && !mapped_cases.is_empty() {
                        mo = mapped_cases.pop().unwrap().1;
                        stats.branches_folded += 1;
                    }

                    // Drop any case whose target is identical to `otherwise`!
                    let mo_args = out.edge_arg_slice(mo.args).to_vec();
                    mapped_cases.retain(|&(_, t)| {
                        !(t.block == mo.block && out.edge_arg_slice(t.args) == mo_args.as_slice())
                    });

                    if mapped_cases.is_empty() {
                        stats.branches_folded += 1;
                        Terminator::Goto(mo)
                    } else if mapped_cases.len() == 1
                        && out.inst(d).op == Opcode::BinOp
                        && decode_binop(out.inst(d).aux) == BinaryOp::Cmp
                        && let Some(cmp_op) = match mapped_cases[0].0 {
                            0 => Some(BinaryOp::Eq),
                            1 => Some(BinaryOp::Gt),
                            0xff | u64::MAX => Some(BinaryOp::Lt),
                            _ => None,
                        }
                    {
                        // Fold `Switch(Cmp(a, b), [(val, t)], otherwise: o)` into `Branch(cmp_op(a, b), t, o)`!
                        let crec = out.inst(d);
                        let bool_ty = out.types.intern(
                            kfrc_body::TypeShape::Bool,
                            Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                        );
                        let mut nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(cmp_op),
                            crec.a,
                            crec.b,
                        );
                        if crec.is_signed() {
                            nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                        }
                        let cond_v = out.append_inst(cur_bb, nrec, bool_ty, ValueFact::Unknown);
                        stats.branches_folded += 1;
                        Terminator::Branch {
                            cond: cond_v,
                            then_target: mapped_cases[0].1,
                            else_target: mo,
                        }
                    } else if mapped_cases.len() == 1 && mapped_cases[0].0 == 0 {
                        // `Switch(d, [(0, t0)], otherwise: t_nz)` == `Branch(d != 0 ? t_nz : t0)`!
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
    out.recompute_uses();
    let rpo_out = out.compute_rpo();
    for &bb in rpo_out.iter().rev() {
        let insts = std::mem::take(&mut out.blocks[bb.index()].insts);
        let mut kept = Vec::with_capacity(insts.len());
        for &v in insts.iter().rev() {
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

    let check_sub = std::env::var_os("KFRC_VERIFY_PASSES").is_some();
    let chk = |f: &Function, stage: &str| {
        if check_sub && let Err(e) = kfrc_cfg_ir::verify::verify_function(f) {
            panic!("verify after {stage} in `{}` failed: {e}", f.symbol);
        }
    };
    chk(&out, "dce");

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

    // 5.5. Narrow discriminant-only enum BlockParams (drops dead `Result::Err`/`Option::Some`
    //      payloads in `.is_ok()`/`.is_some()`) and fold constant-arg join comparisons (`Ordering`).
    narrow_discriminant_only_block_params(&mut out, &mut stats);
    chk(&out, "narrow_disc_bp");
    fold_const_block_param_cmps(&mut out, &mut stats);
    chk(&out, "fold_const_bp_cmp");

    // 6. Diamond `Branch -> Select/Copy` folding (collapses branch-to-const diamonds into
    //    branchless `Select` / `cmov` or `Copy(cond)`!).
    simplify_diamond_branches(&mut out, &mut stats);
    chk(&out, "simplify_diamond");

    // 7. Redundant & dead `BlockParam` elimination (drops unused params & identical-edge params).
    eliminate_redundant_block_params(&mut out);
    chk(&out, "elim_redundant_bp");

    // 8. Linear Block Coalescing (O(B) per merge): merge `bbA -> Goto(bbB(args))` whenever `bbB`
    //    has a single predecessor (`bbA`), turning folded branch/inlined chains into straight-line blocks!
    merge_linear_blocks(&mut out);
    chk(&out, "merge_linear");

    // 9. General Unescaped `Local`-Slot Promotion (Field-Level SROA + Multi-Store Mem2Reg + Dead-Slot DSE)!
    promote_local_slots(&mut out, &mut stats);
    chk(&out, "promote_local_slots");

    out.analyze_cfg_and_escapes();
    out.recompute_uses();
    (out, stats)
}

/// Thread jumps through empty `Goto`-forwarding blocks (`mid(p0..): goto dst(args)`).
/// Eliminates chained trampoline jumps and redundant block-param copies across nested `if`/`match`!
fn thread_empty_goto_blocks(func: &mut Function) {
    func.recompute_uses();
    let n = func.blocks.len();
    let mut forward_info: Vec<Option<(BlockId, Vec<ValueId>, Vec<ValueId>)>> = vec![None; n];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        if let Terminator::Goto(t) = blk.term
            && t.block.index() != bi
            && blk.insts.iter().all(|&v| func.inst(v).is_dead())
        {
            // Preserve dedicated `Goto` preheaders of `Simd128` loops so `LoopXmmPlan` keeps pinning!
            if func.blocks[t.block.index()].loop_depth > blk.loop_depth
                && func.blocks[t.block.index()]
                    .insts
                    .iter()
                    .any(|&v| !func.inst(v).is_dead() && func.inst(v).op == Opcode::Simd128)
            {
                continue;
            }
            let t_args = func.edge_arg_slice(t.args);
            // Every BlockParam of `mid` must ONLY be used inside `mid`'s `Goto` edge args
            // (never directly read in a dominated successor, which would lose dominance after threading!).
            let params_only_forwarded = blk.params.iter().all(|&p| {
                let in_args = t_args.iter().filter(|&&a| a == p).count();
                (func.inst(p).uses as usize) <= in_args
            });
            if params_only_forwarded {
                forward_info[bi] = Some((t.block, blk.params.clone(), t_args.to_vec()));
            }
        }
    }
    if forward_info.iter().all(Option::is_none) {
        return;
    }

    let rpo = func.compute_rpo();
    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut thread_target = |t: &mut JumpTarget| {
            let mut cur_blk = t.block;
            let mut cur_args = func.edge_arg_slice(t.args).to_vec();
            let mut changed = false;
            for _ in 0..8 {
                let Some((next_blk, ref mid_params, ref mid_args)) = forward_info[cur_blk.index()]
                else {
                    break;
                };
                if next_blk == cur_blk || mid_params.len() != cur_args.len() {
                    break;
                }
                let mut next_args = Vec::with_capacity(mid_args.len());
                for &ma in mid_args {
                    if let Some(pos) = mid_params.iter().position(|&p| p == ma) {
                        next_args.push(cur_args[pos]);
                    } else {
                        next_args.push(ma);
                    }
                }
                cur_blk = next_blk;
                cur_args = next_args;
                changed = true;
            }
            if changed {
                t.block = cur_blk;
                t.args = func.push_edge_args(&cur_args);
            }
        };
        match &mut term {
            Terminator::Goto(t) => thread_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                thread_target(then_target);
                thread_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    thread_target(t);
                }
                thread_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }
}

/// Thread `Goto(join(args...))` directly through an empty `Branch(bp ? T : E)` block!
/// Works for BOTH 1-param AND multi-param join blocks (`Option`/`Result`/`ControlFlow`
/// `(tag, payload)` joins!) as long as every `BlockParam` of `join` is only used inside
/// `join`'s `Branch` condition or target edge arguments (preserving strict SSA dominance!).
fn thread_empty_branch_blocks(func: &mut Function, stats: &mut ForwardStats) {
    func.recompute_uses();
    let n = func.blocks.len();
    // `(cond_param_idx, join_params, then_target, else_target)`
    let mut branch_info: Vec<Option<(usize, Vec<ValueId>, JumpTarget, JumpTarget)>> = vec![None; n];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if bi == 0 || blk.params.is_empty() {
            continue;
        }
        if let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = blk.term
            && let Some(cond_pi) = blk.params.iter().position(|&p| p == cond)
            && blk.insts.iter().all(|&v| func.inst(v).is_dead())
            && then_target.block.index() != bi
            && else_target.block.index() != bi
        {
            let t_args = func.edge_arg_slice(then_target.args);
            let e_args = func.edge_arg_slice(else_target.args);
            // Every BlockParam of `bi` must ONLY be used inside `bi`'s own Branch terminator
            // (never read directly in a dominated successor, which would break dominance!).
            let params_only_local = blk.params.iter().all(|&p| {
                let mut local_uses = usize::from(p == cond);
                local_uses += t_args.iter().filter(|&&a| a == p).count();
                local_uses += e_args.iter().filter(|&&a| a == p).count();
                (func.inst(p).uses as usize) <= local_uses
            });
            if params_only_local {
                branch_info[bi] = Some((cond_pi, blk.params.clone(), then_target, else_target));
            }
        }
    }
    if branch_info.iter().all(Option::is_none) {
        return;
    }

    let rpo = func.compute_rpo();
    for &bb in &rpo {
        let Terminator::Goto(t) = func.blocks[bb.index()].term else {
            continue;
        };
        let Some((cond_pi, ref join_params, then_t, else_t)) = branch_info[t.block.index()] else {
            continue;
        };
        let args = func.edge_arg_slice(t.args).to_vec();
        if args.len() != join_params.len() {
            continue;
        }
        let subst_target = |func: &mut Function, target: JumpTarget| -> JumpTarget {
            let old_a = func.edge_arg_slice(target.args);
            if old_a.is_empty() {
                return target;
            }
            let mapped: Vec<ValueId> = old_a
                .iter()
                .map(|&a| {
                    if let Some(pos) = join_params.iter().position(|&p| p == a) {
                        args[pos]
                    } else {
                        a
                    }
                })
                .collect();
            let range = func.push_edge_args(&mapped);
            JumpTarget {
                block: target.block,
                args: range,
            }
        };
        let cond_arg = args[cond_pi];
        if let Some(cv) = const_scalar_of(func, cond_arg) {
            let chosen = if cv != 0 { then_t } else { else_t };
            let new_t = subst_target(func, chosen);
            func.blocks[bb.index()].term = Terminator::Goto(new_t);
            stats.branches_folded += 1;
        } else {
            let new_then = subst_target(func, then_t);
            let new_else = subst_target(func, else_t);
            func.blocks[bb.index()].term = Terminator::Branch {
                cond: cond_arg,
                then_target: new_then,
                else_target: new_else,
            };
            stats.branches_folded += 1;
        }
    }
}

/// Lightweight L-IR CFG cleanup (post-`lower_layout_and_abi`): jump-threads trivial blocks,
/// drops redundant `BlockParam`s, and coalesces linear `Goto` chains without introducing any
/// extra `BlockParam`s or stack-slot spills.
pub fn cleanup_layout_cfg(func: &mut Function) {
    let mut dummy = ForwardStats::default();
    thread_empty_goto_blocks(func);
    thread_empty_branch_blocks(func, &mut dummy);
    simplify_diamond_branches(func, &mut dummy);
    eliminate_redundant_block_params(func);
    merge_linear_blocks(func);
}

fn known_discriminant_of(func: &Function, v: ValueId) -> Option<u64> {
    let mut cur = v;
    for _ in 0..4 {
        let rec = func.inst(cur);
        if rec.op == Opcode::Copy
            || (rec.op == Opcode::Cast
                && matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ))
        {
            cur = ValueId(rec.a);
        } else {
            break;
        }
    }
    let rec = func.inst(cur);
    let known_var = match func.fact(cur) {
        ValueFact::KnownVariant(var) => Some(var),
        _ if rec.op == Opcode::MakeVariant => Some(rec.aux),
        _ => None,
    };
    if let Some(var) = known_var {
        let disc = func
            .types
            .semantic()
            .discriminant(func.ty(cur), var)
            .unwrap_or(u128::from(var));
        return Some(disc as u64);
    }
    if rec.op == Opcode::PackWords
        && let Some(tag_c) = const_scalar_of(func, ValueId(rec.a))
        && let Some(el) = func.types.enums.get(&func.ty(cur))
        && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
    {
        return Some(tag_c);
    }
    if let Some(c) = const_scalar_of(func, cur) {
        let cur_ty = func.ty(cur);
        if let Some(el) = func.types.enums.get(&cur_ty) {
            return match &el.encoding {
                kfrc_body::TagEncoding::Single { discriminant, .. } => Some(*discriminant as u64),
                kfrc_body::TagEncoding::Direct { .. } => Some(c),
                kfrc_body::TagEncoding::Empty => None,
                kfrc_body::TagEncoding::Niche { .. } => {
                    kfrc_cfg_ir::abi::decode_niche_variant(&func.types, cur_ty, u128::from(c))
                        .map(|(_, d)| d)
                }
            };
        }
        return Some(c);
    }
    None
}

fn rewrite_val_in_block(func: &mut Function, bb: BlockId, old_v: ValueId, new_v: ValueId) {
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
                if *slot == old_v.0 {
                    *slot = new_v.0;
                }
            }
        } else {
            let r = &mut func.insts[v.index()];
            match r.op {
                Opcode::Select => {
                    if r.aux == old_v.0 {
                        r.aux = new_v.0;
                    }
                    if r.a == old_v.0 {
                        r.a = new_v.0;
                    }
                    if r.b == old_v.0 {
                        r.b = new_v.0;
                    }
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
                    if r.a == old_v.0 {
                        r.a = new_v.0;
                    }
                    if r.b == old_v.0 {
                        r.b = new_v.0;
                    }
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
                    if r.a == old_v.0 {
                        r.a = new_v.0;
                    }
                }
                _ => {}
            }
        }
    }
    let mut term = std::mem::replace(
        &mut func.blocks[bb.index()].term,
        Terminator::Unreachable,
    );
    let mut rw_t = |t: &mut JumpTarget| {
        let args = func.edge_arg_slice(t.args);
        if args.contains(&old_v) {
            let mapped: Vec<ValueId> = args
                .iter()
                .map(|&a| if a == old_v { new_v } else { a })
                .collect();
            t.args = func.push_edge_args(&mapped);
        }
    };
    match &mut term {
        Terminator::Goto(t) => rw_t(t),
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if *cond == old_v {
                *cond = new_v;
            }
            rw_t(then_target);
            rw_t(else_target);
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            if *discriminant == old_v {
                *discriminant = new_v;
            }
            for (_, t) in cases {
                rw_t(t);
            }
            rw_t(otherwise);
        }
        Terminator::Return(Some(rv)) => {
            if *rv == old_v {
                *rv = new_v;
            }
        }
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    func.blocks[bb.index()].term = term;
}

/// SSA-dominance-preserving jump threading for `Option`/`Result`/`ControlFlow` discriminant
/// joins (and multi-param boolean joins whose payload params are read directly in dominated
/// single-predecessor arms!).
/// Collapses Rust `?` / `ok_or` / `map_err` / `Try::branch` / `slice::get` cascades directly
/// into straight-line branches with zero intermediate tag bounces.
fn thread_variant_branch_blocks(func: &mut Function, stats: &mut ForwardStats) {
    for _iter in 0..16 {
        func.recompute_uses();
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let n = func.blocks.len();
        let mut in_rpo = vec![false; n];
        for &bb in &dom.rpo {
            in_rpo[bb.index()] = true;
        }

        // Precompute which reachable blocks use each `BlockParam` or live inst of non-entry blocks.
        let mut use_blocks: HashMap<ValueId, Vec<BlockId>> = HashMap::default();
        let mut has_any_param = false;
        let mut tracked_val = vec![false; func.insts.len()];
        for &bb in &dom.rpo {
            if bb != BlockId(0) {
                for &p in &func.blocks[bb.index()].params {
                    tracked_val[p.index()] = true;
                    has_any_param = true;
                }
                for &v in &func.blocks[bb.index()].insts {
                    if !func.inst(v).is_dead() {
                        tracked_val[v.index()] = true;
                    }
                }
            }
        }
        if !has_any_param {
            break;
        }
        for &bb in &dom.rpo {
            for &v in &func.blocks[bb.index()].insts {
                if func.inst(v).is_dead() {
                    continue;
                }
                func.for_each_operand(v, |op| {
                    if op.is_valid() && op.index() < tracked_val.len() && tracked_val[op.index()]
                    {
                        let entry = use_blocks.entry(op).or_default();
                        if !entry.contains(&bb) {
                            entry.push(bb);
                        }
                    }
                });
            }
            let mut rec_term_use = |op: ValueId| {
                if op.is_valid() && op.index() < tracked_val.len() && tracked_val[op.index()] {
                    let entry = use_blocks.entry(op).or_default();
                    if !entry.contains(&bb) {
                        entry.push(bb);
                    }
                }
            };
            match &func.blocks[bb.index()].term {
                Terminator::Goto(t) => {
                    for &a in func.edge_arg_slice(t.args) {
                        rec_term_use(a);
                    }
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    rec_term_use(*cond);
                    for &a in func.edge_arg_slice(then_target.args) {
                        rec_term_use(a);
                    }
                    for &a in func.edge_arg_slice(else_target.args) {
                        rec_term_use(a);
                    }
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    rec_term_use(*discriminant);
                    for &(_, t) in cases {
                        for &a in func.edge_arg_slice(t.args) {
                            rec_term_use(a);
                        }
                    }
                    for &a in func.edge_arg_slice(otherwise.args) {
                        rec_term_use(a);
                    }
                }
                Terminator::Return(Some(rv)) => rec_term_use(*rv),
                _ => {}
            }
        }

        let mut threaded_any = false;
        for &join in &dom.rpo {
            if join == BlockId(0) {
                continue;
            }
            let blk = &func.blocks[join.index()];
            if blk.params.is_empty() {
                continue;
            }
            let live_insts: Vec<ValueId> = blk
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if live_insts.len() > 4 {
                continue;
            }
            // No live instruction defined inside `join` may be used in any other block
            // OR passed as an outgoing edge arg (otherwise threading a predecessor past
            // `join` copies that edge arg into `p_bb` and breaks SSA dominance!).
            let inst_used_externally = live_insts.iter().any(|lv| {
                use_blocks
                    .get(lv)
                    .is_some_and(|ubbs| ubbs.iter().any(|&u| u != join))
            });
            let mut edge_arg_uses_join_inst = false;
            blk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if live_insts.contains(&a) {
                        edge_arg_uses_join_inst = true;
                    }
                }
            });
            if inst_used_externally || edge_arg_uses_join_inst {
                continue;
            }

            // Recognize `join` as:
            // (a) Direct branch/switch on `join.params[bp_pi]` (or widening `Cast(IntToInt, bp)`)
            // (b) `d = Discriminant(join.params[bp_pi])` (with optional `Eq/Ne(d, Const(k))` & widening Cast)
            // (c) `c = BinOp(Eq|Ne, join.params[bp_pi], Const(k))` (with optional widening Cast)
            //     — matches EVERY Rust niche-optimized `Option<&T>` / `Option<&[u8]>` iterator merge!
            enum JoinTest {
                DirectScalar { bp_pi: usize },
                Discriminant { bp_pi: usize, cmp: Option<(BinaryOp, u64)> },
                ScalarCmp { bp_pi: usize, op: BinaryOp, rhs: u64 },
            }

            let term_val = match &blk.term {
                Terminator::Branch { cond, .. } => *cond,
                Terminator::Switch { discriminant, .. } => *discriminant,
                _ => continue,
            };
            // Ensure every non-Const instruction in `join` is pure and part of the test chain.
            if live_insts.iter().any(|&v| {
                !matches!(
                    func.inst(v).op,
                    Opcode::Const | Opcode::Copy | Opcode::Cast | Opcode::Discriminant | Opcode::BinOp
                )
            }) {
                continue;
            }

            // Unwrap optional widening `Cast(IntToInt)` / `Copy` from `term_val`.
            let mut cur_test = term_val;
            for _ in 0..2 {
                let r = func.inst(cur_test);
                if r.op == Opcode::Copy {
                    cur_test = ValueId(r.a);
                } else if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt {
                    let inner = ValueId(r.a);
                    if let (Some((sb, _)), Some((db, _))) = (
                        func.scalar_int_info(func.ty(inner)),
                        func.scalar_int_info(func.ty(cur_test)),
                    ) && sb <= db
                        && db <= 64
                    {
                        cur_test = inner;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }

            let join_test = if let Some(bp_pi) = blk.params.iter().position(|&p| p == cur_test) {
                JoinTest::DirectScalar { bp_pi }
            } else {
                let trec = func.inst(cur_test);
                if trec.op == Opcode::Discriminant
                    && let Some(bp_pi) = blk.params.iter().position(|&p| p.0 == trec.a)
                {
                    JoinTest::Discriminant { bp_pi, cmp: None }
                } else if trec.op == Opcode::BinOp
                    && matches!(decode_binop(trec.aux), BinaryOp::Eq | BinaryOp::Ne)
                {
                    let op = decode_binop(trec.aux);
                    let lhs = ValueId(trec.a);
                    let rhs = ValueId(trec.b);
                    let (var_v, k) = if let Some(kv) = const_scalar_of(func, rhs) {
                        (lhs, kv)
                    } else if let Some(kv) = const_scalar_of(func, lhs) {
                        (rhs, kv)
                    } else {
                        continue;
                    };
                    if let Some(bp_pi) = blk.params.iter().position(|&p| p == var_v) {
                        JoinTest::ScalarCmp { bp_pi, op, rhs: k }
                    } else if func.inst(var_v).op == Opcode::Discriminant
                        && let Some(bp_pi) =
                            blk.params.iter().position(|&p| p.0 == func.inst(var_v).a)
                    {
                        JoinTest::Discriminant {
                            bp_pi,
                            cmp: Some((op, k)),
                        }
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            };

            let bp_pi = match join_test {
                JoinTest::DirectScalar { bp_pi }
                | JoinTest::Discriminant { bp_pi, .. }
                | JoinTest::ScalarCmp { bp_pi, .. } => bp_pi,
            };

            // Collect distinct successor targets (none self-looping).
            let mut targets: Vec<BlockId> = Vec::new();
            let mut self_loop = false;
            blk.term.for_each_target(|t| {
                if t.block == join {
                    self_loop = true;
                } else if !targets.contains(&t.block) {
                    targets.push(t.block);
                }
            });
            if self_loop || targets.is_empty() || targets.len() > 6 {
                continue;
            }

            // Evaluate whether an incoming `arg` resolves `join`'s terminator to a known constant target.
            let is_arg_nonzero = |arg: ValueId| -> bool {
                matches!(
                    func.fact(arg),
                    ValueFact::NonNull
                        | ValueFact::UnsignedRange { min: 1.., .. }
                        | ValueFact::SignedRange { min: 1.., .. }
                ) || matches!(func.inst(arg).op, Opcode::SlotAddr | Opcode::SymbolAddr)
            };
            let eval_target = |arg: ValueId| -> Option<JumpTarget> {
                let val = match join_test {
                    JoinTest::DirectScalar { .. } => {
                        if let Some(c) = const_scalar_of(func, arg) {
                            c
                        } else if matches!(func.blocks[join.index()].term, Terminator::Branch { .. })
                            && is_arg_nonzero(arg)
                        {
                            1
                        } else {
                            return None;
                        }
                    }
                    JoinTest::Discriminant { cmp, .. } => {
                        let d = known_discriminant_of(func, arg)?;
                        match cmp {
                            None => d,
                            Some((BinaryOp::Eq, k)) => u64::from(d == k),
                            Some((BinaryOp::Ne, k)) => u64::from(d != k),
                            _ => return None,
                        }
                    }
                    JoinTest::ScalarCmp { op, rhs, .. } => {
                        if let Some(c) = const_scalar_of(func, arg) {
                            match op {
                                BinaryOp::Eq => u64::from(c == rhs),
                                BinaryOp::Ne => u64::from(c != rhs),
                                _ => return None,
                            }
                        } else if rhs == 0 && is_arg_nonzero(arg) {
                            match op {
                                BinaryOp::Eq => 0,
                                BinaryOp::Ne => 1,
                                _ => return None,
                            }
                        } else {
                            return None;
                        }
                    }
                };
                match &func.blocks[join.index()].term {
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => Some(if val != 0 { *then_target } else { *else_target }),
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => Some(
                        cases
                            .iter()
                            .find(|&&(k, _)| k == val)
                            .map_or(*otherwise, |&(_, t)| t),
                    ),
                    _ => None,
                }
            };

            // Check if at least one reachable `Goto` predecessor resolves to a constant target!
            let rpreds: Vec<BlockId> = preds[join.index()]
                .iter()
                .copied()
                .filter(|p| in_rpo[p.index()] && *p != join)
                .collect();
            let mut threadable_preds: Vec<(BlockId, Vec<ValueId>, JumpTarget)> = Vec::new();
            for &p_bb in &rpreds {
                if let Terminator::Goto(t) = func.blocks[p_bb.index()].term
                    && t.block == join
                {
                    let args = func.edge_arg_slice(t.args);
                    if args.len() == blk.params.len()
                        && let Some(chosen) = eval_target(args[bp_pi])
                    {
                        threadable_preds.push((p_bb, args.to_vec(), chosen));
                    }
                }
            }
            if threadable_preds.is_empty() {
                continue;
            }

            // Verify every external use of every `join` param is dominated by a single-predecessor target!
            // Record `(param_idx, target_bb)` pairs that need to be sunk into `target_bb.params`.
            let mut sink_pairs: Vec<(usize, BlockId)> = Vec::new();
            let mut ok_to_thread = true;
            for (pi, &p) in blk.params.iter().enumerate() {
                let Some(ubbs) = use_blocks.get(&p) else {
                    continue;
                };
                for &u_bb in ubbs {
                    if u_bb == join {
                        continue;
                    }
                    let dom_target = targets.iter().copied().find(|&t| dom.dominates(t, u_bb));
                    let Some(t_bb) = dom_target else {
                        ok_to_thread = false;
                        break;
                    };
                    // `t_bb` must have `join` as its ONLY reachable predecessor!
                    let t_rpreds = preds[t_bb.index()]
                        .iter()
                        .filter(|p2| in_rpo[p2.index()])
                        .count();
                    if t_rpreds != 1 {
                        ok_to_thread = false;
                        break;
                    }
                    if !sink_pairs.contains(&(pi, t_bb)) {
                        sink_pairs.push((pi, t_bb));
                    }
                }
                if !ok_to_thread {
                    break;
                }
            }
            if !ok_to_thread {
                continue;
            }

            // Step 1: Sink externally-used `join` params into their dominating single-pred target blocks!
            let join_params = func.blocks[join.index()].params.clone();
            for &(pi, t_bb) in &sink_pairs {
                let p = join_params[pi];
                let p_ty = func.ty(p);
                let new_bp = func.add_block_param(t_bb, p_ty);
                // Append `p` to every edge from `join` targeting `t_bb`.
                let mut jterm = std::mem::replace(
                    &mut func.blocks[join.index()].term,
                    Terminator::Unreachable,
                );
                let mut add_arg = |t: &mut JumpTarget| {
                    if t.block == t_bb {
                        let mut a = func.edge_arg_slice(t.args).to_vec();
                        a.push(p);
                        t.args = func.push_edge_args(&a);
                    }
                };
                match &mut jterm {
                    Terminator::Goto(t) => add_arg(t),
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        add_arg(then_target);
                        add_arg(else_target);
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => {
                        for (_, t) in cases {
                            add_arg(t);
                        }
                        add_arg(otherwise);
                    }
                    _ => {}
                }
                func.blocks[join.index()].term = jterm;

                // Rewrite all uses of `p` in blocks dominated by `t_bb` to `new_bp`!
                for &u_bb in &dom.rpo {
                    if u_bb != join && dom.dominates(t_bb, u_bb) {
                        rewrite_val_in_block(func, u_bb, p, new_bp);
                    }
                }
            }

            // Step 2: Thread every resolvable predecessor directly to its chosen target,
            // re-reading `p_bb`'s edge args AFTER Step 1 (so any backedge carrying a sunk
            // `join` param uses the newly rewritten `new_bp`, never stale `p`!), and
            // substituting `join_params[i] -> pred_args[i]` on the updated target edge args!
            for (p_bb, _stale_args, orig_chosen) in threadable_preds {
                let pred_args = match func.blocks[p_bb.index()].term {
                    Terminator::Goto(t) if t.block == join => {
                        func.edge_arg_slice(t.args).to_vec()
                    }
                    _ => continue,
                };
                if pred_args.len() != join_params.len() {
                    continue;
                }
                // Re-fetch `chosen` from `join`'s updated terminator so newly sunk args are included!
                let updated_chosen = match &func.blocks[join.index()].term {
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        if then_target.block == orig_chosen.block {
                            *then_target
                        } else {
                            *else_target
                        }
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => cases
                        .iter()
                        .find(|&&(_, t)| t.block == orig_chosen.block)
                        .map_or(*otherwise, |&(_, t)| t),
                    _ => continue,
                };
                let old_a = func.edge_arg_slice(updated_chosen.args);
                let mapped: Vec<ValueId> = old_a
                    .iter()
                    .map(|&a| {
                        if let Some(pos) = join_params.iter().position(|&jp| jp == a) {
                            pred_args[pos]
                        } else {
                            a
                        }
                    })
                    .collect();
                let range = func.push_edge_args(&mapped);
                func.blocks[p_bb.index()].term = Terminator::Goto(JumpTarget {
                    block: updated_chosen.block,
                    args: range,
                });
                stats.branches_folded += 1;
            }
            threaded_any = true;
            break;
        }

        if !threaded_any {
            break;
        }
    }
}

/// Narrow enum/variant `BlockParam`s whose ONLY live uses across the entire function are
/// `Opcode::Discriminant(bp)` (e.g. `Result::is_ok()`, `Option::is_some()`, `binary_search().is_ok()`).
/// Replaces the 16-byte `Result`/`Option` block parameter with its scalar discriminant type and
/// projects incoming `MakeVariant(tag, payload)` edges directly to `Const(tag)`, making the dead
/// payload computation (`Err(base + (val < c))`) vanish completely in DCE!
fn narrow_discriminant_only_block_params(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let n_insts = func.insts.len();
    if n_insts == 0 {
        return;
    }

    let mut is_bp = vec![false; n_insts];
    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        for &bp in &func.blocks[bb.index()].params {
            is_bp[bp.index()] = true;
        }
    }
    if !is_bp.iter().any(|&x| x) {
        return;
    }

    let mut bad_use = vec![false; n_insts];
    let mut disc_uses: Vec<Vec<ValueId>> = vec![Vec::new(); n_insts];

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::Discriminant {
                let src = ValueId(rec.a);
                if src.is_valid() && src.index() < n_insts && is_bp[src.index()] {
                    disc_uses[src.index()].push(v);
                    continue;
                }
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                    bad_use[op.index()] = true;
                }
            });
        }
        let mut mark_bad = |op: ValueId| {
            if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                bad_use[op.index()] = true;
            }
        };
        match &func.blocks[bb.index()].term {
            Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    mark_bad(a);
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                mark_bad(*cond);
                for &a in func.edge_arg_slice(then_target.args) {
                    mark_bad(a);
                }
                for &a in func.edge_arg_slice(else_target.args) {
                    mark_bad(a);
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                mark_bad(*discriminant);
                for &(_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        mark_bad(a);
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    mark_bad(a);
                }
            }
            Terminator::Return(Some(rv)) => mark_bad(*rv),
            _ => {}
        }
    }

    // `narrow_plan[bi]` = `Option<Vec<Option<TyId>>>` indexed by param idx.
    let mut narrow_plan: Vec<Option<Vec<Option<TyId>>>> = vec![None; func.blocks.len()];
    let mut any_narrow = false;

    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        let params = func.blocks[bb.index()].params.clone();
        if params.is_empty() {
            continue;
        }
        let mut plan = vec![None; params.len()];
        let mut blk_changed = false;
        for (pi, &bp) in params.iter().enumerate() {
            if !bad_use[bp.index()] && !disc_uses[bp.index()].is_empty() {
                let disc_ty = func.ty(disc_uses[bp.index()][0]);
                if disc_uses[bp.index()].iter().all(|&u| func.ty(u) == disc_ty) {
                    func.tys[bp.index()] = disc_ty;
                    func.facts[bp.index()] = ValueFact::Unknown;
                    for &u in &disc_uses[bp.index()] {
                        func.insts[u.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
                        func.facts[u.index()] = ValueFact::Unknown;
                    }
                    plan[pi] = Some(disc_ty);
                    blk_changed = true;
                    any_narrow = true;
                    stats.variants_folded += 1;
                }
            }
        }
        if blk_changed {
            narrow_plan[bb.index()] = Some(plan);
        }
    }

    if !any_narrow {
        return;
    }

    // Rewrite incoming edge args on all reachable predecessors.
    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut rewrite_target = |t: &mut JumpTarget| {
            let Some(ref plan) = narrow_plan[t.block.index()] else {
                return;
            };
            let mut new_args = func.edge_arg_slice(t.args).to_vec();
            for (pi, arg_slot) in new_args.iter_mut().enumerate() {
                let Some(disc_ty) = plan.get(pi).and_then(|x| *x) else {
                    continue;
                };
                let orig = *arg_slot;
                let new_val = if let Some(disc) = known_discriminant_of(func, orig) {
                    let cid = func.add_const(ConstData::Scalar(disc as u128));
                    func.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        disc_ty,
                        ValueFact::Const(disc),
                    )
                } else {
                    func.append_inst(
                        bb,
                        InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, orig.0, 0),
                        disc_ty,
                        ValueFact::Unknown,
                    )
                };
                *arg_slot = new_val;
            }
            t.args = func.push_edge_args(&new_args);
        };
        match &mut term {
            Terminator::Goto(t) => rewrite_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                rewrite_target(then_target);
                rewrite_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    rewrite_target(t);
                }
                rewrite_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }
}

/// Evaluate a constant integer comparison at exact `bits` width and signedness.
fn eval_const_int_cmp(op: BinaryOp, signed: bool, bits: u8, lhs: u64, rhs: u64) -> Option<bool> {
    let mask = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let a = lhs & mask;
    let b = rhs & mask;
    if signed {
        let shift = 64u32.saturating_sub(bits as u32);
        let sa = ((a << shift) as i64) >> shift;
        let sb = ((b << shift) as i64) >> shift;
        Some(match op {
            BinaryOp::Eq => sa == sb,
            BinaryOp::Ne => sa != sb,
            BinaryOp::Lt => sa < sb,
            BinaryOp::Le => sa <= sb,
            BinaryOp::Gt => sa > sb,
            BinaryOp::Ge => sa >= sb,
            _ => return None,
        })
    } else {
        Some(match op {
            BinaryOp::Eq => a == b,
            BinaryOp::Ne => a != b,
            BinaryOp::Lt => a < b,
            BinaryOp::Le => a <= b,
            BinaryOp::Gt => a > b,
            BinaryOp::Ge => a >= b,
            _ => return None,
        })
    }
}

/// Fold constant-arg join comparisons: when a `BlockParam` `bp` receives a scalar constant `c_i`
/// on EVERY reachable incoming edge, and its ONLY use in the entire function is a comparison
/// `BinOp(Eq|Ne|Lt|Le|Gt|Ge, bp, Const(k))` (or `Const(k)` on LHS) inside the same block (e.g.
/// `Ordering` join followed by `ord == Greater` in `binary_search_by`), evaluate the comparison
/// on every incoming edge and pass the resulting `bool` (`0`/`1`) directly!
/// Immediately collapses dead diamonds (`Less` and `Equal` both mapping to `false`)!
fn fold_const_block_param_cmps(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let n_insts = func.insts.len();
    if n_insts == 0 {
        return;
    }

    let mut is_bp = vec![false; n_insts];
    let mut bp_block = vec![BlockId(0); n_insts];
    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        for &bp in &func.blocks[bb.index()].params {
            if func.scalar_int_info(func.ty(bp)).is_some() {
                is_bp[bp.index()] = true;
                bp_block[bp.index()] = bb;
            }
        }
    }
    if !is_bp.iter().any(|&x| x) {
        return;
    }

    let mut bad_use = vec![false; n_insts];
    let mut sole_use: Vec<Option<ValueId>> = vec![None; n_insts];

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            if func.inst(v).is_dead() {
                continue;
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                    if sole_use[op.index()].is_none() && bb == bp_block[op.index()] {
                        sole_use[op.index()] = Some(v);
                    } else {
                        bad_use[op.index()] = true;
                    }
                }
            });
        }
        let mut mark_bad = |op: ValueId| {
            if op.is_valid() && op.index() < n_insts && is_bp[op.index()] {
                bad_use[op.index()] = true;
            }
        };
        match &func.blocks[bb.index()].term {
            Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    mark_bad(a);
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                mark_bad(*cond);
                for &a in func.edge_arg_slice(then_target.args) {
                    mark_bad(a);
                }
                for &a in func.edge_arg_slice(else_target.args) {
                    mark_bad(a);
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                mark_bad(*discriminant);
                for &(_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        mark_bad(a);
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    mark_bad(a);
                }
            }
            Terminator::Return(Some(rv)) => mark_bad(*rv),
            _ => {}
        }
    }

    // Check which candidate `(bb, pi)` params receive a scalar constant on EVERY incoming edge.
    let mut all_const_edges: Vec<Vec<bool>> = func
        .blocks
        .iter()
        .map(|b| vec![true; b.params.len()])
        .collect();
    let mut edge_count = vec![0u32; func.blocks.len()];
    for &bb in &rpo {
        func.blocks[bb.index()].term.for_each_target(|t| {
            edge_count[t.block.index()] += 1;
            let args = func.edge_arg_slice(t.args);
            for (pi, &a) in args.iter().enumerate() {
                if pi < all_const_edges[t.block.index()].len()
                    && const_scalar_of(func, a).is_none()
                {
                    all_const_edges[t.block.index()][pi] = false;
                }
            }
        });
    }

    // Plan: `(cmp_op, signed, bits, bp_is_lhs, const_k, cmp_ty)`
    #[derive(Clone, Copy)]
    struct CmpFoldPlan {
        op: BinaryOp,
        signed: bool,
        bits: u8,
        bp_is_lhs: bool,
        const_k: u64,
        cmp_ty: TyId,
    }
    let mut fold_plan: Vec<Option<Vec<Option<CmpFoldPlan>>>> = vec![None; func.blocks.len()];
    let mut any_fold = false;

    for &bb in &rpo {
        if bb == BlockId(0) || edge_count[bb.index()] == 0 {
            continue;
        }
        let params = func.blocks[bb.index()].params.clone();
        if params.is_empty() {
            continue;
        }
        let mut plan = vec![None; params.len()];
        let mut blk_changed = false;
        for (pi, &bp) in params.iter().enumerate() {
            if !is_bp[bp.index()]
                || bad_use[bp.index()]
                || !all_const_edges[bb.index()][pi]
            {
                continue;
            }
            let Some(cmp_v) = sole_use[bp.index()] else {
                continue;
            };
            let crec = func.inst(cmp_v);
            if crec.op != Opcode::BinOp {
                continue;
            }
            let op = decode_binop(crec.aux);
            if !matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
            ) {
                continue;
            }
            let (bp_is_lhs, const_k) = if ValueId(crec.a) == bp && ValueId(crec.b) != bp {
                let Some(k) = const_scalar_of(func, ValueId(crec.b)) else {
                    continue;
                };
                (true, k)
            } else if ValueId(crec.b) == bp && ValueId(crec.a) != bp {
                let Some(k) = const_scalar_of(func, ValueId(crec.a)) else {
                    continue;
                };
                (false, k)
            } else {
                continue;
            };
            let Some((bits, _)) = func.scalar_int_info(func.ty(bp)) else {
                continue;
            };
            let cmp_ty = func.ty(cmp_v);
            func.tys[bp.index()] = cmp_ty;
            func.facts[bp.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
            func.insts[cmp_v.index()] =
                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
            func.facts[cmp_v.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
            plan[pi] = Some(CmpFoldPlan {
                op,
                signed: crec.is_signed(),
                bits,
                bp_is_lhs,
                const_k,
                cmp_ty,
            });
            blk_changed = true;
            any_fold = true;
            stats.branches_folded += 1;
        }
        if blk_changed {
            fold_plan[bb.index()] = Some(plan);
        }
    }

    if !any_fold {
        return;
    }

    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut rewrite_target = |t: &mut JumpTarget| {
            let Some(ref plan) = fold_plan[t.block.index()] else {
                return;
            };
            let mut new_args = func.edge_arg_slice(t.args).to_vec();
            for (pi, arg_slot) in new_args.iter_mut().enumerate() {
                let Some(fp) = plan.get(pi).and_then(|x| *x) else {
                    continue;
                };
                let c = const_scalar_of(func, *arg_slot).expect("verified const edge arg");
                let (lhs, rhs) = if fp.bp_is_lhs {
                    (c, fp.const_k)
                } else {
                    (fp.const_k, c)
                };
                let res = eval_const_int_cmp(fp.op, fp.signed, fp.bits, lhs, rhs).unwrap() as u64;
                let cid = func.add_const(ConstData::Scalar(res as u128));
                *arg_slot = func.append_inst(
                    bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    fp.cmp_ty,
                    ValueFact::Const(res),
                );
            }
            t.args = func.push_edge_args(&new_args);
        };
        match &mut term {
            Terminator::Goto(t) => rewrite_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                rewrite_target(then_target);
                rewrite_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    rewrite_target(t);
                }
                rewrite_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }
}

/// Scalarization of 2-word (`9..=16B`) L-IR `BlockParam`s (`PackWords` / `&[T]` / `Option` /
/// `Result` / `ControlFlow`)!
/// Whenever a `BlockParam` `bp` of size `9..=16` bytes is ONLY consumed by `ExtractWord(bp, 0|1)`,
/// splits `bp` into two scalar `u64` `BlockParam`s `(bp_lo, bp_hi)`, unwrapping `PackWords(a, b)`
/// on incoming edges. This immediately exposes constant tags (`0`/`1`) and constant slice lengths
/// (`2`) to `thread_empty_branch_blocks` and `PathFacts`!
pub fn split_pair_block_params(func: &mut Function) -> bool {
    let rpo = func.compute_rpo();
    let n_insts = func.insts.len();
    if n_insts == 0 {
        return false;
    }

    // Track whether a value is ONLY ever used as the base of `ExtractWord(_, 0|1)`.
    let mut is_pair_bp = vec![false; n_insts];
    let mut bad_use = vec![false; n_insts];
    let mut extract_uses: Vec<Vec<(ValueId, u32)>> = vec![Vec::new(); n_insts];

    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        for &bp in &func.blocks[bb.index()].params {
            if func
                .types
                .size_align(func.ty(bp))
                .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
            {
                is_pair_bp[bp.index()] = true;
            }
        }
    }
    if !is_pair_bp.iter().any(|&x| x) {
        return false;
    }

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::ExtractWord && rec.aux <= 1 {
                let src = ValueId(rec.a);
                if src.is_valid() && src.index() < n_insts && is_pair_bp[src.index()] {
                    extract_uses[src.index()].push((v, rec.aux));
                    continue;
                }
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n_insts && is_pair_bp[op.index()] {
                    bad_use[op.index()] = true;
                }
            });
        }
        let mut mark_bad = |op: ValueId| {
            if op.is_valid() && op.index() < n_insts && is_pair_bp[op.index()] {
                bad_use[op.index()] = true;
            }
        };
        match &func.blocks[bb.index()].term {
            Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    mark_bad(a);
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                mark_bad(*cond);
                for &a in func.edge_arg_slice(then_target.args) {
                    mark_bad(a);
                }
                for &a in func.edge_arg_slice(else_target.args) {
                    mark_bad(a);
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                mark_bad(*discriminant);
                for &(_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        mark_bad(a);
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    mark_bad(a);
                }
            }
            Terminator::Return(Some(rv)) => mark_bad(*rv),
            _ => {}
        }
    }

    let u64_ty = func.types.table.intern(kfrc_body::TypeShape::Int {
        width: kfrc_body::IntegerWidth::W64,
        signed: false,
    });

    // Per block: `split_plan[bi]` = `Option<Vec<Option<(ValueId, ValueId)>>>` indexed by original param idx.
    let mut split_plan: Vec<Option<Vec<Option<(ValueId, ValueId)>>>> =
        vec![None; func.blocks.len()];
    let mut any_split = false;

    for &bb in &rpo {
        if bb == BlockId(0) {
            continue;
        }
        let orig_params = func.blocks[bb.index()].params.clone();
        if orig_params.is_empty() {
            continue;
        }
        let mut plan: Vec<Option<(ValueId, ValueId)>> = vec![None; orig_params.len()];
        let mut new_params: Vec<ValueId> = Vec::with_capacity(orig_params.len() + 2);
        let mut blk_changed = false;

        for (pi, &bp) in orig_params.iter().enumerate() {
            if is_pair_bp[bp.index()] && !bad_use[bp.index()] && !extract_uses[bp.index()].is_empty()
            {
                let bp_lo = func.alloc_inst(
                    InstRec::new(
                        Opcode::BlockParam,
                        AliasDomain::NONE,
                        new_params.len() as u32,
                        bb.0,
                        0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                new_params.push(bp_lo);
                let bp_hi = func.alloc_inst(
                    InstRec::new(
                        Opcode::BlockParam,
                        AliasDomain::NONE,
                        new_params.len() as u32,
                        bb.0,
                        0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                new_params.push(bp_hi);
                func.insts[bp.index()].mark_dead();
                for &(use_v, word_idx) in &extract_uses[bp.index()] {
                    let chosen = if word_idx == 0 { bp_lo } else { bp_hi };
                    func.insts[use_v.index()] =
                        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, chosen.0, 0);
                    func.facts[use_v.index()] = ValueFact::Unknown;
                }
                plan[pi] = Some((bp_lo, bp_hi));
                blk_changed = true;
                any_split = true;
            } else {
                func.insts[bp.index()].aux = new_params.len() as u32;
                new_params.push(bp);
            }
        }
        if blk_changed {
            func.blocks[bb.index()].params = new_params;
            split_plan[bb.index()] = Some(plan);
        }
    }

    if !any_split {
        return false;
    }

    // Rewrite every reachable predecessor edge targeting a split block!
    for &bb in &rpo {
        let mut term = std::mem::replace(
            &mut func.blocks[bb.index()].term,
            Terminator::Unreachable,
        );
        let mut rewrite_target = |t: &mut JumpTarget| {
            let Some(ref plan) = split_plan[t.block.index()] else {
                return;
            };
            let old_args = func.edge_arg_slice(t.args).to_vec();
            let mut new_args = Vec::with_capacity(old_args.len() + 2);
            for (pi, &arg) in old_args.iter().enumerate() {
                if plan.get(pi).and_then(|x| *x).is_some() {
                    // Peel trivial Copy / PtrToPtr / Transmute to unwrap `PackWords(lo, hi)` directly!
                    let mut cur = arg;
                    for _ in 0..4 {
                        let crec = func.inst(cur);
                        if crec.op == Opcode::Copy
                            || (crec.op == Opcode::Cast
                                && matches!(
                                    decode_cast(crec.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                ))
                        {
                            cur = ValueId(crec.a);
                        } else {
                            break;
                        }
                    }
                    let crec = func.inst(cur);
                    if crec.op == Opcode::PackWords || crec.op == Opcode::MakeSlice {
                        new_args.push(ValueId(crec.a));
                        new_args.push(ValueId(crec.b));
                    } else if crec.op == Opcode::MakeAggregate && crec.b >= 2 {
                        let fs = func.extra_slice(crec.a, crec.b);
                        new_args.push(ValueId(fs[0]));
                        new_args.push(ValueId(fs[1]));
                    } else if crec.op == Opcode::Const
                        && let ConstData::Scalar(c) = func.consts[crec.aux as usize]
                    {
                        let c0 = func.add_const(ConstData::Scalar(u128::from(c as u64)));
                        let v0 = func.append_inst(
                            bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
                            u64_ty,
                            ValueFact::Const(c as u64),
                        );
                        let c1 = func.add_const(ConstData::Scalar(u128::from((c >> 64) as u64)));
                        let v1 = func.append_inst(
                            bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
                            u64_ty,
                            ValueFact::Const((c >> 64) as u64),
                        );
                        new_args.push(v0);
                        new_args.push(v1);
                    } else {
                        let v0 = func.append_inst(
                            bb,
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, cur.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let v1 = func.append_inst(
                            bb,
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, cur.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        new_args.push(v0);
                        new_args.push(v1);
                    }
                } else {
                    new_args.push(arg);
                }
            }
            t.args = func.push_edge_args(&new_args);
        };
        match &mut term {
            Terminator::Goto(t) => rewrite_target(t),
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                rewrite_target(then_target);
                rewrite_target(else_target);
            }
            Terminator::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    rewrite_target(t);
                }
                rewrite_target(otherwise);
            }
            Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bb.index()].term = term;
    }

    func.recompute_uses();
    true
}

/// Returns true if `ty` fits cleanly in a single scalar/pointer register (safe for `Select`/`CMov`
/// and scalar Mem2Reg).
fn is_single_reg_scalar_or_ptr(func: &Function, ty: TyId) -> bool {
    if func.scalar_int_info(ty).is_some() {
        return true;
    }
    matches!(
        func.types.shape(ty),
        TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. }
    ) && func.types.size_align(ty).is_some_and(|sa| sa.size <= 8)
}

/// Collapse empty/const-only diamond branches (`Branch(cond, bb_t -> join(a), bb_e -> join(b))`)
/// directly into `Goto(join, [Select(cond, a, b), ...])` (or `Copy(cond)` for `1`/`0`).
fn simplify_diamond_branches(func: &mut Function, stats: &mut ForwardStats) {
    let rpo = func.compute_rpo();
    let preds = func.predecessors();

    // Helper: if `target` is a direct join or a single-pred pure-const trampoline `Goto(join)`,
    // return `(join_block, resolved_args, trampoline_consts_needed)`.
    fn resolve_arm(
        func: &Function,
        preds: &[Vec<BlockId>],
        target: JumpTarget,
    ) -> Option<(BlockId, Vec<ValueId>, Vec<(ValueId, ConstData, TyId)>)> {
        let bb = target.block;
        let block = &func.blocks[bb.index()];
        if block.params.is_empty()
            && preds[bb.index()].len() == 1
            && let Terminator::Goto(inner) = block.term
            && inner.block != bb
        {
            // Check every live inst in `bb` is a pure scalar `Const` or `Copy`.
            let mut local_consts: Vec<(ValueId, ConstData, TyId)> = Vec::new();
            let mut copy_map: HashMap<ValueId, ValueId> = HashMap::default();
            let mut local_set: HashMap<ValueId, usize> = HashMap::default();
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Const => {
                        let data = func.consts[rec.aux as usize].clone();
                        local_set.insert(v, local_consts.len());
                        local_consts.push((v, data, func.ty(v)));
                    }
                    Opcode::Copy => {
                        let mut src = ValueId(rec.a);
                        while let Some(&next) = copy_map.get(&src) {
                            src = next;
                        }
                        copy_map.insert(v, src);
                    }
                    _ => return None,
                }
            }
            let args: Vec<ValueId> = func
                .edge_arg_slice(inner.args)
                .iter()
                .map(|&a| *copy_map.get(&a).unwrap_or(&a))
                .collect();
            return Some((inner.block, args, local_consts));
        }
        let args = func.edge_arg_slice(target.args).to_vec();
        Some((bb, args, Vec::new()))
    }

    for &bb in &rpo {
        let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => (cond, then_target, else_target),
            _ => continue,
        };
        let Some((t_join, t_args, t_consts)) = resolve_arm(func, &preds, then_t) else {
            continue;
        };
        let Some((e_join, e_args, e_consts)) = resolve_arm(func, &preds, else_t) else {
            continue;
        };
        if t_join != e_join || t_args.len() != e_args.len() || t_join == bb {
            continue;
        }
        // Only fold if at most 4 differing params and every differing param is a single-reg scalar/ptr.
        let mut diff_count = 0usize;
        let mut all_ok = true;
        for (i, (&ta, &ea)) in t_args.iter().zip(&e_args).enumerate() {
            if ta != ea {
                diff_count += 1;
                let pty = func.ty(func.blocks[t_join.index()].params[i]);
                if !is_single_reg_scalar_or_ptr(func, pty) {
                    all_ok = false;
                    break;
                }
            }
        }
        if !all_ok || diff_count > 4 {
            continue;
        }
        // Materialize any trampoline constants directly into `bb`.
        let mut remapped: HashMap<ValueId, ValueId> = HashMap::default();
        for (old_v, data, ty) in t_consts.into_iter().chain(e_consts) {
            let fact = match data {
                ConstData::Scalar(c)
                    if !func
                        .types
                        .size_align(ty)
                        .is_some_and(|sa| sa.size > 8) =>
                {
                    ValueFact::Const(c as u64)
                }
                _ => ValueFact::Unknown,
            };
            let cid = func.add_const(data);
            let nv = func.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ty,
                fact,
            );
            remapped.insert(old_v, nv);
        }
        let mut merged_args = Vec::with_capacity(t_args.len());
        for (i, (&ta_raw, &ea_raw)) in t_args.iter().zip(&e_args).enumerate() {
            let ta = *remapped.get(&ta_raw).unwrap_or(&ta_raw);
            let ea = *remapped.get(&ea_raw).unwrap_or(&ea_raw);
            if ta == ea {
                merged_args.push(ta);
                continue;
            }
            let pty = func.ty(func.blocks[t_join.index()].params[i]);
            // Special case: `if cond { 1 } else { 0 }` -> `cond` directly when types match!
            if const_scalar_of(func, ta) == Some(1)
                && const_scalar_of(func, ea) == Some(0)
                && func.ty(cond) == pty
            {
                merged_args.push(cond);
                continue;
            }
            let sel = func.append_inst(
                bb,
                InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, ta.0, ea.0),
                pty,
                ValueFact::Unknown,
            );
            merged_args.push(sel);
        }
        let range = func.push_edge_args(&merged_args);
        func.blocks[bb.index()].term = Terminator::Goto(JumpTarget {
            block: t_join,
            args: range,
        });
        stats.branches_folded += 1;
    }
}

/// Remove unused `BlockParam`s and fold `BlockParam`s whose incoming edges all pass the same value.
fn eliminate_redundant_block_params(func: &mut Function) {
    for _ in 0..3 {
        func.recompute_uses();
        let rpo = func.compute_rpo();
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in &rpo {
            in_rpo[bb.index()] = true;
        }
        // Collect incoming arguments per block from reachable predecessors.
        let mut incoming: Vec<Vec<Vec<ValueId>>> = vec![Vec::new(); func.blocks.len()];
        for &bb in &rpo {
            func.blocks[bb.index()].term.for_each_target(|t| {
                if t.block.index() < func.blocks.len() {
                    incoming[t.block.index()].push(func.edge_arg_slice(t.args).to_vec());
                }
            });
        }

        let mut keep_masks: Vec<Option<Vec<bool>>> = vec![None; func.blocks.len()];
        let mut changed = false;

        for &bb in &rpo {
            let params = func.blocks[bb.index()].params.clone();
            if params.is_empty() {
                continue;
            }
            let mut keep = vec![true; params.len()];
            let mut any_drop = false;
            let mut prepend_copies: Vec<ValueId> = Vec::new();
            for (pi, &bp) in params.iter().enumerate() {
                // 1. Unused BlockParam -> drop!
                if func.inst(bp).uses == 0 {
                    keep[pi] = false;
                    any_drop = true;
                    func.insts[bp.index()].mark_dead();
                    continue;
                }
                // 2. All incoming edges pass the exact same value `v` (ignoring self-loops `bp`).
                let edges = &incoming[bb.index()];
                if !edges.is_empty() {
                    let mut unique: Option<ValueId> = None;
                    let mut same = true;
                    for edge in edges {
                        let Some(&arg) = edge.get(pi) else {
                            same = false;
                            break;
                        };
                        if arg == bp {
                            continue;
                        }
                        match unique {
                            None => unique = Some(arg),
                            Some(prev) if prev == arg => {}
                            Some(_) => {
                                same = false;
                                break;
                            }
                        }
                    }
                    // Never emit `Copy(sibling_bp)` in the same sweep as dropping `sibling_bp`
                    // (the next sweep resolves chained sibling params in strict def-before-use order!).
                    if same && let Some(v) = unique && !params.contains(&v) {
                        keep[pi] = false;
                        any_drop = true;
                        let alias = func.inst(v).alias;
                        func.insts[bp.index()] =
                            InstRec::new(Opcode::Copy, alias, 0, v.0, 0);
                        func.facts[bp.index()] = func.fact(v);
                        prepend_copies.push(bp);
                    }
                }
            }
            if !prepend_copies.is_empty() {
                let old_insts = std::mem::take(&mut func.blocks[bb.index()].insts);
                prepend_copies.extend(old_insts);
                func.blocks[bb.index()].insts = prepend_copies;
            }
            if any_drop {
                changed = true;
                let new_params: Vec<ValueId> = func.blocks[bb.index()]
                    .params
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &p)| keep[i].then_some(p))
                    .collect();
                func.blocks[bb.index()].params = new_params;
                keep_masks[bb.index()] = Some(keep);
            }
        }

        if !changed {
            break;
        }
        // Rewrite edge arguments on all reachable blocks to match the narrowed `params`.
        for &bb in &rpo {
            let mut term = std::mem::replace(
                &mut func.blocks[bb.index()].term,
                Terminator::Unreachable,
            );
            let mut rewrite_target = |t: &mut JumpTarget| {
                if let Some(ref mask) = keep_masks[t.block.index()] {
                    let old_args = func.edge_arg_slice(t.args);
                    let filtered: Vec<ValueId> = old_args
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &a)| mask.get(i).copied().unwrap_or(false).then_some(a))
                        .collect();
                    t.args = func.push_edge_args(&filtered);
                }
            };
            match &mut term {
                Terminator::Goto(t) => rewrite_target(t),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } => {
                    rewrite_target(then_target);
                    rewrite_target(else_target);
                }
                Terminator::Switch {
                    cases, otherwise, ..
                } => {
                    for (_, t) in cases {
                        rewrite_target(t);
                    }
                    rewrite_target(otherwise);
                }
                Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
            }
            func.blocks[bb.index()].term = term;
        }
    }
}

/// Return `(byte_size, is_signed)` if `ty` fits in one scalar/pointer register.
fn single_reg_layout(func: &Function, ty: TyId) -> Option<(u32, bool)> {
    if let Some((bits, signed)) = func.scalar_int_info(ty) {
        return Some((bits.div_ceil(8).clamp(1, 8) as u32, signed));
    }
    if matches!(
        func.types.shape(ty),
        TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. }
    ) && let Some(sa) = func.types.size_align(ty)
        && sa.size <= 8
    {
        return Some((sa.size.max(1) as u32, false));
    }
    // Single-register transparent wrappers (`MaybeUninit<usize>`, `ManuallyDrop<T>`,
    // `NonZero<usize>`, `NonNull<T>`) AND 2-word register-pair values (`&[T]`, `&str`,
    // `Option<usize>`, `Result<usize, E>`, `ControlFlow<B, C>`): size `<= 16` bytes!
    if let Some(sa) = func.types.size_align(ty)
        && (matches!(sa.size, 1 | 2 | 4 | 8) || (sa.size > 8 && sa.size <= 16))
    {
        return Some((sa.size as u32, false));
    }
    None
}

/// Full Field-Level SROA + CopyBytes/Pair Splitting + Multi-Store SSA Mem2Reg + Dead-Slot DSE
/// for unescaped `Local` slots!
/// Promotes both whole scalar slots (`char`/`u32`, pointers, loop vars) AND disjoint constant-offset
/// struct/tuple/Option/Result fields accessed via `FieldAddr` or copied via `CopyBytes` chains,
/// zeroing any fully-promoted stack slot.
fn promote_local_slots(func: &mut Function, stats: &mut ForwardStats) {
    if func.slots.is_empty() {
        return;
    }
    for _pass in 0..5 {
        let split = sroa_split_slot_copies_and_pairs(func, stats);
        let promoted = promote_local_slots_once(func, stats);
        if !split && !promoted {
            break;
        }
    }
}

/// LLVM-style `CopyBytes`-Splitting & 16B-Pair-Splitting SROA pre-pass:
/// 1. Splits 16-byte `Load`/`Store` on a local slot into two 8-byte word accesses whenever
///    that slot also has overlapping `<= 8`-byte field accesses (e.g. `&[u8]` / `Range` / `Option`).
/// 2. Splits constant-size `CopyBytes(dst, src, N)` (`1 <= N <= 64`) touching at least one local
///    slot into exact per-field `Load`s followed by `Store`s (filling any padding gaps with
///    aligned `{8,4,2,1}` integer chunks so every byte is preserved), eliminating the `CopyBytes`
///    blocker so `promote_local_slots_once` can promote the entire temporary copy chain into SSA!
fn sroa_split_slot_copies_and_pairs(func: &mut Function, stats: &mut ForwardStats) -> bool {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return false;
    }
    let mut changed_any = false;
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let u16_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W16,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 2, align: 2 }),
    );
    let u32_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W32,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
    );
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
    );

    // Run up to 3 guided passes so multi-hop copy chains (`A -> B -> C`) propagate exact
    // field layouts hop-by-hop before any unguided fallback runs.
    for iter in 0..4 {
        let guided_only = iter < 3;
        let rpo = func.compute_rpo();
        let n_insts = func.insts.len();
        let mut exact_slot_off: Vec<Option<(usize, u32)>> = vec![None; n_insts];
        for &bb in &rpo {
            for &v in &func.blocks[bb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr => {
                        let si = rec.aux as usize;
                        if si < n_slots {
                            exact_slot_off[v.index()] = Some((si, 0));
                        }
                    }
                    Opcode::Copy => {
                        exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    }
                    Opcode::Cast
                        if matches!(
                            decode_cast(rec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ) =>
                    {
                        exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    }
                    Opcode::MakeAggregate if rec.b == 1 => {
                        let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                        if func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(f0)).map(|s| s.size)
                        {
                            exact_slot_off[v.index()] = exact_slot_off[f0.index()];
                        }
                    }
                    Opcode::Field if rec.aux == 0 => {
                        let base = ValueId(rec.a);
                        if func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(base)).map(|s| s.size)
                        {
                            exact_slot_off[v.index()] = exact_slot_off[base.index()];
                        }
                    }
                    Opcode::FieldAddr => {
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                            && let Some(off) = base_off.checked_add(rec.aux)
                        {
                            exact_slot_off[v.index()] = Some((si, off));
                        }
                    }
                    _ => {}
                }
            }
        }

        // Collect observed `(off, sz, ty)` scalar/pair accesses per slot AND track which slots
        // are escaped / `is_indirect_ret` / oversized (`> 32B`) so we NEVER wastefully split
        // `CopyBytes` between two non-promotable slots (which only bloats `.text` on large structs!).
        let mut slot_acc: Vec<Vec<(u32, u32, TyId)>> = vec![Vec::new(); n_slots];
        let mut slot_non_promotable: Vec<bool> = func
            .slots
            .iter()
            .map(|s| s.is_indirect_ret || s.size == 0 || s.size > 64)
            .collect();
        let mut slot_is_wide_vec: Vec<bool> = func
            .slots
            .iter()
            .map(|s| s.size >= 32 && func.types.semantic().is_vector(s.ty))
            .collect();
        let mut has_simd_wide = false;
        for &bb in &rpo {
            let blk = &func.blocks[bb.index()];
            if let Terminator::Return(Some(rv)) = blk.term
                && let Some((si, _)) = exact_slot_off[rv.index()]
            {
                slot_non_promotable[si] = true;
            }
            blk.term.for_each_target(|t| {
                for &arg in func.edge_arg_slice(t.args) {
                    if let Some((si, _)) = exact_slot_off[arg.index()] {
                        slot_non_promotable[si] = true;
                    }
                }
            });
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                    Opcode::Cast
                        if matches!(
                            decode_cast(rec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ) => {}
                    Opcode::MakeAggregate if rec.b == 1 => {}
                    Opcode::Field if rec.aux == 0 => {}
                    Opcode::CopyBytes => {}
                    Opcode::Load => {
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                            && let Some(off) = base_off.checked_add(rec.aux)
                        {
                            let ty = func.ty(v);
                            let sz = kfrc_cfg_ir::summary::mem_access_bytes(func, ty);
                            if matches!(sz, 1 | 2 | 4 | 8 | 16)
                                && !slot_acc[si].iter().any(|&(o, s, _)| o == off && s == sz)
                            {
                                slot_acc[si].push((off, sz, ty));
                            }
                        }
                    }
                    Opcode::Store => {
                        if let Some((si, _)) = exact_slot_off[rec.b as usize] {
                            slot_non_promotable[si] = true;
                        }
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                            && let Some(off) = base_off.checked_add(rec.aux)
                        {
                            let ty = func.ty(ValueId(rec.b));
                            let sz = kfrc_cfg_ir::summary::mem_access_bytes(func, ty);
                            if matches!(sz, 1 | 2 | 4 | 8 | 16)
                                && !slot_acc[si].iter().any(|&(o, s, _)| o == off && s == sz)
                            {
                                slot_acc[si].push((off, sz, ty));
                            }
                        }
                    }
                    Opcode::SimdWide => {
                        has_simd_wide = true;
                        func.for_each_operand(v, |op| {
                            if op.is_valid()
                                && op.index() < exact_slot_off.len()
                                && let Some((si, _)) = exact_slot_off[op.index()]
                            {
                                slot_non_promotable[si] = true;
                                slot_is_wide_vec[si] = true;
                            }
                        });
                    }
                    _ => {
                        func.for_each_operand(v, |op| {
                            if op.is_valid()
                                && op.index() < exact_slot_off.len()
                                && let Some((si, _)) = exact_slot_off[op.index()]
                            {
                                slot_non_promotable[si] = true;
                            }
                        });
                    }
                }
            }
        }

        let is_disjoint = |slices: &[(u32, u32, TyId)]| -> bool {
            let mut tmp: Vec<(u32, u32)> = slices.iter().map(|&(o, s, _)| (o, s)).collect();
            tmp.sort_by_key(|&(o, _)| o);
            for w in tmp.windows(2) {
                if w[0].0.saturating_add(w[0].1) > w[1].0 {
                    return false;
                }
            }
            true
        };

        let fill_gaps = |mut slices: Vec<(u32, u32, TyId)>, total: u32| -> Vec<(u32, u32, TyId)> {
            slices.sort_by_key(|&(o, _, _)| o);
            let mut full = Vec::with_capacity(slices.len() + 4);
            let mut cursor = 0u32;
            let push_gap = |full: &mut Vec<(u32, u32, TyId)>, mut from: u32, to: u32| {
                while from < to {
                    let rem = to - from;
                    let (sz, ty) = if rem >= 8 {
                        (8, u64_ty)
                    } else if rem >= 4 {
                        (4, u32_ty)
                    } else if rem >= 2 {
                        (2, u16_ty)
                    } else {
                        (1, u8_ty)
                    };
                    full.push((from, sz, ty));
                    from += sz;
                }
            };
            for (o, s, ty) in slices {
                if o > cursor {
                    push_gap(&mut full, cursor, o);
                }
                full.push((o, s, ty));
                cursor = o + s;
            }
            if cursor < total {
                push_gap(&mut full, cursor, total);
            }
            full
        };

        let mut iter_changed = false;
        for &bb in &rpo {
            let old_insts = func.blocks[bb.index()].insts.clone();
            let mut new_insts = Vec::with_capacity(old_insts.len());
            let mut block_modified = false;

            for v in old_insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    new_insts.push(v);
                    continue;
                }

                // 1) 16-byte Pair-Splitting SROA when a local slot has overlapping <=8B accesses!
                if rec.op == Opcode::Store
                    && let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                    && let Some(off) = base_off.checked_add(rec.aux)
                {
                    let val_id = ValueId(rec.b);
                    let val_ty = func.ty(val_id);
                    let val_op = func.inst(val_id).op;
                    if single_reg_layout(func, val_ty) == Some((16, false))
                        && !matches!(val_op, Opcode::MakeVariant | Opcode::MakeAggregate)
                        && slot_acc[si]
                            .iter()
                            .any(|&(o, s, _)| s <= 8 && o < off + 16 && o + s > off)
                    {
                        let w0 = func.alloc_inst(
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, val_id.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let w1 = func.alloc_inst(
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, val_id.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let s0 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux, rec.a, w0.0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let s1 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux + 8, rec.a, w1.0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        func.insts[v.index()].mark_dead();
                        new_insts.push(w0);
                        new_insts.push(w1);
                        new_insts.push(s0);
                        new_insts.push(s1);
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                }
                if rec.op == Opcode::Load
                    && let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                    && let Some(off) = base_off.checked_add(rec.aux)
                {
                    let load_ty = func.ty(v);
                    if single_reg_layout(func, load_ty) == Some((16, false))
                        && slot_acc[si]
                            .iter()
                            .any(|&(o, s, _)| s <= 8 && o < off + 16 && o + s > off)
                    {
                        let w0 = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux, rec.a, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let w1 = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux + 8, rec.a, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        func.insts[v.index()] =
                            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0);
                        new_insts.push(w0);
                        new_insts.push(w1);
                        new_insts.push(v);
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                }

                // 2) Constant-size `CopyBytes` Splitting SROA (only on non-cold blocks, <= 32B,
                //    when at least one side is a promotable local slot — avoiding `.text` bloat
                //    on large escaped/sret error structs!).
                if rec.op == Opcode::CopyBytes && rec.b >= 3 && !func.blocks[bb.index()].is_cold {
                    let args = func.extra_slice(rec.a, rec.b);
                    let dst = ValueId(args[0]);
                    let src = ValueId(args[1]);
                    let count = ValueId(args[2]);
                    let total_opt = const_scalar_of(func, count)
                        .and_then(|c| c.checked_mul(u64::from(rec.aux)));
                    if let Some(total_u64) = total_opt
                        && total_u64 >= 1
                        && total_u64 <= 64
                    {
                        let total = total_u64 as u32;
                        let dst_slot = exact_slot_off[dst.index()];
                        let src_slot = exact_slot_off[src.index()];
                        let dst_promotable =
                            dst_slot.is_some_and(|(si, _)| !slot_non_promotable[si]);
                        let src_promotable =
                            src_slot.is_some_and(|(si, _)| !slot_non_promotable[si]);
                        let any_promotable = if total <= 32 {
                            dst_promotable || src_promotable
                        } else {
                            // For 33..=64B structs (e.g. `ChunksExact` = 40B, `Split` = 40B,
                            // `Version` = 48B), split when BOTH sides are unescaped promotable
                            // local slots and either `<= 48B` or multi-field (`>= 2` accessed
                            // fields on `src`), leaving sparse 64B narrow-copy structs to `memcpyopt`.
                            dst_promotable
                                && src_promotable
                                && (total <= 48
                                    || src_slot.is_some_and(|(si, _)| slot_acc[si].len() >= 2))
                        };
                        let is_wide_vec_slot = (total == 32 || total == 64)
                            && (dst_slot.is_some_and(|(si, _)| slot_is_wide_vec[si])
                                || src_slot.is_some_and(|(si, _)| slot_is_wide_vec[si]));
                        if any_promotable && !is_wide_vec_slot {
                            let gather = |slot_opt: Option<(usize, u32)>| -> Vec<(u32, u32, TyId)> {
                                let mut out = Vec::new();
                                if let Some((si, base)) = slot_opt {
                                    for &(o, s, ty) in &slot_acc[si] {
                                        if o >= base && o.saturating_add(s) <= base + total {
                                            let rel = o - base;
                                            if !out.iter().any(|&(ro, rs, _)| ro == rel && rs == s) {
                                                out.push((rel, s, ty));
                                            }
                                        }
                                    }
                                }
                                out
                            };
                            let src_rel = gather(src_slot);
                            let dst_rel = gather(dst_slot);
                            // Never split an opaque 32B/64B copy inside an AVX2/AVX-512 function
                            // into 4×/8× 8-byte scalar loads/stores (causes Zen/Intel 20-cycle STLF
                            // stalls and blocks `memcpyopt`'s `SimdWide` build-in-place!).
                            let opaque_wide_vec = (total == 32 || total == 64)
                                && has_simd_wide
                                && src_rel.is_empty()
                                && dst_rel.is_empty();
                            let plan_seeds: Option<Vec<(u32, u32, TyId)>> = if opaque_wide_vec {
                                None
                            } else {
                                match (!src_rel.is_empty(), !dst_rel.is_empty()) {
                                    (true, true) => {
                                        let mut union = src_rel.clone();
                                        for &(ro, rs, ty) in &dst_rel {
                                            if !union
                                                .iter()
                                                .any(|&(uo, us, _)| uo == ro && us == rs)
                                            {
                                                union.push((ro, rs, ty));
                                            }
                                        }
                                        if is_disjoint(&union) {
                                            Some(union)
                                        } else if is_disjoint(&src_rel) && is_disjoint(&dst_rel) {
                                            if dst_rel.len() > src_rel.len() {
                                                Some(dst_rel)
                                            } else {
                                                Some(src_rel)
                                            }
                                        } else if is_disjoint(&src_rel) {
                                            Some(src_rel)
                                        } else if is_disjoint(&dst_rel) {
                                            Some(dst_rel)
                                        } else {
                                            None
                                        }
                                    }
                                    (true, false) if is_disjoint(&src_rel) => Some(src_rel),
                                    (false, true) if is_disjoint(&dst_rel) => Some(dst_rel),
                                    (false, false)
                                        if !guided_only
                                            && src_slot.is_some()
                                            && dst_slot.is_some()
                                            && total <= 32 =>
                                    {
                                        Some(Vec::new())
                                    }
                                    _ => None,
                                }
                            };

                            if let Some(seeds) = plan_seeds {
                                let plan = fill_gaps(seeds, total);
                                let src_alias = src_slot.map_or(AliasDomain::SHARED_UNKNOWN, |(si, _)| {
                                    func.slots[si].alias
                                });
                                let dst_alias = dst_slot.map_or(AliasDomain::SHARED_UNKNOWN, |(si, _)| {
                                    func.slots[si].alias
                                });
                                // `CopyBytes` is an untyped byte-for-byte copy (often copying
                                // enums/unions such as `FlagValue { Switch(bool), Value(OsString) }`
                                // where one variant has `bool`/`&T` at the same offset another
                                // variant has a raw pointer or integer!). Always copy chunks using
                                // raw validity-free types (`u8`/`u16`/`u32`/`u64`, preserving only
                                // `f32`/`f64`) so sub-word forwarding NEVER masks `ptr & 1` via
                                // `bool` or injects `NonNull` onto nullable/arbitrary enum bytes!
                                let mut raw_plan: Vec<(u32, u32, TyId)> =
                                    Vec::with_capacity(plan.len() + 2);
                                for &(rel_o, sz, chunk_ty) in &plan {
                                    let is_f32 = matches!(
                                        func.types.shape(chunk_ty),
                                        TypeShape::Float { bits: 32 }
                                    );
                                    let is_f64 = matches!(
                                        func.types.shape(chunk_ty),
                                        TypeShape::Float { bits: 64 }
                                    );
                                    match sz {
                                        1 => raw_plan.push((rel_o, 1, u8_ty)),
                                        2 => raw_plan.push((rel_o, 2, u16_ty)),
                                        4 => raw_plan.push((
                                            rel_o,
                                            4,
                                            if is_f32 { chunk_ty } else { u32_ty },
                                        )),
                                        8 => raw_plan.push((
                                            rel_o,
                                            8,
                                            if is_f64 { chunk_ty } else { u64_ty },
                                        )),
                                        16 if !func.types.vectors.contains_key(&chunk_ty)
                                            && (matches!(
                                                func.types.shape(chunk_ty),
                                                TypeShape::Reference { .. }
                                            ) || func.types.enums.contains_key(&chunk_ty)) =>
                                        {
                                            raw_plan.push((rel_o, 8, u64_ty));
                                            raw_plan.push((rel_o + 8, 8, u64_ty));
                                        }
                                        _ => raw_plan.push((rel_o, sz, chunk_ty)),
                                    }
                                }
                                // Emit ALL loads before ALL stores (safe even if src/dst ever alias!).
                                let mut loaded: Vec<(u32, ValueId, TyId)> =
                                    Vec::with_capacity(raw_plan.len());
                                for &(rel_o, _, chunk_ty) in &raw_plan {
                                    let lv = func.alloc_inst(
                                        InstRec::new(Opcode::Load, src_alias, rel_o, src.0, 0),
                                        chunk_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(lv);
                                    loaded.push((rel_o, lv, chunk_ty));
                                }
                                for (rel_o, lv, chunk_ty) in loaded {
                                    let sv = func.alloc_inst(
                                        InstRec::new(Opcode::Store, dst_alias, rel_o, dst.0, lv.0),
                                        chunk_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(sv);
                                }
                                func.insts[v.index()].mark_dead();
                                stats.dead_insts_removed += 1;
                                block_modified = true;
                                iter_changed = true;
                                continue;
                            }
                        }
                    }
                }

                new_insts.push(v);
            }

            if block_modified {
                func.blocks[bb.index()].insts = new_insts;
            }
        }

        if iter_changed {
            changed_any = true;
            // Extend exact_slot_off next iteration if needed.
        } else if !guided_only {
            break;
        }
    }
    changed_any
}

fn promote_local_slots_once(func: &mut Function, stats: &mut ForwardStats) -> bool {
    let n_slots = func.slots.len();
    let dom = DomTree::build(func);
    let preds = func.predecessors();
    let mut in_rpo = vec![false; func.blocks.len()];
    for &bb in &dom.rpo {
        in_rpo[bb.index()] = true;
    }
    let mut promoted_any = false;

    // Track exact `(slot_idx, const_byte_off)` through `SlotAddr`, `Copy`, `PtrToPtr`, and `FieldAddr`!
    let mut exact_slot_off: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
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
                    if si < n_slots {
                        exact_slot_off[v.index()] = Some((si, 0));
                        any_slot_ptr[v.index()] = Some(si);
                    }
                }
                Opcode::Copy => {
                    exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                }
                Opcode::MakeAggregate if rec.b == 1 => {
                    let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                    if func.types.size_align(func.ty(v)).map(|s| s.size)
                        == func.types.size_align(func.ty(f0)).map(|s| s.size)
                    {
                        exact_slot_off[v.index()] = exact_slot_off[f0.index()];
                        any_slot_ptr[v.index()] = any_slot_ptr[f0.index()];
                    }
                }
                Opcode::Field if rec.aux == 0 => {
                    let base = ValueId(rec.a);
                    if func.types.size_align(func.ty(v)).map(|s| s.size)
                        == func.types.size_align(func.ty(base)).map(|s| s.size)
                    {
                        exact_slot_off[v.index()] = exact_slot_off[base.index()];
                        any_slot_ptr[v.index()] = any_slot_ptr[base.index()];
                    }
                }
                Opcode::FieldAddr => {
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                        && let Some(off) = base_off.checked_add(rec.aux)
                    {
                        exact_slot_off[v.index()] = Some((si, off));
                    }
                }
                Opcode::IndexAddr => {
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                }
                _ => {}
            }
        }
    }

    let mut ineligible = vec![false; n_slots];
    // Wave E2 Field-Level Partial SROA: tracks escaped typed sub-field `(off, size)` intervals
    // (from `&s.field` / `&mut s.field` at `off > 0`) so unescaped disjoint sibling fields
    // still promote to SSA registers!
    let mut escaped_ranges: Vec<Vec<(u32, u32)>> = vec![Vec::new(); n_slots];
    // Wave E2 Cold-Branch Materialization (Lightweight PEA): tracks cold-only escape blocks
    // where a slot escapes ONLY on cold error/panic branches so hot paths stay register-resident!
    let mut cold_escape_blocks: Vec<Vec<BlockId>> = vec![Vec::new(); n_slots];
    for (si, s) in func.slots.iter().enumerate() {
        if s.is_indirect_ret || s.size == 0 {
            ineligible[si] = true;
        }
    }
    let typed_ref_pointee_size = |func: &Function, ty: TyId| -> Option<u32> {
        if let TypeShape::Reference { pointee, .. } = func.types.shape(ty)
            && let Some(sa) = func.types.size_align(*pointee)
            && sa.size > 0
            && sa.size <= u32::MAX as u64
        {
            Some(sa.size as u32)
        } else {
            None
        }
    };
    // `(bb, inst, val, pos, byte_off, byte_size)`
    let mut stores_of_slot: Vec<Vec<(BlockId, ValueId, ValueId, usize, u32, u32)>> =
        vec![Vec::new(); n_slots];
    // `(bb, inst, pos, byte_off, byte_size)`
    let mut loads_of_slot: Vec<Vec<(BlockId, ValueId, usize, u32, u32)>> =
        vec![Vec::new(); n_slots];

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
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::MakeAggregate
                    if rec.b == 1 && {
                        let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                        func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(f0)).map(|s| s.size)
                    } => {}
                Opcode::Field
                    if rec.aux == 0
                        && func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(ValueId(rec.a))).map(|s| s.size) => {}
                Opcode::IndexAddr => {
                    if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                Opcode::Store => {
                    if let Some(si) = any_slot_ptr[rec.b as usize] {
                        ineligible[si] = true;
                    }
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize] {
                        // `exact_slot_off[rec.a]` already proves the store targets unescaped local
                        // slot `si` at a constant offset; even if an inlined `&mut self` method
                        // left `rec.alias == AliasDomain::SHARED_UNKNOWN`, slot `si` can still be
                        // promoted whenever no pointer to `si` escaped anywhere in the function.
                        if let Some(off) = base_off.checked_add(rec.aux) {
                            let sz = func
                                .types
                                .size_align(func.ty(ValueId(rec.b)))
                                .map_or(8, |sa| sa.size.max(1) as u32);
                            stores_of_slot[si].push((bb, v, ValueId(rec.b), pos, off, sz));
                        } else {
                            ineligible[si] = true;
                        }
                    } else if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                Opcode::Load => {
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize] {
                        if let Some(off) = base_off.checked_add(rec.aux) {
                            let sz = func
                                .types
                                .size_align(func.ty(v))
                                .map_or(8, |sa| sa.size.max(1) as u32);
                            loads_of_slot[si].push((bb, v, pos, off, sz));
                        } else {
                            ineligible[si] = true;
                        }
                    } else if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                _ => {
                    let is_cold_blk = block.is_cold;
                    let is_call = rec.op == Opcode::Call;
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < any_slot_ptr.len()
                            && let Some(si) = any_slot_ptr[op.index()]
                        {
                            if is_call
                                && let Some((esi, off)) = exact_slot_off[op.index()]
                                && esi == si
                                && off > 0
                                && let Some(psz) = typed_ref_pointee_size(func, func.ty(op))
                                && off.saturating_add(psz) <= func.slots[si].size
                            {
                                // Rust `&s.field` / `&mut s.field` provenance covers only `[off, off+psz)`:
                                // keep sibling fields eligible for Field-Level Partial SROA!
                                if !escaped_ranges[si].contains(&(off, psz)) {
                                    escaped_ranges[si].push((off, psz));
                                }
                            } else if is_cold_blk {
                                if !cold_escape_blocks[si].contains(&bb) {
                                    cold_escape_blocks[si].push(bb);
                                }
                            } else {
                                ineligible[si] = true;
                            }
                        }
                    });
                }
            }
        }
    }

    for si in 0..n_slots {
        if ineligible[si] {
            continue;
        }
        let has_field_escapes = !escaped_ranges[si].is_empty();
        let has_cold_escapes = !cold_escape_blocks[si].is_empty();
        // Case 0: Unescaped dead slot (0 loads across all offsets!) -> kill all stores & zero slot!
        if loads_of_slot[si].is_empty() && !has_field_escapes && !has_cold_escapes {
            for &(_, s_inst, _, _, _, _) in &stores_of_slot[si] {
                func.insts[s_inst.index()].mark_dead();
                stats.dead_insts_removed += 1;
            }
            func.slots[si].size = 0;
            promoted_any = true;
            continue;
        }
        if stores_of_slot[si].is_empty() {
            continue;
        }

        // Collect all accessed `(offset, size)` sub-fields and verify pairwise disjointness!
        let mut fields: Vec<(u32, u32)> = Vec::new();
        for &(_, _, _, _, off, sz) in &stores_of_slot[si] {
            if !fields.contains(&(off, sz)) {
                fields.push((off, sz));
            }
        }
        for &(_, _, _, off, sz) in &loads_of_slot[si] {
            if !fields.contains(&(off, sz)) {
                fields.push((off, sz));
            }
        }
        let mut overlaps = false;
        for i in 0..fields.len() {
            for j in (i + 1)..fields.len() {
                let (o1, s1) = fields[i];
                let (o2, s2) = fields[j];
                if o1 < o2.saturating_add(s2) && o2 < o1.saturating_add(s1) {
                    overlaps = true;
                    break;
                }
            }
            if overlaps {
                break;
            }
        }
        if overlaps {
            continue;
        }

        // For Cold-Branch Materialization (Lightweight PEA): verify every cold block touching
        // or escaping `si` is a direct cold-entry block (all reachable preds are non-cold) and
        // no store to `si` occurs inside any cold block!
        let cold_pea_entries: Option<Vec<BlockId>> = if has_cold_escapes {
            let mut cold_blks = cold_escape_blocks[si].clone();
            let mut cold_store = false;
            for &(s_bb, _, _, _, _, _) in &stores_of_slot[si] {
                if func.blocks[s_bb.index()].is_cold {
                    cold_store = true;
                    break;
                }
            }
            for &(l_bb, _, _, _, _) in &loads_of_slot[si] {
                if func.blocks[l_bb.index()].is_cold && !cold_blks.contains(&l_bb) {
                    cold_blks.push(l_bb);
                }
            }
            let all_direct_entries = !cold_store
                && cold_blks.iter().all(|&cb| {
                    let rpreds: Vec<BlockId> = preds[cb.index()]
                        .iter()
                        .copied()
                        .filter(|p| in_rpo[p.index()])
                        .collect();
                    !rpreds.is_empty() && rpreds.iter().all(|p| !func.blocks[p.index()].is_cold)
                });
            if all_direct_entries {
                Some(cold_blks)
            } else {
                continue;
            }
        } else {
            None
        };

        // Promote each disjoint `(off, sz)` field independently!
        let mut all_fields_promoted = !has_field_escapes && !has_cold_escapes;
        for &(foff, fsz) in &fields {
            if escaped_ranges[si]
                .iter()
                .any(|&(eo, es)| foff < eo.saturating_add(es) && eo < foff.saturating_add(fsz))
            {
                all_fields_promoted = false;
                continue;
            }
            let fstores: Vec<(BlockId, ValueId, ValueId, usize)> = stores_of_slot[si]
                .iter()
                .filter(|x| x.4 == foff && x.5 == fsz)
                .map(|&(b, inst, sv, pos, _, _)| (b, inst, sv, pos))
                .collect();
            let floads: Vec<(BlockId, ValueId, usize)> = loads_of_slot[si]
                .iter()
                .filter(|x| x.3 == foff && x.4 == fsz)
                .map(|&(b, inst, pos, _, _)| (b, inst, pos))
                .collect();

            if let Some(ref c_entries) = cold_pea_entries {
                // Lightweight Cold-Branch PEA: sink single dominating hot store into each
                // direct cold-entry block and forward all hot loads directly to `stored_val`!
                if fstores.len() == 1 {
                    let (s_bb, s_inst, stored_val, s_pos) = fstores[0];
                    let slot_ty = func.ty(stored_val);
                    let slot_layout = single_reg_layout(func, slot_ty);
                    let is_fat_ptr_16 = |ty: TyId| -> bool {
                        matches!(
                            func.types.shape(ty),
                            TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                        ) && func.types.size_align(ty).is_some_and(|sa| sa.size == 16)
                    };
                    let hot_loads: Vec<(BlockId, ValueId, usize)> = floads
                        .iter()
                        .copied()
                        .filter(|&(lb, _, _)| !func.blocks[lb.index()].is_cold)
                        .collect();
                    let compat = hot_loads.iter().all(|&(_, li, _)| {
                        let ty = func.ty(li);
                        ty == slot_ty
                            || (is_fat_ptr_16(slot_ty) && is_fat_ptr_16(ty))
                            || matches!(
                                (slot_layout, single_reg_layout(func, ty)),
                                (Some(l1), Some(l2)) if l1.0 <= 8 && l1 == l2
                            )
                    });
                    let dom_all = compat
                        && hot_loads.iter().all(|&(l_bb, _, l_pos)| {
                            (l_bb == s_bb && s_pos < l_pos)
                                || (l_bb != s_bb && dom.dominates(s_bb, l_bb))
                        })
                        && c_entries.iter().all(|&cb| cb != s_bb && dom.dominates(s_bb, cb));
                    if dom_all {
                        let slot_ty_ptr = func.types.intern(
                            TypeShape::PlaceAddress {
                                pointee: func.slots[si].ty,
                            },
                            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                        );
                        let unit_ty = func.types.intern(
                            TypeShape::Unit,
                            Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
                        );
                        let s_alias = func.slots[si].alias;
                        for &(_, l_inst, _) in &hot_loads {
                            let alias = func.inst(stored_val).alias;
                            func.insts[l_inst.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, stored_val.0, 0);
                            func.facts[l_inst.index()] = func.fact(stored_val);
                            stats.loads_forwarded += 1;
                        }
                        for &cb in c_entries {
                            let sa_v = func.alloc_inst(
                                InstRec::new(Opcode::SlotAddr, s_alias, si as u32, 0, 0),
                                slot_ty_ptr,
                                ValueFact::NonNull,
                            );
                            let st_v = func.alloc_inst(
                                InstRec::new(Opcode::Store, s_alias, foff, sa_v.0, stored_val.0),
                                unit_ty,
                                ValueFact::Unknown,
                            );
                            let mut new_insts = Vec::with_capacity(func.blocks[cb.index()].insts.len() + 2);
                            new_insts.push(sa_v);
                            new_insts.push(st_v);
                            new_insts.extend_from_slice(&func.blocks[cb.index()].insts);
                            func.blocks[cb.index()].insts = new_insts;
                        }
                        func.insts[s_inst.index()].mark_dead();
                        promoted_any = true;
                    }
                }
                continue;
            }

            if floads.is_empty() {
                for &(_, s_inst, _, _) in &fstores {
                    func.insts[s_inst.index()].mark_dead();
                    stats.dead_insts_removed += 1;
                }
                continue;
            }
            if fstores.is_empty() {
                all_fields_promoted = false;
                continue;
            }

            let slot_ty = func.ty(fstores[0].2);
            let slot_layout = single_reg_layout(func, slot_ty);
            let is_fat_ptr_16 = |ty: TyId| -> bool {
                matches!(
                    func.types.shape(ty),
                    TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                ) && func.types.size_align(ty).is_some_and(|sa| sa.size == 16)
            };
            let types_compatible = |ty: TyId| -> bool {
                if ty == slot_ty {
                    return true;
                }
                if is_fat_ptr_16(slot_ty) && is_fat_ptr_16(ty) {
                    // `*const [T]` / `*mut [T]` <-> `&[T]` / `&mut [T]` share identical
                    // 2-word `(data_ptr, metadata)` register-pair layout!
                    return true;
                }
                if let (Some(l1), Some(l2)) = (slot_layout, single_reg_layout(func, ty)) {
                    // For 2-word (> 8B) non-fat-ptr types, require exact `ty == slot_ty` so
                    // enum/struct word layouts never alias mismatched types; for 1-word (<= 8B)
                    // types, require exact `(size, signed)` so signed `i32` (sign-extended)
                    // never aliases unsigned `u32` (zero-extended)!
                    l1.0 <= 8 && l1 == l2
                } else {
                    false
                }
            };
            let all_compat = fstores.iter().all(|&(_, _, sv, _)| types_compatible(func.ty(sv)))
                && floads.iter().all(|&(_, li, _)| types_compatible(func.ty(li)));
            if !all_compat {
                all_fields_promoted = false;
                continue;
            }

            // Fast path: single dominating store -> direct `Copy(stored_val)`!
            if fstores.len() == 1 {
                let (s_bb, s_inst, stored_val, s_pos) = fstores[0];
                let all_dominated = floads.iter().all(|&(l_bb, _, l_pos)| {
                    (l_bb == s_bb && s_pos < l_pos) || (l_bb != s_bb && dom.dominates(s_bb, l_bb))
                });
                if all_dominated {
                    for &(_, l_inst, _) in &floads {
                        let alias = func.inst(stored_val).alias;
                        func.insts[l_inst.index()] =
                            InstRec::new(Opcode::Copy, alias, 0, stored_val.0, 0);
                        func.facts[l_inst.index()] = func.fact(stored_val);
                        stats.loads_forwarded += 1;
                    }
                    func.insts[s_inst.index()].mark_dead();
                    promoted_any = true;
                    continue;
                }
            }

            // General path: multi-store single-register scalar/pointer field -> SSA BlockParams!
            if slot_layout.is_none() {
                all_fields_promoted = false;
                continue;
            }

            let n_blocks = func.blocks.len();
            let mut block_last_store: Vec<Option<ValueId>> = vec![None; n_blocks];
            let mut block_first_store_pos: Vec<Option<usize>> = vec![None; n_blocks];
            for &(s_bb, _, sv, s_pos) in &fstores {
                block_last_store[s_bb.index()] = Some(sv);
                if block_first_store_pos[s_bb.index()].is_none() {
                    block_first_store_pos[s_bb.index()] = Some(s_pos);
                }
            }
            let mut live_in = vec![false; n_blocks];
            let mut work = Vec::new();
            for &(l_bb, _, l_pos) in &floads {
                let dominated_in_bb =
                    block_first_store_pos[l_bb.index()].is_some_and(|sp| sp < l_pos);
                if !dominated_in_bb && !live_in[l_bb.index()] {
                    live_in[l_bb.index()] = true;
                    work.push(l_bb);
                }
            }
            let mut uninit_risk = false;
            while let Some(bb) = work.pop() {
                if bb == BlockId(0) {
                    uninit_risk = true;
                    break;
                }
                for &p in &preds[bb.index()] {
                    if !in_rpo[p.index()] {
                        continue;
                    }
                    if block_last_store[p.index()].is_none() && !live_in[p.index()] {
                        live_in[p.index()] = true;
                        work.push(p);
                    }
                }
            }
            if uninit_risk {
                all_fields_promoted = false;
                continue;
            }

            let mut def_available = vec![true; n_blocks];
            def_available[0] = block_last_store[0].is_some();
            loop {
                let mut changed = false;
                for &bb in &dom.rpo {
                    if bb == BlockId(0) {
                        continue;
                    }
                    let avail = if block_last_store[bb.index()].is_some() {
                        true
                    } else {
                        let rpreds: Vec<BlockId> = preds[bb.index()]
                            .iter()
                            .copied()
                            .filter(|p| in_rpo[p.index()])
                            .collect();
                        !rpreds.is_empty() && rpreds.iter().all(|p| def_available[p.index()])
                    };
                    if def_available[bb.index()] != avail {
                        def_available[bb.index()] = avail;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            let all_live_defined = (0..n_blocks).all(|b| {
                if !live_in[b] {
                    return true;
                }
                let rpreds: Vec<BlockId> = preds[b]
                    .iter()
                    .copied()
                    .filter(|p| in_rpo[p.index()])
                    .collect();
                !rpreds.is_empty() && rpreds.iter().all(|p| def_available[p.index()])
            });
            if !all_live_defined {
                all_fields_promoted = false;
                continue;
            }

            let all_same_ty = fstores.iter().all(|&(_, _, sv, _)| func.ty(sv) == slot_ty)
                && floads.iter().all(|&(_, li, _)| func.ty(li) == slot_ty);
            // When multiple distinct types share one slot (e.g. `Option<bool>` mixing `bool` and
            // `u8`, or `Option<&T>` mixing `&T` and `usize`), NEVER give the join `BlockParam` a
            // narrow-validity type (`bool` / `&T` / `NonNull` / `char`) or its `type_value_fact`!
            // Widen to the neutral raw integer type of the same `(size, signed)` instead.
            let (phi_ty, bp_fact) = if all_same_ty {
                (slot_ty, type_value_fact(func, slot_ty))
            } else if let Some((sz, signed)) = slot_layout {
                let neutral = match sz {
                    1 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W8,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                    ),
                    2 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W16,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 2, align: 2 }),
                    ),
                    4 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W32,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
                    ),
                    8 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W64,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                    ),
                    _ => slot_ty,
                };
                (neutral, ValueFact::Unknown)
            } else {
                // 16B fat pointer mixing `&[T]` and `*const [T]`: prefer raw pointer if present.
                let raw_fat = fstores
                    .iter()
                    .map(|&(_, _, sv, _)| func.ty(sv))
                    .chain(floads.iter().map(|&(_, li, _)| func.ty(li)))
                    .find(|&t| matches!(func.types.shape(t), TypeShape::RawPointer { .. }))
                    .unwrap_or(slot_ty);
                (raw_fat, ValueFact::Unknown)
            };
            let mut entry_val: Vec<Option<ValueId>> = vec![None; n_blocks];
            for &bb in &dom.rpo {
                if live_in[bb.index()] {
                    let bp = func.add_block_param(bb, phi_ty);
                    if bp_fact != ValueFact::Unknown {
                        func.facts[bp.index()] = bp_fact;
                    }
                    entry_val[bb.index()] = Some(bp);
                }
            }
            let mut exit_val: Vec<Option<ValueId>> = vec![None; n_blocks];
            for &bb in &dom.rpo {
                exit_val[bb.index()] = block_last_store[bb.index()].or(entry_val[bb.index()]);
            }
            for &bb in &dom.rpo {
                let mut term = std::mem::replace(
                    &mut func.blocks[bb.index()].term,
                    Terminator::Unreachable,
                );
                let out_v = exit_val[bb.index()];
                let mut wire = |t: &mut JumpTarget| {
                    if live_in[t.block.index()] {
                        let v = out_v.expect("verified live_in predecessor has exit_val");
                        let mut args = func.edge_arg_slice(t.args).to_vec();
                        args.push(v);
                        t.args = func.push_edge_args(&args);
                    }
                };
                match &mut term {
                    Terminator::Goto(t) => wire(t),
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        wire(then_target);
                        wire(else_target);
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => {
                        for (_, t) in cases {
                            wire(t);
                        }
                        wire(otherwise);
                    }
                    Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
                }
                func.blocks[bb.index()].term = term;
            }

            let mut store_set: HashMap<ValueId, ValueId> = HashMap::default();
            for &(_, s_inst, sv, _) in &fstores {
                store_set.insert(s_inst, sv);
            }
            let mut load_set: HashMap<ValueId, ()> = HashMap::default();
            for &(_, l_inst, _) in &floads {
                load_set.insert(l_inst, ());
            }
            for &bb in &dom.rpo {
                let mut cur = entry_val[bb.index()];
                let insts = func.blocks[bb.index()].insts.clone();
                for v in insts {
                    if let Some(&sv) = store_set.get(&v) {
                        cur = Some(sv);
                        func.insts[v.index()].mark_dead();
                    } else if load_set.contains_key(&v) {
                        let src = cur.expect("verified load has reaching def");
                        let alias = func.inst(src).alias;
                        func.insts[v.index()] = InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
                        func.facts[v.index()] = func.fact(src);
                        stats.loads_forwarded += 1;
                        promoted_any = true;
                    }
                }
            }
        }
        if all_fields_promoted {
            func.slots[si].size = 0;
            promoted_any = true;
        }
    }
    // Erase stale `Escape` markers targeting slots that were just fully promoted/zeroed so
    // their `SlotAddr` chains also vanish completely in the next DCE sweep!
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if !rec.is_dead()
                && rec.op == Opcode::Escape
                && (rec.a as usize) < any_slot_ptr.len()
                && let Some(si) = any_slot_ptr[rec.a as usize]
                && func.slots[si].size == 0
            {
                func.insts[v.index()].mark_dead();
            }
        }
    }
    promoted_any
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
    ty: TyId,
    alias_override: Option<AliasDomain>,
    val_map: &[ValueId],
    gvn: &mut HashMap<GvnKey, ValueId>,
    path_facts: &PathFacts,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    cur_escape: &mut EscapeState,
    callees: &dyn CalleeProvider,
    stats: &mut ForwardStats,
) -> ValueId {
    let mut rec = input.inst(old_v);
    if let Some(a) = alias_override {
        rec.alias = a;
    }
    let fact = input.fact(old_v);

    match rec.op {
        Opcode::Copy => resolve_val(val_map, ValueId(rec.a)),

        Opcode::Const => {
            let data = input.consts[rec.aux as usize].clone();
            if let ConstData::Scalar(c) = data {
                if out
                    .types
                    .size_align(ty)
                    .is_some_and(|sa| sa.size > 8)
                {
                    let cid = out.add_const(ConstData::Scalar(c));
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                        ty,
                        ValueFact::Unknown,
                    )
                } else {
                    emit_const_scalar(out, bb, c as u64, ty, gvn)
                }
            } else {
                let is_sym_addr = matches!(data, ConstData::SymbolAddress { .. });
                let cid = out.add_const(data);
                if is_sym_addr {
                    let key = GvnKey {
                        op: Opcode::Const as u8,
                        flags: 0,
                        aux: cid.0,
                        a: 0,
                        b: 0,
                        ty: ty.0,
                    };
                    if let Some(&existing) = gvn.get(&key) {
                        stats.gvn_hits += 1;
                        return existing;
                    }
                    let v = out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                        ty,
                        fact,
                    );
                    gvn.insert(key, v);
                    v
                } else {
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                        ty,
                        fact,
                    )
                }
            }
        }

        // --- First-class Semantic Aggregate / Variant / Slice Folding ---
        Opcode::Field => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let brec = out.inst(base);
            if (brec.op == Opcode::MakeSlice || brec.op == Opcode::PackWords) && rec.aux <= 1 {
                stats.aggregates_folded += 1;
                return ValueId(if rec.aux == 0 { brec.a } else { brec.b });
            }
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
            // `BinaryOp::Cmp` already directly produces the `core::cmp::Ordering` discriminant
            // (`0xff` Less, `0x00` Equal, `0x01` Greater) — stripping `Discriminant` exposes it
            // directly to `Eq/Ne(Cmp(a, b), c)` and `Switch(Cmp(a, b))` folding!
            if out.inst(base).op == Opcode::BinOp
                && decode_binop(out.inst(base).aux) == BinaryOp::Cmp
            {
                stats.variants_folded += 1;
                return base;
            }
            if out.inst(base).op == Opcode::PackWords
                && let Some(tag_c) = const_scalar_of(out, ValueId(out.inst(base).a))
                && let Some(el) = out.types.enums.get(&out.ty(base))
                && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
            {
                stats.variants_folded += 1;
                return emit_const_scalar(out, bb, tag_c, ty, gvn);
            }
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
                let dval = kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, disc);
                stats.variants_folded += 1;
                return emit_const_scalar(out, bb, dval, ty, gvn);
            }
            // Fold `Discriminant(Const(c))` (e.g. `Ordering::Acquire`, `Level::Info`, `None`)!
            if let Some(c) = const_scalar_of(out, base) {
                let base_ty = out.ty(base);
                let disc = if let Some(el) = out.types.enums.get(&base_ty) {
                    match &el.encoding {
                        kfrc_body::TagEncoding::Single { discriminant, .. } => {
                            Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, *discriminant))
                        }
                        kfrc_body::TagEncoding::Direct { .. } => {
                            Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, u128::from(c)))
                        }
                        kfrc_body::TagEncoding::Empty => None,
                        kfrc_body::TagEncoding::Niche { .. } => {
                            kfrc_cfg_ir::abi::decode_niche_variant(&out.types, base_ty, u128::from(c))
                                .map(|(_, d)| {
                                    kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, u128::from(d))
                                })
                        }
                    }
                } else {
                    Some(c)
                };
                if let Some(dval) = disc {
                    stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, dval, ty, gvn);
                }
            }
            // Fold `Discriminant(non_null_niche_enum)` (e.g. `Option<&u8>` from `.rodata`
            // `Const(SymbolAddress)` or `NonNull` value where 0 is the sole niche variant)!
            let base_is_nonnull = out.fact(base) == ValueFact::NonNull
                || (out.inst(base).op == Opcode::Const
                    && matches!(
                        out.consts.get(out.inst(base).aux as usize),
                        Some(ConstData::SymbolAddress { .. })
                    ));
            if base_is_nonnull {
                let base_ty = out.ty(base);
                if out.types.size_align(base_ty).is_some_and(|sa| sa.size == 8)
                    && let Some(el) = out.types.enums.get(&base_ty)
                    && el.tag.is_some_and(|t| t.offset == 0)
                    && let kfrc_body::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } = &el.encoding
                    && *niche_start == 0
                    && niche_variants.start() == niche_variants.end()
                {
                    let disc = out
                        .types
                        .semantic()
                        .discriminant(base_ty, *untagged_variant)
                        .unwrap_or(u128::from(*untagged_variant));
                    let dval = kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, disc);
                    stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, dval, ty, gvn);
                }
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
            // Unwrap 8-byte `.rodata` `Const(SymbolAddress)` niche enum payload (e.g.
            // `Option<&'static u8>::Some(&b'=')` -> `&'static u8`), unlocking downstream
            // `.rodata` constant load folding!
            if brec.op == Opcode::Const
                && let Some(&ConstData::SymbolAddress { symbol, addend }) =
                    out.consts.get(brec.aux as usize)
            {
                let base_ty = out.ty(base);
                let is_niche = out
                    .types
                    .enums
                    .get(&base_ty)
                    .is_some_and(|el| matches!(el.encoding, kfrc_body::TagEncoding::Niche { .. }));
                if is_niche
                    && rec.b == 0
                    && out.types.size_align(base_ty).is_some_and(|sa| sa.size == 8)
                    && out.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                {
                    let cid = out.add_const(ConstData::SymbolAddress { symbol, addend });
                    stats.variants_folded += 1;
                    return out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        ty,
                        ValueFact::NonNull,
                    );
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
            let mut cur = base;
            for _ in 0..6 {
                let crec = out.inst(cur);
                if crec.op == Opcode::Copy
                    || (crec.op == Opcode::Cast
                        && matches!(
                            decode_cast(crec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    cur = ValueId(crec.a);
                } else {
                    break;
                }
            }
            let crec = out.inst(cur);
            if crec.op == Opcode::MakeSlice || crec.op == Opcode::PackWords {
                stats.aggregates_folded += 1;
                return ValueId(crec.a);
            }
            if crec.op == Opcode::MakeAggregate && crec.b >= 1 {
                let fields = out.extra_slice(crec.a, crec.b);
                stats.aggregates_folded += 1;
                return ValueId(fields[0]);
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
            let mut cur = base;
            for _ in 0..6 {
                let crec = out.inst(cur);
                if crec.op == Opcode::Copy
                    || (crec.op == Opcode::Cast
                        && matches!(
                            decode_cast(crec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    cur = ValueId(crec.a);
                } else {
                    break;
                }
            }
            let crec = out.inst(cur);
            if crec.op == Opcode::MakeSlice || crec.op == Opcode::PackWords {
                stats.aggregates_folded += 1;
                return ValueId(crec.b);
            }
            if crec.op == Opcode::MakeAggregate && crec.b >= 2 {
                let fields = out.extra_slice(crec.a, crec.b);
                stats.aggregates_folded += 1;
                return ValueId(fields[1]);
            }
            // Also fold static array length (`[T; N]` / `&[T; N]`) directly to `Const(N)`!
            let static_len = match out.types.shape(out.ty(base)) {
                TypeShape::Array { length, .. } => Some(*length),
                TypeShape::Reference { pointee, .. } | TypeShape::RawPointer { pointee, .. } => {
                    if let TypeShape::Array { length, .. } = out.types.shape(*pointee) {
                        Some(*length)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(len) = static_len {
                stats.aggregates_folded += 1;
                return emit_const_scalar(out, bb, len, ty, gvn);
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

        // --- Algebraic & Constant Folding + Scoped GVN + Path-Sensitive BCE ---
        Opcode::BinOp => {
            let l = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.a)), gvn);
            let r = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.b)), gvn);
            let op = decode_binop(rec.aux);

            let int_info = out
                .scalar_int_info(out.ty(l))
                .filter(|&(bits, _)| bits > 0 && bits <= 64);
            let is_int_64 = int_info.is_some();

            if let Some((int_bits, int_ty_signed)) = int_info
                && let (Some(lc), Some(rc)) = (const_scalar_of(out, l), const_scalar_of(out, r))
                && let Ok(res) = kfrc_cfg_ir::eval::eval_binop_typed(
                    op,
                    lc,
                    rc,
                    int_bits,
                    rec.is_signed() || int_ty_signed,
                )
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, res, ty, gvn);
            }

            // Semantic three-way `Ordering` (`BinaryOp::Cmp`) folding:
            // Unwrap transparent `Cast(IntToInt)` / `BitAnd(_, 0xff)` wrappers around
            // `BinOp::Cmp(a, b)` (which ONLY produces `i8` values `-1 (0xff), 0, 1`):
            // 1) `Eq/Ne(cmp, 0 / 1 / 0xff / -1)` -> direct `Eq/Ne/Gt/Le/Lt/Ge(a, b)`.
            // 2) `Eq/Ne(cmp, c)` for any out-of-range niche `c` (e.g. `Option<Ordering>::None == 2`)
            //    -> `const false` / `const true`!
            // 3) Signed `Gt/Ge/Lt/Le(cmp, 0 / -1 / 1)` -> direct `Gt/Ge/Lt/Le(a, b)`!
            // Collapses `Ord::cmp` & `PartialOrd` (`Option<Ordering>`) in `regex-automata` DFA
            // loops, `binary_search`, `sort`, `semver`, `unicode-*` into a single `cmp + jcc`!
            if matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::Lt
                    | BinaryOp::Le
            ) {
                #[derive(Clone, Copy, PartialEq, Eq)]
                enum CmpRep {
                    Signed8,
                    Unsigned8,
                    SignedWide(u8),
                }
                let unwrap_three_way_cmp =
                    |mut v: ValueId| -> Option<(ValueId, ValueId, bool, CmpRep)> {
                        enum Step {
                            MaskU8,
                            Cast(u8, bool),
                        }
                        let mut steps: [Option<Step>; 5] = [None, None, None, None, None];
                        let mut n_steps = 0usize;
                        let mut root: Option<(ValueId, ValueId, bool)> = None;
                        for _ in 0..5 {
                            let r = out.inst(v);
                            match r.op {
                                Opcode::BinOp if decode_binop(r.aux) == BinaryOp::Cmp => {
                                    root = Some((ValueId(r.a), ValueId(r.b), r.is_signed()));
                                    break;
                                }
                                Opcode::Copy => v = ValueId(r.a),
                                Opcode::Cast if decode_cast(r.aux) == CastKind::IntToInt => {
                                    let (dst_bits, dst_signed) = out.scalar_int_info(out.ty(v))?;
                                    if dst_bits < 8 || n_steps >= steps.len() {
                                        return None;
                                    }
                                    steps[n_steps] = Some(Step::Cast(dst_bits, dst_signed));
                                    n_steps += 1;
                                    v = ValueId(r.a);
                                }
                                Opcode::BinOp if decode_binop(r.aux) == BinaryOp::BitAnd => {
                                    if n_steps >= steps.len() {
                                        return None;
                                    }
                                    if const_scalar_of(out, ValueId(r.b)) == Some(0xff) {
                                        steps[n_steps] = Some(Step::MaskU8);
                                        n_steps += 1;
                                        v = ValueId(r.a);
                                    } else if const_scalar_of(out, ValueId(r.a)) == Some(0xff) {
                                        steps[n_steps] = Some(Step::MaskU8);
                                        n_steps += 1;
                                        v = ValueId(r.b);
                                    } else {
                                        return None;
                                    }
                                }
                                _ => return None,
                            }
                        }
                        let (ca, cb, csigned) = root?;
                        let mut rep = CmpRep::Signed8;
                        for step in steps[..n_steps].iter().rev() {
                            match step.as_ref().unwrap() {
                                Step::MaskU8 => rep = CmpRep::Unsigned8,
                                Step::Cast(dst_bits, dst_signed) => {
                                    if *dst_bits == 8 {
                                        rep = if *dst_signed {
                                            CmpRep::Signed8
                                        } else {
                                            CmpRep::Unsigned8
                                        };
                                    } else {
                                        rep = match rep {
                                            CmpRep::Signed8 => CmpRep::SignedWide(*dst_bits),
                                            CmpRep::Unsigned8 => CmpRep::Unsigned8,
                                            CmpRep::SignedWide(old_bits) => {
                                                if *dst_bits <= old_bits {
                                                    CmpRep::SignedWide(*dst_bits)
                                                } else if *dst_signed {
                                                    CmpRep::SignedWide(*dst_bits)
                                                } else {
                                                    return None;
                                                }
                                            }
                                        };
                                    }
                                }
                            }
                        }
                        Some((ca, cb, csigned, rep))
                    };
                let cmp_and_const = if let Some(rc) = const_scalar_of(out, r) {
                    Some((l, rc, false))
                } else if let Some(lc) = const_scalar_of(out, l) {
                    Some((r, lc, true))
                } else {
                    None
                };
                if let Some((cmp_v, c, swapped)) = cmp_and_const
                    && let Some((ca, cb, csigned, rep)) = unwrap_three_way_cmp(cmp_v)
                {
                    let norm_op = if swapped {
                        match op {
                            BinaryOp::Gt => BinaryOp::Lt,
                            BinaryOp::Ge => BinaryOp::Le,
                            BinaryOp::Lt => BinaryOp::Gt,
                            BinaryOp::Le => BinaryOp::Ge,
                            other => other,
                        }
                    } else {
                        op
                    };
                    let cmp_is_signed =
                        rec.is_signed() || int_info.is_some_and(|(_, s)| s);
                    let cmp_bits = int_info.map_or(8u8, |(b, _)| b);
                    if matches!(norm_op, BinaryOp::Eq | BinaryOp::Ne) {
                        let is_eq = norm_op == BinaryOp::Eq;
                        let is_neg1 = match rep {
                            CmpRep::Unsigned8 => c == 0xff,
                            CmpRep::Signed8 => {
                                c == 0xff
                                    || (cmp_bits == 8 && c == u64::MAX)
                                    || (cmp_bits < 64 && c == ((1u64 << cmp_bits) - 1))
                            }
                            CmpRep::SignedWide(w) => {
                                let eff = w.min(cmp_bits);
                                if eff < 64 {
                                    c == ((1u64 << eff) - 1)
                                } else {
                                    c == u64::MAX
                                }
                            }
                        };
                        let folded = if c == 0 {
                            Some(Ok(if is_eq { BinaryOp::Eq } else { BinaryOp::Ne }))
                        } else if c == 1 {
                            Some(Ok(if is_eq { BinaryOp::Gt } else { BinaryOp::Le }))
                        } else if is_neg1 {
                            Some(Ok(if is_eq { BinaryOp::Lt } else { BinaryOp::Ge }))
                        } else {
                            // `BinaryOp::Cmp` only ever yields `{-1, 0, 1}` (as u8: `{0xff, 0, 1}`),
                            // so comparing against any other constant (e.g. `Option<Ordering>::None == 2`)
                            // is statically decided!
                            Some(Err(!is_eq))
                        };
                        match folded {
                            Some(Err(const_bool)) => {
                                stats.constants_folded += 1;
                                return emit_const_scalar(out, bb, u64::from(const_bool), ty, gvn);
                            }
                            Some(Ok(fop)) => {
                                if let Some(b_res) = path_facts.eval_cmp(out, fop, csigned, ca, cb) {
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, u64::from(b_res), ty, gvn);
                                }
                                let mut nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(fop),
                                    ca.0,
                                    cb.0,
                                );
                                if csigned {
                                    nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                                }
                                stats.constants_folded += 1;
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                            None => {}
                        }
                    } else if cmp_is_signed && matches!(rep, CmpRep::Signed8 | CmpRep::SignedWide(_)) {
                        // Signed ordering comparison (`ord > 0`, `ord >= 0`, `ord < 0`, `ord <= 0`, etc.)
                        // where `ord ∈ {-1, 0, 1}` (only valid when not zero-extended to >8 bits!).
                        let sc = if cmp_bits < 64 {
                            let sh = 64 - u32::from(cmp_bits);
                            ((c << sh) as i64) >> sh
                        } else {
                            c as i64
                        };
                        let fop = match (norm_op, sc) {
                            (BinaryOp::Gt, 0) | (BinaryOp::Ge, 1) => Some(BinaryOp::Gt),
                            (BinaryOp::Ge, 0) | (BinaryOp::Gt, -1) => Some(BinaryOp::Ge),
                            (BinaryOp::Lt, 0) | (BinaryOp::Le, -1) => Some(BinaryOp::Lt),
                            (BinaryOp::Le, 0) | (BinaryOp::Lt, 1) => Some(BinaryOp::Le),
                            _ => None,
                        };
                        if let Some(fop) = fop {
                            if let Some(b_res) = path_facts.eval_cmp(out, fop, csigned, ca, cb) {
                                stats.constants_folded += 1;
                                return emit_const_scalar(out, bb, u64::from(b_res), ty, gvn);
                            }
                            let mut nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(fop),
                                ca.0,
                                cb.0,
                            );
                            if csigned {
                                nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                            }
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                }
            }

            // Strength reduction & algebraic identities (strictly for `<= 64`-bit integers,
            // NEVER for IEEE-754 floats or 128-bit integers)!
            if let Some((int_bits, _)) = int_info
                && let Some(rc) = const_scalar_of(out, r)
            {
                let int_bits_u64 = u64::from(int_bits);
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
                    // `x * 2^k` -> `x << k` (only when `k < int_bits`)
                    BinaryOp::Mul | BinaryOp::MulUnchecked
                        if rc.is_power_of_two() && (rc.trailing_zeros() as u64) < int_bits_u64 =>
                    {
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
                    // Unsigned `x / 2^k` -> `x >> k` (only when `k < int_bits`)
                    BinaryOp::Div | BinaryOp::DivExact
                        if !rec.is_signed()
                            && rc.is_power_of_two()
                            && (rc.trailing_zeros() as u64) < int_bits_u64 =>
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
                    // Engine B: Unsigned `(x / C1) / C2 -> x / (C1 * C2)` (or `0` on overflow)!
                    // Always fold to `0` on overflow; only combine `x / (C1 * C2)` when `x / C1`
                    // has a single use so `(q = x / C, r = x % C)` keeps sharing one `mul`!
                    BinaryOp::Div | BinaryOp::DivExact if !rec.is_signed() && rc >= 2 => {
                        let lrec = out.inst(l);
                        let orig_l_uses = input.inst(ValueId(rec.a)).uses;
                        if lrec.op == Opcode::BinOp
                            && !lrec.is_signed()
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Div | BinaryOp::DivExact
                            )
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                            && let Some(rw) = crate::algebra::simplify_unsigned_div_div(
                                c1,
                                rc,
                                int_bits_u64 as u32,
                            )
                        {
                            match rw {
                                crate::algebra::AlgebraRewrite::Const(v) => {
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, v, ty, gvn);
                                }
                                crate::algebra::AlgebraRewrite::BinOpConst { op, new_rhs }
                                    if orig_l_uses <= 1 =>
                                {
                                    stats.constants_folded += 1;
                                    let c_val = emit_const_scalar(out, bb, new_rhs, ty, gvn);
                                    let nrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        lrec.a,
                                        c_val.0,
                                    );
                                    return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                }
                                _ => {}
                            }
                        }
                    }
                    // Engine B: Unsigned `((x / C1) / C2 ...) <cmp> K -> x <cmp'> thresh`
                    // (walks nested constant divisions so branches resolve directly on `x`
                    // without duplicating any `(div, rem)` hardware multiplies!).
                    BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le
                        if !rec.is_signed() =>
                    {
                        if let Some((lhs_bits, false)) = out.scalar_int_info(out.ty(l)) {
                            let mut cur_val = l;
                            let mut cur_op = op;
                            let mut cur_k = rc;
                            let mut folded_const: Option<u64> = None;
                            let mut rewrote = false;
                            for _ in 0..4 {
                                let crec = out.inst(cur_val);
                                if crec.op == Opcode::BinOp
                                    && !crec.is_signed()
                                    && matches!(
                                        decode_binop(crec.aux),
                                        BinaryOp::Div | BinaryOp::DivExact
                                    )
                                    && let Some(c1) = const_scalar_of(out, ValueId(crec.b))
                                    && let Some(rw) =
                                        crate::algebra::simplify_unsigned_div_cmp(
                                            c1,
                                            cur_op,
                                            cur_k,
                                            u32::from(lhs_bits),
                                        )
                                {
                                    rewrote = true;
                                    match rw {
                                        crate::algebra::AlgebraRewrite::Const(v) => {
                                            folded_const = Some(v);
                                            break;
                                        }
                                        crate::algebra::AlgebraRewrite::BinOpConst {
                                            op: next_op,
                                            new_rhs,
                                        } => {
                                            cur_val = ValueId(crec.a);
                                            cur_op = next_op;
                                            cur_k = new_rhs;
                                        }
                                        _ => break,
                                    }
                                } else {
                                    break;
                                }
                            }
                            if let Some(v) = folded_const {
                                stats.constants_folded += 1;
                                return emit_const_scalar(out, bb, v, ty, gvn);
                            }
                            if rewrote {
                                stats.constants_folded += 1;
                                let lhs_ty = out.ty(cur_val);
                                let c_val = emit_const_scalar(out, bb, cur_k, lhs_ty, gvn);
                                let nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(cur_op),
                                    cur_val.0,
                                    c_val.0,
                                );
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                        }
                    }
                    // Engine B: Combine chained wrapping constant additions `(x + c1) + c2 -> x + (c1 + c2)`
                    // (folds `lea 1(%r), %d; inc %d` in 2x/4x unrolled loops into single `lea 2(%r), %d`!).
                    BinaryOp::Add if rc != 0 && int_bits_u64 <= 64 => {
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::Add
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let mask = if int_bits_u64 == 64 {
                                u64::MAX
                            } else {
                                (1u64 << int_bits_u64) - 1
                            };
                            let sum = c1.wrapping_add(rc) & mask;
                            stats.constants_folded += 1;
                            if sum == 0 {
                                return ValueId(lrec.a);
                            }
                            let c_val = emit_const_scalar(out, bb, sum, ty, gvn);
                            let nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Add),
                                lrec.a,
                                c_val.0,
                            );
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    // `x % 1` -> `0`
                    BinaryOp::Rem if rc == 1 => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    // Unsigned `x % 2^k` -> `x & (2^k - 1)` (eliminates hardware `divq`!)
                    BinaryOp::Rem if !rec.is_signed() && rc.is_power_of_two() => {
                        let mask_val = emit_const_scalar(out, bb, rc - 1, ty, gvn);
                        let nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::BitAnd),
                            l.0,
                            mask_val.0,
                        );
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    // Shift-chain & mask-chain combining:
                    // `(x >> a) >> b -> x >> (a + b)`, `(x << a) << b -> x << (a + b)`,
                    // `(zext_narrow(x) << a) >> b -> x << (a - b) / x >> (b - a)`,
                    // `(x & m1) & m2 -> x & (m1 & m2)`.
                    BinaryOp::Shr | BinaryOp::ShrUnchecked if !rec.is_signed() => {
                        let bits = out.scalar_int_info(ty).map_or(64, |(b, _)| b) as u64;
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let lop = decode_binop(lrec.aux);
                            if matches!(lop, BinaryOp::Shr | BinaryOp::ShrUnchecked)
                                && !lrec.is_signed()
                                && prev_c.saturating_add(rc) < bits
                            {
                                let sh_val = emit_const_scalar(out, bb, prev_c + rc, ty, gvn);
                                let nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(BinaryOp::Shr),
                                    lrec.a,
                                    sh_val.0,
                                );
                                stats.constants_folded += 1;
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                            // `(zext(narrow) << a) >> b`: safe when `narrow_bits + a <= bits`.
                            if matches!(lop, BinaryOp::Shl | BinaryOp::ShlUnchecked) {
                                let base = ValueId(lrec.a);
                                let base_fits = match out.inst(base).op {
                                    Opcode::Cast => {
                                        let src_ty = out.ty(ValueId(out.inst(base).a));
                                        out.scalar_int_info(src_ty).is_some_and(|(sb, sgn)| {
                                            !sgn && (sb as u64) + prev_c <= bits
                                        })
                                    }
                                    _ => match out.fact(base) {
                                        ValueFact::UnsignedRange { max, .. } => {
                                            prev_c < bits && max <= (u64::MAX >> (64 - bits + prev_c))
                                        }
                                        _ => false,
                                    },
                                };
                                if base_fits {
                                    stats.constants_folded += 1;
                                    if prev_c == rc {
                                        return base;
                                    } else if prev_c > rc {
                                        let sh_val =
                                            emit_const_scalar(out, bb, prev_c - rc, ty, gvn);
                                        let nrec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shl),
                                            base.0,
                                            sh_val.0,
                                        );
                                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                    } else {
                                        let sh_val =
                                            emit_const_scalar(out, bb, rc - prev_c, ty, gvn);
                                        let nrec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            base.0,
                                            sh_val.0,
                                        );
                                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                    }
                                }
                            }
                        }
                    }
                    BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                        let bits = out.scalar_int_info(ty).map_or(64, |(b, _)| b) as u64;
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Shl | BinaryOp::ShlUnchecked
                            )
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                            && prev_c.saturating_add(rc) < bits
                        {
                            let sh_val = emit_const_scalar(out, bb, prev_c + rc, ty, gvn);
                            let nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Shl),
                                lrec.a,
                                sh_val.0,
                            );
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    BinaryOp::BitAnd => {
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::BitAnd
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let mask_val = emit_const_scalar(out, bb, prev_c & rc, ty, gvn);
                            let nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::BitAnd),
                                lrec.a,
                                mask_val.0,
                            );
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    // Idiom #18: `((x >> k) & 1) == 0 / != 0` -> `(x & (1 << k)) == 0 / != 0`
                    // (for `k < 31` so `isel.rs` fuses into a single `test $(1 << k), x`!).
                    BinaryOp::Eq | BinaryOp::Ne if rc == 0 => {
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::BitAnd
                            && const_scalar_of(out, ValueId(lrec.b)) == Some(1)
                        {
                            let srec = out.inst(ValueId(lrec.a));
                            if srec.op == Opcode::BinOp
                                && !srec.is_signed()
                                && matches!(
                                    decode_binop(srec.aux),
                                    BinaryOp::Shr | BinaryOp::ShrUnchecked
                                )
                                && let Some(k) = const_scalar_of(out, ValueId(srec.b))
                                && k > 0
                                && k < 31
                            {
                                let x_val = ValueId(srec.a);
                                let x_ty = out.ty(x_val);
                                if out
                                    .scalar_int_info(x_ty)
                                    .is_some_and(|(xb, _)| k < u64::from(xb))
                                {
                                    let bit_mask = emit_const_scalar(out, bb, 1u64 << k, x_ty, gvn);
                                    let masked = emit_gvn_inst(
                                        out,
                                        bb,
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::BitAnd),
                                            x_val.0,
                                            bit_mask.0,
                                        ),
                                        x_ty,
                                        ValueFact::Unknown,
                                        gvn,
                                        stats,
                                    );
                                    let z_val = emit_const_scalar(out, bb, 0, x_ty, gvn);
                                    let cmp_rec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        masked.0,
                                        z_val.0,
                                    );
                                    stats.constants_folded += 1;
                                    return emit_gvn_inst(out, bb, cmp_rec, ty, fact, gvn, stats);
                                }
                            }
                        }
                        if op == BinaryOp::Ne && is_zero_or_one_val(out, l) {
                            stats.constants_folded += 1;
                            if out.ty(l) == ty {
                                return l;
                            }
                            let lrec = out.inst(l);
                            if lrec.op == Opcode::Cast
                                && decode_cast(lrec.aux) == CastKind::IntToInt
                                && out.ty(ValueId(lrec.a)) == ty
                            {
                                return ValueId(lrec.a);
                            }
                            let nrec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                l.0,
                                0,
                            );
                            return emit_gvn_inst(
                                out,
                                bb,
                                nrec,
                                ty,
                                ValueFact::UnsignedRange { min: 0, max: 1 },
                                gvn,
                                stats,
                            );
                        }
                    }
                    BinaryOp::Eq if rc == 1 => {
                        if is_zero_or_one_val(out, l) {
                            stats.constants_folded += 1;
                            if out.ty(l) == ty {
                                return l;
                            }
                            let lrec = out.inst(l);
                            if lrec.op == Opcode::Cast
                                && decode_cast(lrec.aux) == CastKind::IntToInt
                                && out.ty(ValueId(lrec.a)) == ty
                            {
                                return ValueId(lrec.a);
                            }
                            let nrec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                l.0,
                                0,
                            );
                            return emit_gvn_inst(
                                out,
                                bb,
                                nrec,
                                ty,
                                ValueFact::UnsignedRange { min: 0, max: 1 },
                                gvn,
                                stats,
                            );
                        }
                    }
                    _ => {}
                }
            }
            if is_int_64 && l == r {
                match op {
                    BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitOrDisjoint => {
                        stats.constants_folded += 1;
                        return l;
                    }
                    _ => {}
                }
            }
            // Engine B / Idiom #7: Unsigned range-check fusion:
            // `(x >= lo) & (x < hi)` -> `(x - lo) < (hi - lo)`
            // `(x >= lo) & (x <= hi)` -> `(x - lo) <= (hi - lo)`!
            if op == BinaryOp::BitAnd && matches!(out.types.shape(ty), TypeShape::Bool) {
                let parse_unsigned_cmp = |v: ValueId| -> Option<(ValueId, BinaryOp, u64, u32)> {
                    let r0 = out.inst(v);
                    if r0.op != Opcode::BinOp || r0.is_signed() {
                        return None;
                    }
                    let cop = decode_binop(r0.aux);
                    let a = ValueId(r0.a);
                    let b = ValueId(r0.b);
                    let (bits, false) = out.scalar_int_info(out.ty(a))? else {
                        return None;
                    };
                    if let Some(c) = const_scalar_of(out, b) {
                        Some((a, cop, c, u32::from(bits)))
                    } else if let Some(c) = const_scalar_of(out, a) {
                        let flipped = match cop {
                            BinaryOp::Lt => BinaryOp::Gt,
                            BinaryOp::Le => BinaryOp::Ge,
                            BinaryOp::Gt => BinaryOp::Lt,
                            BinaryOp::Ge => BinaryOp::Le,
                            _ => return None,
                        };
                        Some((b, flipped, c, u32::from(bits)))
                    } else {
                        None
                    }
                };
                if let (Some((x1, op1, c1, b1)), Some((x2, op2, c2, b2))) =
                    (parse_unsigned_cmp(l), parse_unsigned_cmp(r))
                    && x1 == x2
                    && b1 == b2
                {
                    let lower_upper = if op1 == BinaryOp::Ge && matches!(op2, BinaryOp::Lt | BinaryOp::Le) {
                        Some((c1, op2, c2))
                    } else if op2 == BinaryOp::Ge && matches!(op1, BinaryOp::Lt | BinaryOp::Le) {
                        Some((c2, op1, c1))
                    } else if op1 == BinaryOp::Gt && matches!(op2, BinaryOp::Lt | BinaryOp::Le) && c1 < u64::MAX {
                        Some((c1 + 1, op2, c2))
                    } else if op2 == BinaryOp::Gt && matches!(op1, BinaryOp::Lt | BinaryOp::Le) && c2 < u64::MAX {
                        Some((c2 + 1, op1, c1))
                    } else {
                        None
                    };
                    if let Some((lo, uop, hi)) = lower_upper
                        && let Some(rw) =
                            crate::algebra::simplify_unsigned_range_and(lo, uop, hi, b1)
                    {
                        stats.constants_folded += 1;
                        match rw {
                            crate::algebra::AlgebraRewrite::Const(v) => {
                                return emit_const_scalar(out, bb, v, ty, gvn);
                            }
                            crate::algebra::AlgebraRewrite::RangeSubCmp {
                                sub_const,
                                cmp_op,
                                cmp_const,
                            } => {
                                let x_ty = out.ty(x1);
                                let lo_v = emit_const_scalar(out, bb, sub_const, x_ty, gvn);
                                let diff = emit_gvn_inst(
                                    out,
                                    bb,
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::Sub),
                                        x1.0,
                                        lo_v.0,
                                    ),
                                    x_ty,
                                    ValueFact::Unknown,
                                    gvn,
                                    stats,
                                );
                                let bound_v = emit_const_scalar(out, bb, cmp_const, x_ty, gvn);
                                let cmp_rec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(cmp_op),
                                    diff.0,
                                    bound_v.0,
                                );
                                return emit_gvn_inst(out, bb, cmp_rec, ty, fact, gvn, stats);
                            }
                            _ => {}
                        }
                    }
                }
            }
            if is_int_64 && let Some(lc) = const_scalar_of(out, l) {
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::BitOr | BinaryOp::BitXor
                        if lc == 0 =>
                    {
                        stats.constants_folded += 1;
                        return r;
                    }
                    // `0 - x` -> `UnaryOp::Neg(x)` (3B `neg` vs 12B `xor + mov + sub`!)
                    BinaryOp::Sub | BinaryOp::SubUnchecked if lc == 0 => {
                        stats.constants_folded += 1;
                        let nrec = InstRec::new(
                            Opcode::UnaryOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_unop(UnaryOp::Neg),
                            r.0,
                            0,
                        );
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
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
            if is_int_64 && l == r {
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
            // Modular cancellation identities (100% sound in two's-complement integer arithmetic!):
            // `(x + y) - x -> y`, `(y + x) - x -> y`, `x - (x - y) -> y`, `(x - y) + y -> x`!
            // Directly folds `SliceLen(&buf[i..i + 32]) = (i + 32) - i -> 32`, crushing chunk BCE!
            if is_int_64 && matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked) {
                let lrec = out.inst(l);
                if lrec.op == Opcode::BinOp
                    && matches!(decode_binop(lrec.aux), BinaryOp::Add | BinaryOp::AddUnchecked)
                {
                    if ValueId(lrec.a) == r {
                        stats.constants_folded += 1;
                        return ValueId(lrec.b);
                    }
                    if ValueId(lrec.b) == r {
                        stats.constants_folded += 1;
                        return ValueId(lrec.a);
                    }
                }
                let rrec = out.inst(r);
                if rrec.op == Opcode::BinOp
                    && matches!(decode_binop(rrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                    && ValueId(rrec.a) == l
                {
                    stats.constants_folded += 1;
                    return ValueId(rrec.b);
                }
            } else if is_int_64 && matches!(op, BinaryOp::Add | BinaryOp::AddUnchecked) {
                let lrec = out.inst(l);
                if lrec.op == Opcode::BinOp
                    && matches!(decode_binop(lrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                    && ValueId(lrec.b) == r
                {
                    stats.constants_folded += 1;
                    return ValueId(lrec.a);
                }
                let rrec = out.inst(r);
                if rrec.op == Opcode::BinOp
                    && matches!(decode_binop(rrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                    && ValueId(rrec.b) == l
                {
                    stats.constants_folded += 1;
                    return ValueId(rrec.a);
                }
            }

            // Canonicalize constants to the RHS so ISel always folds immediates (`cmp $imm, %reg`,
            // `add $imm, %reg`, `and $imm, %reg`), including flipping ordered comparisons!
            let l_is_const = const_scalar_of(out, l).is_some();
            let r_is_const = const_scalar_of(out, r).is_some();
            let (final_op, ca, cb) = if l_is_const && !r_is_const {
                match op {
                    BinaryOp::Lt => (BinaryOp::Gt, r, l),
                    BinaryOp::Le => (BinaryOp::Ge, r, l),
                    BinaryOp::Gt => (BinaryOp::Lt, r, l),
                    BinaryOp::Ge => (BinaryOp::Le, r, l),
                    _ if is_commutative(op) => (op, r, l),
                    _ => (op, l, r),
                }
            } else if is_commutative(op) && !r_is_const && l.0 > r.0 {
                (op, r, l)
            } else {
                (op, l, r)
            };
            if matches!(
                final_op,
                BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            ) && let Some(b_res) = path_facts.eval_cmp(out, final_op, rec.is_signed(), ca, cb)
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, u64::from(b_res), ty, gvn);
            }
            let mut nrec = InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(final_op),
                ca.0,
                cb.0,
            );
            nrec.flags = rec.flags;
            if nrec.is_pinned() {
                out.append_inst(bb, nrec, ty, fact)
            } else {
                emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
            }
        }

        Opcode::UnaryOp => {
            let x = resolve_val(val_map, ValueId(rec.a));
            if let Some(xc) = const_scalar_of(out, x)
                && let Some(res) =
                    kfrc_cfg_ir::eval::eval_unop_typed(decode_unop(rec.aux), xc, out.types.shape(ty))
            {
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
            // Fold `Select(bool_c, 1, 0) -> bool_c` and `Select(bool_c, 0, 1) -> !bool_c`!
            // Eliminates 18B `xor+mov+cmp+mov+cmov` in favor of 7B `cmp+setcc`!
            if is_zero_or_one_val(out, c)
                && let (Some(tc), Some(ec)) = (const_scalar_of(out, t), const_scalar_of(out, e))
            {
                if tc == 1 && ec == 0 {
                    stats.constants_folded += 1;
                    if out.ty(c) == ty {
                        return c;
                    }
                    let nrec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                        c.0,
                        0,
                    );
                    return emit_gvn_inst(out, bb, nrec, ty, ValueFact::UnsignedRange { min: 0, max: 1 }, gvn, stats);
                }
                if tc == 0 && ec == 1 {
                    let crec = out.inst(c);
                    if crec.op == Opcode::BinOp
                        && let Some(inv_op) = match decode_binop(crec.aux) {
                            BinaryOp::Eq => Some(BinaryOp::Ne),
                            BinaryOp::Ne => Some(BinaryOp::Eq),
                            BinaryOp::Lt => Some(BinaryOp::Ge),
                            BinaryOp::Le => Some(BinaryOp::Gt),
                            BinaryOp::Gt => Some(BinaryOp::Le),
                            BinaryOp::Ge => Some(BinaryOp::Lt),
                            _ => None,
                        }
                    {
                        let bool_ty = out.types.intern(
                            kfrc_body::TypeShape::Bool,
                            Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                        );
                        let mut inv = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(inv_op),
                            crec.a,
                            crec.b,
                        );
                        if crec.is_signed() {
                            inv.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                        }
                        let inv_v = emit_gvn_inst(
                            out,
                            bb,
                            inv,
                            bool_ty,
                            ValueFact::UnsignedRange { min: 0, max: 1 },
                            gvn,
                            stats,
                        );
                        stats.constants_folded += 1;
                        if bool_ty == ty {
                            return inv_v;
                        }
                        let nrec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            inv_v.0,
                            0,
                        );
                        return emit_gvn_inst(
                            out,
                            bb,
                            nrec,
                            ty,
                            ValueFact::UnsignedRange { min: 0, max: 1 },
                            gvn,
                            stats,
                        );
                    }
                }
            }
            let nrec = InstRec::new(Opcode::Select, AliasDomain::NONE, c.0, t.0, e.0);
            emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
        }

        // --- Alias-Domain Memory Forwarding & Clobbering ---
        Opcode::Load => {
            let addr = resolve_val(val_map, ValueId(rec.a));
            if let Some(folded) = try_fold_rodata_load(out, bb, addr, rec.aux, ty, gvn, stats) {
                return folded;
            }
            let (norm_base, norm_off) = normalize_mem_base_off(out, addr, rec.aux);
            let key = MemLocKey {
                base: norm_base,
                offset: norm_off,
                ty: ty.0,
            };
            if let Some(cached) = mem_cache.get(&key) {
                stats.loads_forwarded += 1;
                return cached.val;
            }
            // Sub-word & width-combining load forwarding (little-endian x86-64):
            // 1) Extract narrow scalar (`1/2/4`B) from wider cached constant OR non-constant scalar
            //    store at the same normalized base (with zero-cost unpacking of `lo32 | (hi32 << 32)`!).
            // 2) Combine two contiguous cached 4-byte scalar stores into an 8-byte load
            //    (`zext(lo32) | (zext(hi32) << 32)`), eliminating 20-cycle STLF stalls on `[u32; 4]`
            //    copies (e.g. `adler2::U32X4`)!
            if let Some((bits, is_signed)) = out.scalar_int_info(ty)
                && bits <= 64
            {
                let load_bytes = bits.div_ceil(8) as u32;
                let mut found_const: Option<u64> = None;
                let mut found_same_size: Option<ValueId> = None;
                let mut found_wider: Option<(ValueId, u32)> = None;
                for (ckey, cached) in mem_cache.iter() {
                    if ckey.base == norm_base && ckey.offset <= norm_off {
                        let c_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty));
                        if ckey.offset == norm_off
                            && c_bytes == load_bytes
                            && c_bytes <= 4
                            && (out
                                .scalar_int_info(out.ty(cached.val))
                                .is_some_and(|(cb, _)| cb == bits)
                                || (c_bytes == 1
                                    && out.types.enums.contains_key(&out.ty(cached.val))
                                    && !matches!(
                                        out.inst(cached.val).op,
                                        Opcode::MakeAggregate | Opcode::MakeVariant
                                    )))
                        {
                            if let Some(cval) = const_scalar_of(out, cached.val) {
                                let mask = if bits == 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << bits) - 1
                                };
                                found_const = Some(cval & mask);
                                break;
                            } else if found_same_size.is_none() {
                                found_same_size = Some(cached.val);
                            }
                        } else if c_bytes > load_bytes
                            && c_bytes <= 8
                            && norm_off.saturating_add(load_bytes)
                                <= ckey.offset.saturating_add(c_bytes)
                        {
                            let shift = (norm_off - ckey.offset) * 8;
                            if let Some(cval) = const_scalar_of(out, cached.val) {
                                let mask = if bits == 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << bits) - 1
                                };
                                found_const = Some((cval >> shift) & mask);
                                break;
                            } else if found_wider.is_none()
                                && out
                                    .scalar_int_info(out.ty(cached.val))
                                    .is_some_and(|(cb, _)| cb <= 64)
                            {
                                found_wider = Some((cached.val, shift));
                            }
                        }
                    }
                }
                if let Some(val) = found_const {
                    stats.loads_forwarded += 1;
                    stats.constants_folded += 1;
                    return emit_const_scalar(out, bb, val, ty, gvn);
                }
                if let Some(sval) = found_same_size {
                    stats.loads_forwarded += 1;
                    let cast_rec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                        sval.0,
                        0,
                    );
                    return emit_gvn_inst(out, bb, cast_rec, ty, ValueFact::Unknown, gvn, stats);
                }
                if let Some((wval, shift)) = found_wider {
                    // Zero-cost direct unpack of our own `BitOr(zext(lo32), Shl(zext(hi32), 32))`!
                    if load_bytes == 4 && (shift == 0 || shift == 32) {
                        let wrec = out.inst(wval);
                        if wrec.op == Opcode::BinOp
                            && matches!(
                                decode_binop(wrec.aux),
                                BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                            )
                        {
                            let a_id = ValueId(wrec.a);
                            let b_id = ValueId(wrec.b);
                            let unpack_u32 = |v: ValueId| -> Option<ValueId> {
                                let r = out.inst(v);
                                if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt {
                                    let inner = ValueId(r.a);
                                    if out.scalar_int_info(out.ty(inner)) == Some((32, false)) {
                                        return Some(inner);
                                    }
                                }
                                None
                            };
                            let unpack_hi32 = |v: ValueId| -> Option<ValueId> {
                                let r = out.inst(v);
                                if r.op == Opcode::BinOp
                                    && decode_binop(r.aux) == BinaryOp::Shl
                                    && const_scalar_of(out, ValueId(r.b)) == Some(32)
                                {
                                    return unpack_u32(ValueId(r.a));
                                }
                                None
                            };
                            if let (Some(lo32), Some(hi32)) = (unpack_u32(a_id), unpack_hi32(b_id)) {
                                let picked = if shift == 0 { lo32 } else { hi32 };
                                stats.loads_forwarded += 1;
                                if out.ty(picked) == ty {
                                    return picked;
                                }
                                let mut crec = InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                    picked.0,
                                    0,
                                );
                                if is_signed {
                                    crec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                                }
                                return emit_gvn_inst(out, bb, crec, ty, fact, gvn, stats);
                            }
                        }
                    }
                    // General sub-word shift+truncate in registers (`(wval >> shift) as ty`).
                    let shifted = if shift == 0 {
                        wval
                    } else {
                        let u64_ty = out.types.intern(
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W64,
                                signed: false,
                            },
                            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                        );
                        let src_u64 = if out.scalar_int_info(out.ty(wval)) == Some((64, false)) {
                            wval
                        } else {
                            let zrec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                wval.0,
                                0,
                            );
                            emit_gvn_inst(out, bb, zrec, u64_ty, ValueFact::Unknown, gvn, stats)
                        };
                        let sh_c = emit_const_scalar(out, bb, u64::from(shift), u64_ty, gvn);
                        let srec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Shr),
                            src_u64.0,
                            sh_c.0,
                        );
                        emit_gvn_inst(out, bb, srec, u64_ty, ValueFact::Unknown, gvn, stats)
                    };
                    let mut crec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                        shifted.0,
                        0,
                    );
                    if is_signed {
                        crec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                    }
                    stats.loads_forwarded += 1;
                    return emit_gvn_inst(out, bb, crec, ty, fact, gvn, stats);
                }
                // Width-combining 8B load from two contiguous cached 4B scalar stores!
                if load_bytes == 8 {
                    let mut lo4: Option<ValueId> = None;
                    let mut hi4: Option<ValueId> = None;
                    for (ckey, cached) in mem_cache.iter() {
                        if ckey.base == norm_base
                            && kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty)) == 4
                            && out
                                .scalar_int_info(out.ty(cached.val))
                                .is_some_and(|(cb, _)| cb == 32)
                        {
                            if ckey.offset == norm_off {
                                lo4 = Some(cached.val);
                            } else if ckey.offset == norm_off.saturating_add(4) {
                                hi4 = Some(cached.val);
                            }
                        }
                    }
                    if let (Some(l4), Some(h4)) = (lo4, hi4) {
                        let u32_ty = out.types.intern(
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W32,
                                signed: false,
                            },
                            Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
                        );
                        let u64_ty = out.types.intern(
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W64,
                                signed: false,
                            },
                            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                        );
                        let lu32 = if out.scalar_int_info(out.ty(l4)) == Some((32, false)) {
                            l4
                        } else {
                            let r = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                l4.0,
                                0,
                            );
                            emit_gvn_inst(out, bb, r, u32_ty, ValueFact::Unknown, gvn, stats)
                        };
                        let hu32 = if out.scalar_int_info(out.ty(h4)) == Some((32, false)) {
                            h4
                        } else {
                            let r = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                h4.0,
                                0,
                            );
                            emit_gvn_inst(out, bb, r, u32_ty, ValueFact::Unknown, gvn, stats)
                        };
                        let lo64 = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                lu32.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                            gvn,
                            stats,
                        );
                        let hi64 = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                hu32.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                            gvn,
                            stats,
                        );
                        let c32 = emit_const_scalar(out, bb, 32, u64_ty, gvn);
                        let hi_sh = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Shl),
                                hi64.0,
                                c32.0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                            gvn,
                            stats,
                        );
                        let combined = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::BitOr),
                                lo64.0,
                                hi_sh.0,
                            ),
                            ty,
                            fact,
                            gvn,
                            stats,
                        );
                        stats.loads_forwarded += 1;
                        return combined;
                    }
                }
            }
            let addr_dom = out.inst(addr).alias;
            let reader_dom = if rec.alias.is_none() || addr_dom == AliasDomain::SHARED_UNKNOWN {
                AliasDomain::SHARED_UNKNOWN
            } else {
                rec.alias
            };
            let load_fact = if fact != ValueFact::Unknown {
                fact
            } else {
                type_value_fact(out, ty)
            };
            let nrec = InstRec::new(Opcode::Load, reader_dom, rec.aux, addr.0, 0);
            let loaded = out.append_inst(bb, nrec, ty, load_fact);
            mem_cache.insert(
                key,
                CachedMemVal {
                    val: loaded,
                    domain: reader_dom,
                },
            );
            loaded
        }

        Opcode::Store => {
            let addr = resolve_val(val_map, ValueId(rec.a));
            let val = resolve_val(val_map, ValueId(rec.b));
            // Storing a pointer value into memory escapes its pointed-to domain!
            cur_escape.mark_escaped(out.inst(val).alias);
            let addr_dom = out.inst(addr).alias;
            let writer_dom = if rec.alias.is_none() || addr_dom == AliasDomain::SHARED_UNKNOWN {
                AliasDomain::SHARED_UNKNOWN
            } else {
                rec.alias
            };
            let (norm_base, norm_off) = normalize_mem_base_off(out, addr, rec.aux);
            let w_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, out.ty(val));
            // O(1) per-entry invalidation using static Rust alias domains + flow-sensitive escape,
            // preserving provably disjoint field offsets on the exact same base pointer!
            mem_cache.retain(|ckey, cached| {
                if ckey.base == norm_base && w_bytes > 0 {
                    let c_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty));
                    if c_bytes > 0 {
                        let w_start = u64::from(norm_off);
                        let w_end = w_start + u64::from(w_bytes);
                        let c_start = u64::from(ckey.offset);
                        let c_end = c_start + u64::from(c_bytes);
                        return w_end <= c_start || c_end <= w_start;
                    }
                }
                !write_may_clobber_read(writer_dom, cached.domain, *cur_escape)
                    && (addr_dom.is_none()
                        || addr_dom == writer_dom
                        || !write_may_clobber_read(addr_dom, cached.domain, *cur_escape))
            });
            let key = MemLocKey {
                base: norm_base,
                offset: norm_off,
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
            cur_escape.mark_escaped(out.inst(ptr).alias);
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

        Opcode::Simd128 => {
            let mut mapped: Vec<u32> = input
                .extra_slice(rec.a, rec.b)
                .iter()
                .map(|&raw| resolve_val(val_map, ValueId(raw)).0)
                .collect();
            let sop = kfrc_cfg_ir::ir::decode_simd128(rec.aux);
            // Algebraic fold: `Bitmask8(CmpLtS8(x, 0))` / `Bitmask8(CmpGtS8(0, x))` -> `Bitmask8(x)`!
            // Both produce 0xFF iff bit 7 (MSB) of each byte lane is set, which is literally what
            // `pmovmskb` (`Bitmask8`) already extracts directly!
            if sop == kfrc_body::Simd128Op::Bitmask8 && mapped.len() == 1 {
                let mut cur = ValueId(mapped[0]);
                for _ in 0..4 {
                    let cr = out.inst(cur);
                    if cr.op == Opcode::Copy
                        || (cr.op == Opcode::Cast
                            && matches!(
                                decode_cast(cr.aux),
                                CastKind::Transmute | CastKind::PtrToPtr
                            ))
                    {
                        cur = ValueId(cr.a);
                    } else {
                        break;
                    }
                }
                let is_zero_vec = |out: &Function, mut v: ValueId| -> bool {
                    for _ in 0..4 {
                        let vr = out.inst(v);
                        match vr.op {
                            Opcode::Copy => v = ValueId(vr.a),
                            Opcode::Cast
                                if matches!(
                                    decode_cast(vr.aux),
                                    CastKind::Transmute | CastKind::PtrToPtr
                                ) =>
                            {
                                v = ValueId(vr.a);
                            }
                            Opcode::Const => {
                                return matches!(
                                    out.consts.get(vr.aux as usize),
                                    Some(ConstData::Scalar(0))
                                );
                            }
                            Opcode::PackWords => {
                                return const_scalar_of(out, ValueId(vr.a)) == Some(0)
                                    && const_scalar_of(out, ValueId(vr.b)) == Some(0);
                            }
                            Opcode::Simd128 => {
                                let inner = kfrc_cfg_ir::ir::decode_simd128(vr.aux);
                                if inner.splat_bits().is_some() {
                                    let ops = out.extra_slice(vr.a, vr.b);
                                    return ops
                                        .first()
                                        .is_some_and(|&r| const_scalar_of(out, ValueId(r)) == Some(0));
                                }
                                return false;
                            }
                            _ => return false,
                        }
                    }
                    false
                };
                let cr = out.inst(cur);
                if cr.op == Opcode::Simd128 {
                    let inner_op = kfrc_cfg_ir::ir::decode_simd128(cr.aux);
                    let cops = out.extra_slice(cr.a, cr.b);
                    if cops.len() == 2 {
                        if inner_op == kfrc_body::Simd128Op::CmpLtS8
                            && is_zero_vec(out, ValueId(cops[1]))
                        {
                            mapped[0] = cops[0];
                            stats.constants_folded += 1;
                        } else if inner_op == kfrc_body::Simd128Op::CmpGtS8
                            && is_zero_vec(out, ValueId(cops[0]))
                        {
                            mapped[0] = cops[1];
                            stats.constants_folded += 1;
                        }
                    }
                }
            }
            let out_fact = match sop {
                kfrc_body::Simd128Op::Bitmask8 => ValueFact::UnsignedRange { min: 0, max: 0xFFFF },
                kfrc_body::Simd128Op::Bitmask16 => ValueFact::UnsignedRange { min: 0, max: 0xFF },
                kfrc_body::Simd128Op::Bitmask32 => ValueFact::UnsignedRange { min: 0, max: 0xF },
                kfrc_body::Simd128Op::Bitmask64 => ValueFact::UnsignedRange { min: 0, max: 0x3 },
                _ => fact,
            };
            let (start, len) = out.push_extra(&mapped);
            out.append_inst(
                bb,
                InstRec::new(Opcode::Simd128, AliasDomain::NONE, rec.aux, start, len),
                ty,
                out_fact,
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
                    if callee.atomic_kind.is_none()
                        && mapped.len() == 3
                        && matches!(callee.symbol.as_str(), "memcpy" | "memmove" | "memset")
                        && let Some(inlined_v) = try_inline_mem_intrinsic_call(
                            out,
                            bb,
                            &callee.symbol,
                            ValueId(mapped[0]),
                            ValueId(mapped[1]),
                            ValueId(mapped[2]),
                            ty,
                            gvn,
                            mem_cache,
                            *cur_escape,
                            stats,
                        )
                    {
                        return inlined_v;
                    }
                    let summary = if callee.atomic_kind.is_none() {
                        callees.get_summary(&callee.symbol)
                    } else {
                        None
                    };
                    if let Some(s) = summary {
                        // Stage 3 ③ (Blueprint §4.1 ③ / ④): Interprocedural pure constant-return,
                        // identity passthrough, and parameter-relation `FastExitRule` call elision!
                        if s.is_pure
                            && let ValueFact::Const(c) = s.return_fact
                            && out.scalar_int_info(ty).is_some()
                        {
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, c, ty, gvn);
                        }
                        if let Some(pp) = s.passthrough_param
                            && let Some(&arg_raw) = mapped.get(pp as usize)
                            && out.ty(ValueId(arg_raw)) == ty
                        {
                            stats.constants_folded += 1;
                            return ValueId(arg_raw);
                        }
                        if let Some(rule) = s.fast_exit
                            && out.scalar_int_info(ty).is_some()
                            && eval_fast_exit_proven(out, &mapped, rule)
                        {
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, rule.ret_val, ty, gvn);
                        }
                    }
                    let nocapture_mask = summary.map_or(0, |s| s.nocapture_mask);
                    let no_write = summary.is_some_and(|s| s.no_write);
                    let mut arg_domains: Vec<AliasDomain> = Vec::new();
                    for (ai, &arg_raw) in mapped.iter().enumerate() {
                        let dom = out.value_ptr_alias(ValueId(arg_raw));
                        if !dom.is_none() {
                            arg_domains.push(dom);
                        }
                        if ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0 {
                            cur_escape.mark_escaped(dom);
                        }
                    }
                    nrec.aux = out.add_callee(callee).0;
                    // Non-atomic `no_write` callees cannot modify any caller-visible memory,
                    // keeping `mem_cache` completely alive across pure/readonly helper calls!
                    // Writing callees clobber `SharedUnknown` PLUS any pointer domain passed as an arg
                    // (even if that argument is `nocapture`, the callee may still write through it!).
                    if !no_write {
                        mem_cache.retain(|_, cached| {
                            if write_may_clobber_read(
                                AliasDomain::SHARED_UNKNOWN,
                                cached.domain,
                                *cur_escape,
                            ) {
                                return false;
                            }
                            !arg_domains.iter().any(|&w| {
                                write_may_clobber_read(w, cached.domain, *cur_escape)
                            })
                        });
                    }
                } else if rec.op == Opcode::CallIndirect {
                    // Lightweight devirtualization (`devirt`): if the indirect callee pointer
                    // resolved to a known static `SymbolAddr(sym)` (e.g., `hashbrown` key-equality
                    // closure or trait helper after inlining), rewrite to a direct `Opcode::Call`
                    // so the next round can inline and apply `fnattr`!
                    if let Some(&fn_ptr_raw) = mapped.first()
                        && let Some(sym_name) = resolve_static_callee_symbol(out, ValueId(fn_ptr_raw))
                    {
                        let call_args: Vec<u32> = mapped[1..].to_vec();
                        let abi = out.indirect_abis[rec.aux as usize].clone();
                        let cid = out.add_callee(kfrc_cfg_ir::ir::CalleeDecl {
                            symbol: sym_name.clone(),
                            abi,
                            calling_conv: kfrc_cfg_ir::ir::CallingConv::SysV,
                            atomic_kind: None,
                        });
                        let (cstart, clen) = out.push_extra(&call_args);
                        let summary = callees.get_summary(&sym_name);
                        let nocapture_mask = summary.map_or(0, |s| s.nocapture_mask);
                        let no_write = summary.is_some_and(|s| s.no_write);
                        let mut arg_domains: Vec<AliasDomain> = Vec::new();
                        for (ai, &arg_raw) in call_args.iter().enumerate() {
                            let dom = out.value_ptr_alias(ValueId(arg_raw));
                            if !dom.is_none() {
                                arg_domains.push(dom);
                            }
                            if ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0 {
                                cur_escape.mark_escaped(dom);
                            }
                        }
                        if !no_write {
                            mem_cache.retain(|_, cached| {
                                if write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    cached.domain,
                                    *cur_escape,
                                ) {
                                    return false;
                                }
                                !arg_domains.iter().any(|&w| {
                                    write_may_clobber_read(w, cached.domain, *cur_escape)
                                })
                            });
                        }
                        stats.calls_devirtualized += 1;
                        return out.append_inst(
                            bb,
                            InstRec::new(Opcode::Call, rec.alias, cid.0, cstart, clen),
                            ty,
                            fact,
                        );
                    }
                    for &arg_raw in &mapped {
                        cur_escape.mark_escaped(out.value_ptr_alias(ValueId(arg_raw)));
                    }
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(
                            AliasDomain::SHARED_UNKNOWN,
                            cached.domain,
                            *cur_escape,
                        )
                    });
                } else if rec.op == Opcode::CopyBytes {
                    let dst_dom = mapped
                        .first()
                        .map(|&r| out.inst(ValueId(r)).alias)
                        .unwrap_or(AliasDomain::NONE);
                    let unescaped_local_dst =
                        dst_dom.is_local() && !dst_dom.is_escaped(*cur_escape);
                    let w_dom = if unescaped_local_dst {
                        dst_dom
                    } else if rec.alias.is_none() {
                        AliasDomain::SHARED_UNKNOWN
                    } else {
                        rec.alias
                    };
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(w_dom, cached.domain, *cur_escape)
                            && (dst_dom.is_none()
                                || !write_may_clobber_read(dst_dom, cached.domain, *cur_escape))
                            && (unescaped_local_dst
                                || !write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    cached.domain,
                                    *cur_escape,
                                ))
                    });
                } else if rec.op == Opcode::SimdWide {
                    let (_, sop) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
                    if !sop.is_bitmask() {
                        let dst_dom = mapped
                            .first()
                            .map(|&r| out.inst(ValueId(r)).alias)
                            .unwrap_or(AliasDomain::NONE);
                        let w_dom = if rec.alias.is_none() {
                            AliasDomain::SHARED_UNKNOWN
                        } else {
                            rec.alias
                        };
                        mem_cache.retain(|_, cached| {
                            !write_may_clobber_read(w_dom, cached.domain, *cur_escape)
                                && (dst_dom.is_none()
                                    || !write_may_clobber_read(
                                        dst_dom,
                                        cached.domain,
                                        *cur_escape,
                                    ))
                        });
                    }
                }
                let out_fact = if rec.op == Opcode::MakeVariant {
                    ValueFact::KnownVariant(rec.aux)
                } else if rec.op == Opcode::Call && fact == ValueFact::Unknown {
                    let csym = &out.callees[nrec.aux as usize].symbol;
                    callees
                        .get_summary(csym)
                        .map_or(fact, |s| s.return_fact)
                } else {
                    fact
                };
                out.append_inst(bb, nrec, ty, out_fact)
            } else {
                match rec.op {
                    Opcode::FieldAddr => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        if rec.aux == 0 {
                            stats.constants_folded += 1;
                            return base;
                        }
                        nrec.a = base.0;
                    }
                    Opcode::IndexAddr => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        let idx = resolve_val(val_map, ValueId(rec.b));
                        let stride = rec.aux;
                        if let Some(k) = const_scalar_of(out, idx) {
                            if k == 0 || stride == 0 {
                                stats.constants_folded += 1;
                                return base;
                            }
                            if let Some(byte_off) = k.checked_mul(u64::from(stride))
                                && let Ok(off_u32) = u32::try_from(byte_off)
                            {
                                stats.constants_folded += 1;
                                let fa = InstRec::new(
                                    Opcode::FieldAddr,
                                    rec.alias,
                                    off_u32,
                                    base.0,
                                    0,
                                );
                                return emit_gvn_inst(out, bb, fa, ty, fact, gvn, stats);
                            }
                        }
                        nrec.a = base.0;
                        nrec.b = idx.0;
                    }
                    Opcode::ExtractWord => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        let mut cur = base;
                        for _ in 0..6 {
                            let crec = out.inst(cur);
                            if crec.op == Opcode::Copy
                                || (crec.op == Opcode::Cast
                                    && matches!(
                                        decode_cast(crec.aux),
                                        CastKind::PtrToPtr | CastKind::Transmute
                                    ))
                            {
                                cur = ValueId(crec.a);
                            } else {
                                break;
                            }
                        }
                        let crec = out.inst(cur);
                        if (crec.op == Opcode::PackWords || crec.op == Opcode::MakeSlice)
                            && rec.aux <= 1
                        {
                            stats.aggregates_folded += 1;
                            return ValueId(if rec.aux == 0 { crec.a } else { crec.b });
                        }
                        if crec.op == Opcode::MakeAggregate
                            && crec.b == 2
                            && rec.aux <= 1
                        {
                            let fs = out.extra_slice(crec.a, crec.b);
                            let f0_sz = out.types.size_align(out.ty(ValueId(fs[0]))).map(|s| s.size);
                            if f0_sz == Some(8) {
                                stats.aggregates_folded += 1;
                                return ValueId(fs[rec.aux as usize]);
                            }
                        }
                        if crec.op == Opcode::Const
                            && let ConstData::Scalar(c) = out.consts[crec.aux as usize]
                            && rec.aux <= 1
                        {
                            let w = if rec.aux == 0 {
                                c as u64
                            } else {
                                (c >> 64) as u64
                            };
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, w, ty, gvn);
                        }
                        nrec.a = cur.0;
                        if rec.aux == 0
                            && matches!(
                                out.types.shape(out.ty(base)),
                                TypeShape::Reference { .. }
                            )
                        {
                            let nn = if fact == ValueFact::Unknown {
                                ValueFact::UnsignedRange { min: 1, max: u64::MAX }
                            } else {
                                fact
                            };
                            return emit_gvn_inst(out, bb, nrec, ty, nn, gvn, stats);
                        }
                    }
                    Opcode::Opaque | Opcode::Cast | Opcode::Assume => {
                        nrec.a = resolve_val(val_map, ValueId(rec.a)).0;
                    }
                    Opcode::CheckedBinOp
                    | Opcode::UpdateField
                    | Opcode::MakeSlice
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

/// Lightweight zero-clone Dry-Run Callsite Preview (LLVM `CallAnalyzer` inspired):
/// walks only blocks of `callee` reachable under the caller's known `Const`/`KnownVariant`
/// actual arguments, returning the pruned residual cost (hot + 0.25 * cold) in < 2 us!
fn preview_const_pruned_residual_cost(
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
fn inline_callee_partial_eval(
    out: &mut Function,
    call_bb: BlockId,
    callee: &Function,
    args: &[ValueId],
    ret_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    caller_escape: &mut EscapeState,
    stats: &mut ForwardStats,
) -> Option<(BlockId, ValueId)> {
    let callee_dom = DomTree::build(callee);
    let rpo = &callee_dom.rpo;
    if rpo.is_empty() {
        return None;
    }

    let mut ty_cache: Vec<Option<TyId>> = vec![None; callee.types.table.len()];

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
    // - `Unique(u)` / `Frozen(f)` belonging to `callee.param_values[i]` -> `out.inst(args[i]).alias`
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
        let a_dom = out.inst(args[i]).alias;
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
            None => emit_const_scalar(out, call_bb, 0, ret_ty, gvn),
        };
        return Some((call_bb, ret_val));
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
                let nv = reduce_inlined_inst(
                    callee,
                    out,
                    out_bb,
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
                esc.mark_escaped(out.inst(ValueId(arg_raw)).alias);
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

fn resolve_val(map: &[ValueId], v: ValueId) -> ValueId {
    if v.is_valid() && v.index() < map.len() && map[v.index()].is_valid() {
        map[v.index()]
    } else {
        v
    }
}

fn is_zero_or_one_val(func: &Function, v: ValueId) -> bool {
    if !v.is_valid() || v.index() >= func.insts.len() {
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
    if !v.is_valid() || v.index() >= func.insts.len() {
        return None;
    }
    if let ValueFact::Const(c) = func.fact(v) {
        if func
            .types
            .size_align(func.ty(v))
            .is_some_and(|sa| sa.size > 8)
        {
            return None;
        }
        return Some(c);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let ConstData::Scalar(c) = func.consts[rec.aux as usize]
    {
        if func
            .types
            .size_align(func.ty(v))
            .is_some_and(|sa| sa.size > 8)
        {
            return None;
        }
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

/// Dominator-scoped path-sensitive facts inherited down the dominator tree and refined on
/// single-predecessor `Branch` / `Switch` edges and `Assume` instructions.
///
/// Enables sound deduplication of dominated comparisons, edge constant substitution, and
/// offset-implied bounds-check elimination (BCE) for Rust slice splits and chunked loops.
#[derive(Clone, Default)]
struct PathFacts {
    eq_const: Vec<(ValueId, u64)>,
    not_eq_const: Vec<(ValueId, u64)>,
    known_bool: Vec<(ValueId, bool)>,
    /// Canonical true comparisons `(op, is_signed, lhs, rhs)`.
    known_cmps: Vec<(BinaryOp, bool, ValueId, ValueId)>,
}

impl PathFacts {
    fn known_const_of(&self, v: ValueId) -> Option<u64> {
        self.eq_const.iter().rev().find(|&&(k, _)| k == v).map(|&(_, c)| c)
    }

    fn is_not_eq_const(&self, v: ValueId, c: u64) -> bool {
        self.not_eq_const.iter().any(|&(k, val)| k == v && val == c)
    }

    fn known_bool_of(&self, v: ValueId) -> Option<bool> {
        self.known_bool.iter().rev().find(|&&(k, _)| k == v).map(|&(_, b)| b)
    }

    fn subst_const(
        &self,
        out: &mut Function,
        bb: BlockId,
        v: ValueId,
        gvn: &mut HashMap<GvnKey, ValueId>,
    ) -> ValueId {
        if let Some(c) = self.known_const_of(v) {
            let ty = out.ty(v);
            if out.scalar_int_info(ty).is_some() {
                return emit_const_scalar(out, bb, c, ty, gvn);
            }
        }
        v
    }

    fn record_const(&mut self, v: ValueId, c: u64) {
        if self.eq_const.len() < 32 && !self.eq_const.iter().any(|&(k, _)| k == v) {
            self.eq_const.push((v, c));
        }
    }

    fn record_not_const(&mut self, v: ValueId, c: u64) {
        if self.not_eq_const.len() < 32
            && !self.not_eq_const.iter().any(|&(k, val)| k == v && val == c)
        {
            self.not_eq_const.push((v, c));
        }
    }

    fn record_true(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, true));
        }
        let rec = out.inst(cond);
        if rec.op == Opcode::BinOp {
            let op = decode_binop(rec.aux);
            let a = ValueId(rec.a);
            let b = ValueId(rec.b);
            let signed = rec.is_signed();
            if matches!(
                op,
                BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            ) {
                if op == BinaryOp::Eq {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_const(b, c);
                    }
                } else if op == BinaryOp::Ne {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_not_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_not_const(b, c);
                    }
                }
                if self.known_cmps.len() < 32 {
                    self.known_cmps.push((op, signed, a, b));
                }
            }
        }
    }

    fn record_false(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, false));
        }
        let rec = out.inst(cond);
        if rec.op == Opcode::BinOp {
            let op = decode_binop(rec.aux);
            let a = ValueId(rec.a);
            let b = ValueId(rec.b);
            let signed = rec.is_signed();
            if let Some(neg_op) = invert_cmp_op(op) {
                if neg_op == BinaryOp::Eq {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_const(b, c);
                    }
                } else if neg_op == BinaryOp::Ne {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_not_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_not_const(b, c);
                    }
                }
                if self.known_cmps.len() < 32 {
                    self.known_cmps.push((neg_op, signed, a, b));
                }
            }
        }
    }

    fn proves_u_ge_const(&self, out: &Function, v: ValueId, k: u64) -> bool {
        if k == 0 {
            return true;
        }
        if k == 1 && self.is_not_eq_const(v, 0) {
            return true;
        }
        if let Some(c) = const_scalar_of(out, v) {
            return c >= k;
        }
        if let ValueFact::UnsignedRange { min, .. } = out.fact(v)
            && min >= k
        {
            return true;
        }
        for &(kop, ks, ka, kb) in &self.known_cmps {
            if ks {
                continue;
            }
            if ka == v && let Some(c) = const_scalar_of(out, kb) {
                match kop {
                    BinaryOp::Ge if c >= k => return true,
                    BinaryOp::Gt if c.saturating_add(1) >= k => return true,
                    BinaryOp::Eq if c >= k => return true,
                    BinaryOp::Ne if c == 0 && k == 1 => return true,
                    _ => {}
                }
            }
            if kb == v && let Some(c) = const_scalar_of(out, ka) {
                match kop {
                    BinaryOp::Le if c >= k => return true,
                    BinaryOp::Lt if c.saturating_add(1) >= k => return true,
                    BinaryOp::Eq if c >= k => return true,
                    BinaryOp::Ne if c == 0 && k == 1 => return true,
                    _ => {}
                }
            }
        }
        false
    }

    fn max_u_of(&self, out: &Function, v: ValueId, depth: u8) -> Option<u64> {
        if let Some(c) = const_scalar_of(out, v) {
            return Some(c);
        }
        let mut best = match out.fact(v) {
            ValueFact::Const(c) => Some(c),
            ValueFact::UnsignedRange { max, .. } => Some(max),
            _ => None,
        };
        if let Some((bits, false)) = out.scalar_int_info(out.ty(v))
            && bits < 64
        {
            let type_max = (1u64 << bits) - 1;
            best = Some(best.map_or(type_max, |b| b.min(type_max)));
        }
        for &(kop, ks, ka, kb) in &self.known_cmps {
            if ks {
                continue;
            }
            if ka == v && let Some(c) = const_scalar_of(out, kb) {
                let bound = match kop {
                    BinaryOp::Lt => c.checked_sub(1),
                    BinaryOp::Le | BinaryOp::Eq => Some(c),
                    _ => None,
                };
                if let Some(b) = bound {
                    best = Some(best.map_or(b, |prev| prev.min(b)));
                }
            } else if kb == v && let Some(c) = const_scalar_of(out, ka) {
                let bound = match kop {
                    BinaryOp::Gt => c.checked_sub(1),
                    BinaryOp::Ge | BinaryOp::Eq => Some(c),
                    _ => None,
                };
                if let Some(b) = bound {
                    best = Some(best.map_or(b, |prev| prev.min(b)));
                }
            }
        }
        if depth > 0 {
            let rec = out.inst(v);
            match rec.op {
                Opcode::BinOp => {
                    let op = decode_binop(rec.aux);
                    if op == BinaryOp::Shr && !rec.is_signed()
                        && let Some(sh) = const_scalar_of(out, ValueId(rec.b))
                        && sh < 64
                        && let Some(am) = self.max_u_of(out, ValueId(rec.a), depth - 1)
                    {
                        let shifted = am >> (sh as u32);
                        best = Some(best.map_or(shifted, |prev| prev.min(shifted)));
                    } else if op == BinaryOp::Rem && !rec.is_signed()
                        && let Some(k) = const_scalar_of(out, ValueId(rec.b))
                        && k > 0
                    {
                        let rmax = k - 1;
                        best = Some(best.map_or(rmax, |prev| prev.min(rmax)));
                    } else if op == BinaryOp::BitAnd {
                        if let Some(m) = const_scalar_of(out, ValueId(rec.b)) {
                            let am = self
                                .max_u_of(out, ValueId(rec.a), depth - 1)
                                .unwrap_or(u64::MAX);
                            let b = am.min(m);
                            best = Some(best.map_or(b, |prev| prev.min(b)));
                        } else if let Some(m) = const_scalar_of(out, ValueId(rec.a)) {
                            let bm = self
                                .max_u_of(out, ValueId(rec.b), depth - 1)
                                .unwrap_or(u64::MAX);
                            let b = bm.min(m);
                            best = Some(best.map_or(b, |prev| prev.min(b)));
                        }
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                    let src = ValueId(rec.a);
                    if let (Some((sb, false)), Some((db, false))) = (
                        out.scalar_int_info(out.ty(src)),
                        out.scalar_int_info(out.ty(v)),
                    ) && sb <= db
                        && let Some(sm) = self.max_u_of(out, src, depth - 1)
                    {
                        best = Some(best.map_or(sm, |prev| prev.min(sm)));
                    }
                }
                Opcode::Copy => {
                    if let Some(sm) = self.max_u_of(out, ValueId(rec.a), depth - 1) {
                        best = Some(best.map_or(sm, |prev| prev.min(sm)));
                    }
                }
                _ => {}
            }
        }
        best
    }

    fn eval_cmp(
        &self,
        out: &Function,
        op: BinaryOp,
        is_signed: bool,
        a: ValueId,
        b: ValueId,
    ) -> Option<bool> {
        let a_const = const_scalar_of(out, a);
        let b_const = const_scalar_of(out, b);

        // 0. Direct `not_eq_const` checks (from `Branch(x != K)` and `Switch` `otherwise` edges!):
        //    proves `x == K -> false`, `x != K -> true`, and unsigned `x != 0 => x >= 1`!
        if !self.not_eq_const.is_empty() {
            if let Some(d) = b_const {
                if self.is_not_eq_const(a, d) {
                    if let Some(res) = cmp_implies(BinaryOp::Ne, op) {
                        return Some(res);
                    }
                }
                if !is_signed && self.is_not_eq_const(a, 0) {
                    if d == 1 && let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                        return Some(res);
                    }
                    if d == 0 && let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                        return Some(res);
                    }
                }
            } else if let Some(d) = a_const {
                let swapped = swap_cmp_op(op);
                if self.is_not_eq_const(b, d) {
                    if let Some(res) = cmp_implies(BinaryOp::Ne, swapped) {
                        return Some(res);
                    }
                }
                if !is_signed && self.is_not_eq_const(b, 0) {
                    if d == 1 && let Some(res) = cmp_implies(BinaryOp::Ge, swapped) {
                        return Some(res);
                    }
                    if d == 0 && let Some(res) = cmp_implies(BinaryOp::Gt, swapped) {
                        return Some(res);
                    }
                }
            }
        }

        // 0.5. Unsigned upper-bound propagation through `Shr`, `BitAnd`, `Cast(IntToInt)`
        //      (e.g. `b <= 0x7f` => `(b as usize) >> 5 <= 3 < 4` -> eliminates array BCE!).
        if !is_signed {
            if let Some(d) = b_const
                && let Some(a_max) = self.max_u_of(out, a, 3)
            {
                if a_max < d {
                    if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                        return Some(res);
                    }
                } else if a_max == d {
                    if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                        return Some(res);
                    }
                }
            } else if let Some(d) = a_const
                && let Some(b_max) = self.max_u_of(out, b, 3)
            {
                let swapped = swap_cmp_op(op);
                if b_max < d {
                    if let Some(res) = cmp_implies(BinaryOp::Lt, swapped) {
                        return Some(res);
                    }
                } else if b_max == d {
                    if let Some(res) = cmp_implies(BinaryOp::Le, swapped) {
                        return Some(res);
                    }
                }
            }
        }

        if self.known_cmps.is_empty() {
            return None;
        }

        // 1. Direct & swapped comparison implication + constant bound tightening.
        for &(kop, ks, ka, kb) in &self.known_cmps {
            if ks != is_signed {
                continue;
            }
            if ka == a && kb == b {
                if let Some(res) = cmp_implies(kop, op) {
                    return Some(res);
                }
            } else if ka == b && kb == a {
                if let Some(res) = cmp_implies(swap_cmp_op(kop), op) {
                    return Some(res);
                }
            } else if !is_signed && ka == a && let (Some(c), Some(d)) = (const_scalar_of(out, kb), b_const) {
                if let Some(res) = unsigned_const_bound_implies(kop, c, op, d) {
                    return Some(res);
                }
            } else if !is_signed && kb == a && let (Some(c), Some(d)) = (const_scalar_of(out, ka), b_const) {
                if let Some(res) = unsigned_const_bound_implies(swap_cmp_op(kop), c, op, d) {
                    return Some(res);
                }
            }
        }

        // 2. Unsigned 64-bit Offset-Implied BCE (slice splits & chunked buffer windows)!
        if !is_signed && out.scalar_int_info(out.ty(a)) == Some((64, false)) {
            let (a_base, a_off) = split_add_const(out, a);
            let (b_base, b_off) = split_add_const(out, b);

            for &(kop, ks, ka, kb) in &self.known_cmps {
                if ks {
                    continue;
                }
                // Normalize `kop` so we test `lo_v < hi_v` or `lo_v <= hi_v`.
                let (norm_op, lo_v, hi_v) = match kop {
                    BinaryOp::Lt | BinaryOp::Le => (kop, ka, kb),
                    BinaryOp::Gt => (BinaryOp::Lt, kb, ka),
                    BinaryOp::Ge => (BinaryOp::Le, kb, ka),
                    _ => continue,
                };

                // Case A: Known `i < len` => `i + 1 <= len` (no overflow since `i < len <= u64::MAX`)
                // and `i + 1 > i`! Eliminates redundant slice-split checks (`&s[..i]`, `&s[i..i+1]`, `&s[i+1..]`).
                if norm_op == BinaryOp::Lt {
                    if a_base == lo_v && a_off == 1 && b == hi_v {
                        if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                            return Some(res);
                        }
                    } else if b_base == lo_v && b_off == 1 && a == hi_v {
                        if let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                            return Some(res);
                        }
                    } else if a_base == lo_v && a_off == 1 && b == lo_v {
                        if let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                            return Some(res);
                        }
                    } else if b_base == lo_v && b_off == 1 && a == lo_v {
                        if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                            return Some(res);
                        }
                    }
                }

                // Case B: Known `i < len - K` (or `i <= len - K`) with `len >= K` (no underflow!)
                // => for all `0 <= k <= K`: `i + k < len` (and `i + K + 1 <= len`)!
                if let Some((len_v, big_k)) = split_sub_const(out, hi_v)
                    && self.proves_u_ge_const(out, len_v, big_k)
                {
                    let strict_max = if norm_op == BinaryOp::Lt {
                        big_k
                    } else {
                        big_k.saturating_sub(1)
                    };
                    let le_max = if norm_op == BinaryOp::Lt {
                        big_k.saturating_add(1)
                    } else {
                        big_k
                    };
                    if a_base == lo_v && b == len_v {
                        if a_off <= strict_max && (norm_op == BinaryOp::Lt || big_k > 0) {
                            if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                                return Some(res);
                            }
                        } else if a_off <= le_max {
                            if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                                return Some(res);
                            }
                        }
                    } else if b_base == lo_v && a == len_v {
                        if b_off <= strict_max && (norm_op == BinaryOp::Lt || big_k > 0) {
                            if let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                                return Some(res);
                            }
                        } else if b_off <= le_max {
                            if let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                                return Some(res);
                            }
                        }
                    }
                }

                // Case C: Known `i + K < len` (or `i + K <= len`) where `i + K` cannot overflow
                // (e.g. `AddUnchecked` OR `len <= isize::MAX` from Rust slice invariant with `i < len`)
                // => for all `0 <= k <= K`, `i + k < len` (or `<= len`)!
                let (lo_base, lo_off) = split_add_const(out, lo_v);
                if lo_off > 0 && lo_off <= (i64::MAX as u64) {
                    let lo_rec = out.inst(lo_v);
                    let no_wrap = (lo_rec.op == Opcode::BinOp
                        && decode_binop(lo_rec.aux) == BinaryOp::AddUnchecked)
                        || (matches!(out.fact(hi_v), ValueFact::UnsignedRange { max, .. } if max <= i64::MAX as u64)
                            && self.known_cmps.iter().any(|&(k2, s2, a2, b2)| {
                                !s2 && ((k2 == BinaryOp::Lt && a2 == lo_base && b2 == hi_v)
                                    || (k2 == BinaryOp::Gt && a2 == hi_v && b2 == lo_base))
                            }));
                    if no_wrap {
                        if a_base == lo_base && b == hi_v && a_off <= lo_off {
                            let implied = if norm_op == BinaryOp::Lt || a_off < lo_off {
                                BinaryOp::Lt
                            } else {
                                BinaryOp::Le
                            };
                            if let Some(res) = cmp_implies(implied, op) {
                                return Some(res);
                            }
                        } else if b_base == lo_base && a == hi_v && b_off <= lo_off {
                            let implied = if norm_op == BinaryOp::Lt || b_off < lo_off {
                                BinaryOp::Gt
                            } else {
                                BinaryOp::Ge
                            };
                            if let Some(res) = cmp_implies(implied, op) {
                                return Some(res);
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

fn invert_cmp_op(op: BinaryOp) -> Option<BinaryOp> {
    Some(match op {
        BinaryOp::Eq => BinaryOp::Ne,
        BinaryOp::Ne => BinaryOp::Eq,
        BinaryOp::Lt => BinaryOp::Ge,
        BinaryOp::Le => BinaryOp::Gt,
        BinaryOp::Gt => BinaryOp::Le,
        BinaryOp::Ge => BinaryOp::Lt,
        _ => return None,
    })
}

fn swap_cmp_op(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        other => other,
    }
}

fn cmp_implies(known: BinaryOp, query: BinaryOp) -> Option<bool> {
    match known {
        BinaryOp::Eq => Some(matches!(query, BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge)),
        BinaryOp::Ne => match query {
            BinaryOp::Ne => Some(true),
            BinaryOp::Eq => Some(false),
            _ => None,
        },
        BinaryOp::Lt => Some(matches!(query, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Ne)),
        BinaryOp::Le => match query {
            BinaryOp::Le => Some(true),
            BinaryOp::Gt => Some(false),
            _ => None,
        },
        BinaryOp::Gt => Some(matches!(query, BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Ne)),
        BinaryOp::Ge => match query {
            BinaryOp::Ge => Some(true),
            BinaryOp::Lt => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn unsigned_const_bound_implies(known: BinaryOp, c: u64, query: BinaryOp, d: u64) -> Option<bool> {
    match known {
        BinaryOp::Eq => Some(match query {
            BinaryOp::Eq => c == d,
            BinaryOp::Ne => c != d,
            BinaryOp::Lt => c < d,
            BinaryOp::Le => c <= d,
            BinaryOp::Gt => c > d,
            BinaryOp::Ge => c >= d,
            _ => return None,
        }),
        BinaryOp::Ne if c == d => cmp_implies(BinaryOp::Ne, query),
        BinaryOp::Ne if c == 0 && d == 1 => cmp_implies(BinaryOp::Ge, query),
        BinaryOp::Ne if c == 0 && d == 0 => cmp_implies(BinaryOp::Gt, query),
        BinaryOp::Lt if d >= c => cmp_implies(BinaryOp::Lt, query),
        BinaryOp::Le if d > c => cmp_implies(BinaryOp::Lt, query),
        BinaryOp::Le if d == c => cmp_implies(BinaryOp::Le, query),
        BinaryOp::Gt if d <= c => cmp_implies(BinaryOp::Gt, query),
        BinaryOp::Ge if d < c => cmp_implies(BinaryOp::Gt, query),
        BinaryOp::Ge if d == c => cmp_implies(BinaryOp::Ge, query),
        _ => None,
    }
}

fn split_add_const(out: &Function, v: ValueId) -> (ValueId, u64) {
    let rec = out.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(decode_binop(rec.aux), BinaryOp::Add | BinaryOp::AddUnchecked)
    {
        if let Some(c) = const_scalar_of(out, ValueId(rec.b)) {
            return (ValueId(rec.a), c);
        }
        if let Some(c) = const_scalar_of(out, ValueId(rec.a)) {
            return (ValueId(rec.b), c);
        }
    }
    (v, 0)
}

fn split_sub_const(out: &Function, v: ValueId) -> Option<(ValueId, u64)> {
    let rec = out.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(decode_binop(rec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
        && let Some(c) = const_scalar_of(out, ValueId(rec.b))
    {
        return Some((ValueId(rec.a), c));
    }
    None
}

fn refine_path_facts_from_edge(
    input: &Function,
    out: &Function,
    val_map: &[ValueId],
    pred_old: BlockId,
    dst_old: BlockId,
    facts: &mut PathFacts,
) {
    match &input.blocks[pred_old.index()].term {
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if then_target.block == dst_old && else_target.block != dst_old {
                let c = resolve_val(val_map, *cond);
                if c.is_valid() && c.index() < out.insts.len() {
                    facts.record_true(out, c);
                }
            } else if else_target.block == dst_old && then_target.block != dst_old {
                let c = resolve_val(val_map, *cond);
                if c.is_valid() && c.index() < out.insts.len() {
                    facts.record_false(out, c);
                }
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            let matching: Vec<u64> = cases
                .iter()
                .filter(|&&(_, t)| t.block == dst_old)
                .map(|&(k, _)| k)
                .collect();
            if matching.len() == 1 && otherwise.block != dst_old {
                let d = resolve_val(val_map, *discriminant);
                if d.is_valid() && d.index() < out.insts.len() {
                    facts.record_const(d, matching[0]);
                }
            } else if matching.is_empty() && otherwise.block == dst_old {
                // On the `otherwise` edge of a `Switch`, `d` is provably NOT equal to any case key!
                let d = resolve_val(val_map, *discriminant);
                if d.is_valid() && d.index() < out.insts.len() {
                    for &(k, _) in cases {
                        facts.record_not_const(d, k);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Prune `Branch` / `Switch` arms that target pure `Terminator::Unreachable` blocks
/// (such as `Assume(0)` UB-check blocks truncated during forward pass!).
fn prune_unreachable_targets(func: &mut Function, stats: &mut ForwardStats) {
    let n = func.blocks.len();
    if n < 2 {
        return;
    }
    let mut is_pure_unreach = vec![false; n];
    let mut any_unreach = false;
    for (bi, blk) in func.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        if matches!(blk.term, Terminator::Unreachable)
            && blk.insts.iter().all(|&v| {
                let rec = func.inst(v);
                rec.is_dead() || !rec.is_pinned()
            })
        {
            is_pure_unreach[bi] = true;
            any_unreach = true;
        }
    }
    if !any_unreach {
        return;
    }
    for bi in 0..n {
        let mut term = std::mem::replace(&mut func.blocks[bi].term, Terminator::Unreachable);
        match &mut term {
            Terminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                let t_u = is_pure_unreach[then_target.block.index()];
                let e_u = is_pure_unreach[else_target.block.index()];
                if t_u && !e_u {
                    term = Terminator::Goto(*else_target);
                    stats.branches_folded += 1;
                } else if e_u && !t_u {
                    term = Terminator::Goto(*then_target);
                    stats.branches_folded += 1;
                } else if t_u && e_u {
                    term = Terminator::Unreachable;
                    stats.branches_folded += 1;
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let before = cases.len();
                cases.retain(|&(_, t)| !is_pure_unreach[t.block.index()]);
                let oth_u = is_pure_unreach[otherwise.block.index()];
                if cases.len() < before || oth_u {
                    stats.branches_folded += 1;
                    if oth_u {
                        if let Some((_, last_t)) = cases.pop() {
                            *otherwise = last_t;
                        } else {
                            func.blocks[bi].term = Terminator::Unreachable;
                            continue;
                        }
                    }
                    if cases.is_empty() {
                        term = Terminator::Goto(*otherwise);
                    } else if cases.len() == 1 && cases[0].0 == 0 {
                        term = Terminator::Branch {
                            cond: *discriminant,
                            then_target: *otherwise,
                            else_target: cases[0].1,
                        };
                    }
                }
            }
            _ => {}
        }
        func.blocks[bi].term = term;
    }
}

/// Fold loads from immutable, relocation-free `.rodata` data objects (e.g. promoted Rust
/// `Option::None`, `Result::Err(0)`, `size_hint` constants) directly into `Const` / `PackWords`!
fn normalize_mem_base_off(out: &Function, mut addr: ValueId, mut off: u32) -> (ValueId, u32) {
    for _ in 0..8 {
        if !addr.is_valid() || addr.index() >= out.insts.len() {
            break;
        }
        let rec = out.inst(addr);
        match rec.op {
            Opcode::Copy => addr = ValueId(rec.a),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => addr = ValueId(rec.a),
            Opcode::FieldAddr => {
                if let Some(next_off) = off.checked_add(rec.aux) {
                    off = next_off;
                    addr = ValueId(rec.a);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (addr, off)
}

fn try_fold_rodata_load(
    out: &mut Function,
    bb: BlockId,
    addr: ValueId,
    load_off: u32,
    ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if out.data_objects.is_empty() {
        return None;
    }
    let mut cur = addr;
    let mut total_off = i64::from(load_off);
    for _ in 0..8 {
        let rec = out.inst(cur);
        match rec.op {
            Opcode::Copy => cur = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                cur = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                total_off = total_off.checked_add(i64::from(rec.aux))?;
                cur = ValueId(rec.a);
            }
            Opcode::IndexAddr => {
                let idx_rec = out.inst(ValueId(rec.b));
                if idx_rec.op != Opcode::Const {
                    return None;
                }
                let ConstData::Scalar(c) = out.consts.get(idx_rec.aux as usize)? else {
                    return None;
                };
                let step = (*c as i64).checked_mul(i64::from(rec.aux))?;
                total_off = total_off.checked_add(step)?;
                cur = ValueId(rec.a);
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                let const_i64 = |vid: ValueId| -> Option<i64> {
                    let r = out.inst(vid);
                    if r.op == Opcode::Const {
                        if let Some(ConstData::Scalar(c)) = out.consts.get(r.aux as usize) {
                            return Some(*c as i64);
                        }
                    }
                    None
                };
                match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = const_i64(ValueId(rec.b)) {
                            total_off = total_off.checked_add(k)?;
                            cur = ValueId(rec.a);
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = const_i64(ValueId(rec.a))
                        {
                            total_off = total_off.checked_add(k)?;
                            cur = ValueId(rec.b);
                        } else {
                            return None;
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        let k = const_i64(ValueId(rec.b))?;
                        total_off = total_off.checked_sub(k)?;
                        cur = ValueId(rec.a);
                    }
                    _ => return None,
                }
            }
            Opcode::SymbolAddr => {
                let sym = out.symbols.get(rec.aux as usize)?.clone();
                return fold_rodata_bytes(out, bb, &sym, total_off, ty, gvn, stats);
            }
            Opcode::Const => {
                if let ConstData::SymbolAddress { symbol, addend } =
                    out.consts.get(rec.aux as usize)?
                {
                    let sym = out.symbols.get(symbol.index())?.clone();
                    let off = total_off.checked_add(*addend)?;
                    return fold_rodata_bytes(out, bb, &sym, off, ty, gvn, stats);
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

fn fold_rodata_bytes(
    out: &mut Function,
    bb: BlockId,
    sym: &str,
    byte_off: i64,
    ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if byte_off < 0 {
        return None;
    }
    let off = byte_off as usize;
    let obj = out
        .data_objects
        .iter()
        .find(|o| o.symbol == sym && !o.writable && !o.thread_local)?;
    let bytes = obj.bytes.clone();
    let relocs = obj.relocations.clone();

    let overlaps_reloc = |start: usize, len: usize| -> bool {
        let end = start.saturating_add(len);
        relocs.iter().any(|r| {
            let rs = r.offset as usize;
            let re = rs.saturating_add(8);
            rs < end && re > start
        })
    };

    let read_le = |start: usize, len: usize| -> Option<u64> {
        if start.checked_add(len)? > bytes.len() || len == 0 || len > 8 {
            return None;
        }
        if overlaps_reloc(start, len) {
            return None;
        }
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(&bytes[start..start + len]);
        Some(u64::from_le_bytes(buf))
    };

    // 1. Scalar / 1-word load (`1..=8` bytes) with no overlapping relocation: fold directly into `Const`!
    if let Some((bits, _)) = out.scalar_int_info(ty) {
        let n = bits.div_ceil(8) as usize;
        if let Some(val) = read_le(off, n) {
            stats.constants_folded += 1;
            return Some(emit_const_scalar(out, bb, val, ty, gvn));
        }
    }
    let sa = out.types.size_align(ty)?;
    if sa.size >= 1 && sa.size <= 8 {
        if let Some(val) = read_le(off, sa.size as usize) {
            stats.constants_folded += 1;
            return Some(emit_const_scalar(out, bb, val, ty, gvn));
        }
        // Single 8-byte relocated pointer stored in `.rodata` -> `Const(SymbolAddress)`!
        // Covers `&T`, `*const T`, `fn(...)` (`TypeShape::Other`), `usize`/`u64`,
        // `Option<&T>`, `NonNull<T>`, and single-pointer 8B tuples/ADTs.
        if sa.size == 8
            && let Some(r) = relocs.iter().find(|r| r.offset as usize == off)
            && matches!(
                out.types.shape(ty),
                TypeShape::Reference { .. }
                    | TypeShape::RawPointer { .. }
                    | TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W64,
                        ..
                    }
                    | TypeShape::Adt { .. }
                    | TypeShape::Tuple(_)
                    | TypeShape::Other { .. }
            )
        {
            let sym_id = out.intern_symbol(&r.target);
            let cid = out.add_const(ConstData::SymbolAddress {
                symbol: sym_id,
                addend: r.addend,
            });
            stats.constants_folded += 1;
            return Some(out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ty,
                ValueFact::NonNull,
            ));
        }
        return None;
    }
    // 2. 2-word (`9..=16` byte) immutable `.rodata` fat pointer (`&'static [T]` / `&'static str`),
    //    struct, tuple, or enum constant: fold directly to `PackWords(w0, w1)`!
    if sa.size == 16
        && matches!(
            out.types.shape(ty),
            TypeShape::Reference { .. }
                | TypeShape::RawPointer { .. }
                | TypeShape::Adt { .. }
                | TypeShape::Tuple(_)
        )
        && let Some(r) = relocs.iter().find(|r| r.offset as usize == off)
        && let Some(len_val) = read_le(off + 8, 8)
    {
        let u64_ty = out.types.table.intern(kfrc_body::TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        });
        let sym_id = out.intern_symbol(&r.target);
        let cid = out.add_const(ConstData::SymbolAddress {
            symbol: sym_id,
            addend: r.addend,
        });
        let ptr_v = out.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u64_ty,
            ValueFact::NonNull,
        );
        let len_v = emit_const_scalar(out, bb, len_val, u64_ty, gvn);
        let nrec = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, ptr_v.0, len_v.0);
        stats.constants_folded += 1;
        return Some(emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats));
    }
    if sa.size > 8 && sa.size <= 16 {
        let w0 = if let Some(el) = out.types.enums.get(&ty)
            && matches!(
                el.encoding,
                kfrc_body::TagEncoding::Direct { .. } | kfrc_body::TagEncoding::Niche { .. }
            )
            && let Some(tag_field) = el.tag
            && tag_field.offset == 0
        {
            let tag_sz = out.types.size_align(tag_field.ty)?.size as usize;
            read_le(off, tag_sz)?
        } else if matches!(
            out.types.shape(ty),
            TypeShape::Adt { .. } | TypeShape::Tuple(_)
        ) && !out.types.enums.contains_key(&ty) {
            read_le(off, 8)?
        } else {
            return None;
        };
        let rem = (sa.size as usize).saturating_sub(8);
        let w1 = if rem > 0 { read_le(off + 8, rem)? } else { 0 };
        let u64_ty = out.types.table.intern(kfrc_body::TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        });
        let c0 = emit_const_scalar(out, bb, w0, u64_ty, gvn);
        let c1 = emit_const_scalar(out, bb, w1, u64_ty, gvn);
        let nrec = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, c0.0, c1.0);
        stats.constants_folded += 1;
        return Some(emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats));
    }
    None
}

/// Trace a function pointer value back to a static symbol name if it comes directly from
/// `Opcode::SymbolAddr` or `ConstData::SymbolAddress { addend: 0 }` (through `Copy` / `Cast`).
fn resolve_static_callee_symbol(func: &Function, mut v: ValueId) -> Option<String> {
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.insts.len() {
            return None;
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
            Opcode::SymbolAddr => {
                return func.symbols.get(rec.aux as usize).cloned();
            }
            Opcode::Const => {
                if let Some(ConstData::SymbolAddress { symbol, addend: 0 }) =
                    func.consts.get(rec.aux as usize)
                {
                    return func.symbols.get(symbol.index()).cloned();
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

/// Derive an intrinsic `ValueFact` from a Rust type (used on `Load` and promoted `BlockParam`s).
pub(crate) fn type_value_fact(func: &Function, ty: TyId) -> ValueFact {
    let is_thin = func.types.size_align(ty).is_some_and(|sa| sa.size <= 8);
    match func.types.shape(ty) {
        TypeShape::Reference { .. } if is_thin => ValueFact::NonNull,
        TypeShape::Bool => ValueFact::UnsignedRange { min: 0, max: 1 },
        TypeShape::Adt { name } if is_thin => {
            if name.starts_with("core::ptr::non_null::NonNull<")
                || name.starts_with("alloc::boxed::Box<")
                || name.starts_with("core::num::nonzero::NonZero<")
                || name.starts_with("core::num::NonZero")
            {
                ValueFact::NonNull
            } else {
                ValueFact::Unknown
            }
        }
        _ => ValueFact::Unknown,
    }
}

/// Inline small constant-length `memcpy`, `memmove`, and `memset` calls directly into
/// scalar `Load`/`Store` sequences (or `CopyBytes` for 33..=64B `memcpy`).
///
/// For `memmove` (and `memcpy` <= 32B), ALL chunk `Load`s are emitted BEFORE any `Store`,
/// making the transformation 100% overlap-safe while exposing the accesses to Mem2Reg/SROA,
/// load-store forwarding, and avoiding `crosses_call` register clobbering in hot loops!
#[allow(clippy::too_many_arguments)]
fn try_inline_mem_intrinsic_call(
    out: &mut Function,
    bb: BlockId,
    symbol: &str,
    dst: ValueId,
    arg1: ValueId,
    len_v: ValueId,
    ret_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    cur_escape: EscapeState,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    let n = const_scalar_of(out, len_v)?;
    let is_cold = out.blocks[bb.index()].is_cold;
    let ret_val = |out: &mut Function, dst: ValueId, ret_ty: TyId| -> ValueId {
        if out.types.size_align(ret_ty).is_some_and(|sa| sa.size == 0) {
            let cid = out.add_const(ConstData::ZeroSized);
            out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ret_ty,
                ValueFact::Unknown,
            )
        } else if out.ty(dst) == ret_ty {
            dst
        } else {
            out.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    out.value_ptr_alias(dst),
                    kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                    dst.0,
                    0,
                ),
                ret_ty,
                out.fact(dst),
            )
        }
    };

    if n == 0 {
        stats.loads_forwarded += 1;
        return Some(ret_val(out, dst, ret_ty));
    }

    let dst_dom = {
        let d = out.value_ptr_alias(dst);
        if d.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            d
        }
    };
    let unit_ty = out.types.intern(
        TypeShape::Unit,
        Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
    );
    let intern_uint = |out: &mut Function, w: u32| -> TyId {
        let width = match w {
            1 => kfrc_body::IntegerWidth::W8,
            2 => kfrc_body::IntegerWidth::W16,
            4 => kfrc_body::IntegerWidth::W32,
            _ => kfrc_body::IntegerWidth::W64,
        };
        out.types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(kfrc_body::SizeAlign {
                size: u64::from(w),
                align: u64::from(w),
            }),
        )
    };

    match symbol {
        "memcpy" | "memmove" => {
            let max_inline = if is_cold { 16 } else { 32 };
            if n <= max_inline {
                let src = arg1;
                let src_dom = {
                    let d = out.value_ptr_alias(src);
                    if d.is_none() {
                        AliasDomain::SHARED_UNKNOWN
                    } else {
                        d
                    }
                };
                // Decompose `[0, n)` into greedy non-overlapping 8/4/2/1-byte chunks.
                let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(6);
                let mut off = 0u32;
                let mut rem = n as u32;
                while rem > 0 {
                    let w = if rem >= 8 {
                        8
                    } else if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    chunks.push((off, w));
                    off += w;
                    rem -= w;
                }
                // Phase 1: emit ALL Loads before any Store (100% overlap-safe for `memmove`!).
                let mut loaded: Vec<(u32, ValueId)> = Vec::with_capacity(chunks.len());
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let lv = out.append_inst(
                        bb,
                        InstRec::new(Opcode::Load, src_dom, co, src.0, 0),
                        cty,
                        ValueFact::Unknown,
                    );
                    loaded.push((co, lv));
                }
                // Invalidate clobbered `mem_cache` entries for `dst_dom`.
                mem_cache.retain(|_, cached| {
                    !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
                });
                // Phase 2: emit ALL Stores.
                for &(co, lv) in &loaded {
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, lv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
                stats.loads_forwarded += 1;
                return Some(ret_val(out, dst, ret_ty));
            }
            if symbol == "memcpy" && !is_cold && n <= 64 {
                let (start, len) = out.push_extra(&[dst.0, arg1.0, len_v.0]);
                mem_cache.retain(|_, cached| {
                    !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
                });
                out.append_inst(
                    bb,
                    InstRec::new(Opcode::CopyBytes, dst_dom, 1, start, len),
                    unit_ty,
                    ValueFact::Unknown,
                );
                stats.loads_forwarded += 1;
                return Some(ret_val(out, dst, ret_ty));
            }
            None
        }
        "memset" => {
            let const_byte = const_scalar_of(out, arg1).map(|v| (v & 0xff) as u64);
            let max_inline = if is_cold {
                16
            } else if const_byte.is_some() {
                64
            } else {
                32
            };
            if n > max_inline {
                return None;
            }
            let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(8);
            let mut off = 0u32;
            let mut rem = n as u32;
            while rem > 0 {
                let w = if rem >= 8 {
                    8
                } else if rem >= 4 {
                    4
                } else if rem >= 2 {
                    2
                } else {
                    1
                };
                chunks.push((off, w));
                off += w;
                rem -= w;
            }
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
            });
            if let Some(byte) = const_byte {
                let splat64 = byte.wrapping_mul(0x0101_0101_0101_0101u64);
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let mask = if cw == 8 {
                        u64::MAX
                    } else {
                        (1u64 << (cw * 8)) - 1
                    };
                    let sv = emit_const_scalar(out, bb, splat64 & mask, cty, gvn);
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, sv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            } else {
                // Runtime byte value: compute `splat64 = (val & 0xff) * 0x0101_0101_0101_0101` once.
                let u64_ty = intern_uint(out, 8);
                let val64 = if out.ty(arg1) == u64_ty {
                    arg1
                } else {
                    out.append_inst(
                        bb,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            arg1.0,
                            0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                };
                let c_ff = emit_const_scalar(out, bb, 0xff, u64_ty, gvn);
                let byte64 = emit_gvn_inst(
                    out,
                    bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::BitAnd),
                        val64.0,
                        c_ff.0,
                    ),
                    u64_ty,
                    ValueFact::UnsignedRange { min: 0, max: 255 },
                    gvn,
                    stats,
                );
                let splat64 = if n >= 2 {
                    let c_rep = emit_const_scalar(out, bb, 0x0101_0101_0101_0101, u64_ty, gvn);
                    emit_gvn_inst(
                        out,
                        bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Mul),
                            byte64.0,
                            c_rep.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                        gvn,
                        stats,
                    )
                } else {
                    byte64
                };
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let sv = if cw == 8 {
                        splat64
                    } else {
                        out.append_inst(
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                splat64.0,
                                0,
                            ),
                            cty,
                            ValueFact::Unknown,
                        )
                    };
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, sv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            }
            stats.loads_forwarded += 1;
            Some(ret_val(out, dst, ret_ty))
        }
        _ => None,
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
            if !v.is_valid() || v.index() >= out.insts.len() {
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

    match rule.rhs {
        FastExitRhs::Const(c) => {
            if let Some(a) = const_scalar_of(out, lhs_v) {
                return rule.op.eval(a, c, rule.signed);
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
            if lhs_v == rhs_v {
                return matches!(rule.op, FastExitCmp::Eq | FastExitCmp::Le | FastExitCmp::Ge);
            }
            if let (Some(a), Some(b)) = (const_scalar_of(out, lhs_v), const_scalar_of(out, rhs_v)) {
                return rule.op.eval(a, b, rule.signed);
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
