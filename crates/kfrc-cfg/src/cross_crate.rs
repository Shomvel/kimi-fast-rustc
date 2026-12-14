//! In-memory cross-crate optimization core (Route C, 100% `tcx`-free Functional Core).
//!
//! Designed for single-process multi-crate compilation (`Shomvel/rustc` `kfrc-server` /
//! `WorkspaceCtxt`), where upstream `rlib` crates publish an immutable `Arc<InMemCrateUnit>`
//! (post-`pre_opt_fast` S-IR + `FunctionSummary` + `DataObject` + symbol metadata) directly
//! into process RAM with zero disk I/O and zero serialization overhead.
//!
//! Supports two composable modes on top of the exact same `Arc<InMemCrateUnit>`:
//! 1. **Thin-Import (`apply_inmem_thin_import`)**:
//!    - Zero-copy imports all upstream `FunctionSummary` facts (`no_write`, `nocapture_mask`,
//!      `nounwind`, `return_fact`, `fast_exit`, `passthrough_param`) into downstream crates.
//!    - Imports eligible small/hot upstream S-IR bodies into `CratePipelineInput` as
//!      `import_only_symbols` (inlinable via `MapCalleeProvider`, never re-emitted).
//!    - Enforces the linker visibility invariant: skips importing any body that references
//!      an upstream `Local` function or non-inlineable `Local` data object.
//! 2. **Whole-Program Fat LTO (`merge_whole_program_lto`)**:
//!    - Performs pre-clone whole-program reachability BFS from binary roots, `address_taken`,
//!      `adapter_targets`, non-private exports, `InlineAsm` refs, and `opaque_pins`.
//!    - Deterministically deduplicates `LinkOnceODR`/`Weak` generics across crates.
//!    - Safely internalizes Rust-private dependency functions (`internal_symbols`), unlocking
//!      cross-crate CGSCC inlining, `sole_call_site`, `devirt`, `ipcp`, `argfacts`,
//!      `DualChannelResult`, `MergeFunctions`, `fastpath`, Safe ICF, and GlobalDCE.
//!    - Runs whole-program `freeze_unwritten_statics` (`globalopt`): converts never-written
//!      Rust-private writable/atomic statics into `ReadOnlyConst` and lowers their atomic loads
//!      to plain constant-foldable loads.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{DataBinding, DataObject};

use crate::alias::AliasDomain;
use crate::ir::{
    AtomicCallKind, ConstData, Function, InstRec, IrAsmOperand, Opcode, ValueFact, ValueId,
    decode_cast,
};
use crate::pipeline::{CratePipelineInput, for_each_referenced_symbol};
use crate::summary::FunctionSummary;

/// Linker binding of a function symbol independent of object-file format crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CrossCrateBinding {
    Local,
    Weak { hidden: bool },
    Global { hidden: bool },
}

/// Runtime routine spec carried across crates so Fat LTO can emit any un-folded
/// crate-private atomic/volatile/clmul helper referenced by merged dependency IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeRoutineSpec {
    Atomic(crate::runtime::AtomicOperation, u8, bool),
    Volatile(crate::runtime::VolatileOperation, u8, bool),
    VolatileCopy,
    Clmul,
}

/// Immutable in-memory snapshot published by a compiled `rlib` crate into RAM.
#[derive(Clone, Debug)]
pub struct InMemCrateUnit {
    pub crate_name: String,
    pub crate_id: u64,
    pub rlib_path: Option<PathBuf>,
    /// Pre-optimized S-IR bodies (after `pre_opt_fast`, before layout lowering).
    pub s_irs: HashMap<String, Function>,
    /// Function summaries computed over `s_irs` (including crate-local `fnattrs`).
    pub summaries: HashMap<String, FunctionSummary>,
    /// All data objects (`.rodata`, vtables, statics) defined by this crate.
    pub all_data: HashMap<String, DataObject>,
    pub data_order: Vec<String>,
    /// Declared function bindings in deterministic order.
    pub fn_bindings: Vec<(String, CrossCrateBinding)>,
    /// Functions that already have crate-local (`Internal`) linkage.
    pub internal_symbols: HashSet<String>,
    /// Functions/statics that only Rust code can name (no `#[no_mangle]`, `#[export_name]`,
    /// `#[used]`, `#[rustc_std_internal_symbol]`, not an entry point or `InlineAsm` target).
    pub rust_private_symbols: HashSet<String>,
    /// `LinkOnceODR`/`LinkOnceAny` generic symbols discardable when unreferenced.
    pub discardable_symbols: HashSet<String>,
    /// Symbols whose address is taken in data relocations or `InlineAsm`.
    pub address_taken: HashSet<String>,
    /// Symbols named by `InlineAsm` (must never be internalized or elided).
    pub asm_symbols: HashSet<String>,
    pub no_inline_symbols: HashSet<String>,
    pub always_inline_symbols: HashSet<String>,
    pub hint_inline_symbols: HashSet<String>,
    pub target_feature_masks: HashMap<String, kfrc_cfg_ir::TargetFeatureSet>,
    /// Crate-private atomic/volatile/clmul runtime routines belonging to this crate.
    pub runtime_specs: Vec<(String, RuntimeRoutineSpec)>,
    /// True if this crate skipped native codegen under `KFRC_INMEM_LAZY_LIBS=1`.
    pub is_deferred_stub: bool,
}

/// Telemetry returned by cross-crate import or whole-program LTO merge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrossCrateStats {
    pub deps_used: usize,
    pub summaries_imported: usize,
    pub thin_bodies_imported: usize,
    pub thin_bodies_skipped_local_ref: usize,
    pub live_dep_fns: usize,
    pub pruned_dep_fns: usize,
    pub internalized_fns: usize,
    pub deduped_weak_fns: usize,
    pub frozen_statics: usize,
    pub atomic_loads_downgraded: usize,
}

/// Maximum size for automatic read-only Thin-Import of unannotated upstream functions.
const THIN_IMPORT_MAX_INSTS: u32 = 80;
/// Maximum size for `#[inline]`-hinted upstream functions in Thin-Import.
const THIN_IMPORT_HINT_MAX_INSTS: u32 = 128;
/// Maximum size for parameter-switching upstream dispatchers in Thin-Import.
const THIN_IMPORT_SWITCH_MAX_INSTS: u32 = 144;
/// Payloads are Arc-backed. Bound graph traversal and relocation metadata,
/// not the length of immutable data shared by the imported functions.
const THIN_IMPORT_RODATA_NODES: usize = 128;
/// Maximum size of a non-address-taken crate-private `Local` helper cloned alongside a Thin-Import body.
const THIN_IMPORT_LOCAL_HELPER_MAX_INSTS: u32 = 80;
/// Maximum number of transitive `Local` helpers imported per Thin-Import body.
const THIN_IMPORT_MAX_LOCAL_HELPERS: usize = 4;

/// Recursively collect an immutable, non-TLS `DataBinding::Local` `.rodata` DAG (e.g. a
/// `core::panic::Location` pointing to its filename `.rodata` string, or a lookup table)
/// verifying that every transitive relocation target is either linker-visible (`!Local`)
/// or another eligible immutable `Local` `.rodata` object in `unit.all_data`.
fn collect_thin_rodata_dag(
    unit: &InMemCrateUnit,
    sym: &str,
    out_rodata: &mut Vec<DataObject>,
    seen: &mut HashSet<String>,
    node_count: &mut usize,
) -> bool {
    if seen.contains(sym) {
        return true;
    }
    let Some(obj) = unit.all_data.get(sym) else {
        // Not a local data object in `unit`; reject if it is an internal function symbol
        // (we never duplicate data relocations pointing to `Local` functions to preserve fn-ptr identity).
        return !unit.internal_symbols.contains(sym);
    };
    if obj.binding != DataBinding::Local {
        return true;
    }
    // Stage 5 (`program-graph.md` §4): ONLY `unnamed_address && !writable && !thread_local`
    // Local `.rodata` may be copied into a downstream crate; named address-sensitive Local
    // statics (`!obj.unnamed_address`, e.g. `&up_X`) must NEVER be duplicated!
    if !obj.unnamed_address
        || obj.writable
        || obj.thread_local
        || *node_count >= THIN_IMPORT_RODATA_NODES
    {
        return false;
    }
    seen.insert(sym.to_owned());
    *node_count += 1;
    for r in &obj.relocations {
        if unit.internal_symbols.contains(&r.target) {
            return false;
        }
        if !collect_thin_rodata_dag(unit, &r.target, out_rodata, seen, node_count) {
            return false;
        }
    }
    out_rodata.push(obj.clone());
    true
}

