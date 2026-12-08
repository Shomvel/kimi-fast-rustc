//! CFG-SSA codegen pipeline driving `kfrc-cfg` directly from rustc MIR:
//! `rustc MIR -> kfrc_body::Body -> parallel kfrc-cfg (flat RPO CFG-SSA + fused opt + direct x86-64)
//!   -> live-relocation dead internal function pruning -> kfrc-object (ELF)`.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_cfg::build::build_function;
use kfrc_cfg::opt::OptConfig;
use kfrc_cfg::opt::forward::MapCalleeProvider;
use kfrc_cfg::summary::FunctionSummary;
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_codegen_ssa::{CompiledModule, CrateInfo, ModuleKind};
use rustc_middle::mir::mono::{MonoItem, Visibility};
use rustc_middle::ty::{Instance, TyCtxt};
use rustc_session::config::{CrateType, OutputType};

use crate::{
    OngoingCodegen, OngoingModules, allocator, config, constants, convert, parallel, profile,
    shell_entry,
};

enum RuntimeSpec {
    Atomic(kfrc_cfg::runtime::AtomicOperation, u8, bool),
    Volatile(kfrc_cfg::runtime::VolatileOperation, u8, bool),
    VolatileCopy,
    Clmul,
}

struct AsyncCfgJob {
    crate_name: String,
    threads: usize,
    optimize: bool,
    inline: bool,
    pre_opt: bool,
    phase_timings: bool,
    t_start: Option<std::time::Instant>,
    t_collect: Option<std::time::Instant>,
    t_extract: Option<std::time::Instant>,
    pool: parallel::WorkPool,
    built: Vec<Result<(String, kfrc_cfg::ir::Function, FunctionSummary), String>>,
    all_fns: Vec<(String, SymbolBinding)>,
    output_shards: Vec<(String, PathBuf)>,
    precomputed_entry: Option<(Option<String>, String, ObjectFunction)>,
    runtime_specs: Vec<(String, RuntimeSpec)>,
    internal_symbols: HashSet<String>,
    discardable_symbols: HashSet<String>,
    no_inline_symbols: HashSet<String>,
    always_inline_symbols: HashSet<String>,
    hint_inline_symbols: HashSet<String>,
    target_feature_masks: HashMap<String, u32>,
    root_symbols: BTreeSet<String>,
    adapters: BTreeMap<String, crate::shell_entry::CompiledFunction>,
    all_data: HashMap<String, kfrc_body::DataObject>,
    data_order: Vec<String>,
}

