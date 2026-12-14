//! CFG-SSA codegen pipeline driving `kfrc-cfg` directly from rustc MIR:
//! `rustc MIR -> kfrc_body::Body -> parallel kfrc-cfg (flat RPO CFG-SSA + fused opt + direct x86-64)
//!   -> live-relocation dead internal function pruning -> kfrc-object (ELF)`.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

static ACTIVE_CODEGEN_CRATES: AtomicUsize = AtomicUsize::new(0);

struct ActiveCrateGuard;

impl ActiveCrateGuard {
    fn enter() -> (Self, usize) {
        let active = ACTIVE_CODEGEN_CRATES.fetch_add(1, Ordering::Relaxed) + 1;
        (Self, active)
    }
}

impl Drop for ActiveCrateGuard {
    fn drop(&mut self) {
        ACTIVE_CODEGEN_CRATES.fetch_sub(1, Ordering::Relaxed);
    }
}

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_cfg::build::build_function;
use kfrc_cfg::cross_crate::{
    CrossCrateStats, InMemCrateUnit, RuntimeRoutineSpec, WholeProgramLocalInput,
    apply_inmem_thin_import, merge_whole_program_lto,
};
use kfrc_cfg::opt::OptConfig;
use kfrc_cfg::summary::FunctionSummary;
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_codegen_ssa::{CompiledModule, CrateInfo, ModuleKind};
use rustc_middle::mir::mono::{MonoItem, Visibility};
use rustc_middle::ty::{Instance, TyCtxt};
use rustc_session::config::{CrateType, OutputType};