/// Prepared Thin-Import body plus any bounded transitive `Local` helpers that must be
/// imported as discardable `CrossCrateBinding::Local` functions in the downstream crate.
struct PreparedThinImport {
    body: Function,
    local_helpers: Vec<(String, Function)>,
}

/// Verify that `func` is sound to import into a downstream crate without merging `unit`'s
/// object file, collecting:
/// - any immutable non-TLS `Local` `.rodata` DAGs (e.g. `core::panic::Location` + filename), and
/// - up to `THIN_IMPORT_MAX_LOCAL_HELPERS` tiny non-address-taken `Local` helper functions.
fn prepare_thin_import_body(
    unit: &InMemCrateUnit,
    func: &Function,
) -> Option<PreparedThinImport> {
    let mut rodata_nodes = 0usize;
    let mut helper_seen: HashSet<String> = HashSet::default();
    let mut helpers: Vec<(String, Function)> = Vec::new();

    fn validate_and_collect(
        unit: &InMemCrateUnit,
        func: &Function,
        rodata_nodes: &mut usize,
        helper_seen: &mut HashSet<String>,
        helpers: &mut Vec<(String, Function)>,
    ) -> Option<Function> {
        let mut local_rodata_seen: HashSet<String> = HashSet::default();
        let mut extra_rodata: Vec<DataObject> = Vec::new();
        let mut sound = true;

        for_each_referenced_symbol(func, |target| {
            if !sound {
                return;
            }
            if unit.internal_symbols.contains(target) {
                if helper_seen.contains(target) {
                    return;
                }
                if helpers.len() >= THIN_IMPORT_MAX_LOCAL_HELPERS
                    || unit.address_taken.contains(target)
                    || unit.asm_symbols.contains(target)
                    || unit.no_inline_symbols.contains(target)
                {
                    sound = false;
                    return;
                }
                let (Some(h_fn), Some(h_sum)) =
                    (unit.s_irs.get(target), unit.summaries.get(target))
                else {
                    sound = false;
                    return;
                };
                if h_sum.live_insts > THIN_IMPORT_LOCAL_HELPER_MAX_INSTS {
                    sound = false;
                    return;
                }
                helper_seen.insert(target.to_owned());
                if let Some(prepared_h) =
                    validate_and_collect(unit, h_fn, rodata_nodes, helper_seen, helpers)
                {
                    helpers.push((target.to_owned(), prepared_h));
                } else {
                    sound = false;
                }
                return;
            }
            if let Some(obj) = unit.all_data.get(target)
                && obj.binding == DataBinding::Local
                && !collect_thin_rodata_dag(
                    unit,
                    target,
                    &mut extra_rodata,
                    &mut local_rodata_seen,
                    rodata_nodes,
                )
            {
                sound = false;
            }
        });

        if !sound {
            return None;
        }
        let mut cloned = func.clone();
        for obj in extra_rodata {
            if !cloned.data_objects.iter().any(|o| o.symbol == obj.symbol) {
                cloned.data_objects.push(obj);
            }
        }
        Some(cloned)
    }

    let body = validate_and_collect(unit, func, &mut rodata_nodes, &mut helper_seen, &mut helpers)?;
    Some(PreparedThinImport {
        body,
        local_helpers: helpers,
    })
}

/// Apply Route C Thin-Import: zero-copy inject upstream `FunctionSummary` facts and eligible small
/// hot S-IR bodies directly from in-memory `Arc<InMemCrateUnit>` dependencies into `input`.
///
/// Imported global bodies are recorded in `input.import_only_symbols` so `run_crate_pipeline`
/// exposes them to `MapCalleeProvider` for partial-evaluation inlining while never lowering or
/// re-emitting them into the downstream crate's object file. Any tiny non-address-taken `Local`
/// helper functions pulled in alongside them are appended to `imported_local_helpers` (and added
/// to `input.internal_symbols` + `input.work_symbols`) so the caller registers them with
/// `CrossCrateBinding::Local` (omitted by GlobalDCE if fully inlined, linker-safe `STB_LOCAL` if not).
pub fn apply_inmem_thin_import(
    input: &mut CratePipelineInput,
    deps: &[Arc<InMemCrateUnit>],
    imported_local_helpers: &mut Vec<String>,
) -> CrossCrateStats {
    let mut stats = CrossCrateStats::default();
    if deps.is_empty() {
        return stats;
    }
    stats.deps_used = deps.len();

    // Collect every external symbol actually referenced by this crate so we only clone bodies
    // that have at least one direct call site in this crate (plus 1-hop transitive callees).
    let mut needed_syms: HashSet<String> = HashSet::default();
    for func in input.s_irs.values() {
        for callee in &func.callees {
            if !input.s_irs.contains_key(&callee.symbol) {
                needed_syms.insert(callee.symbol.clone());
            }
        }
    }

    // 1. Always import ALL upstream summaries (tiny metadata, unlocks cross-crate `no_write`,
    //    `nocapture_mask`, `nounwind`, `return_fact`, `fast_exit` even without inlining).
    for dep in deps {
        for (sym, sum) in &dep.summaries {
            if !input.summaries.contains_key(sym) && !dep.internal_symbols.contains(sym) {
                input.summaries.insert(sym.clone(), sum.clone());
                stats.summaries_imported += 1;
            }
        }
        for sym in &dep.no_inline_symbols {
            if !input.s_irs.contains_key(sym) {
                input.no_inline_symbols.insert(sym.clone());
            }
        }
        for sym in &dep.always_inline_symbols {
            if !input.s_irs.contains_key(sym) {
                input.always_inline_symbols.insert(sym.clone());
            }
        }
        for sym in &dep.hint_inline_symbols {
            if !input.s_irs.contains_key(sym) {
                input.hint_inline_symbols.insert(sym.clone());
            }
        }
        for (sym, tf) in &dep.target_feature_masks {
            input
                .target_feature_masks
                .entry(sym.clone())
                .or_insert_with(|| tf.clone());
        }
    }

    if !input.optimize || !input.inline || needed_syms.is_empty() {
        return stats;
    }

    // 2. Import eligible small/hot bodies referenced by this crate (up to 2 hops so thin wrappers
    //    like `Strategy::search_half -> StartTable::start` inline cleanly across crate chains).
    let mut frontier = needed_syms;
    for _hop in 0..2 {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier: HashSet<String> = HashSet::default();
        for dep in deps {
            for sym in &frontier {
                if input.s_irs.contains_key(sym) || dep.internal_symbols.contains(sym) {
                    continue;
                }
                if dep.no_inline_symbols.contains(sym) {
                    continue;
                }
                let Some(func) = dep.s_irs.get(sym) else {
                    continue;
                };
                let Some(sum) = dep.summaries.get(sym) else {
                    continue;
                };
                if sum.is_cold_heavy_slowpath {
                    continue;
                }
                let is_always = dep.always_inline_symbols.contains(sym);
                let is_hint = dep.hint_inline_symbols.contains(sym);
                let eligible = is_always
                    || sum.live_insts <= THIN_IMPORT_MAX_INSTS
                    || (is_hint && sum.live_insts <= THIN_IMPORT_HINT_MAX_INSTS)
                    || (sum.switches_on_param && sum.live_insts <= THIN_IMPORT_SWITCH_MAX_INSTS);
                if !eligible {
                    continue;
                }
                if let Some(prepared) = prepare_thin_import_body(dep, func) {
                    for c in &prepared.body.callees {
                        if !input.s_irs.contains_key(&c.symbol) {
                            next_frontier.insert(c.symbol.clone());
                        }
                    }
                    for (hsym, hfn) in prepared.local_helpers {
                        if !input.s_irs.contains_key(&hsym) {
                            for c in &hfn.callees {
                                if !input.s_irs.contains_key(&c.symbol) {
                                    next_frontier.insert(c.symbol.clone());
                                }
                            }
                            if let Some(hsum) = dep.summaries.get(&hsym) {
                                input.summaries.insert(hsym.clone(), hsum.clone());
                            }
                            if dep.always_inline_symbols.contains(&hsym) {
                                input.always_inline_symbols.insert(hsym.clone());
                            }
                            if dep.hint_inline_symbols.contains(&hsym) {
                                input.hint_inline_symbols.insert(hsym.clone());
                            }
                            if let Some(tf) = dep.target_feature_masks.get(&hsym) {
                                input
                                    .target_feature_masks
                                    .entry(hsym.clone())
                                    .or_insert_with(|| tf.clone());
                            }
                            input.internal_symbols.insert(hsym.clone());
                            input.work_symbols.push(hsym.clone());
                            input.s_irs.insert(hsym.clone(), hfn);
                            imported_local_helpers.push(hsym);
                        }
                    }
                    input.s_irs.insert(sym.clone(), prepared.body);
                    input.import_only_symbols.insert(sym.clone());
                    stats.thin_bodies_imported += 1;
                } else {
                    stats.thin_bodies_skipped_local_ref += 1;
                }
            }
        }
        frontier = next_frontier;
    }

    stats
}