pub(crate) fn codegen_crate_cfg<'tcx>(tcx: TyCtxt<'tcx>) -> Box<dyn Any> {
    let cfg = config::get();
    let t_start = cfg.phase_timings.then(std::time::Instant::now);
    let max_threads = parallel::thread_limit()
        .unwrap_or_else(|error| tcx.dcx().fatal(error))
        .min(16);
    let crate_name = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE);
    let measurement = profile::start_total(crate_name.as_str());
    let outputs = tcx.output_filenames(());
    let invocation_temp = tcx.sess.invocation_temp.as_deref();
    let entry_plan =
        rustc_middle::ty::print::with_no_trimmed_paths!(shell_entry::UnitEntryPlan::new(tcx));
    let entry_symbol = tcx
        .entry_fn(())
        .map(|(entry, _)| tcx.symbol_name(Instance::mono(tcx, entry)).name.to_string());
    let partition = tcx.collect_and_partition_mono_items(());
    let t_collect = cfg.phase_timings.then(std::time::Instant::now);

    // Adaptive thread count: avoid spawning 12–16 threads for tiny crates, and reduce
    // oversubscription when Cargo's jobserver (`CARGO_MAKEFLAGS`) runs many rustc processes in parallel!
    let fn_count_est: usize = partition
        .codegen_units
        .iter()
        .map(|cgu| cgu.items().len())
        .sum();
    let under_jobserver = std::env::var_os("CARGO_MAKEFLAGS").is_some();
    let effective_max = if under_jobserver {
        if fn_count_est < 128 {
            max_threads.min(4)
        } else if fn_count_est < 512 {
            max_threads.min(6)
        } else {
            max_threads
        }
    } else {
        max_threads
    };
    let threads = fn_count_est.div_ceil(8).clamp(1, effective_max);
    let pool = parallel::WorkPool::new(threads);

    // Build exact compiler-synthesized atomic symbol table BEFORE streaming extraction so
    // background workers can immediately build + pre_opt_fast every extracted Body!
    let mut exact_atomic_symbols: HashMap<String, kfrc_cfg::ir::AtomicCallKind> =
        HashMap::default();
    exact_atomic_symbols.insert(
        crate::atomic::symbol(tcx, kfrc_cfg::runtime::AtomicOperation::Fence, 64, false),
        kfrc_cfg::ir::AtomicCallKind::Fence,
    );
    for (bits, bytes) in [(8u8, 1u8), (16, 2), (32, 4), (64, 8)] {
        for signed in [false, true] {
            exact_atomic_symbols.insert(
                crate::atomic::symbol(tcx, kfrc_cfg::runtime::AtomicOperation::Load, bits, signed),
                kfrc_cfg::ir::AtomicCallKind::Load { bytes, signed },
            );
            exact_atomic_symbols.insert(
                crate::atomic::symbol(tcx, kfrc_cfg::runtime::AtomicOperation::Store, bits, signed),
                kfrc_cfg::ir::AtomicCallKind::Store {
                    bytes,
                    seq_cst: true,
                },
            );
            exact_atomic_symbols.insert(
                crate::atomic::store_release_symbol(tcx, bits, signed),
                kfrc_cfg::ir::AtomicCallKind::Store {
                    bytes,
                    seq_cst: false,
                },
            );
        }
    }
    let shared_atomic_symbols = Arc::new(exact_atomic_symbols);

    // Start streaming `build + pre_opt_fast + FunctionSummary::compute` on worker threads
    // while the main thread extracts MIR bodies sequentially!
    let pre_opt = cfg.optimize;
    let mut build_stream = pool.start_stream({
        let atomic_syms = shared_atomic_symbols.clone();
        move |(body, dod_hints): (kfrc_body::Body, crate::dod_bridge::DodFunctionHints)| {
            let sym = body.symbol.clone();
            let mut func = build_function(&body).map_err(|e| format!("{sym}: {e}"))?;
            crate::dod_bridge::apply_dod_hints(&mut func, &dod_hints);
            for callee in &mut func.callees {
                if let Some(&kind) = atomic_syms.get(&callee.symbol) {
                    callee.atomic_kind = Some(kind);
                }
            }
            let func = if pre_opt {
                kfrc_cfg::opt::optimize_function(
                    func,
                    &kfrc_cfg::opt::forward::NoCallees,
                    OptConfig::pre_opt_fast(),
                )
                .0
            } else {
                func
            };
            let sum = FunctionSummary::compute(&func);
            Ok::<_, String>((sym, func, sum))
        }
    });

    let extract_cache = std::rc::Rc::new(std::cell::RefCell::new(
        convert::ExtractCache::default(),
    ));
    let mut seen_symbols: HashSet<String> = HashSet::default();
    let mut internal_symbols = HashSet::default();
    let mut discardable_symbols = HashSet::default();
    let mut no_inline_symbols = HashSet::default();
    let mut always_inline_symbols = HashSet::default();
    let mut hint_inline_symbols = HashSet::default();
    let mut target_feature_masks: HashMap<String, u32> = HashMap::default();
    let mut root_symbols = BTreeSet::new();
    if let Some(entry) = &entry_symbol {
        root_symbols.insert(entry.clone());
    }
    let mut adapters = BTreeMap::new();
    let mut all_fns: Vec<(String, SymbolBinding)> = Vec::with_capacity(fn_count_est);
    let mut primary_shard: Option<(String, PathBuf)> = None;
    let mut extra_shards: Vec<(String, PathBuf)> = Vec::with_capacity(3);
    let mut all_data: HashMap<String, kfrc_body::DataObject> = HashMap::default();
    let mut data_order: Vec<String> = Vec::new();

    for cgu in partition.codegen_units {
        let cgu_name = cgu.name().to_string();
        if cgu.is_primary() {
            if primary_shard.is_none() {
                let path = outputs.temp_path_for_cgu(OutputType::Object, &cgu_name, invocation_temp);
                primary_shard = Some((cgu_name, path));
            }
        } else if extra_shards.len() < 3 {
            let path = outputs.temp_path_for_cgu(OutputType::Object, &cgu_name, invocation_temp);
            extra_shards.push((cgu_name, path));
        }
        for (item, data) in cgu.items_in_deterministic_order(tcx) {
            match item {
                MonoItem::Fn(instance) => {
                    let symbol = tcx.symbol_name(instance).name.to_string();
                    let binding = match data.linkage {
                        rustc_hir::attrs::Linkage::Internal => {
                            internal_symbols.insert(symbol.clone());
                            SymbolBinding::Local
                        }
                        rustc_hir::attrs::Linkage::LinkOnceODR
                        | rustc_hir::attrs::Linkage::LinkOnceAny => {
                            // LLVM LangRef (`GlobalDCE`): `linkonce_odr` / `linkonce` generics
                            // are discardable when unreferenced from exported/WeakODR/data roots!
                            discardable_symbols.insert(symbol.clone());
                            SymbolBinding::Weak {
                                hidden: data.visibility == Visibility::Hidden,
                            }
                        }
                        rustc_hir::attrs::Linkage::WeakODR
                        | rustc_hir::attrs::Linkage::WeakAny => {
                            root_symbols.insert(symbol.clone());
                            SymbolBinding::Weak {
                                hidden: data.visibility == Visibility::Hidden,
                            }
                        }
                        _ => {
                            root_symbols.insert(symbol.clone());
                            SymbolBinding::Global {
                                hidden: data.visibility == Visibility::Hidden,
                            }
                        }
                    };

                    if seen_symbols.insert(symbol.clone()) {
                        all_fns.push((symbol.clone(), binding));
                        if let Some(adapter) = entry_plan.as_ref().and_then(|plan| {
                            rustc_middle::ty::print::with_no_trimmed_paths!(
                                plan.compile(tcx, instance)
                            )
                        }) {
                            root_symbols.insert(symbol.clone());
                            adapters.insert(symbol, adapter);
                        } else {
                            let fn_attrs = tcx.codegen_fn_attrs(instance.def_id());
                            if !fn_attrs.target_features.is_empty() {
                                let mut mask = 0u32;
                                // x86-64 SysV baseline always includes SSE2 (`0`), and higher SIMD
                                // tiers imply all lower tiers so `avx2` callers can inline `sse2`/`avx`
                                // helpers (e.g. `memchr`, `aho-corasick`, `regex-automata`)!
                                const SSE3: u32 = 1 << 1;
                                const SSSE3: u32 = (1 << 2) | SSE3;
                                const SSE41: u32 = (1 << 3) | SSSE3;
                                const SSE42: u32 = (1 << 4) | SSE41;
                                const AVX: u32 = (1 << 5) | SSE42;
                                const AVX2: u32 = (1 << 6) | AVX;
                                const AVX512F: u32 = (1 << 7) | AVX2;
                                for tf in &fn_attrs.target_features {
                                    mask |= match tf.name.as_str() {
                                        "sse2" => 0,
                                        "sse3" => SSE3,
                                        "ssse3" => SSSE3,
                                        "sse4.1" => SSE41,
                                        "sse4.2" => SSE42,
                                        "avx" => AVX,
                                        "avx2" => AVX2,
                                        "avx512f" => AVX512F,
                                        "avx512bw" => (1 << 8) | AVX512F,
                                        "avx512vl" => (1 << 9) | AVX512F,
                                        "pclmulqdq" => 1 << 10,
                                        "vpclmulqdq" => (1 << 11) | (1 << 10) | AVX512F,
                                        "bmi1" => 1 << 12,
                                        "bmi2" => 1 << 13,
                                        "popcnt" => 1 << 14,
                                        "lzcnt" => 1 << 15,
                                        "fma" => (1 << 16) | AVX,
                                        "aes" => 1 << 17,
                                        "sha" => 1 << 18,
                                        _ => 1 << 31,
                                    };
                                }
                                if mask != 0 {
                                    target_feature_masks.insert(symbol.clone(), mask);
                                }
                            }
                            let is_cold_fn = fn_attrs
                                .flags
                                .contains(rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags::COLD);
                            if fn_attrs.inline == rustc_hir::attrs::InlineAttr::Never || is_cold_fn
                            {
                                no_inline_symbols.insert(symbol.clone());
                            } else if fn_attrs.inline == rustc_hir::attrs::InlineAttr::Always
                                || (fn_attrs.inline == rustc_hir::attrs::InlineAttr::Hint
                                    && symbol.contains("9core_arch"))
                            {
                                always_inline_symbols.insert(symbol.clone());
                            } else if fn_attrs.inline == rustc_hir::attrs::InlineAttr::Hint {
                                hint_inline_symbols.insert(symbol.clone());
                            }
                            let body = rustc_middle::ty::print::with_no_trimmed_paths!(
                                convert::convert_instance_with_cache(
                                    tcx,
                                    &extract_cache,
                                    instance,
                                    symbol.clone(),
                                    is_cold_fn,
                                )
                            )
                            .unwrap_or_else(|error| {
                                tcx.dcx().fatal(format!(
                                    "kfrc-cfg: MIR conversion failed for `{symbol}`: {error}"
                                ))
                            });
                            if cfg.dump_body {
                                eprintln!("{body}");
                            }
                            for obj in &body.data_objects {
                                if !all_data.contains_key(&obj.symbol) {
                                    data_order.push(obj.symbol.clone());
                                    all_data.insert(obj.symbol.clone(), obj.clone());
                                }
                            }
                            let dod_hints = crate::dod_bridge::extract_dod_hints(
                                tcx,
                                instance.def_id(),
                                &symbol,
                            );
                            if dod_hints.is_cold_preserve_most {
                                no_inline_symbols.insert(symbol.clone());
                            }
                            build_stream.push((body, dod_hints));
                        }
                    }
                }
                MonoItem::Static(def_id) => {
                    let symbol = tcx.symbol_name(Instance::mono(tcx, def_id)).name;
                    let binding = match (data.linkage, data.visibility) {
                        (rustc_hir::attrs::Linkage::Internal, _) => kfrc_body::DataBinding::Local,
                        (
                            rustc_hir::attrs::Linkage::LinkOnceODR
                            | rustc_hir::attrs::Linkage::WeakODR
                            | rustc_hir::attrs::Linkage::LinkOnceAny
                            | rustc_hir::attrs::Linkage::WeakAny,
                            vis,
                        ) => kfrc_body::DataBinding::Weak {
                            hidden: vis == Visibility::Hidden,
                        },
                        (rustc_hir::attrs::Linkage::External, Visibility::Hidden) => {
                            kfrc_body::DataBinding::Global { hidden: true }
                        }
                        (rustc_hir::attrs::Linkage::External, Visibility::Default) => {
                            kfrc_body::DataBinding::Global { hidden: false }
                        }
                        (linkage, visibility) => tcx.dcx().fatal(format!(
                            "kfrc-cfg: static `{}` has unsupported linkage {linkage:?} / {visibility:?}",
                            tcx.def_path_str(def_id)
                        )),
                    };
                    let mut builder = kfrc_body::BodyBuilder::new(
                        symbol,
                        kfrc_body::FunctionAbi {
                            args: Vec::new(),
                            ret: kfrc_body::PassMode::Ignore,
                            c_variadic: false,
                        },
                        kfrc_body::RecordedTypes::new(),
                    );
                    constants::ConstantCx::new(tcx, symbol)
                        .static_data(def_id, binding, &mut builder)
                        .unwrap_or_else(|error| {
                            tcx.dcx().fatal(format!("kfrc-cfg: static data: {error}"))
                        });
                    for obj in builder.finish().data_objects {
                        if !obj.unnamed_address || obj.binding != kfrc_body::DataBinding::Local {
                            root_symbols.insert(obj.symbol.clone());
                            for reloc in &obj.relocations {
                                root_symbols.insert(reloc.target.clone());
                            }
                        }
                        if !all_data.contains_key(&obj.symbol) {
                            data_order.push(obj.symbol.clone());
                        }
                        all_data.insert(obj.symbol.clone(), obj);
                    }
                }
                MonoItem::GlobalAsm(_) => tcx.dcx().fatal("kfrc-cfg: global_asm! is not supported"),
            }
        }
    }
    let mut output_shards: Vec<(String, PathBuf)> = Vec::with_capacity(1 + extra_shards.len());
    if let Some(primary) = primary_shard {
        output_shards.push(primary);
    }
    output_shards.extend(extra_shards);
    let t_extract = cfg.phase_timings.then(std::time::Instant::now);

    // Precompute `tcx`-dependent runtime symbols, entry wrapper, allocator, and crate info on the
    // main thread so the entire optimization, codegen, and object emission pipeline can run on a
    // background coordinator thread in parallel with `rustc`'s `.rmeta` encoding!
    let mut runtime_specs: Vec<(String, RuntimeSpec)> = Vec::with_capacity(128);
    for &operation in kfrc_cfg::runtime::AtomicOperation::ALL {
        for bits in [8u8, 16, 32, 64] {
            for signed in [false, true] {
                if operation == kfrc_cfg::runtime::AtomicOperation::Fence && (bits != 64 || signed)
                {
                    continue;
                }
                let sym = crate::atomic::symbol(tcx, operation, bits, signed);
                runtime_specs.push((sym, RuntimeSpec::Atomic(operation, bits, signed)));
            }
        }
    }
    for &operation in kfrc_cfg::runtime::VolatileOperation::ALL {
        for bits in [8u8, 16, 32, 64] {
            for signed in [false, true] {
                let sym = crate::volatile::symbol(tcx, operation, bits, signed);
                runtime_specs.push((sym, RuntimeSpec::Volatile(operation, bits, signed)));
            }
        }
    }
    runtime_specs.push((crate::volatile::copy_symbol(tcx), RuntimeSpec::VolatileCopy));
    runtime_specs.push((crate::volatile::clmul_symbol(tcx), RuntimeSpec::Clmul));

    let precomputed_entry = if tcx.crate_types().contains(&CrateType::Executable) {
        shell_entry::prepare_entry_wrapper(tcx)
    } else {
        None
    };
    let target_cpu = tcx
        .sess
        .opts
        .cg
        .target_cpu
        .clone()
        .unwrap_or_else(|| tcx.sess.target.cpu.to_string());
    let allocator_module = allocator::codegen(tcx);
    let crate_info = CrateInfo::new(tcx, target_cpu);

    // Finish streaming `build + pre_opt_fast + FunctionSummary::compute` (overlapped with MIR
    // extraction above), then hand off the owned job to the background coordinator thread!
    let built = build_stream.finish();
    let crate_name_str = crate_name.to_string();
    let job = AsyncCfgJob {
        crate_name: crate_name_str.clone(),
        threads,
        optimize: cfg.optimize,
        inline: cfg.inline,
        pre_opt,
        phase_timings: cfg.phase_timings,
        t_start,
        t_collect,
        t_extract,
        pool,
        built,
        all_fns,
        output_shards,
        precomputed_entry,
        runtime_specs,
        internal_symbols,
        discardable_symbols,
        no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        target_feature_masks,
        root_symbols,
        adapters,
        all_data,
        data_order,
    };

    #[cfg(feature = "kfrc-dod-fork")]
    let modules = {
        let (mods, ipra_entries) = finish_cfg_codegen(job)
            .unwrap_or_else(|error| tcx.dcx().fatal(error));
        for (sym, is_leaf) in ipra_entries {
            crate::dod_bridge::record_ipra_clobber(tcx, &sym, 0x0fff, 0x00ff, is_leaf, 0);
        }
        OngoingModules::Ready(mods)
    };

    #[cfg(not(feature = "kfrc-dod-fork"))]
    let modules = {
        let handle = std::thread::Builder::new()
            .name(format!("kfrc-cfg-{crate_name_str}"))
            .spawn(move || finish_cfg_codegen(job).map(|(mods, _)| mods))
            .unwrap_or_else(|error| {
                tcx.dcx()
                    .fatal(format!("kfrc-cfg: failed to spawn coordinator thread: {error}"))
            });
        OngoingModules::Async(handle)
    };

    Box::new(OngoingCodegen {
        modules,
        allocator_module,
        crate_info,
        measurement,
    })
}

