//! Crate-level CFG-SSA compilation pipeline (pure, `tcx`-free Functional Core):
//!
//! 1. Call-graph reachability & sole-call-site analysis (`compute_call_graph_info`).
//! 2. Kahn-DAG concurrent bottom-up Tarjan CGSCC pre-inlining waves (Phase 1.5).
//! 3. Demand-driven root-first S-IR → L-IR optimization & lowering with zero-clone move-out (Phase 2a).
//! 4. Live L-IR reachability BFS & parameterized function merging (`merge_parameterized_functions`, Phase 2b).
//! 5. Parallel native x86-64 encoding & Safe ICF deduplication (`emit_tail_jmp_thunk`, Phase 2c).

use std::collections::BTreeSet;
use std::sync::Arc;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{DataObject, EncodedFunction};

use crate::codegen::IpraClobberMask;
use crate::ir::{CompileTier, ConstData, Function, Opcode, ValueFact, ValueId};
use crate::opt::OptConfig;
use crate::opt::forward::{IncomingCalls, MapCalleeProvider};
use crate::runtime::{
    SHARED_BOUNDS_TRAP_SYMBOL, emit_shared_bounds_trap_stub, emit_tail_jmp_thunk,
};
use crate::summary::{
    FunctionSummary, compute_module_fnattrs, merge_parameterized_functions, safe_icf_fingerprint,
};

/// Parallel map executor abstraction allowing `kfrc-cfg` to stay free of thread-pool dependencies
/// while `rustc_codegen_kfrc` plugs in its jobserver-aware `WorkPool`.
pub trait ParExecutor {
    fn par_map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static;
}

/// Single-threaded executor for tests and non-parallel callers.
pub struct SerialExecutor;

impl ParExecutor for SerialExecutor {
    fn par_map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static,
    {
        items.into_iter().map(f).collect()
    }
}

/// Inputs to the `tcx`-free crate-level CFG optimization, merging, and codegen pipeline.
pub struct CratePipelineInput {
    pub s_irs: HashMap<String, Function>,
    pub summaries: HashMap<String, FunctionSummary>,
    pub work_symbols: Vec<String>,
    pub internal_symbols: HashSet<String>,
    pub address_taken: HashSet<String>,
    pub no_inline_symbols: HashSet<String>,
    pub always_inline_symbols: HashSet<String>,
    pub hint_inline_symbols: HashSet<String>,
    pub target_feature_masks: HashMap<String, kfrc_cfg_ir::TargetFeatureSet>,
    pub root_symbols: BTreeSet<String>,
    /// Symbols directly referenced by external adapters (e.g. entry shims) that must stay live.
    pub adapter_targets: HashSet<String>,
    /// Data-object relocation targets (`data_sym -> target_syms`) for live-LIR reachability BFS.
    pub data_reloc_targets: HashMap<String, Vec<String>>,
    /// Read-only cross-crate imported functions present in `s_irs` for inlining only
    /// (never lowered, mutated by module passes, or emitted into the current crate's object).
    pub import_only_symbols: HashSet<String>,
    /// Whole-program LTO: Rust-private static symbols eligible for `freeze_unwritten_statics`
    /// right after Phase 1.5 CGSCC inlining (empty when not in whole-program LTO).
    pub freeze_private_statics: HashSet<String>,
    /// Whole-program LTO: symbols pinned by `InlineAsm` or opaque `.rlib` boundaries
    /// (excluded from `freeze_unwritten_statics`).
    pub freeze_pinned_statics: HashSet<String>,
    /// Pillar 1 (`LazyMonoGraph`): generic instantiations proven cold-only by the frontend
    /// (direct `CompileTier::Tier0Cold` seeds for call-graph tier propagation).
    pub lazy_cold_only_symbols: HashSet<String>,
    /// Pillar 7 (`ClosedChaTable`) + 3-state `LtoScope` degradation table (`Backend v3` M3).
    pub cha_table: crate::ClosedChaTable,
    pub optimize: bool,
    pub inline: bool,
    pub pre_opt: bool,
    pub enable_merge_functions: bool,
}

/// Output of the crate-level CFG compilation pipeline.
pub struct CratePipelineOutput {
    pub encoded_map: HashMap<String, EncodedFunction>,
    pub merged_helpers: Vec<String>,
    pub merged_data_objects: Vec<DataObject>,
    /// Post-RA exact physical clobber masks for crate-internal functions (Backend v3 M2 / Pillar 2 IPRA).
    pub ipra_clobbers: HashMap<String, IpraClobberMask>,
    pub total_inlined: u32,
    /// Previously finished functions receiving only a local pass after IPA.
    pub ipa_revisits: usize,
    pub shape_dedup: usize,
    pub frozen_statics: usize,
    pub atomic_loads_downgraded: usize,
}