/// Output of `merge_whole_program_lto`: ready to feed straight into `run_crate_pipeline` and
/// object emission.
pub struct WholeProgramMergeOutput {
    pub pipeline_input: CratePipelineInput,
    pub all_fns: Vec<(String, CrossCrateBinding)>,
    pub all_data: HashMap<String, DataObject>,
    pub data_order: Vec<String>,
    pub discardable_symbols: HashSet<String>,
    pub stats: CrossCrateStats,
}

/// Local (binary) crate inputs to whole-program in-memory LTO merge.
pub struct WholeProgramLocalInput {
    pub pipeline_input: CratePipelineInput,
    pub all_fns: Vec<(String, CrossCrateBinding)>,
    pub all_data: HashMap<String, DataObject>,
    pub data_order: Vec<String>,
    pub discardable_symbols: HashSet<String>,
    pub asm_symbols: HashSet<String>,
}

/// Merge a binary crate with all in-memory static dependency `InMemCrateUnit`s into a single
/// whole-program `CratePipelineInput`:
/// - Reachability-pruned before cloning (dead dependency functions are never copied).
/// - Deterministic `LinkOnceODR` / `Weak` deduplication across crates.
/// - Safe whole-program internalization of Rust-private dependency functions.
/// - Whole-program `freeze_unwritten_statics` (`globalopt`).
pub fn merge_whole_program_lto(
    local: WholeProgramLocalInput,
    deps: &[Arc<InMemCrateUnit>],
    opaque_pins: &HashSet<String>,
) -> WholeProgramMergeOutput {
    let WholeProgramLocalInput {
        mut pipeline_input,
        mut all_fns,
        mut all_data,
        mut data_order,
        mut discardable_symbols,
        mut asm_symbols,
    } = local;

    let mut stats = CrossCrateStats {
        deps_used: deps.len(),
        ..CrossCrateStats::default()
    };

    if deps.is_empty() {
        return WholeProgramMergeOutput {
            pipeline_input,
            all_fns,
            all_data,
            data_order,
            discardable_symbols,
            stats,
        };
    }

    // Sort deps deterministically by `(crate_id, crate_name)` for reproducible canonical winners.
    let mut sorted_deps: Vec<&Arc<InMemCrateUnit>> = deps.iter().collect();
    sorted_deps.sort_by(|a, b| {
        a.crate_id
            .cmp(&b.crate_id)
            .then_with(|| a.crate_name.cmp(&b.crate_name))
    });

    // 1. Build canonical owner tables for dependency functions and data objects following
    //    strict ELF strong-beats-weak semantics across BOTH local crate and linked dependencies
    //    (`program-graph.md` §4): `Global` strictly beats `Weak`/`Discardable` for BOTH `Func`
    //    and `Data`; `Weak` vs `Weak` breaks ties deterministically by `(crate_id, crate_name)`.
    let local_fn_binding: HashMap<String, CrossCrateBinding> = all_fns
        .iter()
        .map(|(s, b)| (s.clone(), *b))
        .collect();
    let mut local_weak_fn_overridden: HashSet<String> = HashSet::default();
    let mut local_weak_data_overridden: HashSet<String> = HashSet::default();
    let mut dep_fn_owner: HashMap<&str, (usize, CrossCrateBinding)> = HashMap::default();
    let mut dep_data_owner: HashMap<&str, (usize, DataBinding)> = HashMap::default();
    let mut total_dep_fns = 0usize;

    for (di, dep) in sorted_deps.iter().enumerate() {
        for sym in &dep.asm_symbols {
            asm_symbols.insert(sym.clone());
            pipeline_input.address_taken.insert(sym.clone());
        }
        let binding_map: HashMap<&str, CrossCrateBinding> = dep
            .fn_bindings
            .iter()
            .map(|(s, b)| (s.as_str(), *b))
            .collect();
        for sym in dep.s_irs.keys() {
            total_dep_fns += 1;
            let bind = binding_map
                .get(sym.as_str())
                .copied()
                .unwrap_or(CrossCrateBinding::Global { hidden: false });
            let new_is_global = matches!(bind, CrossCrateBinding::Global { .. });
            if pipeline_input.s_irs.contains_key(sym) {
                let local_is_global = local_fn_binding
                    .get(sym)
                    .is_some_and(|b| matches!(b, CrossCrateBinding::Global { .. }));
                let local_is_weak = local_fn_binding
                    .get(sym)
                    .is_some_and(|b| matches!(b, CrossCrateBinding::Weak { .. }))
                    || discardable_symbols.contains(sym);
                if new_is_global && local_is_weak && !local_is_global {
                    // Strong dependency definition strictly beats local weak definition!
                    local_weak_fn_overridden.insert(sym.clone());
                } else {
                    stats.deduped_weak_fns += 1;
                    continue;
                }
            }
            if let Some(existing) = dep_fn_owner.get_mut(sym.as_str()) {
                stats.deduped_weak_fns += 1;
                let existing_is_global = matches!(existing.1, CrossCrateBinding::Global { .. });
                if new_is_global && !existing_is_global {
                    *existing = (di, bind);
                }
            } else {
                dep_fn_owner.insert(sym.as_str(), (di, bind));
            }
        }
        for (sym, dep_obj) in &dep.all_data {
            let new_is_global = matches!(dep_obj.binding, DataBinding::Global { .. });
            if let Some(local_obj) = all_data.get(sym) {
                let local_is_weak = matches!(local_obj.binding, DataBinding::Weak { .. });
                if new_is_global && local_is_weak {
                    // Strong dependency data strictly beats local weak data!
                    local_weak_data_overridden.insert(sym.clone());
                } else {
                    continue;
                }
            }
            if let Some(existing) = dep_data_owner.get_mut(sym.as_str()) {
                let existing_is_global = matches!(existing.1, DataBinding::Global { .. });
                if new_is_global && !existing_is_global {
                    *existing = (di, dep_obj.binding);
                }
            } else {
                dep_data_owner.insert(sym.as_str(), (di, dep_obj.binding));
            }
        }
    }
    // Remove local weak definitions that were overridden by a strong dependency definition.
    if !local_weak_fn_overridden.is_empty() {
        for sym in &local_weak_fn_overridden {
            pipeline_input.s_irs.remove(sym);
            pipeline_input.summaries.remove(sym);
            discardable_symbols.remove(sym);
        }
        pipeline_input
            .work_symbols
            .retain(|s| !local_weak_fn_overridden.contains(s));
        all_fns.retain(|(s, _)| !local_weak_fn_overridden.contains(s));
    }
    if !local_weak_data_overridden.is_empty() {
        for sym in &local_weak_data_overridden {
            all_data.remove(sym);
        }
        data_order.retain(|s| !local_weak_data_overridden.contains(s));
    }

    // Pin all opaque-boundary symbols in roots so they are never internalized or pruned.
    pipeline_input.cha_table.scope = crate::LtoScope::WholeProgramFat;
    for pin in opaque_pins {
        pipeline_input.root_symbols.insert(pin.clone());
    }

    // 2. Pre-clone whole-program reachability BFS over local + dependency IR & data.
    let mut live_syms: HashSet<String> = HashSet::default();
    let mut bfs: Vec<String> = Vec::new();
    let mut seed = |s: &str| {
        if live_syms.insert(s.to_owned()) {
            bfs.push(s.to_owned());
        }
    };

    for sym in &pipeline_input.root_symbols {
        seed(sym);
    }
    for sym in &pipeline_input.address_taken {
        seed(sym);
    }
    for sym in &pipeline_input.adapter_targets {
        seed(sym);
    }
    for sym in &asm_symbols {
        seed(sym);
    }
    // Non-private exported symbols in dependencies (e.g. `#[no_mangle]`, `#[used]`,
    // `#[export_name]`, `#[rustc_std_internal_symbol]`) must remain roots!
    for (di, dep) in sorted_deps.iter().enumerate() {
        for (sym, bind) in &dep.fn_bindings {
            if *bind != CrossCrateBinding::Local
                && !dep.rust_private_symbols.contains(sym)
                && !dep.discardable_symbols.contains(sym)
                && dep_fn_owner.get(sym.as_str()).is_some_and(|&(owner, _)| owner == di)
            {
                pipeline_input.root_symbols.insert(sym.clone());
                seed(sym);
            }
        }
        for (sym, obj) in &dep.all_data {
            if obj.binding != DataBinding::Local
                && !dep.rust_private_symbols.contains(sym)
                && dep_data_owner
                    .get(sym.as_str())
                    .is_some_and(|&(owner, _)| owner == di)
            {
                pipeline_input.root_symbols.insert(sym.clone());
                seed(sym);
            }
        }
    }

    while let Some(sym) = bfs.pop() {
        // Follow function references.
        if let Some(func) = pipeline_input.s_irs.get(&sym) {
            for_each_referenced_symbol(func, |target| {
                if live_syms.insert(target.to_owned()) {
                    bfs.push(target.to_owned());
                }
            });
        } else if let Some(&(di, _)) = dep_fn_owner.get(sym.as_str())
            && let Some(func) = sorted_deps[di].s_irs.get(&sym)
        {
            for_each_referenced_symbol(func, |target| {
                if live_syms.insert(target.to_owned()) {
                    bfs.push(target.to_owned());
                }
            });
        }

        // Follow data relocations.
        if let Some(obj) = all_data.get(&sym) {
            for r in &obj.relocations {
                if live_syms.insert(r.target.clone()) {
                    bfs.push(r.target.clone());
                }
            }
        } else if let Some(&(di, _)) = dep_data_owner.get(sym.as_str())
            && let Some(obj) = sorted_deps[di].all_data.get(&sym)
        {
            for r in &obj.relocations {
                if live_syms.insert(r.target.clone()) {
                    bfs.push(r.target.clone());
                }
            }
        }
    }

    // 3. Clone ONLY live dependency functions & data into the unified whole-program module,
    //    internalizing every Rust-private non-root non-asm non-opaque function!
    let mut existing_fns: HashSet<String> = all_fns.iter().map(|(s, _)| s.clone()).collect();
    let mut rust_private_data: HashSet<String> = HashSet::default();

    for (di, dep) in sorted_deps.iter().enumerate() {
        // Merge live data objects in deterministic crate order.
        for dsym in &dep.data_order {
            if !live_syms.contains(dsym)
                || !dep_data_owner
                    .get(dsym.as_str())
                    .is_some_and(|&(owner, _)| owner == di)
            {
                continue;
            }
            if let Some(obj) = dep.all_data.get(dsym) {
                let is_priv_data =
                    dep.rust_private_symbols.contains(dsym) || obj.binding == DataBinding::Local;
                if is_priv_data {
                    rust_private_data.insert(dsym.clone());
                }
                if !obj.relocations.is_empty() {
                    let mut targets = Vec::with_capacity(obj.relocations.len());
                    for r in &obj.relocations {
                        pipeline_input.address_taken.insert(r.target.clone());
                        targets.push(r.target.clone());
                    }
                    pipeline_input
                        .data_reloc_targets
                        .insert(dsym.clone(), targets);
                }
                let mut merged_obj = obj.clone();
                if is_priv_data
                    && !pipeline_input.root_symbols.contains(dsym)
                    && !opaque_pins.contains(dsym)
                    && !asm_symbols.contains(dsym)
                {
                    merged_obj.binding = DataBinding::Local;
                }
                data_order.push(dsym.clone());
                all_data.insert(dsym.clone(), merged_obj);
            }
        }

        // Merge live functions in deterministic crate order.
        for (sym, orig_bind) in &dep.fn_bindings {
            if !live_syms.contains(sym)
                || !dep_fn_owner
                    .get(sym.as_str())
                    .is_some_and(|&(owner, _)| owner == di)
            {
                continue;
            }
            let Some(func) = dep.s_irs.get(sym) else {
                continue;
            };
            stats.live_dep_fns += 1;

            let can_internalize = (dep.internal_symbols.contains(sym)
                || dep.rust_private_symbols.contains(sym))
                && !pipeline_input.root_symbols.contains(sym)
                && !opaque_pins.contains(sym)
                && !asm_symbols.contains(sym);

            let final_bind = if can_internalize {
                if !dep.internal_symbols.contains(sym) {
                    stats.internalized_fns += 1;
                }
                pipeline_input.internal_symbols.insert(sym.clone());
                CrossCrateBinding::Local
            } else {
                if dep.discardable_symbols.contains(sym) {
                    discardable_symbols.insert(sym.clone());
                }
                *orig_bind
            };

            pipeline_input.s_irs.insert(sym.clone(), func.clone());
            if let Some(sum) = dep.summaries.get(sym) {
                pipeline_input.summaries.insert(sym.clone(), sum.clone());
            }
            pipeline_input.work_symbols.push(sym.clone());
            if existing_fns.insert(sym.clone()) {
                all_fns.push((sym.clone(), final_bind));
            }
            if dep.address_taken.contains(sym) {
                pipeline_input.address_taken.insert(sym.clone());
            }
            if dep.no_inline_symbols.contains(sym) {
                pipeline_input.no_inline_symbols.insert(sym.clone());
            }
            if dep.always_inline_symbols.contains(sym) {
                pipeline_input.always_inline_symbols.insert(sym.clone());
            }
            if dep.hint_inline_symbols.contains(sym) {
                pipeline_input.hint_inline_symbols.insert(sym.clone());
            }
            if let Some(tf) = dep.target_feature_masks.get(sym) {
                pipeline_input
                    .target_feature_masks
                    .insert(sym.clone(), tf.clone());
            }
        }
    }

    stats.pruned_dep_fns = total_dep_fns.saturating_sub(stats.live_dep_fns + stats.deduped_weak_fns);

    // 4. Populate `freeze_private_statics` & `freeze_pinned_statics` so `run_crate_pipeline`
    //    executes `freeze_unwritten_statics` right after Phase 1.5 CGSCC inlining (once thin
    //    `core::sync::atomic` wrappers have been inlined into their callers!).
    if pipeline_input.optimize {
        for (sym, obj) in &all_data {
            if obj.binding == DataBinding::Local {
                rust_private_data.insert(sym.clone());
            }
        }
        pipeline_input.freeze_private_statics = rust_private_data;
        let mut pinned = asm_symbols;
        for pin in opaque_pins {
            pinned.insert(pin.clone());
        }
        if !kfrc_cfg_ir::PassEnv::get().is_disabled("lto_local_rodata") {
            for func in pipeline_input.s_irs.values_mut() {
                mark_local_rodata(func, &all_data, &pinned);
            }
        }
        pipeline_input.freeze_pinned_statics = pinned;
    }

    // Recompute module-wide `fnattrs` across the unified whole-program call graph.
    crate::summary::compute_module_fnattrs(&pipeline_input.s_irs, &mut pipeline_input.summaries);

    WholeProgramMergeOutput {
        pipeline_input,
        all_fns,
        all_data,
        data_order,
        discardable_symbols,
        stats,
    }
}