use crate::{
    OngoingCodegen, OngoingModules, allocator, config, constants, convert, inmem_lto, parallel,
    profile, shell_entry,
};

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
    _active_guard: ActiveCrateGuard,
    ipra_sink: crate::dod_bridge::IpraSink,
    cha_table: kfrc_cfg::ClosedChaTable,
    lazy_cold_only_symbols: HashSet<String>,
    extracted: Vec<(kfrc_body::Body, crate::dod_bridge::DodFunctionHints)>,
    crate_types: Arc<kfrc_body::RecordedTypes>,
    shared_atomic_symbols: Arc<HashMap<String, kfrc_cfg::ir::AtomicCallKind>>,
    dump_body: bool,
    all_fns: Vec<(String, SymbolBinding)>,
    output_shards: Vec<(String, PathBuf)>,
    precomputed_entry: Option<(Option<String>, String, ObjectFunction)>,
    runtime_specs: Vec<(String, RuntimeRoutineSpec)>,
    internal_symbols: HashSet<String>,
    rust_private_symbols: HashSet<String>,
    discardable_symbols: HashSet<String>,
    no_inline_symbols: HashSet<String>,
    always_inline_symbols: HashSet<String>,
    hint_inline_symbols: HashSet<String>,
    target_feature_masks: HashMap<String, kfrc_cfg::TargetFeatureSet>,
    crate_base_features: kfrc_cfg::TargetFeatureSet,
    root_symbols: BTreeSet<String>,
    adapters: BTreeMap<String, crate::shell_entry::CompiledFunction>,
    all_data: HashMap<String, kfrc_body::DataObject>,
    data_order: Vec<String>,
    inmem_plan: inmem_lto::InMemCratePlan,
    cgu_reinternalized_count: usize,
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
    let opt_from_sess = !matches!(tcx.sess.opts.optimize, rustc_session::config::OptLevel::No);
    let optimize = cfg.optimize_override.unwrap_or(opt_from_sess);
    let inline = cfg.inline_override.unwrap_or(optimize);
    let (_active_guard, active_crates) = ActiveCrateGuard::enter();
    let in_server = cfg.in_server;
    let under_jobserver = cfg.under_jobserver;
    let effective_max = if in_server {
        let dynamic_budget = (max_threads / active_crates).max(2);
        if fn_count_est < 64 {
            dynamic_budget.min(2)
        } else if fn_count_est < 256 {
            dynamic_budget.min(4)
        } else {
            dynamic_budget
        }
    } else if under_jobserver {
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
    let pre_opt = optimize;
    let mut extracted: Vec<(kfrc_body::Body, crate::dod_bridge::DodFunctionHints)> =
        Vec::with_capacity(fn_count_est);

    let extract_cache = std::rc::Rc::new(std::cell::RefCell::new(
        convert::ExtractCache::default(),
    ));
    let mut seen_symbols: HashSet<String> = HashSet::default();
    let mut internal_symbols = HashSet::default();
    let mut rust_private_symbols = HashSet::default();
    let mut discardable_symbols = HashSet::default();
    let mut no_inline_symbols = HashSet::default();
    let mut always_inline_symbols = HashSet::default();
    let mut hint_inline_symbols = HashSet::default();
    let mut lazy_cold_only_symbols = HashSet::default();
    let crate_base_features = kfrc_cfg::TargetFeatureSet::from_cpu_and_features(
        tcx.sess.opts.cg.target_cpu.as_deref(),
        &tcx.sess.opts.cg.target_feature,
    );
    let mut target_feature_masks: HashMap<String, kfrc_cfg::TargetFeatureSet> = HashMap::default();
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

    let enable_cgu_reinternalize =
        optimize && !kfrc_cfg::PassEnv::get().is_disabled("cgu_reinternalize");
    let is_compiler_builtins = tcx.is_compiler_builtins(rustc_span::def_id::LOCAL_CRATE);
    let crate_types_list = tcx.crate_types();
    let is_pure_exe = crate_types_list.len() == 1
        && crate_types_list[0] == CrateType::Executable
        && !tcx.sess.opts.cg.prefer_dynamic;
    let mut cgu_reinternalized_count = 0usize;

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
                    if seen_symbols.insert(symbol.clone()) {
                        let adapter_opt = entry_plan.as_ref().and_then(|plan| {
                            rustc_middle::ty::print::with_no_trimmed_paths!(
                                plan.compile(tcx, instance)
                            )
                        });
                        let shape_alias_opt = if adapter_opt.is_none() {
                            crate::dod_bridge::probe_shape_alias(tcx, &symbol)
                        } else {
                            None
                        };
                        let fn_attrs = if adapter_opt.is_none() && shape_alias_opt.is_none() {
                            Some(tcx.codegen_fn_attrs(instance.def_id()))
                        } else {
                            None
                        };
                        // Wave 9A (`cgu_reinternalize`): Under `-Ccodegen-units=16`, rustc promotes
                        // crate-private cross-CGU functions from `Linkage::Internal` to
                        // `Linkage::External + Visibility::Hidden`. Because `kfrc` merges all CGUs
                        // into a unified pipeline (and automatically promotes cross-shard `Local`
                        // refs to `Weak { hidden: true }` only when emitting >1 ELF shard), restore
                        // crate-private functions back to `internal_symbols` + `SymbolBinding::Local`
                        // to unlock GlobalDCE, `WideMultiRegReturn`, `ColdPreserveMost`,
                        // `sole_call_site` inlining, IPCP, and `argfacts`.
                        let cgu_reinternalize = enable_cgu_reinternalize
                            && !is_compiler_builtins
                            && data.linkage == rustc_hir::attrs::Linkage::External
                            && data.visibility == Visibility::Hidden
                            && entry_symbol.as_deref() != Some(symbol.as_str())
                            && fn_attrs.is_some_and(inmem_lto::is_rust_private_attrs)
                            && tcx.lang_items().from_def_id(instance.def_id()).is_none()
                            && (is_pure_exe
                                || (matches!(
                                    instance.def,
                                    rustc_middle::ty::InstanceKind::Item(_)
                                ) && instance.def_id().is_local()
                                    && instance.args.is_empty()
                                    && !tcx.is_reachable_non_generic(instance.def_id())));
                        let binding = if cgu_reinternalize {
                            internal_symbols.insert(symbol.clone());
                            cgu_reinternalized_count += 1;
                            SymbolBinding::Local
                        } else {
                            match data.linkage {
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
                            }
                        };

                        all_fns.push((symbol.clone(), binding));
                        if let Some(adapter) = adapter_opt {
                            root_symbols.insert(symbol.clone());
                            adapters.insert(symbol, adapter);
                        } else if let Some(shape_alias) = shape_alias_opt {
                            // Backend v3 M1 (Pillar 4 / S7): Pre-conversion ShapeErasure
                            // bypasses MIR->Body->S-IR->L-IR->x64 completely via a 5B tail-jmp
                            // thunk (preserving distinct function-pointer identity and keeping
                            // canonical_symbol live via `adapter_targets`).
                            let thunk = kfrc_cfg::runtime::emit_tail_jmp_thunk(
                                &symbol,
                                &shape_alias.canonical_symbol,
                            );
                            adapters.insert(symbol, (thunk, Vec::new()));
                        } else {
                            let fn_attrs = fn_attrs.unwrap();
                            if entry_symbol.as_deref() != Some(symbol.as_str())
                                && inmem_lto::is_rust_private_attrs(fn_attrs)
                            {
                                rust_private_symbols.insert(symbol.clone());
                            }
                            if !fn_attrs.target_features.is_empty()
                                || crate_base_features.has_non_baseline()
                            {
                                let mut tf = crate_base_features.clone();
                                for feat in &fn_attrs.target_features {
                                    tf.enable(feat.name.as_str());
                                }
                                if tf.has_non_baseline() {
                                    target_feature_masks.insert(symbol.clone(), tf);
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
                                convert::convert_instance_shared_types(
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
                            for obj in &body.data_objects {
                                if !all_data.contains_key(&obj.symbol) {
                                    data_order.push(obj.symbol.clone());
                                    all_data.insert(obj.symbol.clone(), obj.clone());
                                }
                            }
                            let dod_hints = crate::dod_bridge::extract_dod_hints(
                                tcx,
                                instance,
                                &symbol,
                                body.abi.ret == kfrc_body::PassMode::Indirect,
                            );
                            if is_cold_fn || dod_hints.is_lazy_cold_only {
                                lazy_cold_only_symbols.insert(symbol.clone());
                            }
                            if dod_hints.internal_cc
                                == crate::dod_bridge::InternalCcHint::ColdPreserveMost
                            {
                                no_inline_symbols.insert(symbol.clone());
                                lazy_cold_only_symbols.insert(symbol.clone());
                            }
                            extracted.push((body, dod_hints));
                        }
                    }
                }
                MonoItem::Static(def_id) => {
                    let symbol = tcx.symbol_name(Instance::mono(tcx, def_id)).name;
                    if inmem_lto::is_rust_private_attrs(tcx.codegen_fn_attrs(def_id)) {
                        rust_private_symbols.insert(symbol.to_owned());
                    }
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
    let mut runtime_specs: Vec<(String, RuntimeRoutineSpec)> = Vec::with_capacity(128);
    for &operation in kfrc_cfg::runtime::AtomicOperation::ALL {
        for bits in [8u8, 16, 32, 64] {
            for signed in [false, true] {
                if operation == kfrc_cfg::runtime::AtomicOperation::Fence && (bits != 64 || signed)
                {
                    continue;
                }
                let sym = crate::atomic::symbol(tcx, operation, bits, signed);
                runtime_specs.push((sym, RuntimeRoutineSpec::Atomic(operation, bits, signed)));
                if operation == kfrc_cfg::runtime::AtomicOperation::Store {
                    // L39: Also register store_release fallback stub!
                    let rel_sym = crate::atomic::store_release_symbol(tcx, bits, signed);
                    runtime_specs.push((
                        rel_sym,
                        RuntimeRoutineSpec::Atomic(operation, bits, signed),
                    ));
                }
            }
        }
    }
    for &operation in kfrc_cfg::runtime::VolatileOperation::ALL {
        for bits in [8u8, 16, 32, 64] {
            for signed in [false, true] {
                let sym = crate::volatile::symbol(tcx, operation, bits, signed);
                runtime_specs.push((sym, RuntimeRoutineSpec::Volatile(operation, bits, signed)));
            }
        }
    }
    runtime_specs.push((
        crate::volatile::copy_symbol(tcx),
        RuntimeRoutineSpec::VolatileCopy,
    ));
    runtime_specs.push((
        crate::volatile::clmul_symbol(tcx),
        RuntimeRoutineSpec::Clmul,
    ));

    let inmem_plan = inmem_lto::plan_for_crate(tcx, optimize);
    if let Some(ref stale_err) = inmem_plan.stale_deferred_error {
        tcx.dcx().fatal(stale_err.clone());
    }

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
    let mut crate_info = CrateInfo::new(tcx, target_cpu);
    // When `-Clto=thin` or `-Clto=fat` is passed, `rustc_codegen_ssa::back::link` normally strips
    // Rust object files from every upstream `.rlib` (including sysroot `std`/`core`/`alloc`)
    // assuming LLVM LTO absorbed them. Mark every upstream crate NOT absorbed into kfrc's
    // Whole-Program Fat LTO so `rustc`'s linker keeps those `.rlib` archives intact!
    if matches!(
        tcx.sess.lto(),
        rustc_session::config::Lto::Thin | rustc_session::config::Lto::Fat
    ) {
        let absorbed_ids: HashSet<u64> = if inmem_plan.run_fat_lto {
            inmem_plan.inmem_deps.iter().map(|u| u.crate_id).collect()
        } else {
            HashSet::default()
        };
        for &cnum in tcx.crates(()) {
            let dep_id = tcx.stable_crate_id(cnum).as_u64();
            if !absorbed_ids.contains(&dep_id) {
                crate_info.is_no_builtins.insert(cnum);
            }
        }
    }

    // Freeze the single crate-wide `Arc<RecordedTypes>` and immediately hand off `build +
    // pre_opt_fast + opt+cg + obj` to the background coordinator thread so `rustc` starts
    // encoding `.rmeta` right away without waiting for `build`!
    let crate_types = Arc::new(extract_cache.borrow_mut().take_shared_types());
    let crate_name_str = crate_name.to_string();
    let ipra_sink = crate::dod_bridge::IpraSink::from_tcx(tcx);
    let lto_scope = if inmem_plan.run_fat_lto {
        kfrc_cfg::LtoScope::WholeProgramFat
    } else if !inmem_plan.inmem_deps.is_empty() {
        kfrc_cfg::LtoScope::ThinImport
    } else {
        kfrc_cfg::LtoScope::SingleCrate
    };
    let cha_table = crate::dod_bridge::extract_closed_cha_table(tcx, lto_scope);
    let job = AsyncCfgJob {
        crate_name: crate_name_str.clone(),
        threads,
        optimize,
        inline,
        pre_opt,
        phase_timings: cfg.phase_timings,
        t_start,
        t_collect,
        t_extract,
        pool,
        _active_guard,
        ipra_sink,
        cha_table,
        extracted,
        crate_types,
        shared_atomic_symbols,
        dump_body: cfg.dump_body,
        all_fns,
        output_shards,
        precomputed_entry,
        runtime_specs,
        internal_symbols,
        rust_private_symbols,
        discardable_symbols,
        no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        lazy_cold_only_symbols,
        target_feature_masks,
        crate_base_features,
        root_symbols,
        adapters,
        all_data,
        data_order,
        inmem_plan,
        cgu_reinternalized_count,
    };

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

struct WorkPoolExecutor<'a>(&'a parallel::WorkPool);

impl kfrc_cfg::pipeline::ParExecutor for WorkPoolExecutor<'_> {
    fn par_map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static,
    {
        self.0.map(items, f)
    }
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
        _active_guard,
        ipra_sink,
        cha_table,
        extracted,
        crate_types,
        shared_atomic_symbols,
        dump_body,
        mut all_fns,
        output_shards,
        precomputed_entry,
        mut runtime_specs,
        mut internal_symbols,
        mut rust_private_symbols,
        mut discardable_symbols,
        no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        lazy_cold_only_symbols,
        target_feature_masks,
        crate_base_features,
        mut root_symbols,
        mut adapters,
        mut all_data,
        mut data_order,
        inmem_plan,
        cgu_reinternalized_count,
    } = job;

    // Conservatively treat symbols referenced in data relocations as address-taken.
    let mut address_taken = HashSet::default();
    let mut data_reloc_targets: HashMap<String, Vec<String>> = HashMap::default();
    for (sym, obj) in &all_data {
        if !obj.relocations.is_empty() {
            let mut targets = Vec::with_capacity(obj.relocations.len());
            for reloc in &obj.relocations {
                address_taken.insert(reloc.target.clone());
                targets.push(reloc.target.clone());
            }
            data_reloc_targets.insert(sym.clone(), targets);
        }
    }

    let mut adapter_targets: HashSet<String> = HashSet::default();
    for (enc, objs) in adapters.values() {
        for target in enc.references() {
            adapter_targets.insert(target.to_owned());
        }
        for obj in objs {
            for r in &obj.relocations {
                adapter_targets.insert(r.target.clone());
            }
        }
    }

    let shared_target_features = Arc::new(target_feature_masks.clone());
    let shared_base_features = crate_base_features;
    let built = pool.map(extracted, {
        let crate_types = crate_types.clone();
        let atomic_syms = shared_atomic_symbols.clone();
        let tf_map = Arc::clone(&shared_target_features);
        let base_tf = shared_base_features.clone();
        move |(mut body, dod_hints)| {
            body.types = kfrc_body::RecordedTypes::with_base(Arc::clone(&crate_types));
            if dump_body {
                eprintln!("{body}");
            }
            let sym = body.symbol.clone();
            let mut func = build_function(&body).map_err(|e| format!("{sym}: {e}"))?;
            func.target_features = tf_map.get(&sym).cloned().unwrap_or_else(|| base_tf.clone());
            crate::dod_bridge::apply_dod_hints(&mut func, &dod_hints);
            for callee in &mut func.callees {
                if let Some(&kind) = atomic_syms.get(&callee.symbol) {
                    callee.atomic_kind = Some(kind);
                }
            }
            // Only a definition with no operations and a unit return is a
            // removable cold hint. Keep calls to all other cold functions.
            let empty_cold = body.is_cold && body.arg_count == 0
                && matches!(func.types.shape(func.return_ty), kfrc_body::TypeShape::Unit)
                && func.blocks.len() == 1
                && matches!(func.blocks[0].term, kfrc_cfg::ir::Terminator::Return(_))
                && func.blocks[0].insts.iter().all(|&v| {
                    let r = func.inst(v);
                    r.is_dead() || matches!(r.op, kfrc_cfg::ir::Opcode::Const)
                });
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
            Ok::<_, String>((sym, func, sum, empty_cold))
        }
    });

    let mut s_irs: HashMap<String, kfrc_cfg::ir::Function> = HashMap::default();
    let mut summaries: HashMap<String, FunctionSummary> = HashMap::default();
    let mut work_symbols = Vec::with_capacity(built.len());
    let mut empty_cold_locals = HashSet::default();
    for res in built {
        let (sym, func, sum, empty_cold) = res.map_err(|e| format!("kfrc-cfg: {e}"))?;
        if empty_cold && internal_symbols.contains(&sym) {
            empty_cold_locals.insert(sym.clone());
        }
        work_symbols.push(sym.clone());
        summaries.insert(sym.clone(), sum);
        s_irs.insert(sym, func);
    }
    if optimize && !empty_cold_locals.is_empty() {
        for (symbol, f) in &mut s_irs {
            if !f.callees.iter().any(|c| empty_cold_locals.contains(&c.symbol)) { continue; }
            f.recompute_uses();
            let calls: Vec<_> = f.blocks.iter().flat_map(|b| &b.insts).copied().filter(|&v| {
                let r = f.inst(v);
                !r.is_dead() && r.op == kfrc_cfg::ir::Opcode::Call && r.uses == 0 && r.b == 0
                    && empty_cold_locals.contains(&f.callees[r.aux as usize].symbol)
            }).collect();
            if !calls.is_empty() {
                for v in calls { f.mark_dead(v); }
                summaries.insert(symbol.clone(), FunctionSummary::compute(f));
            }
        }
    }
    kfrc_cfg::summary::compute_module_fnattrs(&s_irs, &mut summaries);
    let t_build = phase_timings.then(std::time::Instant::now);

    // Collect symbols referenced inside `Opcode::InlineAsm` so they are pinned as address-taken
    // and never internalized across crate boundaries.
    let mut asm_symbols: HashSet<String> = HashSet::default();
    for func in s_irs.values() {
        for asm in &func.inline_asms {
            for op in &asm.operands {
                if let kfrc_cfg::ir::IrAsmOperand::SymFn(target)
                | kfrc_cfg::ir::IrAsmOperand::SymStatic(target) = op
                {
                    asm_symbols.insert(target.clone());
                    address_taken.insert(target.clone());
                    rust_private_symbols.remove(target);
                    if internal_symbols.remove(target) {
                        root_symbols.insert(target.clone());
                        for (sym, bind) in &mut all_fns {
                            if sym == target && *bind == SymbolBinding::Local {
                                *bind = SymbolBinding::Global { hidden: true };
                            }
                        }
                    }
                }
            }
        }
    }

    // Route C: Publish immutable post-`pre_opt_fast` S-IR unit for upstream `rlib` into RAM
    // (`kfrc-server`) and/or serialize `.kfrc.ir` for embedding inside `.rlib` (cross-process LTO).
    let mut embedded_ir_bytes: Option<Vec<u8>> = None;
    if inmem_plan.publish_rlib.is_some() || inmem_plan.embed_rlib_ir {
        let publish_to_ram = inmem_plan.publish_rlib.is_some();
        let rlib_path = inmem_plan.publish_rlib.flatten();
        let unit = Arc::new(InMemCrateUnit {
            crate_name: crate_name.clone(),
            crate_id: inmem_plan.crate_id,
            rlib_path,
            s_irs: s_irs.clone(),
            summaries: summaries.clone(),
            all_data: all_data.clone(),
            data_order: data_order.clone(),
            fn_bindings: all_fns
                .iter()
                .map(|(s, b)| (s.clone(), inmem_lto::to_cross_binding(*b)))
                .collect(),
            internal_symbols: internal_symbols.clone(),
            rust_private_symbols: rust_private_symbols.clone(),
            discardable_symbols: discardable_symbols.clone(),
            address_taken: address_taken.clone(),
            asm_symbols: asm_symbols.clone(),
            no_inline_symbols: no_inline_symbols.clone(),
            always_inline_symbols: always_inline_symbols.clone(),
            hint_inline_symbols: hint_inline_symbols.clone(),
            target_feature_masks: target_feature_masks.clone(),
            runtime_specs: runtime_specs.clone(),
            is_deferred_stub: inmem_plan.emit_deferred_stub,
        });
        if inmem_plan.embed_rlib_ir && !inmem_plan.emit_deferred_stub {
            embedded_ir_bytes = Some(kfrc_cfg::cross_crate_codec::encode_crate_unit(&unit));
        }
        if publish_to_ram {
            inmem_lto::store().publish(unit);
        }

        if inmem_plan.emit_deferred_stub {
            let modules = if let Some((name, path)) = output_shards.into_iter().next() {
                vec![inmem_lto::emit_deferred_stub_object(
                    inmem_plan.crate_id,
                    name,
                    path,
                )?]
            } else {
                Vec::new()
            };
            drop(pool);
            if let (Some(t0), Some(tc), Some(te), Some(tb)) =
                (t_start, t_collect, t_extract, t_build)
            {
                let t_end = std::time::Instant::now();
                let ms = |a: std::time::Instant, b: std::time::Instant| {
                    b.duration_since(a).as_secs_f64() * 1000.0
                };
                eprintln!(
                    "kfrc-cfg {crate_name} ({threads}T): DEFERRED_STUB fns={} | collect={:.1}ms extract={:.1}ms build={:.1}ms TOTAL={:.1}ms",
                    s_irs.len(),
                    ms(t0, tc),
                    ms(tc, te),
                    ms(te, tb),
                    ms(t0, t_end),
                );
            }
            return Ok((modules, Vec::new()));
        }
    }

    let mut pipeline_input = kfrc_cfg::pipeline::CratePipelineInput {
        s_irs,
        summaries,
        work_symbols,
        internal_symbols: internal_symbols.clone(),
        address_taken: address_taken.clone(),
        no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        target_feature_masks,
        root_symbols: root_symbols.clone(),
        adapter_targets,
        data_reloc_targets,
        import_only_symbols: HashSet::default(),
        freeze_private_statics: HashSet::default(),
        freeze_pinned_statics: HashSet::default(),
        lazy_cold_only_symbols,
        cha_table,
        optimize,
        inline,
        pre_opt,
        enable_merge_functions: !output_shards.is_empty(),
    };

    // Route C: Apply either Whole-Program Fat LTO (for `bin`) or Thin-Import (for `rlib`/`thin`).
    let mut xcrate_stats: Option<(&'static str, CrossCrateStats)> = None;
    let mut deferred_fallback_deps: Vec<Arc<InMemCrateUnit>> = Vec::new();
    if optimize && !inmem_plan.inmem_deps.is_empty() {
        if inmem_plan.run_fat_lto {
            let mut seen_rt: HashSet<String> =
                runtime_specs.iter().map(|(s, _)| s.clone()).collect();
            for dep in &inmem_plan.inmem_deps {
                for (sym, spec) in &dep.runtime_specs {
                    if seen_rt.insert(sym.clone()) {
                        runtime_specs.push((sym.clone(), *spec));
                    }
                }
            }
            let local_in = WholeProgramLocalInput {
                pipeline_input,
                all_fns: all_fns
                    .into_iter()
                    .map(|(s, b)| (s, inmem_lto::to_cross_binding(b)))
                    .collect(),
                all_data,
                data_order,
                discardable_symbols,
                asm_symbols,
            };
            let merged = merge_whole_program_lto(
                local_in,
                &inmem_plan.inmem_deps,
                &inmem_plan.opaque_pins,
            );
            pipeline_input = merged.pipeline_input;
            all_fns = merged
                .all_fns
                .into_iter()
                .map(|(s, b)| (s, inmem_lto::from_cross_binding(b)))
                .collect();
            all_data = merged.all_data;
            data_order = merged.data_order;
            discardable_symbols = merged.discardable_symbols;
            internal_symbols = pipeline_input.internal_symbols.clone();
            root_symbols = pipeline_input.root_symbols.clone();
            address_taken = pipeline_input.address_taken.clone();
            xcrate_stats = Some(("fat", merged.stats));
        } else if inmem_plan.mode.is_enabled() {
            let mut seen_rt: HashSet<String> =
                runtime_specs.iter().map(|(s, _)| s.clone()).collect();
            for dep in &inmem_plan.inmem_deps {
                for (sym, spec) in &dep.runtime_specs {
                    if seen_rt.insert(sym.clone()) {
                        runtime_specs.push((sym.clone(), *spec));
                    }
                }
            }
            let mut thin_local_helpers = Vec::new();
            let st = apply_inmem_thin_import(
                &mut pipeline_input,
                &inmem_plan.inmem_deps,
                &mut thin_local_helpers,
            );
            for hsym in thin_local_helpers {
                internal_symbols.insert(hsym.clone());
                all_fns.push((hsym, SymbolBinding::Local));
            }
            xcrate_stats = Some(("thin", st));
            if inmem_plan.fallback_obj_dir.is_some() {
                for dep in &inmem_plan.inmem_deps {
                    if dep.is_deferred_stub {
                        deferred_fallback_deps.push(Arc::clone(dep));
                    }
                }
            }
        }
    }

    let pipeline_out = kfrc_cfg::pipeline::run_crate_pipeline(
        pipeline_input,
        Some(&mut all_data),
        &WorkPoolExecutor(&pool),
    )?;
    // Pillar 2 bottom-up IPRA writeback into `Shomvel/rustc` (zero-cost no-op on Stock rustc).
    for (sym, mask) in &pipeline_out.ipra_clobbers {
        ipra_sink.record_clobber(
            sym,
            mask.gpr_mask,
            mask.xmm_mask,
            mask.is_leaf,
            mask.stack_frame_bytes,
        );
    }
    if let Some((_, ref mut st)) = xcrate_stats {
        st.frozen_statics += pipeline_out.frozen_statics;
        st.atomic_loads_downgraded += pipeline_out.atomic_loads_downgraded;
    }

    let mut encoded_map = pipeline_out.encoded_map;
    let total_inlined = pipeline_out.total_inlined;
    let ipa_revisits = pipeline_out.ipa_revisits;
    let shape_dedup = pipeline_out.shape_dedup;
    for helper_sym in pipeline_out.merged_helpers {
        internal_symbols.insert(helper_sym.clone());
        all_fns.push((helper_sym, SymbolBinding::Local));
    }
    for obj in pipeline_out.merged_data_objects {
        if !all_data.contains_key(&obj.symbol) {
            data_order.push(obj.symbol.clone());
            all_data.insert(obj.symbol.clone(), obj);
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
                let func = inmem_lto::lower_runtime_routine(&sym, spec)?;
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

    let embedded_ir_size = embedded_ir_bytes.as_ref().map_or(0, Vec::len);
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

        fn write_cgu_object(
            mut functions: Vec<ObjectFunction>,
            mut data_objects: Vec<kfrc_body::DataObject>,
            kfrc_ir_payload: Option<&[u8]>,
        ) -> Result<Vec<u8>, kfrc_object::ObjectError> {
            let needs_cpu_caps = functions.iter().any(|f| {
                f.function
                    .relocations
                    .iter()
                    .any(|r| r.target == kfrc_cfg::codegen::runtime::CPU_CAPS_SYMBOL)
            });
            let empty_weak = HashSet::default();
            if needs_cpu_caps
                && !data_objects
                    .iter()
                    .any(|d| d.symbol == kfrc_cfg::codegen::runtime::CPU_CAPS_SYMBOL)
            {
                let (init_fn, caps_data) =
                    kfrc_cfg::codegen::runtime::emit_cpu_caps_runtime_shim();
                functions.push(ObjectFunction {
                    function: init_fn,
                    binding: SymbolBinding::Weak { hidden: true },
                });
                data_objects.push(caps_data);
                kfrc_object::write_object_with_options(
                    &functions,
                    &data_objects,
                    &empty_weak,
                    &[kfrc_cfg::codegen::runtime::CPU_CAPS_INIT_SYMBOL],
                    kfrc_ir_payload,
                )
            } else {
                kfrc_object::write_object_with_options(
                    &functions,
                    &data_objects,
                    &empty_weak,
                    &[],
                    kfrc_ir_payload,
                )
            }
        }

        let mut built_modules = Vec::with_capacity(object_tasks.len());
        let embedded_ir_len = embedded_ir_bytes.as_ref().map_or(0, Vec::len);
        if object_tasks.len() == 1 {
            let (name, path, functions, data_objects) = object_tasks.pop().unwrap();
            let bytes = write_cgu_object(functions, data_objects, embedded_ir_bytes.as_deref())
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
            let mut ir_for_shard0 = embedded_ir_bytes;
            let shard_tasks: Vec<_> = object_tasks
                .into_iter()
                .enumerate()
                .map(|(idx, (name, path, functions, data_objects))| {
                    let ir = if idx == 0 { ir_for_shard0.take() } else { None };
                    (name, path, functions, data_objects, ir)
                })
                .collect();
            let results =
                pool.map(shard_tasks, |(name, path, functions, data_objects, ir)| {
                    let bytes = write_cgu_object(functions, data_objects, ir.as_deref())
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
        let _ = embedded_ir_len;
        if let Some(ref out_dir) = inmem_plan.fallback_obj_dir {
            for dep in &deferred_fallback_deps {
                built_modules.push(inmem_lto::materialize_deferred_unit(
                    dep,
                    out_dir,
                    &WorkPoolExecutor(&pool),
                )?);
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
        let xcrate_tag = match xcrate_stats {
            Some(("fat", ref s)) => format!(
                " xcrate=fat(deps={},live={},pruned={},intern={},dedup={},frozen={})",
                s.deps_used,
                s.live_dep_fns,
                s.pruned_dep_fns,
                s.internalized_fns,
                s.deduped_weak_fns,
                s.frozen_statics
            ),
            Some(("thin", ref s)) => format!(
                " xcrate=thin(deps={},sums={},bodies={},skip_local={})",
                s.deps_used,
                s.summaries_imported,
                s.thin_bodies_imported,
                s.thin_bodies_skipped_local_ref
            ),
            _ => String::new(),
        };
        let ir_tag = if embedded_ir_size > 0 {
            format!(" ir_embed={embedded_ir_size}B")
        } else {
            String::new()
        };
        eprintln!(
            "kfrc-cfg {crate_name} ({threads}T): fns={emitted_fn_count} omitted={omitted_internal} reintern={cgu_reinternalized_count} inlined={total_inlined} ipa_revisits={ipa_revisits} shape_eq={shape_dedup} text={emitted_text_bytes}B{ir_tag}{xcrate_tag} | collect={:.1}ms extract={:.1}ms build={:.1}ms opt+cg={:.1}ms obj={:.1}ms TOTAL={:.1}ms",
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