fn finish_cfg_codegen(
    job: AsyncCfgJob,
) -> Result<(Vec<CompiledModule>, Vec<(String, bool)>), String> {
    let AsyncCfgJob {
        crate_name,
        threads,
        optimize,
        inline,
        pre_opt,
        phase_timings,
        t_start,
        t_collect,
        t_extract,
        pool,
        built,
        mut all_fns,
        output_shards,
        precomputed_entry,
        runtime_specs,
        mut internal_symbols,
        discardable_symbols,
        mut no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        target_feature_masks,
        root_symbols,
        mut adapters,
        mut all_data,
        mut data_order,
    } = job;

    // Conservatively treat symbols referenced in data relocations as address-taken.
    let mut address_taken = HashSet::default();
    for obj in all_data.values() {
        for reloc in &obj.relocations {
            address_taken.insert(reloc.target.clone());
        }
    }

    let mut s_irs: HashMap<String, kfrc_cfg::ir::Function> = HashMap::default();
    let mut summaries: HashMap<String, FunctionSummary> = HashMap::default();
    let mut work_symbols = Vec::with_capacity(built.len());
    for res in built {
        let (sym, func, sum) = res.map_err(|e| format!("kfrc-cfg: {e}"))?;
        work_symbols.push(sym.clone());
        summaries.insert(sym.clone(), sum);
        s_irs.insert(sym, func);
    }
    kfrc_cfg::summary::compute_module_fnattrs(&s_irs, &mut summaries);
    let t_build = phase_timings.then(std::time::Instant::now);

    // Compute sole-call-site & dual-small crate-internal non-address-taken callees for guaranteed
    // zero-bloat inlining, plus exact reachable per-callee call counts for multi-caller throttling!
    let compute_call_graph_info = |irs: &HashMap<String, kfrc_cfg::ir::Function>,
                                   sums: &HashMap<String, FunctionSummary>,
                                   internals: &HashSet<String>,
                                   addr_taken: &HashSet<String>,
                                   roots: &BTreeSet<String>|
     -> (HashMap<String, String>, HashSet<String>, HashMap<String, usize>) {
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
                        if !rec.is_dead() && rec.op == kfrc_cfg::ir::Opcode::Call {
                            let target = &func.callees[rec.aux as usize].symbol;
                            if !reachable.contains(target) {
                                q.push(target.clone());
                            }
                        }
                    }
                }
            }
        }

        let mut call_counts: HashMap<String, (usize, Option<String>)> = HashMap::default();
        for sym in &reachable {
            if let Some(func) = irs.get(sym) {
                for block in &func.blocks {
                    for &v in &block.insts {
                        let rec = func.inst(v);
                        if !rec.is_dead() && rec.op == kfrc_cfg::ir::Opcode::Call {
                            let target = &func.callees[rec.aux as usize].symbol;
                            let entry = call_counts
                                .entry(target.clone())
                                .or_insert_with(|| (0, Some(sym.clone())));
                            entry.0 += 1;
                            if entry.1.as_deref() != Some(sym.as_str()) {
                                entry.1 = None;
                            }
                        }
                    }
                }
            }
        }
        let mut sole = HashMap::default();
        let mut dual_small = HashSet::default();
        let mut total_counts = HashMap::default();
        for (sym, (count, unique_caller)) in call_counts {
            total_counts.insert(sym.clone(), count);
            if internals.contains(&sym) && !addr_taken.contains(&sym) {
                if let Some(caller) = unique_caller
                    && (count == 1
                        || (count == 2
                            && sums.get(&sym).is_some_and(|s| {
                                s.atomic_or_leaf_dispatcher && !s.has_loops && s.hot_insts <= 45
                            })))
                {
                    sole.insert(sym, caller);
                } else if count == 2
                    && sums.get(&sym).is_some_and(|s| {
                        !s.has_loops
                            && !s.is_cold_heavy_slowpath
                            && s.live_insts <= 28
                            && s.block_count <= 6
                    })
                {
                    dual_small.insert(sym);
                }
            }
        }
        (sole, dual_small, total_counts)
    };

    // Protect exported thin wrappers owning a large/loop sole callee from being inlined
    // into callers (shared helper used before and after Phase 1.5).
    let protect_exported_sole_wrappers = |sole_map: &HashMap<String, String>,
                                          sums: &HashMap<String, FunctionSummary>,
                                          internals: &HashSet<String>,
                                          no_inline: &mut HashSet<String>| {
        for (callee_sym, owner_sym) in sole_map {
            if !internals.contains(owner_sym)
                && sums.get(owner_sym).is_some_and(|s| s.live_insts <= 65)
                && sums
                    .get(callee_sym)
                    .is_some_and(|s| s.has_loops || s.live_insts > 40)
            {
                no_inline.insert(owner_sym.clone());
            }
        }
    };

    // Phase 1.5: Levelized Bottom-Up CGSCC Pre-Inlining Waves (parallel across all threads!).
    // Compute Tarjan SCCs on the local call graph so leaf helpers collapse first (wave 1:
    // `NonNull::add`/`ptr::add`, wave 2: `split_at`/`_mm256_movemask_epi8`, wave 3:
    // `ChunksExact::next`/`Range::next`, wave 4: mid-level wrappers), shrinking helper IR and
    // stack slots via CopyBytes-SROA BEFORE being inlined into hot callers in Phase 2!
    if optimize && inline {
        let (initial_sole_map, _init_dual, initial_call_counts) = compute_call_graph_info(
            &s_irs,
            &summaries,
            &internal_symbols,
            &address_taken,
            &root_symbols,
        );
        let shared_init_counts = Arc::new(initial_call_counts);
        protect_exported_sole_wrappers(
            &initial_sole_map,
            &summaries,
            &internal_symbols,
            &mut no_inline_symbols,
        );
        let initial_sole: HashSet<String> = initial_sole_map.keys().cloned().collect();

        // Build compact integer call graph & Tarjan SCC bottom-up topological levels.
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
        // Iterative Tarjan SCC algorithm (no recursion overflow on deep call graphs).
        let mut index_counter = 0u32;
        let mut indices = vec![u32::MAX; n_fn];
        let mut lowlink = vec![0u32; n_fn];
        let mut on_stack = vec![false; n_fn];
        let mut tarjan_stack: Vec<usize> = Vec::with_capacity(n_fn);
        let mut scc_of = vec![usize::MAX; n_fn];
        let mut scc_nodes: Vec<Vec<usize>> = Vec::new();
        for start in 0..n_fn {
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
        // `scc_nodes` is in reverse topological order (callees before callers).

        // Kahn DAG Concurrent Bottom-Up CGSCC (no fixed 3-wave depth limit!):
        // Build condensed SCC DAG (`callee_scc -> caller_scc`, `in_degree`), start from leaf
        // SCCs (`in_degree == 0`), and process each ready topological frontier in parallel until
        // all deep helper chains converge or the linearly-scaled crate prep budget is reached!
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
            let mut wave: Vec<String> = Vec::new();
            for &sid in &cur_sccs {
                for &u in &scc_nodes[sid] {
                    if adj[u].is_empty() {
                        continue;
                    }
                    let sym = &work_symbols[u];
                    let sum = &summaries[sym];
                    let is_internal = internal_symbols.contains(sym);
                    let eligible = if is_internal {
                        sum.live_insts <= 160
                    } else {
                        always_inline_symbols.contains(sym)
                            && !no_inline_symbols.contains(sym)
                            && !sum.has_loops
                            && sum.live_insts <= 80
                    };
                    if eligible {
                        prep_work_used += sum.live_insts as usize;
                        wave.push(sym.clone());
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
                let pre_inlined = pool.map(wave, {
                    let snap_irs = snap_irs.clone();
                    let snap_sums = snap_sums.clone();
                    let snap_small_sole = snap_small_sole.clone();
                    let snap_no_inline = snap_no_inline.clone();
                    let snap_always_inline = snap_always_inline.clone();
                    let snap_hint_inline = snap_hint_inline.clone();
                    let snap_target_features = snap_target_features.clone();
                    let snap_caller_counts = shared_init_counts.clone();
                    move |sym| {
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
                            caller_counts: Some(&snap_caller_counts),
                        };
                        let (opt_f, _) = kfrc_cfg::opt::optimize_function(
                            func,
                            &provider,
                            OptConfig::pre_inline_fast(),
                        );
                        let new_sum = FunctionSummary::compute(&opt_f);
                        // Allow compact residual growth while preventing multi-hundred-inst
                        // sole-call-site snowballs before Phase 2a.
                        if new_sum.residual_hot_cost > 200 || new_sum.live_insts > 260 {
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
            kfrc_cfg::summary::compute_module_fnattrs(&s_irs, &mut summaries);
        }
    }

    // Phase 1.75: Module-wide Devirtualization (`devirt` with `.rodata` vtables),
    // Interprocedural Constant & Symbol Propagation (`ipcp`), and Caller Private-Slot
    // Pointer Facts (`argfacts`) right before final Phase 2a optimization!
    let pass_env = kfrc_cfg::PassEnv::get();
    if optimize {
        let mut mod_opt_touched: HashSet<String> = HashSet::default();
        if !pass_env.is_disabled("devirt") {
            for (sym, func) in &mut s_irs {
                let dv = kfrc_cfg::opt::devirt::run_devirt(func, Some(&all_data));
                if dv.calls_devirtualized > 0
                    || dv.vtable_loads_folded > 0
                    || dv.uniform_params_replaced > 0
                {
                    mod_opt_touched.insert(sym.clone());
                }
            }
        }
        if !pass_env.is_disabled("ipcp") {
            let st = kfrc_cfg::opt::module_opt::run_module_ipcp(
                &mut s_irs,
                &internal_symbols,
                &address_taken,
            );
            for sym in st.touched_funcs {
                if !pass_env.is_disabled("devirt")
                    && let Some(func) = s_irs.get_mut(&sym)
                {
                    let _ = kfrc_cfg::opt::devirt::run_devirt(func, Some(&all_data));
                }
                mod_opt_touched.insert(sym);
            }
        }
        if !pass_env.is_disabled("argfacts") {
            let st = kfrc_cfg::opt::module_opt::run_module_argfacts(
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
            kfrc_cfg::summary::compute_module_fnattrs(&s_irs, &mut summaries);
        }
    }

    let (sole_caller_map, dual_small_sites, final_caller_counts) = compute_call_graph_info(
        &s_irs,
        &summaries,
        &internal_symbols,
        &address_taken,
        &root_symbols,
    );
    protect_exported_sole_wrappers(
        &sole_caller_map,
        &summaries,
        &internal_symbols,
        &mut no_inline_symbols,
    );
    let mut sole_call_sites: HashSet<String> = sole_caller_map.keys().cloned().collect();
    sole_call_sites.extend(dual_small_sites);

    // 2a. Demand-Driven Root-First Phase 2a with zero-clone ownership move for un-inlinable
    //     initial-frontier roots:
    //     Before wrapping `s_irs` in `Arc`, move out initial-frontier roots that cannot be
    //     inlined into any caller (`!optimize`, `!inline`, `no_inline`, or 0 callers in crate)
    //     so Phase 2a avoids cloning the largest root functions!
    let mut lowered_map: HashMap<String, kfrc_cfg::ir::Function> = HashMap::default();
    let mut total_inlined = 0u32;
    let mut initial_syms: Vec<String> = Vec::new();
    let mut queued: HashSet<String> = HashSet::default();
    let mut adapter_targets: HashSet<String> = HashSet::default();
    if optimize {
        for sym in &root_symbols {
            if s_irs.contains_key(sym) && queued.insert(sym.clone()) {
                initial_syms.push(sym.clone());
            }
        }
        for sym in &address_taken {
            if s_irs.contains_key(sym) && queued.insert(sym.clone()) {
                initial_syms.push(sym.clone());
            }
        }
        for (enc, objs) in adapters.values() {
            for target in enc.references() {
                adapter_targets.insert(target.to_owned());
                if s_irs.contains_key(target) && queued.insert(target.to_owned()) {
                    initial_syms.push(target.to_owned());
                }
            }
            for obj in objs {
                for r in &obj.relocations {
                    adapter_targets.insert(r.target.clone());
                    if s_irs.contains_key(&r.target) && queued.insert(r.target.clone()) {
                        initial_syms.push(r.target.clone());
                    }
                }
            }
        }
    } else {
        for sym in &work_symbols {
            if queued.insert(sym.clone()) {
                initial_syms.push(sym.clone());
            }
        }
    }

    let mut frontier: Vec<(String, Option<kfrc_cfg::ir::Function>)> =
        Vec::with_capacity(initial_syms.len());
    for sym in initial_syms {
        let can_move_out = !optimize
            || !inline
            || no_inline_symbols.contains(&sym)
            || (final_caller_counts.get(&sym).copied().unwrap_or(0) == 0
                && !adapter_targets.contains(&sym));
        let owned = if can_move_out {
            s_irs.remove(&sym)
        } else {
            None
        };
        frontier.push((sym, owned));
    }

    let shared_irs = Arc::new(s_irs);
    let shared_sums = Arc::new(summaries);
    let shared_internal = Arc::new(internal_symbols.clone());
    let shared_addr = Arc::new(address_taken.clone());
    let shared_sole = Arc::new(sole_call_sites);
    let shared_no_inline = Arc::new(no_inline_symbols);
    let shared_always_inline = Arc::new(always_inline_symbols);
    let shared_hint_inline = Arc::new(hint_inline_symbols);
    let shared_target_features = Arc::new(target_feature_masks);
    let shared_caller_counts = Arc::new(final_caller_counts);
    let opt_cfg = OptConfig {
        optimize,
        inline,
        run_loops: optimize,
        max_forward_rounds: 4,
    };

    while !frontier.is_empty() {
        let batch = std::mem::take(&mut frontier);
        let lowered_results = pool.map(batch, {
            let shared_irs = shared_irs.clone();
            let shared_sums = shared_sums.clone();
            let shared_internal = shared_internal.clone();
            let shared_addr = shared_addr.clone();
            let shared_sole = shared_sole.clone();
            let shared_no_inline = shared_no_inline.clone();
            let shared_always_inline = shared_always_inline.clone();
            let shared_hint_inline = shared_hint_inline.clone();
            let shared_target_features = shared_target_features.clone();
            let shared_caller_counts = shared_caller_counts.clone();
            move |(sym, owned_func)| {
                let provider = MapCalleeProvider {
                    bodies: &shared_irs,
                    summaries: &shared_sums,
                    sole_call_sites: Some(&shared_sole),
                    no_inline: Some(&shared_no_inline),
                    always_inline: Some(&shared_always_inline),
                    hint_inline: Some(&shared_hint_inline),
                    target_features: Some(&shared_target_features),
                    caller_counts: Some(&shared_caller_counts),
                };
                let func = owned_func.unwrap_or_else(|| shared_irs[&sym].clone());
                let is_internal = shared_internal.contains(&sym);
                let is_addr_taken = shared_addr.contains(&sym);
                let (lowered, inlined) = kfrc_cfg::optimize_and_lower_prepared_function(
                    func,
                    &provider,
                    &shared_sums,
                    is_internal,
                    is_addr_taken,
                    pre_opt,
                    opt_cfg,
                )
                .map_err(|e| format!("{sym}: {e}"))?;
                Ok::<_, String>((sym, lowered, inlined))
            }
        });

        for res in lowered_results {
            let (sym, lowered, inlined) = res.map_err(|e| format!("kfrc-cfg: {e}"))?;
            total_inlined += inlined;
            if optimize {
                for block in &lowered.blocks {
                    for &v in &block.insts {
                        let rec = lowered.inst(v);
                        if rec.is_dead() {
                            continue;
                        }
                        match rec.op {
                            kfrc_cfg::ir::Opcode::Call => {
                                let target = &lowered.callees[rec.aux as usize].symbol;
                                if shared_irs.contains_key(target) && queued.insert(target.clone())
                                {
                                    frontier.push((target.clone(), None));
                                }
                            }
                            kfrc_cfg::ir::Opcode::SymbolAddr => {
                                if let Some(target) = lowered.symbols.get(rec.aux as usize)
                                    && shared_irs.contains_key(target)
                                    && queued.insert(target.clone())
                                {
                                    frontier.push((target.clone(), None));
                                }
                            }
                            kfrc_cfg::ir::Opcode::Const => {
                                if let Some(kfrc_cfg::ir::ConstData::SymbolAddress {
                                    symbol, ..
                                }) = lowered.consts.get(rec.aux as usize)
                                    && let Some(target) = lowered.symbols.get(symbol.index())
                                    && shared_irs.contains_key(target)
                                    && queued.insert(target.clone())
                                {
                                    frontier.push((target.clone(), None));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            lowered_map.insert(sym, lowered);
        }
    }

    // Drop shared S-IR snapshot early so memory is reclaimed before Phase 2b/2c/obj!
    drop(shared_irs);

    // 2b. Crate-wide Parameterized Safe Function Merging (MergeFunctions, Issue #24 P1.2)!
    //     Run on live post-opt L-IR functions (reachable from roots/data) so parameterized
    //     duplicates (`word`/`sentence`/`grapheme`/`emoji_category`, `XID_Start`/`XID_Continue`,
    //     etc.) share ONE compiled internal body via 12-17B sibling tail-call thunks!
    let mut shape_dedup = 0usize;
    let mut live_lir_for_encode: Option<HashSet<String>> = None;
    if optimize && !output_shards.is_empty() {
        let mut live_lir: HashSet<String> = HashSet::default();
        let mut q: Vec<String> = root_symbols.iter().cloned().collect();
        for sym in &address_taken {
            if lowered_map.contains_key(sym) {
                q.push(sym.clone());
            }
        }
        while let Some(sym) = q.pop() {
            if !live_lir.insert(sym.clone()) {
                continue;
            }
            if let Some(func) = lowered_map.get(&sym) {
                for block in &func.blocks {
                    for &v in &block.insts {
                        let rec = func.inst(v);
                        if rec.is_dead() {
                            continue;
                        }
                        match rec.op {
                            kfrc_cfg::ir::Opcode::Call => {
                                let target = &func.callees[rec.aux as usize].symbol;
                                if !live_lir.contains(target) {
                                    q.push(target.clone());
                                }
                            }
                            kfrc_cfg::ir::Opcode::SymbolAddr => {
                                if let Some(target) = func.symbols.get(rec.aux as usize)
                                    && !live_lir.contains(target)
                                {
                                    q.push(target.clone());
                                }
                            }
                            kfrc_cfg::ir::Opcode::Const => {
                                if let Some(kfrc_cfg::ir::ConstData::SymbolAddress {
                                    symbol, ..
                                }) = func.consts.get(rec.aux as usize)
                                    && let Some(target) = func.symbols.get(symbol.index())
                                    && !live_lir.contains(target)
                                {
                                    q.push(target.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            } else if let Some((enc, objs)) = adapters.get(&sym) {
                for target in enc.references() {
                    if !live_lir.contains(target) {
                        q.push(target.to_owned());
                    }
                }
                for obj in objs {
                    for r in &obj.relocations {
                        if !live_lir.contains(&r.target) {
                            q.push(r.target.clone());
                        }
                    }
                }
            }
            if let Some(obj) = all_data.get(&sym) {
                for r in &obj.relocations {
                    if !live_lir.contains(&r.target) {
                        q.push(r.target.clone());
                    }
                }
            }
        }
        let live_order: Vec<String> = work_symbols
            .iter()
            .filter(|s| live_lir.contains(*s))
            .cloned()
            .collect();
        let merged_groups =
            kfrc_cfg::summary::merge_parameterized_functions(&lowered_map, &live_order);
        for grp in merged_groups {
            let helper_sym = grp.helper.symbol.clone();
            internal_symbols.insert(helper_sym.clone());
            all_fns.push((helper_sym.clone(), SymbolBinding::Global { hidden: true }));
            live_lir.insert(helper_sym.clone());
            work_symbols.push(helper_sym.clone());
            lowered_map.insert(helper_sym, grp.helper);
            shape_dedup += grp.wrappers.len().saturating_sub(1);
            for (wsym, wfn, desc_obj) in grp.wrappers {
                if let Some(obj) = desc_obj {
                    if !all_data.contains_key(&obj.symbol) {
                        data_order.push(obj.symbol.clone());
                        all_data.insert(obj.symbol.clone(), obj);
                    }
                }
                lowered_map.insert(wsym, wfn);
            }
        }
        if !pass_env.is_disabled("fastpath") {
            let live_order_fp: Vec<String> = work_symbols
                .iter()
                .filter(|s| live_lir.contains(*s))
                .cloned()
                .collect();
            let (slow_fns, _) =
                kfrc_cfg::opt::module_opt::run_module_fastpath(&mut lowered_map, &live_order_fp);
            for slow in slow_fns {
                let slow_sym = slow.symbol.clone();
                internal_symbols.insert(slow_sym.clone());
                all_fns.push((slow_sym.clone(), SymbolBinding::Global { hidden: true }));
                live_lir.insert(slow_sym.clone());
                work_symbols.push(slow_sym.clone());
                lowered_map.insert(slow_sym, slow);
            }
        }
        live_lir_for_encode = Some(live_lir);
    }

    // 2c. Encode ONLY live L-IR functions directly to x86-64 in parallel (skips dead inlined
    //     internal functions before ISel/RegAlloc/Encode, cutting both compile time and `.text`!).
    let encode_list: Vec<(String, kfrc_cfg::ir::Function)> = work_symbols
        .into_iter()
        .filter(|s| {
            live_lir_for_encode
                .as_ref()
                .is_none_or(|live| live.contains(s))
        })
        .filter_map(|s| lowered_map.remove(&s).map(|f| (s, f)))
        .collect();
    let compiled_results = pool.map(encode_list, |(sym, func)| {
        let encoded = kfrc_cfg::encode_lowered_function(&func);
        (sym, encoded)
    });

    let mut encoded_map: HashMap<String, kfrc_body::EncodedFunction> = HashMap::default();
    let mut icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut global_icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut icf_redirect: HashMap<String, String> = HashMap::default();
    for (sym, encoded) in compiled_results {
        // Safe ICF (Issue #24 P1.5):
        // 1. Internal, non-address-taken functions with identical machine bytes + relocations
        //    redirect callers directly to one canonical body (0B duplicate!).
        // 2. Exported Global functions (INCLUDING address-taken vtable entries!) with identical
        //    machine bytes + relocations become a 5-byte sibling `jmp canonical` thunk —
        //    preserving distinct symbol addresses (`&fn_a != &fn_b`) & exact ABI!
        if optimize {
            let fp = kfrc_cfg::summary::safe_icf_fingerprint(&encoded);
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
                    let thunk = kfrc_body::EncodedFunction {
                        symbol: sym.clone(),
                        bytes: vec![0xE9, 0x00, 0x00, 0x00, 0x00],
                        align: 16,
                        relocations: vec![kfrc_body::CodeRelocation {
                            offset: 1,
                            target: canon.clone(),
                            addend: -4,
                            kind: kfrc_body::CodeRelocationKind::Call,
                        }],
                    };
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
    }

    // Register crate-private atomic / volatile / clmul runtime routines referenced by any function.
    if !output_shards.is_empty() {
        let mut all_refs: HashSet<String> = HashSet::default();
        for enc in encoded_map.values() {
            for target in enc.references() {
                all_refs.insert(target.to_owned());
            }
        }
        for (enc, _) in adapters.values() {
            for target in enc.references() {
                all_refs.insert(target.to_owned());
            }
        }
        for (sym, spec) in runtime_specs {
            if all_refs.contains(&sym)
                && !encoded_map.contains_key(&sym)
                && !adapters.contains_key(&sym)
            {
                let func = match spec {
                    RuntimeSpec::Atomic(operation, bits, signed) => {
                        kfrc_cfg::runtime::lower_atomic_runtime(&sym, operation, bits, signed)
                            .map_err(|e| format!("kfrc-cfg: atomic runtime {sym}: {e}"))?
                    }
                    RuntimeSpec::Volatile(operation, bits, signed) => {
                        kfrc_cfg::runtime::lower_volatile_runtime(&sym, operation, bits, signed)
                            .map_err(|e| format!("kfrc-cfg: volatile runtime {sym}: {e}"))?
                    }
                    RuntimeSpec::VolatileCopy => kfrc_cfg::runtime::lower_volatile_copy(&sym),
                    RuntimeSpec::Clmul => kfrc_cfg::runtime::lower_clmul_u64(&sym),
                };
                encoded_map.insert(sym.clone(), func);
                internal_symbols.insert(sym.clone());
                all_fns.push((sym, SymbolBinding::Local));
            }
        }
    }
    let t_codegen = phase_timings.then(std::time::Instant::now);

    // 3. Crate-level Reachable-Relocation Dead Internal Function Elimination!
    //    Any internal helper fully inlined into its callers has zero remaining machine
    //    relocations and is omitted from `.text` completely.
    let mut live_symbols: HashSet<String> = HashSet::default();
    let mut bfs: Vec<String> = if optimize {
        root_symbols
            .into_iter()
            .chain(address_taken.iter().cloned())
            .collect()
    } else {
        encoded_map
            .keys()
            .chain(adapters.keys())
            .cloned()
            .collect()
    };
    while let Some(sym) = bfs.pop() {
        if !live_symbols.insert(sym.clone()) {
            continue;
        }
        if let Some(enc) = encoded_map.get(&sym) {
            for target in enc.references() {
                if !live_symbols.contains(target) {
                    bfs.push(target.to_owned());
                }
            }
        } else if let Some((enc, objs)) = adapters.get(&sym) {
            for target in enc.references() {
                if !live_symbols.contains(target) {
                    bfs.push(target.to_owned());
                }
            }
            for obj in objs {
                for r in &obj.relocations {
                    if !live_symbols.contains(&r.target) {
                        bfs.push(r.target.clone());
                    }
                }
            }
        }
        if let Some(obj) = all_data.get(&sym) {
            for r in &obj.relocations {
                if !live_symbols.contains(&r.target) {
                    bfs.push(r.target.clone());
                }
            }
        }
    }

    // 4. Unified Single-Object (or Bounded 2–4 Shard for mega-crates > 2000 live fns) Emission!
    //    Emitting 1 primary `.o` eliminates 16× ELF header/section/symbol overhead, avoids
    //    cross-CGU `Weak` promotion scans, and reduces `ar`/linker I/O across Cargo builds.
    let mut emitted_symbols = HashSet::default();
    let mut surviving_fns: Vec<ObjectFunction> = Vec::with_capacity(all_fns.len());
    let mut emitted_text_bytes = 0usize;
    let mut emitted_fn_count = 0usize;
    let mut omitted_internal = 0usize;
    let mut ipra_entries: Vec<(String, bool)> = Vec::new();
    let record_ipra = cfg!(feature = "kfrc-dod-fork");

    for (sym, binding) in all_fns {
        if !emitted_symbols.insert(sym.clone()) {
            continue;
        }
        if optimize
            && (internal_symbols.contains(&sym) || discardable_symbols.contains(&sym))
            && !live_symbols.contains(&sym)
        {
            omitted_internal += 1;
            continue;
        }
        if let Some((adapter_fn, adapter_data)) = adapters.remove(&sym) {
            emitted_text_bytes += adapter_fn.bytes.len();
            emitted_fn_count += 1;
            surviving_fns.push(ObjectFunction {
                function: adapter_fn,
                binding,
            });
            for obj in adapter_data {
                live_symbols.insert(obj.symbol.clone());
                if !all_data.contains_key(&obj.symbol) {
                    data_order.push(obj.symbol.clone());
                    all_data.insert(obj.symbol.clone(), obj);
                }
            }
        } else if let Some(encoded) = encoded_map.remove(&sym) {
            emitted_text_bytes += encoded.bytes.len();
            emitted_fn_count += 1;
            if record_ipra {
                let is_leaf = encoded.references().next().is_none();
                ipra_entries.push((sym, is_leaf));
            }
            surviving_fns.push(ObjectFunction {
                function: encoded,
                binding,
            });
        }
    }

    // Collect live or exported/weak DataObjects in deterministic order (pruning dead local rodata!).
    let mut surviving_data: Vec<kfrc_body::DataObject> = Vec::with_capacity(all_data.len());
    for sym in data_order {
        if let Some(obj) = all_data.remove(&sym)
            && (!optimize
                || obj.binding != kfrc_body::DataBinding::Local
                || live_symbols.contains(&obj.symbol))
        {
            surviving_data.push(obj);
        }
    }

    let modules = if output_shards.is_empty() {
        Vec::new()
    } else {
        const SHARD_FN_THRESHOLD: usize = 2000;
        let num_shards =
            if surviving_fns.len() <= SHARD_FN_THRESHOLD || output_shards.len() <= 1 {
                1
            } else {
                surviving_fns
                    .len()
                    .div_ceil(SHARD_FN_THRESHOLD)
                    .min(output_shards.len())
            };

        let mut object_tasks: Vec<(String, PathBuf, Vec<ObjectFunction>, Vec<kfrc_body::DataObject>)> =
            output_shards
                .into_iter()
                .take(num_shards)
                .map(|(name, path)| (name, path, Vec::new(), Vec::new()))
                .collect();

        if num_shards == 1 {
            if let Some((_, entry_name, wrapper)) = precomputed_entry {
                if surviving_fns
                    .iter()
                    .any(|f| f.function.symbol == entry_name)
                {
                    return Err(format!(
                        "kfrc-cfg: entry wrapper `{entry_name}` collides with an existing symbol"
                    ));
                }
                surviving_fns.push(wrapper);
            }
            object_tasks[0].2 = surviving_fns;
            object_tasks[0].3 = surviving_data;
        } else {
            let chunk_size = surviving_fns.len().div_ceil(num_shards);
            let mut emitted_fn_owner: HashMap<String, usize> =
                HashMap::with_capacity_and_hasher(surviving_fns.len(), Default::default());
            let mut emitted_data_owner: HashMap<String, usize> =
                HashMap::with_capacity_and_hasher(surviving_data.len(), Default::default());
            for (idx, f) in surviving_fns.into_iter().enumerate() {
                let shard = (idx / chunk_size).min(num_shards - 1);
                emitted_fn_owner.insert(f.function.symbol.clone(), shard);
                object_tasks[shard].2.push(f);
            }
            for obj in surviving_data {
                emitted_data_owner.insert(obj.symbol.clone(), 0);
                object_tasks[0].3.push(obj);
            }
            if let Some((expected_main, entry_name, wrapper)) = precomputed_entry {
                if emitted_fn_owner.contains_key(&entry_name) {
                    return Err(format!(
                        "kfrc-cfg: entry wrapper `{entry_name}` collides with an existing symbol"
                    ));
                }
                let target_shard = expected_main
                    .as_deref()
                    .and_then(|m| emitted_fn_owner.get(m).copied())
                    .unwrap_or(0);
                emitted_fn_owner.insert(entry_name, target_shard);
                object_tasks[target_shard].2.push(wrapper);
            }
            // Promote any `Local` function or `DataObject` referenced from another shard to
            // `Weak { hidden: true }` so multi-shard linking resolves cross-shard references cleanly.
            let mut cross_cgu_fns: HashSet<String> = HashSet::default();
            let mut cross_cgu_data: HashSet<String> = HashSet::default();
            for (cgu_idx, (_, _, functions, data_objects)) in object_tasks.iter().enumerate() {
                for f in functions {
                    for target in f.function.references() {
                        if let Some(&owner) = emitted_fn_owner.get(target)
                            && owner != cgu_idx
                        {
                            cross_cgu_fns.insert(target.to_owned());
                        }
                        if let Some(&owner) = emitted_data_owner.get(target)
                            && owner != cgu_idx
                        {
                            cross_cgu_data.insert(target.to_owned());
                        }
                    }
                }
                for obj in data_objects {
                    for r in &obj.relocations {
                        if let Some(&owner) = emitted_fn_owner.get(&r.target)
                            && owner != cgu_idx
                        {
                            cross_cgu_fns.insert(r.target.clone());
                        }
                        if let Some(&owner) = emitted_data_owner.get(&r.target)
                            && owner != cgu_idx
                        {
                            cross_cgu_data.insert(r.target.clone());
                        }
                    }
                }
            }
            for (_, _, functions, data_objects) in &mut object_tasks {
                for f in functions {
                    if f.binding == SymbolBinding::Local
                        && cross_cgu_fns.contains(&f.function.symbol)
                    {
                        f.binding = SymbolBinding::Weak { hidden: true };
                    }
                }
                for obj in data_objects {
                    if obj.binding == kfrc_body::DataBinding::Local
                        && cross_cgu_data.contains(&obj.symbol)
                    {
                        obj.binding = kfrc_body::DataBinding::Weak { hidden: true };
                    }
                }
            }
        }

        let mut built_modules = Vec::with_capacity(object_tasks.len());
        if object_tasks.len() == 1 {
            let (name, path, functions, data_objects) = object_tasks.pop().unwrap();
            let bytes = kfrc_object::write_object_with_data(&functions, &data_objects)
                .map_err(|error| format!("kfrc-cfg: {error}"))?;
            fs::write(&path, bytes)
                .map_err(|error| format!("kfrc-cfg: writing {}: {error}", path.display()))?;
            built_modules.push(CompiledModule {
                name,
                kind: ModuleKind::Regular,
                object: Some(path),
                dwarf_object: None,
                bytecode: None,
                assembly: None,
                llvm_ir: None,
                links_from_incr_cache: Vec::new(),
            });
        } else {
            let results = pool.map(object_tasks, |(name, path, functions, data_objects)| {
                let bytes = kfrc_object::write_object_with_data(&functions, &data_objects)
                    .map_err(|error| format!("kfrc-cfg: {error}"))?;
                fs::write(&path, bytes)
                    .map_err(|error| format!("kfrc-cfg: writing {}: {error}", path.display()))?;
                Ok::<_, String>(CompiledModule {
                    name,
                    kind: ModuleKind::Regular,
                    object: Some(path),
                    dwarf_object: None,
                    bytecode: None,
                    assembly: None,
                    llvm_ir: None,
                    links_from_incr_cache: Vec::new(),
                })
            });
            for res in results {
                built_modules.push(res?);
            }
        }
        built_modules
    };
    drop(pool);

    if let (Some(t0), Some(tc), Some(te), Some(tb), Some(tg)) =
        (t_start, t_collect, t_extract, t_build, t_codegen)
    {
        let t_end = std::time::Instant::now();
        let ms = |a: std::time::Instant, b: std::time::Instant| {
            b.duration_since(a).as_secs_f64() * 1000.0
        };
        eprintln!(
            "kfrc-cfg {crate_name} ({threads}T): fns={emitted_fn_count} omitted={omitted_internal} inlined={total_inlined} shape_eq={shape_dedup} text={emitted_text_bytes}B | collect={:.1}ms extract={:.1}ms build={:.1}ms opt+cg={:.1}ms obj={:.1}ms TOTAL={:.1}ms",
            ms(t0, tc),
            ms(tc, te),
            ms(te, tb),
            ms(tb, tg),
            ms(tg, t_end),
            ms(t0, t_end),
        );
    }

    Ok((modules, ipra_entries))
}