/// Only after owner resolution and internalization can we trust the storage
/// behind a named static in another crate. Keep its single definition in the
/// merged module; do not import bytes or propagate the domain through loads.
fn mark_local_rodata(
    f: &mut Function,
    data: &HashMap<String, DataObject>,
    pinned: &HashSet<String>,
) {
    for i in 0..f.num_insts() {
        let r = &f.insts()[i];
        if r.is_dead() || r.alias == AliasDomain::READONLY_CONST {
            continue;
        }
        let symbol = match r.op {
            Opcode::SymbolAddr => r.aux as usize,
            Opcode::Const => match f.consts.get(r.aux as usize) {
                Some(ConstData::SymbolAddress { symbol, .. }) => symbol.index(),
                _ => continue,
            },
            _ => continue,
        };
        let name = &f.symbols[symbol];
        if let Some(obj) = data.get(name)
            && obj.binding == DataBinding::Local
            && !obj.writable
            && !obj.thread_local
            && !pinned.contains(name)
            && !f.weak_extern_symbols.contains(name)
        {
            f.insts_mut()[i].alias = AliasDomain::READONLY_CONST;
        }
    }
}

/// Whole-program `globalopt` pass (adapted from Forge `freeze_unwritten_statics` for S-IR):
///
/// Marks a live, non-TLS, Rust-private writable static as read-only (`writable = false`) when
/// no live data relocation holds its address and every use of its address across all live functions
/// is a pure read (`Load`, `AtomicCallKind::Load`, or source of `CopyBytes`).
///
/// Atomic loads targeting frozen statics are downgraded to plain `Opcode::Load` with
/// `AliasDomain::READONLY_CONST`, allowing `forward/reduce.rs` to fold them to constants!
pub fn freeze_unwritten_statics(
    s_irs: &mut HashMap<String, Function>,
    all_data: &mut HashMap<String, DataObject>,
    rust_private_data: &HashSet<String>,
    root_symbols: &BTreeSet<String>,
    asm_symbols: &HashSet<String>,
    opaque_pins: &HashSet<String>,
) -> (usize, usize) {
    let mut candidates: HashSet<String> = HashSet::default();
    for (sym, obj) in all_data.iter() {
        if obj.writable
            && !obj.thread_local
            && rust_private_data.contains(sym)
            && !root_symbols.contains(sym)
            && !asm_symbols.contains(sym)
            && !opaque_pins.contains(sym)
        {
            candidates.insert(sym.clone());
        }
    }
    if candidates.is_empty() {
        return (0, 0);
    }

    // Any static whose address is stored in another data object could be loaded and written through.
    for obj in all_data.values() {
        for r in &obj.relocations {
            candidates.remove(&r.target);
        }
    }
    if candidates.is_empty() {
        return (0, 0);
    }

    // Scan every live function: disqualify any candidate whose address escapes or is written to.
    let mut disqualified: HashSet<String> = HashSet::default();
    for func in s_irs.values() {
        // Track which SSA values directly hold the address of a candidate static.
        let mut val_sym: Vec<Option<&str>> = vec![None; func.num_insts()];
        let mut any_cand_in_fn = false;

        // Propagate static-address provenance to fixpoint (handles arbitrary block order).
        loop {
            let mut changed = false;
            for block in &func.blocks {
                for &v in &block.insts {
                    let rec = func.inst(v);
                    if rec.is_dead() || val_sym[v.index()].is_some() {
                        continue;
                    }
                    let derived = match rec.op {
                        Opcode::SymbolAddr => func
                            .symbols
                            .get(rec.aux as usize)
                            .filter(|s| candidates.contains(s.as_str()))
                            .map(String::as_str),
                        Opcode::Const => {
                            if let Some(ConstData::SymbolAddress { symbol, .. }) =
                                func.consts.get(rec.aux as usize)
                            {
                                func.symbols
                                    .get(symbol.index())
                                    .filter(|s| candidates.contains(s.as_str()))
                                    .map(String::as_str)
                            } else {
                                None
                            }
                        }
                        Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                            val_sym.get(rec.a as usize).copied().flatten()
                        }
                        Opcode::Cast
                            if matches!(
                                decode_cast(rec.aux),
                                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                            ) =>
                        {
                            val_sym.get(rec.a as usize).copied().flatten()
                        }
                        _ => None,
                    };
                    if let Some(s) = derived {
                        val_sym[v.index()] = Some(s);
                        any_cand_in_fn = true;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        if !any_cand_in_fn {
            continue;
        }

        // Verify every use of any tracked static-address value is strictly read-only.
        for block in &func.blocks {
            // Returning or passing a candidate address across a CFG block param is conservatively
            // treated as escaping (avoids inter-block provenance tracking complexity).
            block.term.for_each_target(|t| {
                for &arg in func.edge_arg_slice(t.args) {
                    if let Some(s) = val_sym.get(arg.index()).copied().flatten() {
                        disqualified.insert(s.to_owned());
                    }
                }
            });
            if let crate::ir::Terminator::Return(Some(rv)) = block.term
                && let Some(s) = val_sym.get(rv.index()).copied().flatten()
            {
                disqualified.insert(s.to_owned());
            }

            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    // Pure address derivation / propagation already tracked above.
                    Opcode::Copy | Opcode::FieldAddr => {}
                    Opcode::IndexAddr => {
                        if let Some(s) = val_sym.get(rec.b as usize).copied().flatten() {
                            disqualified.insert(s.to_owned());
                        }
                    }
                    Opcode::Cast => {
                        if !matches!(
                            decode_cast(rec.aux),
                            kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                        ) && let Some(s) = val_sym.get(rec.a as usize).copied().flatten()
                        {
                            disqualified.insert(s.to_owned());
                        }
                    }
                    // Plain load reads through `rec.a` — safe!
                    Opcode::Load => {}
                    // CopyBytes: safe only when candidate is `src` (`extra[1]`), never `dst` (`extra[0]`).
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if let Some(&dst) = args.first()
                            && let Some(s) = val_sym.get(dst as usize).copied().flatten()
                        {
                            disqualified.insert(s.to_owned());
                        }
                        if let Some(&cnt) = args.get(2)
                            && let Some(s) = val_sym.get(cnt as usize).copied().flatten()
                        {
                            disqualified.insert(s.to_owned());
                        }
                    }
                    // Direct call: safe ONLY if it is a 1-arg `AtomicCallKind::Load` taking the static addr.
                    Opcode::Call => {
                        let args = func.extra_slice(rec.a, rec.b);
                        let is_atomic_load = args.len() == 1
                            && matches!(
                                func.callees.get(rec.aux as usize).and_then(|c| c.atomic_kind),
                                Some(AtomicCallKind::Load { .. })
                            );
                        if !is_atomic_load {
                            for &arg in args {
                                if let Some(s) = val_sym.get(arg as usize).copied().flatten() {
                                    disqualified.insert(s.to_owned());
                                }
                            }
                        }
                    }
                    // InlineAsm / Store / CallIndirect / SimdWide / anything else: disqualify all operands.
                    _ => {
                        func.for_each_operand(v, |op_v| {
                            if let Some(s) = val_sym.get(op_v.index()).copied().flatten() {
                                disqualified.insert(s.to_owned());
                            }
                        });
                        if rec.op == Opcode::InlineAsm
                            && let Some(asm) = func.inline_asms.get(rec.aux as usize)
                        {
                            for op in &asm.operands {
                                if let IrAsmOperand::SymStatic(s) | IrAsmOperand::SymFn(s) = op {
                                    disqualified.insert(s.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for bad in &disqualified {
        candidates.remove(bad);
    }
    if candidates.is_empty() {
        return (0, 0);
    }

    // Freeze surviving unwritten statics to ReadOnly.
    let mut frozen_count = 0usize;
    for sym in &candidates {
        if let Some(obj) = all_data.get_mut(sym) {
            obj.writable = false;
            frozen_count += 1;
        }
    }

    // Downgrade `AtomicCallKind::Load` on frozen statics into plain `Opcode::Load` with
    // `AliasDomain::READONLY_CONST`, tag plain `Load`s as `READONLY_CONST`, and attach
    // frozen `DataObject`s to `func.data_objects` so `path_mem.rs` folds reads to constants!
    let mut downgraded = 0usize;
    for func in s_irs.values_mut() {
        let mut val_frozen: Vec<Option<String>> = vec![None; func.num_insts()];
        let mut touched_syms: HashSet<String> = HashSet::default();
        loop {
            let mut changed = false;
            for block in &func.blocks {
                for &v in &block.insts {
                    let rec = func.inst(v);
                    if rec.is_dead() || val_frozen[v.index()].is_some() {
                        continue;
                    }
                    let derived = match rec.op {
                        Opcode::SymbolAddr => func
                            .symbols
                            .get(rec.aux as usize)
                            .filter(|s| candidates.contains(s.as_str()))
                            .cloned(),
                        Opcode::Const => {
                            if let Some(ConstData::SymbolAddress { symbol, .. }) =
                                func.consts.get(rec.aux as usize)
                            {
                                func.symbols
                                    .get(symbol.index())
                                    .filter(|s| candidates.contains(s.as_str()))
                                    .cloned()
                            } else {
                                None
                            }
                        }
                        Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                            val_frozen.get(rec.a as usize).and_then(|o| o.clone())
                        }
                        Opcode::Cast
                            if matches!(
                                decode_cast(rec.aux),
                                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                            ) =>
                        {
                            val_frozen.get(rec.a as usize).and_then(|o| o.clone())
                        }
                        _ => None,
                    };
                    if let Some(sym) = derived {
                        touched_syms.insert(sym.clone());
                        val_frozen[v.index()] = Some(sym);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        if touched_syms.is_empty() {
            continue;
        }

        for sym in &touched_syms {
            if let Some(obj) = all_data.get(sym)
                && !func.data_objects.iter().any(|o| o.symbol == obj.symbol)
            {
                func.data_objects.push(obj.clone());
            }
        }

        for bi in 0..func.blocks.len() {
            let inst_ids: Vec<ValueId> = func.blocks[bi].insts.clone();
            for v in inst_ids {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::Load
                    && val_frozen.get(rec.a as usize).is_some_and(Option::is_some)
                {
                    func.insts_mut()[v.index()].alias = AliasDomain::READONLY_CONST;
                } else if rec.op == Opcode::Call
                    && matches!(
                        func.callees.get(rec.aux as usize).and_then(|c| c.atomic_kind),
                        Some(AtomicCallKind::Load { .. })
                    )
                {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() == 1
                        && val_frozen
                            .get(args[0] as usize)
                            .is_some_and(Option::is_some)
                    {
                        func.insts_mut()[v.index()] = InstRec::new(
                            Opcode::Load,
                            AliasDomain::READONLY_CONST,
                            0,
                            args[0],
                            0,
                        );
                        func.facts_mut()[v.index()] = ValueFact::Unknown;
                        downgraded += 1;
                    }
                }
            }
        }
    }

    (frozen_count, downgraded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{
        AtomicCallKind, CalleeDecl, CallingConv, ConstData, Function, InstRec, Opcode, Terminator,
        ValueFact, encode_binop,
    };
    use crate::pipeline::{SerialExecutor, run_crate_pipeline};
    use crate::summary::FunctionSummary;
    use kfrc_body::{
        BinaryOp, DataBinding, DataObject, FunctionAbi, IntegerWidth, PassMode, RecordedTypes,
        TypeShape,
    };

    fn make_u64_types() -> (Arc<RecordedTypes>, kfrc_body::TyId) {
        let mut rt = RecordedTypes::new();
        let u64_ty = rt.intern_shape(TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        });
        (Arc::new(rt), u64_ty)
    }

    /// Build `fn sym(x: u64) -> u64 { x + addend }` in its own fresh `RecordedTypes`.
    fn make_add_const_fn(sym: &str, addend: u64) -> (Arc<RecordedTypes>, Function) {
        let (rt, u64_ty) = make_u64_types();
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(sym, abi, u64_ty, RecordedTypes::with_base(Arc::clone(&rt)));
        let bb = f.new_block();
        let p0 = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.param_values.push(p0);
        f.param_tys.push(u64_ty);
        let c_id = f.add_const(ConstData::Scalar(u128::from(addend)));
        let cv = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c_id.0, 0, 0),
            u64_ty,
            ValueFact::Const(addend),
        );
        let sum = f.append_inst(
            bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                p0.0,
                cv.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(sum));
        (rt, f)
    }

    /// Build `fn caller(x: u64) -> u64 { callee(x) }` in its own fresh `RecordedTypes`.
    fn make_call_u64_fn(sym: &str, callee_sym: &str) -> (Arc<RecordedTypes>, Function) {
        let (rt, u64_ty) = make_u64_types();
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(
            sym,
            abi.clone(),
            u64_ty,
            RecordedTypes::with_base(Arc::clone(&rt)),
        );
        let bb = f.new_block();
        let p0 = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.param_values.push(p0);
        f.param_tys.push(u64_ty);
        let cid = f.add_callee(CalleeDecl {
            symbol: callee_sym.to_owned(),
            abi,
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[p0.0]);
        let res = f.append_inst(
            bb,
            InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, es, el),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(res));
        (rt, f)
    }

    fn make_empty_unit(name: &str, crate_id: u64) -> InMemCrateUnit {
        InMemCrateUnit {
            crate_name: name.to_owned(),
            crate_id,
            rlib_path: None,
            s_irs: HashMap::default(),
            summaries: HashMap::default(),
            all_data: HashMap::default(),
            data_order: Vec::new(),
            fn_bindings: Vec::new(),
            internal_symbols: HashSet::default(),
            rust_private_symbols: HashSet::default(),
            discardable_symbols: HashSet::default(),
            address_taken: HashSet::default(),
            asm_symbols: HashSet::default(),
            no_inline_symbols: HashSet::default(),
            always_inline_symbols: HashSet::default(),
            hint_inline_symbols: HashSet::default(),
            target_feature_masks: HashMap::default(),
            runtime_specs: Vec::new(),
            is_deferred_stub: false,
        }
    }

    #[test]
    fn thin_import_inlines_across_separate_recorded_types_and_guards_local_refs() {
        // Upstream crate A:
        // - `dep_add7`: public leaf -> eligible for Thin-Import!
        // - `dep_calls_tiny_local`: calls tiny non-addr-taken `dep_tiny_local` -> imported WITH
        //   private local helper (and omitted by GlobalDCE once inlined)!
        // - `dep_calls_local`: calls `dep_local_helper` (Internal + address_taken) -> MUST be rejected!
        let mut dep = make_empty_unit("dep_a", 0xA001);
        let (_rt1, add7) = make_add_const_fn("dep_add7", 7);
        let (_rt2, local_h) = make_add_const_fn("dep_local_helper", 3);
        let (_rt3, calls_local) = make_call_u64_fn("dep_calls_local", "dep_local_helper");
        let (_rt4, tiny_h) = make_add_const_fn("dep_tiny_local", 11);
        let (_rt5, calls_tiny) = make_call_u64_fn("dep_calls_tiny_local", "dep_tiny_local");
        dep.summaries
            .insert("dep_add7".into(), FunctionSummary::compute(&add7));
        dep.summaries
            .insert("dep_local_helper".into(), FunctionSummary::compute(&local_h));
        dep.summaries.insert(
            "dep_calls_local".into(),
            FunctionSummary::compute(&calls_local),
        );
        dep.summaries
            .insert("dep_tiny_local".into(), FunctionSummary::compute(&tiny_h));
        dep.summaries.insert(
            "dep_calls_tiny_local".into(),
            FunctionSummary::compute(&calls_tiny),
        );
        dep.s_irs.insert("dep_add7".into(), add7);
        dep.s_irs.insert("dep_local_helper".into(), local_h);
        dep.s_irs.insert("dep_calls_local".into(), calls_local);
        dep.s_irs.insert("dep_tiny_local".into(), tiny_h);
        dep.s_irs.insert("dep_calls_tiny_local".into(), calls_tiny);
        dep.internal_symbols.insert("dep_local_helper".into());
        dep.address_taken.insert("dep_local_helper".into());
        dep.internal_symbols.insert("dep_tiny_local".into());
        dep.fn_bindings
            .push(("dep_add7".into(), CrossCrateBinding::Global { hidden: false }));
        dep.fn_bindings
            .push(("dep_local_helper".into(), CrossCrateBinding::Local));
        dep.fn_bindings.push((
            "dep_calls_local".into(),
            CrossCrateBinding::Global { hidden: false },
        ));
        dep.fn_bindings
            .push(("dep_tiny_local".into(), CrossCrateBinding::Local));
        dep.fn_bindings.push((
            "dep_calls_tiny_local".into(),
            CrossCrateBinding::Global { hidden: false },
        ));
        let dep = Arc::new(dep);

        // Downstream crate B calls `dep_add7`, `dep_calls_tiny_local`, and `dep_calls_local`.
        let (_rt_b1, f1) = make_call_u64_fn("bin_call_add7", "dep_add7");
        let (_rt_b2, f2) = make_call_u64_fn("bin_call_local_wrap", "dep_calls_local");
        let (_rt_b3, f3) = make_call_u64_fn("bin_call_tiny_wrap", "dep_calls_tiny_local");
        let mut s_irs = HashMap::default();
        let mut summaries = HashMap::default();
        summaries.insert("bin_call_add7".into(), FunctionSummary::compute(&f1));
        summaries.insert("bin_call_local_wrap".into(), FunctionSummary::compute(&f2));
        summaries.insert("bin_call_tiny_wrap".into(), FunctionSummary::compute(&f3));
        s_irs.insert("bin_call_add7".into(), f1);
        s_irs.insert("bin_call_local_wrap".into(), f2);
        s_irs.insert("bin_call_tiny_wrap".into(), f3);
        let mut roots = BTreeSet::new();
        roots.insert("bin_call_add7".into());
        roots.insert("bin_call_local_wrap".into());
        roots.insert("bin_call_tiny_wrap".into());

        let mut input = CratePipelineInput {
            s_irs,
            summaries,
            work_symbols: vec![
                "bin_call_add7".into(),
                "bin_call_local_wrap".into(),
                "bin_call_tiny_wrap".into(),
            ],
            internal_symbols: HashSet::default(),
            address_taken: HashSet::default(),
            no_inline_symbols: HashSet::default(),
            always_inline_symbols: HashSet::default(),
            hint_inline_symbols: HashSet::default(),
            target_feature_masks: HashMap::default(),
            root_symbols: roots,
            adapter_targets: HashSet::default(),
            data_reloc_targets: HashMap::default(),
            import_only_symbols: HashSet::default(),
            freeze_private_statics: HashSet::default(),
            freeze_pinned_statics: HashSet::default(),
            lazy_cold_only_symbols: HashSet::default(),
            cha_table: crate::ClosedChaTable::default(),
            optimize: true,
            inline: true,
            pre_opt: true,
            enable_merge_functions: false,
        };

        let mut thin_helpers = Vec::new();
        let stats = apply_inmem_thin_import(&mut input, &[dep], &mut thin_helpers);
        assert_eq!(stats.thin_bodies_imported, 2);
        assert_eq!(stats.thin_bodies_skipped_local_ref, 1);
        assert!(input.import_only_symbols.contains("dep_add7"));
        assert!(input.import_only_symbols.contains("dep_calls_tiny_local"));
        assert!(!input.import_only_symbols.contains("dep_calls_local"));
        assert_eq!(thin_helpers, vec!["dep_tiny_local".to_string()]);

        let out = run_crate_pipeline(input, None, &SerialExecutor).expect("pipeline ok");
        // Imported global symbols must NEVER be emitted as duplicates in crate B!
        assert!(!out.encoded_map.contains_key("dep_add7"));
        assert!(!out.encoded_map.contains_key("dep_calls_tiny_local"));
        // `dep_tiny_local` was fully inlined and must be omitted by GlobalDCE!
        assert!(!out.encoded_map.contains_key("dep_tiny_local"));
        // `bin_call_add7` and `bin_call_tiny_wrap` must have zero remaining call relocations!
        let enc_add7 = &out.encoded_map["bin_call_add7"];
        assert!(
            enc_add7.relocations.is_empty(),
            "expected dep_add7 to be inlined, got relocs: {:?}",
            enc_add7.relocations
        );
        let enc_tiny = &out.encoded_map["bin_call_tiny_wrap"];
        assert!(
            enc_tiny.relocations.is_empty(),
            "expected dep_calls_tiny_local -> dep_tiny_local to be inlined, got relocs: {:?}",
            enc_tiny.relocations
        );
        // `bin_call_local_wrap` must keep its call to `dep_calls_local` (address-taken local ref).
        let enc_wrap = &out.encoded_map["bin_call_local_wrap"];
        assert!(
            enc_wrap
                .relocations
                .iter()
                .any(|r| r.target == "dep_calls_local")
        );
    }

    #[test]
    fn fat_lto_prunes_dead_internalizes_respects_target_features_and_pins_opaque() {
        let mut dep = make_empty_unit("dep_fat", 0xB002);
        let (_, local_h) = make_add_const_fn("dep_local_h", 5);
        let (_, pub_wrap) = make_call_u64_fn("dep_pub_wrap", "dep_local_h");
        let (_, avx2_fn) = make_add_const_fn("dep_avx2_leaf", 9);
        let (_, dead_fn) = make_add_const_fn("dep_dead_unused", 99);
        let (_, opaque_used) = make_add_const_fn("dep_opaque_used", 42);

        for (name, f, bind, is_priv) in [
            ("dep_local_h", local_h, CrossCrateBinding::Local, true),
            (
                "dep_pub_wrap",
                pub_wrap,
                CrossCrateBinding::Global { hidden: false },
                true,
            ),
            (
                "dep_avx2_leaf",
                avx2_fn,
                CrossCrateBinding::Global { hidden: false },
                true,
            ),
            (
                "dep_dead_unused",
                dead_fn,
                CrossCrateBinding::Global { hidden: false },
                true,
            ),
            (
                "dep_opaque_used",
                opaque_used,
                CrossCrateBinding::Global { hidden: false },
                true,
            ),
        ] {
            dep.summaries
                .insert(name.into(), FunctionSummary::compute(&f));
            dep.s_irs.insert(name.into(), f);
            dep.fn_bindings.push((name.into(), bind));
            if bind == CrossCrateBinding::Local {
                dep.internal_symbols.insert(name.into());
            }
            if is_priv {
                dep.rust_private_symbols.insert(name.into());
            }
        }
        // Mark `dep_avx2_leaf` as requiring AVX2 so baseline caller must NOT inline it.
        let mut avx2_tf = kfrc_cfg_ir::TargetFeatureSet::baseline();
        avx2_tf.enable("avx2");
        dep.target_feature_masks
            .insert("dep_avx2_leaf".into(), avx2_tf);
        let dep = Arc::new(dep);

        // Binary crate calls `dep_pub_wrap` (baseline) and `dep_avx2_leaf` (baseline -> AVX2!).
        let (_, bin_wrap) = make_call_u64_fn("main_wrap", "dep_pub_wrap");
        let (_, bin_avx2) = make_call_u64_fn("main_avx2", "dep_avx2_leaf");
        let mut s_irs = HashMap::default();
        let mut summaries = HashMap::default();
        summaries.insert("main_wrap".into(), FunctionSummary::compute(&bin_wrap));
        summaries.insert("main_avx2".into(), FunctionSummary::compute(&bin_avx2));
        s_irs.insert("main_wrap".into(), bin_wrap);
        s_irs.insert("main_avx2".into(), bin_avx2);
        let mut roots = BTreeSet::new();
        roots.insert("main_wrap".into());
        roots.insert("main_avx2".into());

        let local = WholeProgramLocalInput {
            pipeline_input: CratePipelineInput {
                s_irs,
                summaries,
                work_symbols: vec!["main_wrap".into(), "main_avx2".into()],
                internal_symbols: HashSet::default(),
                address_taken: HashSet::default(),
                no_inline_symbols: HashSet::default(),
                always_inline_symbols: HashSet::default(),
                hint_inline_symbols: HashSet::default(),
                target_feature_masks: HashMap::default(),
                root_symbols: roots,
                adapter_targets: HashSet::default(),
                data_reloc_targets: HashMap::default(),
                import_only_symbols: HashSet::default(),
                freeze_private_statics: HashSet::default(),
                freeze_pinned_statics: HashSet::default(),
                lazy_cold_only_symbols: HashSet::default(),
                cha_table: crate::ClosedChaTable::default(),
                optimize: true,
                inline: true,
                pre_opt: true,
                enable_merge_functions: false,
            },
            all_fns: vec![
                ("main_wrap".into(), CrossCrateBinding::Global { hidden: false }),
                ("main_avx2".into(), CrossCrateBinding::Global { hidden: false }),
            ],
            all_data: HashMap::default(),
            data_order: Vec::new(),
            discardable_symbols: HashSet::default(),
            asm_symbols: HashSet::default(),
        };

        let mut opaque_pins = HashSet::default();
        opaque_pins.insert("dep_opaque_used".to_owned());

        let merged = merge_whole_program_lto(local, &[dep], &opaque_pins);
        // Dead function must be pruned BEFORE cloning!
        assert!(!merged.pipeline_input.s_irs.contains_key("dep_dead_unused"));
        assert_eq!(merged.stats.pruned_dep_fns, 1);
        // Rust-private `dep_pub_wrap` and `dep_avx2_leaf` internalized; opaque-pinned kept Global!
        assert!(merged.pipeline_input.internal_symbols.contains("dep_pub_wrap"));
        assert!(
            !merged
                .pipeline_input
                .internal_symbols
                .contains("dep_opaque_used")
        );
        assert!(merged.pipeline_input.root_symbols.contains("dep_opaque_used"));

        let mut all_data = merged.all_data;
        let out = run_crate_pipeline(merged.pipeline_input, Some(&mut all_data), &SerialExecutor)
            .expect("fat lto pipeline ok");
        // `main_wrap` inlined BOTH `dep_pub_wrap` AND `dep_local_h`!
        assert!(
            out.encoded_map["main_wrap"].relocations.is_empty(),
            "expected 2-hop cross-crate inline through local helper, got: {:?}",
            out.encoded_map["main_wrap"].relocations
        );
        // `main_avx2` MUST NOT inline `dep_avx2_leaf` across target_feature boundary!
        assert!(
            out.encoded_map["main_avx2"]
                .relocations
                .iter()
                .any(|r| r.target == "dep_avx2_leaf")
        );
        // Opaque-pinned symbol MUST be emitted!
        assert!(out.encoded_map.contains_key("dep_opaque_used"));
    }

    #[test]
    fn lto_only_trusts_resolved_private_readonly_addresses() {
        let (_, mut f) = make_add_const_fn("reader", 1);
        let ty = f.param_tys[0];
        let mut data = HashMap::default();
        let pinned = HashSet::from_iter(["pinned".to_owned()]);
        f.weak_extern_symbols.insert("weak".into());
        let mut cases = Vec::new();
        for name in [
            "table", "global", "mutable", "tls", "weak", "pinned", "missing",
        ] {
            if name != "missing" {
                data.insert(name.to_owned(), DataObject {
                    symbol: name.to_owned(),
                    binding: if name == "global" {
                        DataBinding::Global { hidden: false }
                    } else {
                        DataBinding::Local
                    },
                    writable: name == "mutable",
                    thread_local: name == "tls",
                    bytes: vec![0; 16].into(),
                    ..DataObject::default()
                });
            }
            for offset in [0, 4] {
                cases.push((name, f.alloc_symbol_address(name, offset, ty)));
            }
        }
        mark_local_rodata(&mut f, &data, &pinned);
        for (name, addr) in cases {
            let expected = if name == "table" {
                AliasDomain::READONLY_CONST
            } else {
                AliasDomain::SHARED_UNKNOWN
            };
            assert_eq!(f.ptr_access_alias(addr), expected, "{name}");
        }
        assert!(f.data_objects.is_empty());
    }

    #[test]
    fn freeze_unwritten_statics_folds_atomic_read_and_preserves_written_static() {
        let (rt, u64_ty) = make_u64_types();
        let mut rt_mut = RecordedTypes::with_base(Arc::clone(&rt));
        let ptr_ty = rt_mut.intern_shape(TypeShape::RawPointer {
            mutability: kfrc_body::Mutability::Mut,
            pointee: u64_ty,
        });

        let abi_ret_u64 = FunctionAbi {
            args: Vec::new(),
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let atomic_load_abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };

        // Function reading unwritten atomic static `STATIC_UNWRITTEN` (init = 123).
        let mut reader = Function::new("read_unwritten", abi_ret_u64.clone(), u64_ty, rt_mut.clone());
        let bb = reader.new_block();
        let sid = reader.intern_symbol("STATIC_UNWRITTEN");
        let addr = reader.append_inst(
            bb,
            InstRec::new(Opcode::SymbolAddr, AliasDomain::NONE, sid.0, 0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        let cid = reader.add_callee(CalleeDecl {
            symbol: "__kfrc_atomic_load_u64".into(),
            abi: atomic_load_abi,
            calling_conv: CallingConv::SysV,
            atomic_kind: Some(AtomicCallKind::Load {
                bytes: 8,
                signed: false,
            }),
        });
        let (es, el) = reader.push_extra(&[addr.0]);
        let val = reader.append_inst(
            bb,
            InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, es, el),
            u64_ty,
            ValueFact::Unknown,
        );
        reader.blocks[bb.index()].term = Terminator::Return(Some(val));

        // Function writing to `STATIC_WRITTEN`.
        let mut writer = Function::new(
            "write_static",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            u64_ty,
            rt_mut,
        );
        let wbb = writer.new_block();
        let wp0 = writer.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        writer.param_values.push(wp0);
        writer.param_tys.push(u64_ty);
        let wsid = writer.intern_symbol("STATIC_WRITTEN");
        let waddr = writer.append_inst(
            wbb,
            InstRec::new(Opcode::SymbolAddr, AliasDomain::NONE, wsid.0, 0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        writer.append_inst(
            wbb,
            InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, waddr.0, wp0.0),
            u64_ty,
            ValueFact::Unknown,
        );
        writer.blocks[wbb.index()].term = Terminator::Return(None);

        let mut s_irs = HashMap::default();
        s_irs.insert("read_unwritten".into(), reader);
        s_irs.insert("write_static".into(), writer);

        let mut all_data = HashMap::default();
        all_data.insert(
            "STATIC_UNWRITTEN".into(),
            DataObject {
                symbol: "STATIC_UNWRITTEN".into(),
                binding: DataBinding::Local,
                writable: true,
                thread_local: false,
                unnamed_address: false,
                align: 8,
                bytes: 123u64.to_le_bytes().to_vec().into(),
                relocations: Vec::new(),
            },
        );
        all_data.insert(
            "STATIC_WRITTEN".into(),
            DataObject {
                symbol: "STATIC_WRITTEN".into(),
                binding: DataBinding::Local,
                writable: true,
                thread_local: false,
                unnamed_address: false,
                align: 8,
                bytes: 0u64.to_le_bytes().to_vec().into(),
                relocations: Vec::new(),
            },
        );

        let mut rust_priv = HashSet::default();
        rust_priv.insert("STATIC_UNWRITTEN".into());
        rust_priv.insert("STATIC_WRITTEN".into());

        let (frozen, downgraded) = freeze_unwritten_statics(
            &mut s_irs,
            &mut all_data,
            &rust_priv,
            &BTreeSet::new(),
            &HashSet::default(),
            &HashSet::default(),
        );
        assert_eq!(frozen, 1);
        assert_eq!(downgraded, 1);
        assert!(!all_data["STATIC_UNWRITTEN"].writable);
        assert!(all_data["STATIC_WRITTEN"].writable);

        // Optimizing `read_unwritten` must now constant-fold the load to `123` with ZERO memory refs!
        let (opt_reader, _) = crate::opt::optimize_function(
            s_irs.remove("read_unwritten").unwrap(),
            &crate::opt::forward::NoCallees,
            crate::opt::OptConfig::default(),
        );
        let lir_reader = crate::opt::lowering::lower_sir_to_lir(crate::SirFunction::new(opt_reader))
            .expect("reader should lower to LirFunction");
        let enc = crate::encode_lowered_function(&lir_reader);
        assert!(
            enc.relocations.is_empty(),
            "expected frozen atomic static load to fold to constant 123, got relocs: {:?}",
            enc.relocations
        );
    }
}