/// Visit every symbol referenced by live instructions in `func`
/// (`Opcode::Call`, `Opcode::SymbolAddr`, and `ConstData::SymbolAddress`).
pub fn for_each_referenced_symbol<'a>(func: &'a Function, mut f: impl FnMut(&'a str)) {
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Call => {
                    f(&func.callees[rec.aux as usize].symbol);
                }
                Opcode::SymbolAddr | Opcode::TlsAddr => {
                    if let Some(target) = func.symbols.get(rec.aux as usize) {
                        f(target);
                    }
                }
                Opcode::Const => {
                    if let Some(ConstData::SymbolAddress { symbol, .. }) =
                        func.consts.get(rec.aux as usize)
                        && let Some(target) = func.symbols.get(symbol.index())
                    {
                        f(target);
                    }
                }
                Opcode::HeapAlloc => {
                    let decl = func.heap_alloc_decl(rec.aux);
                    if let Some(sid) = decl.alloc_sym
                        && let Some(target) = func.symbols.get(sid as usize)
                    {
                        f(target);
                    }
                }
                Opcode::HeapFree => {
                    if rec.aux >= 1
                        && let Some(target) = func.symbols.get((rec.aux - 1) as usize)
                    {
                        f(target);
                    }
                }
                Opcode::InlineAsm => {
                    if let Some(asm) = func.inline_asms.get(rec.aux as usize) {
                        for op in &asm.operands {
                            if let crate::ir::IrAsmOperand::SymFn(target)
                            | crate::ir::IrAsmOperand::SymStatic(target) = op
                            {
                                f(target);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

struct CallGraphInfo {
    sole: HashMap<String, String>,
    incoming: HashMap<String, IncomingCalls>,
    constant_callers: HashSet<String>,
}

// Track up to eight scalar argument positions, as in the inliner's call-site mask.
// Intersection requires the same position to be constant at every reachable direct
// call, but the values themselves may differ (e.g. distinct parser delimiters).
fn scalar_argument_mask(func: &Function, args: &[u32]) -> u8 {
    args.iter().take(8).enumerate().fold(0, |mask, (i, &v)| {
        mask | (u8::from(matches!(func.fact(ValueId(v)), ValueFact::Const(_))) << i)
    })
}

/// Repeatedly passing pair-valued call results to the same helper can hide
/// their second word from IPSCCP. Preparing the caller folds the producers
/// first (e.g. returning a slice of a constant length).
fn repeats_pair_call_result(func: &Function) -> bool {
    let mut counts = HashMap::<u32, u8>::default();
    for block in &func.blocks {
        for &v in &block.insts {
            let inst = func.inst(v);
            if inst.is_dead() || inst.op != Opcode::Call {
                continue;
            }
            let callee = &func.callees[inst.aux as usize];
            if func.extra_slice(inst.a, inst.b).iter().zip(&callee.abi.args)
                .any(|(&arg, mode)| mode.is_pair() && func.inst(ValueId(arg)).op == Opcode::Call)
            {
                let count = counts.entry(inst.aux).or_default();
                *count += 1;
                if *count == 3 {
                    return true;
                }
            }
        }
    }
    false
}

/// Compute true single-use private callees and reachable edge counts. A second
/// site is a second copy even when it occurs in the same function.
fn compute_call_graph_info(
    irs: &HashMap<String, Function>,
    internals: &HashSet<String>,
    addr_taken: &HashSet<String>,
    roots: &BTreeSet<String>,
) -> CallGraphInfo {
    // First find functions reachable in the S-IR call graph from exported roots/data
    // so dead internal functions don't inflate call counts!
    let mut reachable: HashSet<String> = HashSet::default();
    let mut q: Vec<String> = roots.iter().cloned().collect();
    for sym in addr_taken {
        if irs.contains_key(sym) {
            q.push(sym.clone());
        }
    }
    while let Some(sym) = q.pop() {
        if !reachable.insert(sym.clone()) {
            continue;
        }
        if let Some(func) = irs.get(&sym) {
            for block in &func.blocks {
                for &v in &block.insts {
                    let rec = func.inst(v);
                    if !rec.is_dead() && rec.op == Opcode::Call {
                        let target = &func.callees[rec.aux as usize].symbol;
                        if !reachable.contains(target) {
                            q.push(target.clone());
                        }
                    }
                }
            }
        }
    }

    struct Uses<'a> {
        incoming: IncomingCalls,
        last_caller: &'a str,
        constant_mask: u8,
    }
    let mut call_counts: HashMap<&str, Uses<'_>> = HashMap::default();
    for sym in &reachable {
        if let Some(func) = irs.get(sym) {
            for block in &func.blocks {
                for &v in &block.insts {
                    let rec = func.inst(v);
                    if !rec.is_dead() && rec.op == Opcode::Call {
                        let target = &func.callees[rec.aux as usize].symbol;
                        let entry = call_counts.entry(target).or_insert_with(|| Uses {
                            incoming: IncomingCalls {
                                private: internals.contains(target) && !addr_taken.contains(target),
                                ..Default::default()
                            },
                            last_caller: sym,
                            constant_mask: u8::MAX,
                        });
                        if entry.constant_mask != 0 {
                            entry.constant_mask &=
                                scalar_argument_mask(func, func.extra_slice(rec.a, rec.b));
                        }
                        if entry.incoming.sites == 0 || entry.last_caller != sym {
                            entry.incoming.distinct_callers += 1;
                            entry.last_caller = sym;
                        }
                        entry.incoming.sites += 1;
                        entry.incoming.in_hot_loop |= block.loop_depth > 0 && !block.infrequent();
                    }
                }
            }
        }
    }
    let mut sole = HashMap::default();
    let mut incoming = HashMap::default();
    let mut constant_callers = HashSet::default();
    for (name, uses) in call_counts {
        let sym = name.to_owned();
        let count = uses.incoming.sites;
        let mask = uses.constant_mask;
        if mask != 0 {
            constant_callers.insert(sym.clone());
        }
        incoming.insert(sym.clone(), uses.incoming);
        if uses.incoming.private && count == 1 {
            sole.insert(sym, uses.last_caller.to_owned());
        }
    }
    CallGraphInfo {
        sole,
        incoming,
        constant_callers,
    }
}

/// Protect exported wrappers owning a large or looping callee from duplication. If
/// all observed callers offer a common constant argument, let normal inlining costs
/// decide instead. The generic copy remains valid for unknown external callers.
fn protect_exported_sole_wrappers(
    sole_map: &HashMap<String, String>,
    sums: &HashMap<String, FunctionSummary>,
    internals: &HashSet<String>,
    constant_callers: &HashSet<String>,
    no_inline: &mut HashSet<String>,
) {
    for (callee_sym, owner_sym) in sole_map {
        if !constant_callers.contains(owner_sym)
            && !internals.contains(owner_sym)
            && sums.get(owner_sym).is_some_and(|s| s.live_insts <= 65)
            && sums
                .get(callee_sym)
                .is_some_and(|s| s.has_loops || s.live_insts > 40)
        {
            no_inline.insert(owner_sym.clone());
        }
    }
}

/// Run iterative Tarjan SCC on adjacency list `adj`, returning `(scc_of, scc_nodes)` in reverse
/// topological order (callees before callers).
fn compute_tarjan_sccs(adj: &[Vec<usize>]) -> (Vec<usize>, Vec<Vec<usize>>) {
    let n = adj.len();
    let mut index_counter = 0u32;
    let mut indices = vec![u32::MAX; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::with_capacity(n);
    let mut scc_of = vec![usize::MAX; n];
    let mut scc_nodes: Vec<Vec<usize>> = Vec::new();

    for start in 0..n {
        if indices[start] != u32::MAX {
            continue;
        }
        let mut dfs_stack: Vec<(usize, usize)> = vec![(start, 0)];
        indices[start] = index_counter;
        lowlink[start] = index_counter;
        index_counter += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        while let Some((v, ei)) = dfs_stack.last_mut() {
            let v = *v;
            if *ei < adj[v].len() {
                let w = adj[v][*ei];
                *ei += 1;
                if indices[w] == u32::MAX {
                    indices[w] = index_counter;
                    lowlink[w] = index_counter;
                    index_counter += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    dfs_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w]);
                }
            } else {
                if lowlink[v] == indices[v] {
                    let sid = scc_nodes.len();
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        scc_of[w] = sid;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    scc_nodes.push(comp);
                }
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
            }
        }
    }
    (scc_of, scc_nodes)
}

/// O(V+E) crate/whole-program physical 3-tier classification (`tiered-pipeline.md` §2.2):
///
/// 1. Seeds `Tier0Cold` from Pillar 1 `lazy_cold_only_symbols`, `#[cold]` entry blocks,
///    panic/fmt/unwrap/drop-glue symbol names, and 100%-cold functions (`hot_insts == 0`).
///    Note: mixed fast+slow functions (`is_cold_heavy_slowpath` with `hot_insts > 0`) remain
///    in `Tier1Warm`/`Tier2Hot` so `fastpath` splits out their `.slow` tail into `Tier0Cold`
///    without degrading their hot fast path!
/// 2. Propagates cold contagion to internal non-root, non-`address_taken` callees whose every
///    direct call site lies inside a caller's `is_cold` block or inside a `Tier0Cold` caller.
/// 3. Promotes non-cold functions with hot loops, non-baseline `#[target_feature]`, or direct
///    callees of hot loops in `Tier2Hot` callers to `Tier2Hot`.
/// 4. Assigns remaining functions to `Tier1Warm`.
#[allow(clippy::too_many_arguments)]
pub fn classify_crate_compile_tiers(
    s_irs: &mut HashMap<String, Function>,
    summaries: &HashMap<String, FunctionSummary>,
    internal_symbols: &HashSet<String>,
    address_taken: &HashSet<String>,
    root_symbols: &BTreeSet<String>,
    adapter_targets: &HashSet<String>,
    import_only_symbols: &HashSet<String>,
    target_feature_masks: &HashMap<String, kfrc_cfg_ir::TargetFeatureSet>,
    lazy_cold_only_symbols: &HashSet<String>,
) {
    let mut tiers: HashMap<String, CompileTier> =
        HashMap::with_capacity_and_hasher(s_irs.len(), Default::default());

    // Step 1: Seed initial cold & hot tiers.
    for (sym, func) in s_irs.iter() {
        if import_only_symbols.contains(sym) {
            continue;
        }
        let is_root = root_symbols.contains(sym) || adapter_targets.contains(sym);
        let alloc_fast = crate::opt::is_alloc_fast_symbol(sym);
        let has_hot_loop =
            func.has_loops && func.blocks.iter().any(|b| b.loop_depth > 0 && !b.is_cold);
        let all_cold_body = summaries
            .get(sym)
            .is_some_and(|s| s.hot_insts == 0 && s.live_insts > 0);

        let initial = if !has_hot_loop
            && !alloc_fast
            && (lazy_cold_only_symbols.contains(sym)
                || func.compile_tier == CompileTier::Tier0Cold
                || func.blocks.first().is_some_and(|b| b.is_cold)
                || (crate::opt::is_cold_symbol_name(sym) && !func.has_loops)
                || (all_cold_body && !is_root))
        {
            CompileTier::Tier0Cold
        } else if has_hot_loop
            || target_feature_masks.contains_key(sym)
            || func.target_features.has_non_baseline()
        {
            CompileTier::Tier2Hot
        } else {
            CompileTier::Tier1Warm
        };
        tiers.insert(sym.clone(), initial);
    }

    // Build caller->callee edges with `(in_cold_block, in_hot_loop)` flags.
    let mut incoming_calls: HashMap<String, Vec<(String, bool, bool)>> = HashMap::default();
    for (caller_sym, func) in s_irs.iter() {
        for blk in &func.blocks {
            let in_hot_loop = !blk.is_cold && blk.loop_depth > 0;
            for &v in &blk.insts {
                let rec = func.inst(v);
                if !rec.is_dead() && rec.op == Opcode::Call {
                    let callee_sym = &func.callees[rec.aux as usize].symbol;
                    if callee_sym != caller_sym && tiers.contains_key(callee_sym) {
                        incoming_calls
                            .entry(callee_sym.clone())
                            .or_default()
                            .push((caller_sym.clone(), blk.is_cold, in_hot_loop));
                    }
                }
            }
        }
    }

    // Step 2: Bounded fixpoint call-graph cold contagion (internal, non-root, non-addr-taken).
    for _ in 0..8 {
        let mut changed = false;
        let candidates: Vec<String> = tiers
            .iter()
            .filter_map(|(sym, &t)| {
                if t != CompileTier::Tier0Cold
                    && !crate::opt::is_alloc_fast_symbol(sym)
                    && internal_symbols.contains(sym)
                    && !address_taken.contains(sym)
                    && !root_symbols.contains(sym)
                    && !adapter_targets.contains(sym)
                {
                    Some(sym.clone())
                } else {
                    None
                }
            })
            .collect();
        for sym in candidates {
            let Some(callers) = incoming_calls.get(&sym) else {
                continue;
            };
            if callers.is_empty() {
                continue;
            }
            let all_cold = callers.iter().all(|(caller, in_cold_blk, _)| {
                *in_cold_blk || tiers.get(caller) == Some(&CompileTier::Tier0Cold)
            });
            if all_cold {
                tiers.insert(sym, CompileTier::Tier0Cold);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // Step 3: Promote non-cold callees invoked directly inside a hot loop of a Tier2Hot caller.
    let hot_loop_callees: Vec<String> = incoming_calls
        .iter()
        .filter_map(|(callee, callers)| {
            if tiers.get(callee) == Some(&CompileTier::Tier1Warm)
                && callers.iter().any(|(caller, _, in_hot_loop)| {
                    *in_hot_loop && tiers.get(caller) == Some(&CompileTier::Tier2Hot)
                })
            {
                Some(callee.clone())
            } else {
                None
            }
        })
        .collect();
    for sym in hot_loop_callees {
        tiers.insert(sym, CompileTier::Tier2Hot);
    }

    for (sym, tier) in tiers {
        if let Some(func) = s_irs.get_mut(&sym) {
            func.compile_tier = tier;
        }
    }
}

/// Propagate `does_not_return` from crate-internal diverging functions (e.g., `Tier0Cold` panic
/// closures whose bodies have zero `Return` / `TailCall*` terminators) into their warm/hot callers.
///
/// Truncates any caller block immediately after a direct call to a proven-diverging callee,
/// replaces its terminator with `Terminator::Trap`, marks the block `is_cold = true`, and clears
/// any blocks rendered unreachable so callers outline cold panic calls cleanly out of hot loops
/// without needing to inline `Tier0Cold` panic closures.
pub fn propagate_noreturn_cold_calls(
    s_irs: &mut HashMap<String, Function>,
    import_only_symbols: &HashSet<String>,
) -> usize {
    use crate::ir::Terminator;

    let mut noreturn_syms: HashSet<String> = HashSet::default();
    for (sym, func) in s_irs.iter() {
        if import_only_symbols.contains(sym) || func.blocks.is_empty() {
            continue;
        }
        let can_return = func
            .blocks
            .iter()
            .any(|b| matches!(b.term, Terminator::Return(_)));
        if !can_return {
            noreturn_syms.insert(sym.clone());
        }
    }
    if noreturn_syms.is_empty() {
        return 0;
    }

    let mut truncated_blocks = 0usize;
    for (sym, func) in s_irs.iter_mut() {
        if import_only_symbols.contains(sym) || func.compile_tier == CompileTier::Tier0Cold {
            continue;
        }
        let mut changed = false;
        for bi in 0..func.blocks.len() {
            if matches!(
                func.blocks[bi].term,
                Terminator::Trap { .. } | Terminator::Unreachable
            ) {
                continue;
            }
            let cut_pos = func.blocks[bi].insts.iter().position(|&v| {
                let rec = func.inst(v);
                !rec.is_dead()
                    && rec.op == Opcode::Call
                    && noreturn_syms.contains(&func.callees[rec.aux as usize].symbol)
            });
            if let Some(pos) = cut_pos {
                let trailing: Vec<_> = func.blocks[bi].insts.drain((pos + 1)..).collect();
                for tv in trailing {
                    func.mark_dead(tv);
                }
                func.blocks[bi].term = Terminator::Unreachable;
                func.blocks[bi].is_cold = true;
                truncated_blocks += 1;
                changed = true;
            }
        }
        if changed {
            // Clear instructions in blocks that became unreachable from entry so IR verification
            // never sees live uses of instructions truncated in a dominating noreturn block.
            let n_blks = func.blocks.len();
            let mut reachable = vec![false; n_blks];
            let mut stack = Vec::with_capacity(n_blks);
            reachable[0] = true;
            stack.push(0usize);
            while let Some(bi) = stack.pop() {
                func.blocks[bi].term.for_each_target(|t| {
                    let ti = t.block.index();
                    if ti < n_blks && !reachable[ti] {
                        reachable[ti] = true;
                        stack.push(ti);
                    }
                });
            }
            for bi in 0..n_blks {
                if !reachable[bi] {
                    let dead_insts = std::mem::take(&mut func.blocks[bi].insts);
                    for dv in dead_insts {
                        func.mark_dead(dv);
                    }
                    func.blocks[bi].term = Terminator::Unreachable;
                }
            }
            func.recompute_uses();
            func.analyze_cfg_and_escapes();
            func.bump_cfg_epoch();
            func.bump_def_epoch();
        }
    }
    truncated_blocks
}

/// Resolve every internal function's final `CallingConv` and synchronize all caller
/// `CalleeDecl::calling_conv` fields so callers and callees always agree (Pillar 2 soundness).
fn synchronize_internal_calling_convs(
    s_irs: &mut HashMap<String, Function>,
    internal_symbols: &HashSet<String>,
    address_taken: &HashSet<String>,
    import_only_symbols: &HashSet<String>,
    adapter_targets: &HashSet<String>,
) {
    let mut resolved: HashMap<String, crate::ir::CallingConv> =
        HashMap::with_capacity_and_hasher(s_irs.len(), Default::default());
    for (sym, func) in s_irs.iter_mut() {
        if import_only_symbols.contains(sym) {
            continue;
        }
        let is_internal = internal_symbols.contains(sym) && !adapter_targets.contains(sym);
        let is_addr = address_taken.contains(sym);
        let cc = crate::abi::select_calling_conv_direct(func, is_internal, is_addr);
        func.calling_conv = cc;
        resolved.insert(sym.clone(), cc);
    }
    for (sym, func) in s_irs.iter_mut() {
        if import_only_symbols.contains(sym) {
            continue;
        }
        for callee in &mut func.callees {
            if let Some(&cc) = resolved.get(&callee.symbol) {
                callee.calling_conv = cc;
            }
        }
    }
}

/// Run the full crate-level CFG optimization, CGSCC pre-inlining, demand-driven layout lowering,
/// parameterized MergeFunctions, x86-64 codegen, and Safe ICF pipeline.
pub fn run_crate_pipeline<E: ParExecutor>(
    input: CratePipelineInput,
    mut all_data: Option<&mut HashMap<String, DataObject>>,
    exec: &E,
) -> Result<CratePipelineOutput, String> {
    let CratePipelineInput {
        mut s_irs,
        mut summaries,
        mut work_symbols,
        mut internal_symbols,
        mut address_taken,
        mut no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        target_feature_masks,
        root_symbols,
        adapter_targets,
        mut data_reloc_targets,
        import_only_symbols,
        freeze_private_statics,
        freeze_pinned_statics,
        lazy_cold_only_symbols,
        mut cha_table,
        optimize,
        inline,
        pre_opt,
        enable_merge_functions,
    } = input;

    // L35: Unify `address_taken` across ALL function bodies (`SymbolAddr`, `ConstData::SymbolAddress`,
    // `InlineAsm::{SymFn, SymStatic}`) AND `adapter_targets` so `Safe ICF` never merges two
    // address-taken functions (`let a = f1 as fn(); let b = f2 as fn(); assert_ne!(a, b)`) and
    // never leaves dangling adapter relocations!
    for target in &adapter_targets {
        address_taken.insert(target.clone());
    }
    for func in s_irs.values() {
        for c in &func.consts {
            if let kfrc_cfg_ir::ir::ConstData::SymbolAddress { symbol, .. } = c
                && let Some(name) = func.symbols.get(symbol.index())
            {
                address_taken.insert(name.clone());
            }
        }
        for asm in &func.inline_asms {
            for op in &asm.operands {
                if let kfrc_cfg_ir::ir::IrAsmOperand::SymFn(s)
                | kfrc_cfg_ir::ir::IrAsmOperand::SymStatic(s) = op
                {
                    address_taken.insert(s.clone());
                }
            }
        }
        for blk in &func.blocks {
            for &v in &blk.insts {
                let rec = func.inst(v);
                if !rec.is_dead()
                    && matches!(rec.op, Opcode::SymbolAddr | Opcode::TlsAddr)
                    && let Some(name) = func.symbols.get(rec.aux as usize)
                {
                    address_taken.insert(name.clone());
                }
            }
        }
    }

    // Phase 1.5: Levelized Bottom-Up CGSCC Pre-Inlining Waves (parallel across threads).
    if optimize && inline {
        let initial = compute_call_graph_info(
            &s_irs,
            &internal_symbols,
            &address_taken,
            &root_symbols,
        );
        let shared_initial_incoming = Arc::new(initial.incoming);
        protect_exported_sole_wrappers(
            &initial.sole,
            &summaries,
            &internal_symbols,
            &initial.constant_callers,
            &mut no_inline_symbols,
        );
        let initial_sole: HashSet<String> = initial.sole.keys().cloned().collect();

        let n_fn = work_symbols.len();
        let mut sym_to_id: HashMap<&str, usize> = HashMap::default();
        for (i, s) in work_symbols.iter().enumerate() {
            sym_to_id.insert(s.as_str(), i);
        }
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_fn];
        for (i, s) in work_symbols.iter().enumerate() {
            if let Some(func) = s_irs.get(s) {
                for c in &func.callees {
                    if c.symbol != *s
                        && let Some(&j) = sym_to_id.get(c.symbol.as_str())
                        && !adj[i].contains(&j)
                    {
                        adj[i].push(j);
                    }
                }
            }
        }
        let (scc_of, scc_nodes) = compute_tarjan_sccs(&adj);

        let n_scc = scc_nodes.len();
        let mut scc_callers: Vec<Vec<usize>> = vec![Vec::new(); n_scc];
        let mut scc_in_deg = vec![0usize; n_scc];
        for (sid, comp) in scc_nodes.iter().enumerate() {
            let mut seen_callee_sccs: Vec<usize> = Vec::new();
            for &u in comp {
                for &w in &adj[u] {
                    let wsid = scc_of[w];
                    if wsid != sid && !seen_callee_sccs.contains(&wsid) {
                        seen_callee_sccs.push(wsid);
                        scc_callers[wsid].push(sid);
                        scc_in_deg[sid] += 1;
                    }
                }
            }
        }
        let total_crate_insts: usize = summaries.values().map(|s| s.live_insts as usize).sum();
        let max_prep_work = (total_crate_insts.saturating_mul(4)).max(4000);
        let mut prep_work_used = 0usize;

        let mut ready_sccs: Vec<usize> = (0..n_scc).filter(|&s| scc_in_deg[s] == 0).collect();
        let snap_no_inline = Arc::new(no_inline_symbols.clone());
        let snap_always_inline = Arc::new(always_inline_symbols.clone());
        let snap_hint_inline = Arc::new(hint_inline_symbols.clone());
        let snap_target_features = Arc::new(target_feature_masks.clone());

        let mut phase15_updated_any = false;
        while !ready_sccs.is_empty() && prep_work_used < max_prep_work {
            let cur_sccs = std::mem::take(&mut ready_sccs);
            let mut wave = Vec::new();
            for &sid in &cur_sccs {
                for &u in &scc_nodes[sid] {
                    if adj[u].is_empty() {
                        continue;
                    }
                    let sym = &work_symbols[u];
                    let sum = &summaries[sym];
                    let is_internal = internal_symbols.contains(sym);
                    let prep_pair_args = is_internal
                        && (161..=1000).contains(&sum.live_insts)
                        && s_irs[sym].num_insts() <= 2000
                        && repeats_pair_call_result(&s_irs[sym]);
                    // Prepare repeated calls from a hot loop before pricing their
                    // large, unoptimized ABI and bounds-check graphs.
                    let prep_hot_helper = (161..=320).contains(&sum.live_insts)
                        && !sum.has_loops
                        && always_inline_symbols.contains(sym)
                        && shared_initial_incoming.get(sym).is_some_and(|u| {
                            u.in_hot_loop && u.distinct_callers <= 2 && (2..=4).contains(&u.sites)
                        });
                    let mut shrink_only = false;
                    let eligible = if prep_hot_helper {
                        !no_inline_symbols.contains(sym)
                    } else if is_internal {
                        if !crate::PassEnv::get().is_disabled("phase15_const_wrapper_shrink")
                            && !prep_pair_args
                            && !sum.has_loops
                            && sum.live_insts <= 64
                            && initial.constant_callers.contains(sym)
                            && shared_initial_incoming
                                .get(sym)
                                .is_some_and(|u| u.sites >= 2)
                        {
                            // Multi-site small wrappers called with constant arguments (e.g.
                            // distinct delimiters like `str::strip_prefix(char)` internalized
                            // by Fat LTO) must only publish Phase 1.5 pre-opt when strictly
                            // shrinking; expanding them before callers' constants are visible
                            // blocks constant-folding inlining at the call sites.
                            shrink_only = true;
                        }
                        sum.live_insts <= 160 || prep_pair_args
                    } else if always_inline_symbols.contains(sym)
                        && !no_inline_symbols.contains(sym)
                        && !sum.has_loops
                        && sum.live_insts <= 80
                    {
                        true
                    } else if !crate::PassEnv::get().is_disabled("prep_non_internal_small")
                        && !no_inline_symbols.contains(sym)
                        && !sum.has_loops
                        && ((hint_inline_symbols.contains(sym) && sum.live_insts <= 64)
                            || sum.live_insts <= 48)
                    {
                        // Non-internal library helpers only publish Phase 1.5 pre-opt when they
                        // strictly shrink (e.g. `Identifier::is_empty` 12 -> 3 insts), never
                        // expanding dispatchers like `semver::eval::matches_impl`.
                        shrink_only = true;
                        true
                    } else {
                        false
                    };
                    if eligible {
                        prep_work_used += sum.live_insts as usize;
                        wave.push((sym.clone(), prep_pair_args, shrink_only));
                    }
                }
            }
            if !wave.is_empty() {
                let wave_small_sole: HashSet<String> = initial_sole
                    .iter()
                    .filter(|s| {
                        summaries
                            .get(*s)
                            .is_some_and(|sum| sum.residual_hot_cost <= 64 && !sum.has_loops)
                    })
                    .cloned()
                    .collect();
                let snap_irs = Arc::new(s_irs);
                let snap_sums = Arc::new(summaries);
                let snap_small_sole = Arc::new(wave_small_sole);
                let pre_inlined = exec.par_map(wave, {
                    let snap_irs = snap_irs.clone();
                    let snap_sums = snap_sums.clone();
                    let snap_small_sole = snap_small_sole.clone();
                    let snap_no_inline = snap_no_inline.clone();
                    let snap_always_inline = snap_always_inline.clone();
                    let snap_hint_inline = snap_hint_inline.clone();
                    let snap_target_features = snap_target_features.clone();
                    let snap_incoming = shared_initial_incoming.clone();
                    move |(sym, prep_pair_args, shrink_only)| {
                        let func = snap_irs[&sym].clone();
                        let has_call = func.callees.iter().any(|c| {
                            c.symbol != func.symbol
                                && !snap_no_inline.contains(&c.symbol)
                                && snap_irs.contains_key(&c.symbol)
                        });
                        if !has_call {
                            return (sym, None);
                        }
                        let provider = MapCalleeProvider {
                            bodies: &snap_irs,
                            summaries: &snap_sums,
                            sole_call_sites: Some(&snap_small_sole),
                            no_inline: Some(&snap_no_inline),
                            always_inline: Some(&snap_always_inline),
                            hint_inline: Some(&snap_hint_inline),
                            target_features: Some(&snap_target_features),
                            incoming: Some(&snap_incoming),
                        };
                        let (opt_f, _) = crate::opt::optimize_function(
                            func,
                            &provider,
                            OptConfig::pre_inline_fast(),
                        );
                        let new_sum =
                            FunctionSummary::compute_with_callees(&opt_f, |s| snap_sums.get(s));
                        // Preparing a wrapper should expose simplifications, not
                        // publish an expanded call chain with a much larger frame
                        // before its caller's arguments and budget are available.
                        let original = &snap_sums[&sym];
                        // Allow a tiny call-wrapper (e.g. `checked_mul().ok_or(...)`) to publish
                        // its Phase 1.5 body when pre-inlining collapses all calls into a tiny
                        // call-free, loop-free leaf without increasing stack slots or hot cost.
                        let collapsed_to_tiny_leaf =
                            !crate::PassEnv::get().is_disabled("prep_leaf_collapse")
                                && !original.atomic_or_leaf_dispatcher
                                && new_sum.atomic_or_leaf_dispatcher
                                && !new_sum.calls_external
                                && !new_sum.has_loops
                                && new_sum.live_insts <= 20
                                && new_sum.block_count <= 4
                                && new_sum.slot_count <= original.slot_count
                                && new_sum.residual_hot_cost <= original.residual_hot_cost;
                        if shrink_only
                            && !collapsed_to_tiny_leaf
                            && (new_sum.live_insts > original.live_insts
                                || new_sum.residual_hot_cost >= original.residual_hot_cost
                                || new_sum.slot_count > original.slot_count)
                        {
                            return (sym, None);
                        }
                        if !prep_pair_args
                            && new_sum.live_insts > 100
                            && new_sum.live_insts > original.live_insts.saturating_mul(2)
                            && new_sum.slot_count >= original.slot_count.saturating_add(4)
                        {
                            return (sym, None);
                        }
                        // Keep larger prepared callers only for pair-argument propagation;
                        // the crate-wide work cap still applies to the entire wave.
                        let (hot_cap, live_cap) = if prep_pair_args { (1000, 1200) } else { (200, 260) };
                        if new_sum.residual_hot_cost > hot_cap || new_sum.live_insts > live_cap {
                            return (sym, None);
                        }
                        (sym, Some((opt_f, new_sum)))
                    }
                });
                s_irs = Arc::try_unwrap(snap_irs).unwrap_or_else(|a| (*a).clone());
                summaries = Arc::try_unwrap(snap_sums).unwrap_or_else(|a| (*a).clone());
                for (sym, updated) in pre_inlined {
                    if let Some((opt_f, new_sum)) = updated {
                        summaries.insert(sym.clone(), new_sum);
                        s_irs.insert(sym, opt_f);
                        phase15_updated_any = true;
                    }
                }
            }
            for &sid in &cur_sccs {
                for &caller_sid in &scc_callers[sid] {
                    scc_in_deg[caller_sid] -= 1;
                    if scc_in_deg[caller_sid] == 0 {
                        ready_sccs.push(caller_sid);
                    }
                }
            }
        }
        if phase15_updated_any {
            compute_module_fnattrs(&s_irs, &mut summaries);
        }
    }

    // Phase 1.75: Whole-program `freeze_unwritten_statics` (now that Phase 1.5 has inlined
    // thin `core::sync::atomic` wrappers so static addresses flow directly into `AtomicCallKind::Load`),
    // followed by module-wide Devirtualization (`devirt` with `.rodata` vtables), IPCP, and ArgFacts!
    let pass_env = crate::PassEnv::get();
    let mut frozen_statics = 0usize;
    let mut atomic_loads_downgraded = 0usize;
    // L50: If any function contains a Pending raw inline-assembly template whose symbol writes
    // are not yet resolved into structured operands, conservatively skip static freezing!
    let has_pending_asm = s_irs
        .values()
        .any(crate::program::has_pending_raw_asm_template);
    if optimize
        && !has_pending_asm
        && !freeze_private_statics.is_empty()
        && let Some(data_map) = all_data.as_deref_mut()
    {
        let (f, d) = crate::cross_crate::freeze_unwritten_statics(
            &mut s_irs,
            data_map,
            &freeze_private_statics,
            &root_symbols,
            &freeze_pinned_statics,
            &HashSet::default(),
        );
        frozen_statics = f;
        atomic_loads_downgraded = d;
    }
    let all_data_ref: Option<&HashMap<String, DataObject>> = all_data.as_deref();
    // A pre-optimized body predates IPA facts. Only invalidate that shortcut
    // for functions actually changed by a module pass.
    let mut mod_opt_touched: HashSet<String> = HashSet::default();
    if optimize {
        if !pass_env.is_disabled("devirt") {
            let cha_opt = (!cha_table.is_empty()).then_some(&cha_table);
            for (sym, func) in &mut s_irs {
                if import_only_symbols.contains(sym) {
                    continue;
                }
                let dv = crate::opt::devirt::run_devirt_with_cha(func, all_data_ref, cha_opt);
                if dv.calls_devirtualized > 0
                    || dv.calls_pruned_uninhabited > 0
                    || dv.calls_speculated > 0
                    || dv.vtable_loads_folded > 0
                    || dv.uniform_params_replaced > 0
                {
                    mod_opt_touched.insert(sym.clone());
                }
            }
        }
        if !pass_env.is_disabled("ipcp") {
            let scope = cha_table.scope;
            let st = crate::opt::module_opt::run_module_ipsccp(
                &mut s_irs,
                &internal_symbols,
                &address_taken,
                Some(&root_symbols),
                all_data_ref,
                Some(&mut cha_table),
                scope,
            );
            let cha_opt = (!cha_table.is_empty()).then_some(&cha_table);
            for sym in st.touched_funcs {
                if !pass_env.is_disabled("devirt")
                    && let Some(func) = s_irs.get_mut(&sym)
                {
                    let _ = crate::opt::devirt::run_devirt_with_cha(func, all_data_ref, cha_opt);
                }
                mod_opt_touched.insert(sym);
            }
        }
        if !pass_env.is_disabled("argfacts") {
            let st = crate::opt::module_opt::run_module_argfacts(
                &mut s_irs,
                &internal_symbols,
                &address_taken,
            );
            for sym in st.touched_funcs {
                mod_opt_touched.insert(sym);
            }
        }
        if !mod_opt_touched.is_empty() {
            for sym in &mod_opt_touched {
                if let Some(f) = s_irs.get(sym) {
                    summaries.insert(sym.clone(), FunctionSummary::compute(f));
                }
            }
            compute_module_fnattrs(&s_irs, &mut summaries);
        }
    }

    let graph = compute_call_graph_info(
        &s_irs,
        &internal_symbols,
        &address_taken,
        &root_symbols,
    );
    protect_exported_sole_wrappers(
        &graph.sole,
        &summaries,
        &internal_symbols,
        &graph.constant_callers,
        &mut no_inline_symbols,
    );
    let sole_call_sites: HashSet<String> = graph.sole.keys().cloned().collect();
    let final_incoming = graph.incoming;

    // Backend v3 M1 + Wave 2-A: Propagate physical 3-tier classification (`Tier0Cold` / `Tier1Warm` /
    // `Tier2Hot`), interprocedural `nounwind` facts, and Pillar 2 internal calling conventions
    // (`ColdPreserveMost` & `WideMultiRegReturn`) across all callers on Stock rustc too.
    if optimize {
        for (sym, func) in s_irs.iter_mut() {
            if !import_only_symbols.contains(sym)
                && let Some(sum) = summaries.get(sym)
                && sum.nounwind
            {
                func.is_nounwind = true;
            }
        }
        classify_crate_compile_tiers(
            &mut s_irs,
            &summaries,
            &internal_symbols,
            &address_taken,
            &root_symbols,
            &adapter_targets,
            &import_only_symbols,
            &target_feature_masks,
            &lazy_cold_only_symbols,
        );
        propagate_noreturn_cold_calls(&mut s_irs, &import_only_symbols);
    }
    synchronize_internal_calling_convs(
        &mut s_irs,
        &internal_symbols,
        &address_taken,
        &import_only_symbols,
        &adapter_targets,
    );

    // Phase 2a: Demand-Driven Root-First Lowering with zero-clone ownership move for un-inlinable
    // initial-frontier roots.
    let mut lowered_map: HashMap<String, crate::LirFunction> = HashMap::default();
    let mut total_inlined = 0u32;
    let mut ipa_revisits = 0;
    let mut initial_syms: Vec<String> = Vec::new();
    let mut queued: HashSet<String> = HashSet::default();
    if optimize {
        for sym in &root_symbols {
            if s_irs.contains_key(sym)
                && !import_only_symbols.contains(sym)
                && queued.insert(sym.clone())
            {
                initial_syms.push(sym.clone());
            }
        }
        for sym in &address_taken {
            if s_irs.contains_key(sym)
                && !import_only_symbols.contains(sym)
                && queued.insert(sym.clone())
            {
                initial_syms.push(sym.clone());
            }
        }
        for target in &adapter_targets {
            if s_irs.contains_key(target)
                && !import_only_symbols.contains(target)
                && queued.insert(target.clone())
            {
                initial_syms.push(target.clone());
            }
        }
    } else {
        for sym in &work_symbols {
            if !import_only_symbols.contains(sym) && queued.insert(sym.clone()) {
                initial_syms.push(sym.clone());
            }
        }
    }

    let mut frontier: Vec<(String, Option<Function>)> = Vec::with_capacity(initial_syms.len());
    for sym in initial_syms {
        let can_move_out = !optimize
            || !inline
            || no_inline_symbols.contains(&sym)
            || (!final_incoming.contains_key(&sym) && !adapter_targets.contains(&sym));
        let owned = if can_move_out {
            s_irs.remove(&sym)
        } else {
            None
        };
        frontier.push((sym, owned));
    }

    // Named local tables have one definition in the crate. Share their
    // bytes for analysis only on the private copy being lowered, so the
    // inliner never treats an identity-bearing static as a literal to import.
    let mut tables = HashMap::default();
    if optimize && !pass_env.is_disabled("static_table")
        && let Some(data) = all_data_ref
    {
        for obj in data.values() {
            if obj.binding == kfrc_body::DataBinding::Local && !obj.unnamed_address
                && !obj.writable && !obj.thread_local && obj.relocations.is_empty()
            {
                tables.insert(obj.symbol.clone(), obj.clone());
            }
        }
    }
    let tables = Arc::new(tables);
    let shared_irs = Arc::new(s_irs);
    let shared_sums = Arc::new(summaries);
    let shared_internal = Arc::new(internal_symbols.clone());
    let shared_addr = Arc::new(address_taken.clone());
    let shared_sole = Arc::new(sole_call_sites);
    let shared_no_inline = Arc::new(no_inline_symbols);
    let shared_always_inline = Arc::new(always_inline_symbols);
    let shared_hint_inline = Arc::new(hint_inline_symbols);
    let shared_target_features = Arc::new(target_feature_masks);
    let shared_incoming = Arc::new(final_incoming);
    let shared_cha = Arc::new(cha_table);
    let mod_opt_touched = Arc::new(mod_opt_touched);
    let opt_cfg = OptConfig {
        optimize,
        inline,
        run_loops: optimize,
        max_forward_rounds: 4,
    };

    while !frontier.is_empty() {
        let mut batch = std::mem::take(&mut frontier);
        // LPT scheduling: dispatch largest functions first to prevent tail stragglers on parallel waves.
        if batch.len() > 2 {
            batch.sort_by(|(a_sym, a_fn), (b_sym, b_fn)| {
                let a_sz = a_fn
                    .as_ref()
                    .map_or_else(|| shared_irs.get(a_sym).map_or(0, |f| f.num_insts()), |f| f.num_insts());
                let b_sz = b_fn
                    .as_ref()
                    .map_or_else(|| shared_irs.get(b_sym).map_or(0, |f| f.num_insts()), |f| f.num_insts());
                b_sz.cmp(&a_sz)
            });
        }
        let lowered_results = exec.par_map(batch, {
            let tables = tables.clone();
            let shared_irs = shared_irs.clone();
            let shared_sums = shared_sums.clone();
            let shared_internal = shared_internal.clone();
            let shared_addr = shared_addr.clone();
            let shared_sole = shared_sole.clone();
            let shared_no_inline = shared_no_inline.clone();
            let shared_always_inline = shared_always_inline.clone();
            let shared_hint_inline = shared_hint_inline.clone();
            let shared_target_features = shared_target_features.clone();
            let shared_incoming = shared_incoming.clone();
            let shared_cha = shared_cha.clone();
            let mod_opt_touched = mod_opt_touched.clone();
            move |(sym, owned_func)| {
                let provider = MapCalleeProvider {
                    bodies: &shared_irs,
                    summaries: &shared_sums,
                    sole_call_sites: Some(&shared_sole),
                    no_inline: Some(&shared_no_inline),
                    always_inline: Some(&shared_always_inline),
                    hint_inline: Some(&shared_hint_inline),
                    target_features: Some(&shared_target_features),
                    incoming: Some(&shared_incoming),
                };
                let mut func = owned_func.unwrap_or_else(|| shared_irs[&sym].clone());
                if !tables.is_empty() {
                    for name in &func.symbols {
                        if let Some(obj) = tables.get(name)
                            && !func.data_objects.iter().any(|o| o.symbol == *name)
                        {
                            func.data_objects.push(obj.clone());
                        }
                    }
                }
                let is_internal = shared_internal.contains(&sym);
                let is_addr_taken = shared_addr.contains(&sym);
                let cha_opt = (!shared_cha.is_empty()).then_some(shared_cha.as_ref());
                let stage = if !pre_opt {
                    crate::Preparation::Initial
                } else if mod_opt_touched.contains(&sym) {
                    crate::Preparation::ChangedByIpa
                } else {
                    crate::Preparation::Ready
                };
                let (lowered, inlined, revisited) = crate::lower_prepared(
                    func,
                    &provider,
                    is_internal,
                    is_addr_taken,
                    stage,
                    opt_cfg,
                    cha_opt,
                )
                .map_err(|e| format!("{sym}: {e}"))?;
                Ok::<_, String>((sym, lowered, inlined, revisited))
            }
        });

        for res in lowered_results {
            let (sym, lowered, inlined, revisited) = res.map_err(|e| format!("kfrc-cfg: {e}"))?;
            ipa_revisits += usize::from(revisited);
            total_inlined += inlined;
            if optimize {
                for_each_referenced_symbol(&lowered, |target| {
                    if shared_irs.contains_key(target)
                        && !import_only_symbols.contains(target)
                        && queued.insert(target.to_owned())
                    {
                        frontier.push((target.to_owned(), None));
                    }
                });
            }
            lowered_map.insert(sym, lowered);
        }
    }

    // Reclaim S-IR memory before Phase 2b/2c.
    drop(shared_irs);

    if optimize && !has_pending_asm && !pass_env.is_disabled("ipa_sra") {
        crate::opt::module_opt::promote_private_arguments(
            &mut lowered_map, &internal_symbols, &address_taken,
            |s| root_symbols.contains(s) || import_only_symbols.contains(s) || adapter_targets.contains(s),
        ).map_err(|e| format!("kfrc-cfg: argument promotion: {e}"))?;
    }

    if optimize && !pass_env.is_disabled("reuse_returned_calls") {
        crate::opt::module_opt::reuse_returned_calls(&mut lowered_map, &internal_symbols, &address_taken)
            .map_err(|e| format!("kfrc-cfg: repeated call: {e}"))?;
    }

    // Phase 2b: Crate-wide Parameterized Safe Function Merging (MergeFunctions).
    let mut shape_dedup = 0usize;
    let mut merged_helpers = Vec::new();
    let mut merged_data_objects = Vec::new();
    let mut harvested_data_syms: HashSet<String> = HashSet::default();
    for func in lowered_map.values() {
        for obj in &func.data_objects {
            if !obj.relocations.is_empty() && !data_reloc_targets.contains_key(&obj.symbol) {
                data_reloc_targets.insert(
                    obj.symbol.clone(),
                    obj.relocations.iter().map(|r| r.target.clone()).collect(),
                );
            }
        }
    }
    let mut live_lir_for_encode: Option<HashSet<String>> = None;
    if optimize && enable_merge_functions {
        let mut live_lir: HashSet<String> = HashSet::default();
        let mut q: Vec<String> = root_symbols.iter().cloned().collect();
        for sym in &address_taken {
            if lowered_map.contains_key(sym) {
                q.push(sym.clone());
            }
        }
        for sym in &adapter_targets {
            q.push(sym.clone());
        }
        while let Some(sym) = q.pop() {
            if !live_lir.insert(sym.clone()) {
                continue;
            }
            if let Some(func) = lowered_map.get(&sym) {
                for_each_referenced_symbol(func, |target| {
                    if !live_lir.contains(target) {
                        q.push(target.to_owned());
                    }
                });
            }
            if let Some(relocs) = data_reloc_targets.get(&sym) {
                for target in relocs {
                    if !live_lir.contains(target) {
                        q.push(target.clone());
                    }
                }
            }
        }
        let live_order: Vec<String> = work_symbols
            .iter()
            .filter(|s| live_lir.contains(*s))
            .cloned()
            .collect();
        let merged_groups = merge_parameterized_functions(&lowered_map, &live_order);
        for grp in merged_groups {
            let helper_sym = grp.helper.symbol.clone();
            let sealed_helper = crate::LirFunction::try_seal(grp.helper)
                .map_err(|e| format!("kfrc-cfg: {helper_sym}: {e}"))?;
            internal_symbols.insert(helper_sym.clone());
            merged_helpers.push(helper_sym.clone());
            live_lir.insert(helper_sym.clone());
            work_symbols.push(helper_sym.clone());
            lowered_map.insert(helper_sym, sealed_helper);
            shape_dedup += grp.wrappers.len().saturating_sub(1);
            for (wsym, wfn, desc_obj) in grp.wrappers {
                let sealed_wrapper = crate::LirFunction::try_seal(wfn)
                    .map_err(|e| format!("kfrc-cfg: {wsym}: {e}"))?;
                if let Some(obj) = desc_obj {
                    for r in &obj.relocations {
                        address_taken.insert(r.target.clone());
                    }
                    if harvested_data_syms.insert(obj.symbol.clone()) {
                        merged_data_objects.push(obj);
                    }
                }
                lowered_map.insert(wsym, sealed_wrapper);
            }
        }
        if !pass_env.is_disabled("fastpath") {
            let live_order_fp: Vec<String> = work_symbols
                .iter()
                .filter(|s| live_lir.contains(*s))
                .cloned()
                .collect();
            let (slow_fns, _) =
                crate::opt::module_opt::run_module_fastpath_lir(&mut lowered_map, &live_order_fp)
                    .map_err(|e| format!("kfrc-cfg: fastpath: {e}"))?;
            for slow in slow_fns {
                let slow_sym = slow.symbol.clone();
                internal_symbols.insert(slow_sym.clone());
                merged_helpers.push(slow_sym.clone());
                live_lir.insert(slow_sym.clone());
                work_symbols.push(slow_sym.clone());
                lowered_map.insert(slow_sym, slow);
            }
        }
        if !pass_env.is_disabled("cold_args") {
            for helper in crate::opt::module_opt::outline_cold_call_args(&mut lowered_map, &live_order)
                .map_err(|e| format!("kfrc-cfg: cold_args: {e}"))?
            {
                let sym = helper.symbol.clone();
                internal_symbols.insert(sym.clone());
                merged_helpers.push(sym.clone());
                live_lir.insert(sym.clone());
                work_symbols.push(sym.clone());
                lowered_map.insert(sym, helper);
            }
        }
        live_lir_for_encode = Some(live_lir);
    }

    // Phase 2c: Parallel x86-64 Encoding & Safe ICF (LPT-sorted largest first).
    let mut encode_list: Vec<(String, crate::LirFunction)> = work_symbols
        .into_iter()
        .filter(|s| {
            live_lir_for_encode
                .as_ref()
                .is_none_or(|live| live.contains(s))
        })
        .filter_map(|s| lowered_map.remove(&s).map(|f| (s, f)))
        .collect();
    // Harvest any pass-synthesized or thin-imported DataObjects (e.g. `switch_lut` `.Lkfrc_lut_*`
    // tables, `core::panic::Location` `.rodata` DAGs) attached to live functions, filtering to
    // objects transitively referenced by the final lowered `encode_list` so folded-away branches
    // emit zero dead `.rodata`.
    let mut live_func_data_refs: HashSet<String> = HashSet::default();
    let mut attached_data_map: HashMap<String, DataObject> = HashMap::default();
    let mut attached_data_order: Vec<String> = Vec::new();
    // Seed from already-emitted `merged_data_objects` (e.g. `MergeFunctions` `.Lkfrc_mdesc_*`
    // descriptors that reference `.Lkfrc_lut_*` tables living on merged wrapper functions).
    for obj in &merged_data_objects {
        for r in &obj.relocations {
            live_func_data_refs.insert(r.target.clone());
        }
    }
    for (_, func) in &encode_list {
        for_each_referenced_symbol(func, |target| {
            live_func_data_refs.insert(target.to_owned());
        });
        for obj in &func.data_objects {
            if all_data.as_deref().is_none_or(|m| !m.contains_key(&obj.symbol))
                && !attached_data_map.contains_key(&obj.symbol)
            {
                attached_data_order.push(obj.symbol.clone());
                attached_data_map.insert(obj.symbol.clone(), obj.clone());
            }
        }
    }
    if !attached_data_map.is_empty() {
        let mut data_bfs: Vec<String> = attached_data_order
            .iter()
            .filter(|s| live_func_data_refs.contains(s.as_str()))
            .cloned()
            .collect();
        while let Some(dsym) = data_bfs.pop() {
            if let Some(obj) = attached_data_map.get(&dsym) {
                for r in &obj.relocations {
                    if live_func_data_refs.insert(r.target.clone()) {
                        data_bfs.push(r.target.clone());
                    }
                }
            }
        }
        for dsym in attached_data_order {
            if live_func_data_refs.contains(&dsym)
                && harvested_data_syms.insert(dsym.clone())
                && let Some(obj) = attached_data_map.remove(&dsym)
            {
                for r in &obj.relocations {
                    address_taken.insert(r.target.clone());
                }
                merged_data_objects.push(obj);
            }
        }
    }
    // Phase 2c: Bottom-Up CGSCC Kahn-Wave x86-64 Encoding with Pillar 2 IPRA + Safe ICF.
    // Compiles internal leaf callees first, records each callee's exact post-RA `IpraClobberMask`,
    // and feeds those masks into higher-wave callers to shrink call-clobber spills.
    let mut ipra_clobbers: HashMap<String, IpraClobberMask> = HashMap::default();
    let compiled_results: Vec<(String, EncodedFunction)> = if optimize
        && encode_list.len() > 1
        && !pass_env.is_disabled("ipra")
    {
        let n_enc = encode_list.len();
        let mut sym_to_idx: HashMap<String, usize> =
            HashMap::with_capacity_and_hasher(n_enc, Default::default());
        for (i, (sym, _)) in encode_list.iter().enumerate() {
            sym_to_idx.insert(sym.clone(), i);
        }
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_enc];
        for (u, (_, func)) in encode_list.iter().enumerate() {
            for blk in &func.blocks {
                for &v in &blk.insts {
                    let rec = func.inst(v);
                    if !rec.is_dead() && rec.op == Opcode::Call {
                        let callee_sym = &func.callees[rec.aux as usize].symbol;
                        if internal_symbols.contains(callee_sym)
                            && let Some(&w) = sym_to_idx.get(callee_sym)
                            && w != u
                            && !adj[u].contains(&w)
                        {
                            adj[u].push(w);
                        }
                    }
                }
            }
        }
        let (scc_of, scc_nodes) = compute_tarjan_sccs(&adj);
        const MAX_IPRA_WAVES: usize = 16;
        let mut scc_wave = vec![0usize; scc_nodes.len()];
        let mut max_wave = 0usize;
        // Tarjan emits SCCs in reverse topological order (callees have smaller `sid` than callers).
        for (sid, comp) in scc_nodes.iter().enumerate() {
            let mut w = 0usize;
            for &u in comp {
                for &v in &adj[u] {
                    let csid = scc_of[v];
                    if csid != sid {
                        w = w.max(scc_wave[csid] + 1);
                    }
                }
            }
            let w = w.min(MAX_IPRA_WAVES - 1);
            scc_wave[sid] = w;
            max_wave = max_wave.max(w);
        }
        let mut waves: Vec<Vec<(String, crate::LirFunction)>> =
            (0..=max_wave).map(|_| Vec::new()).collect();
        for (idx, item) in encode_list.into_iter().enumerate() {
            let w = scc_wave[scc_of[idx]];
            waves[w].push(item);
        }

        let mut all_compiled = Vec::with_capacity(n_enc);
        for mut wave_items in waves {
            if wave_items.is_empty() {
                continue;
            }
            if wave_items.len() > 2 {
                wave_items.sort_by(|(_, a), (_, b)| b.num_insts().cmp(&a.num_insts()));
            }
            let ipra_snap: Option<Arc<HashMap<String, IpraClobberMask>>> =
                if ipra_clobbers.is_empty() {
                    None
                } else {
                    Some(Arc::new(ipra_clobbers.clone()))
                };
            let wave_res = exec.par_map(wave_items, move |(sym, func)| {
                let (encoded, mask) =
                    crate::encode_lowered_function_with_ipra(&func, ipra_snap.as_deref());
                (sym, encoded, mask)
            });
            for (sym, encoded, mask) in wave_res {
                if internal_symbols.contains(&sym) {
                    ipra_clobbers.insert(sym.clone(), mask);
                }
                all_compiled.push((sym, encoded));
            }
        }
        all_compiled
    } else {
        if encode_list.len() > 2 {
            encode_list.sort_by(|(_, a), (_, b)| b.num_insts().cmp(&a.num_insts()));
        }
        let wave_res = exec.par_map(encode_list, |(sym, func)| {
            let (encoded, mask) = crate::encode_lowered_function_with_ipra(&func, None);
            (sym, encoded, mask)
        });
        let mut all_compiled = Vec::with_capacity(wave_res.len());
        for (sym, encoded, mask) in wave_res {
            if internal_symbols.contains(&sym) {
                ipra_clobbers.insert(sym.clone(), mask);
            }
            all_compiled.push((sym, encoded));
        }
        all_compiled
    };

    let mut encoded_map: HashMap<String, EncodedFunction> = HashMap::default();
    let mut icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut global_icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut icf_redirect: HashMap<String, String> = HashMap::default();
    for (sym, encoded) in compiled_results {
        if optimize {
            let fp = safe_icf_fingerprint(&encoded);
            if internal_symbols.contains(&sym) {
                if !address_taken.contains(&sym) {
                    if let Some(canon) = icf_canonical.get(&fp)
                        && encoded_map.get(canon).is_some_and(|c| {
                            c.bytes == encoded.bytes && c.relocations == encoded.relocations
                        })
                    {
                        icf_redirect.insert(sym.clone(), canon.clone());
                        shape_dedup += 1;
                        continue;
                    }
                    icf_canonical.insert(fp, sym.clone());
                }
            } else if encoded.bytes.len() > 8 {
                if let Some(canon) = global_icf_canonical.get(&fp)
                    && encoded_map.get(canon).is_some_and(|c| {
                        c.bytes == encoded.bytes && c.relocations == encoded.relocations
                    })
                {
                    let thunk = emit_tail_jmp_thunk(&sym, canon);
                    encoded_map.insert(sym, thunk);
                    shape_dedup += 1;
                    continue;
                }
                global_icf_canonical.insert(fp, sym.clone());
            }
        }
        encoded_map.insert(sym, encoded);
    }
    if !icf_redirect.is_empty() {
        for enc in encoded_map.values_mut() {
            for reloc in &mut enc.relocations {
                if let Some(canon) = icf_redirect.get(&reloc.target) {
                    reloc.target = canon.clone();
                }
            }
        }
        for obj in &mut merged_data_objects {
            for reloc in &mut obj.relocations {
                if let Some(canon) = icf_redirect.get(&reloc.target) {
                    reloc.target = canon.clone();
                }
            }
        }
    }

    // Backend v3 M1 (Pillar 6 / S10): Materialize crate-shared cold panic/bounds-check
    // trampoline `__kfrc_bounds_trap` in `.text.cold.__kfrc_bounds_trap` if any function jumped to it.
    let references_shared_trap = encoded_map
        .values()
        .any(|enc| enc.references().any(|r| r == SHARED_BOUNDS_TRAP_SYMBOL));
    if references_shared_trap && !encoded_map.contains_key(SHARED_BOUNDS_TRAP_SYMBOL) {
        let stub = emit_shared_bounds_trap_stub();
        merged_helpers.push(SHARED_BOUNDS_TRAP_SYMBOL.to_owned());
        encoded_map.insert(SHARED_BOUNDS_TRAP_SYMBOL.to_owned(), stub);
    }

    Ok(CratePipelineOutput {
        encoded_map,
        merged_helpers,
        merged_data_objects,
        ipra_clobbers,
        total_inlined,
        ipa_revisits,
        shape_dedup,
        frozen_statics,
        atomic_loads_downgraded,
    })
}

#[cfg(test)]
mod tests;
