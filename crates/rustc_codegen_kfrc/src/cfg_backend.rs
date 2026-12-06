//! Opt-in `KFRC_BACKEND=cfg` pipeline driving `kfrc-cfg` directly from rustc MIR.
//!
//! Bypasses Sea-of-Nodes (`kfrc-son`) and Cranelift (`kfrc-cranelift`) completely:
//! `rustc MIR -> kfrc_body::Body -> parallel kfrc-cfg (flat RPO CFG-SSA + fused opt + direct x86-64)
//!   -> live-relocation dead internal function pruning -> kfrc-object (ELF)`.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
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
    OngoingCodegen, allocator, config, constants, convert, merge_data_objects, parallel, profile,
    shell_entry,
};

pub(crate) fn codegen_crate_cfg<'tcx>(tcx: TyCtxt<'tcx>) -> Box<dyn Any> {
    let cfg = config::get();
    let t_start = cfg.phase_timings.then(std::time::Instant::now);
    let threads = parallel::thread_limit().unwrap_or_else(|error| tcx.dcx().fatal(error));
    let pool = parallel::WorkPool::new(threads);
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

    let mut bodies = Vec::new();
    let mut seen_symbols = BTreeSet::new();
    let mut internal_symbols = HashSet::default();
    let mut root_symbols = BTreeSet::new();
    if let Some(entry) = &entry_symbol {
        root_symbols.insert(entry.clone());
    }
    let mut adapters = BTreeMap::new();
    let mut cgu_plans = Vec::with_capacity(partition.codegen_units.len());
    let mut all_data: HashMap<String, kfrc_body::DataObject> = HashMap::default();

    for cgu in partition.codegen_units {
        let mut data_objects = Vec::new();
        let mut cgu_fns = BTreeMap::new();
        for (item, data) in cgu.items_in_deterministic_order(tcx) {
            match item {
                MonoItem::Fn(instance) => {
                    let symbol = tcx.symbol_name(instance).name.to_string();
                    let binding = match data.linkage {
                        rustc_hir::attrs::Linkage::Internal => {
                            internal_symbols.insert(symbol.clone());
                            SymbolBinding::Local
                        }
                        _ => {
                            root_symbols.insert(symbol.clone());
                            SymbolBinding::Global {
                                hidden: data.visibility == Visibility::Hidden,
                            }
                        }
                    };
                    cgu_fns.insert(symbol.clone(), binding);

                    if seen_symbols.insert(symbol.clone()) {
                        if let Some(adapter) = entry_plan.as_ref().and_then(|plan| {
                            rustc_middle::ty::print::with_no_trimmed_paths!(
                                plan.compile(tcx, instance)
                            )
                        }) {
                            root_symbols.insert(symbol.clone());
                            adapters.insert(symbol, adapter);
                        } else {
                            let body = rustc_middle::ty::print::with_no_trimmed_paths!(
                                convert::convert_instance(tcx, instance)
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
                                all_data
                                    .entry(obj.symbol.clone())
                                    .or_insert_with(|| obj.clone());
                            }
                            merge_data_objects(tcx, &mut data_objects, body.data_objects.clone());
                            bodies.push(body);
                        }
                    }
                }
                MonoItem::Static(def_id) => {
                    let symbol = tcx.symbol_name(Instance::mono(tcx, def_id)).name;
                    let binding = match (data.linkage, data.visibility) {
                        (rustc_hir::attrs::Linkage::Internal, _) => kfrc_body::DataBinding::Local,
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
                    let objs = builder.finish().data_objects;
                    for obj in &objs {
                        if !obj.unnamed_address || obj.binding != kfrc_body::DataBinding::Local {
                            for reloc in &obj.relocations {
                                root_symbols.insert(reloc.target.clone());
                            }
                        }
                        all_data
                            .entry(obj.symbol.clone())
                            .or_insert_with(|| obj.clone());
                    }
                    merge_data_objects(tcx, &mut data_objects, objs);
                }
                MonoItem::GlobalAsm(_) => tcx.dcx().fatal("kfrc-cfg: global_asm! is not supported"),
            }
        }
        cgu_plans.push((cgu.name().to_string(), cgu.is_primary(), cgu_fns, data_objects));
    }
    let t_extract = cfg.phase_timings.then(std::time::Instant::now);

    // Conservatively treat symbols referenced in data relocations as address-taken.
    let mut address_taken = HashSet::default();
    for obj in all_data.values() {
        for reloc in &obj.relocations {
            address_taken.insert(reloc.target.clone());
        }
    }

    // 1. Build S-IR, run fast local (non-inlining) pre-opt, and compute true post-opt
    //    Semantic Summaries in parallel! Pre-optimizing callees once before summary/inlining
    //    exposes true 1..6-inst helper sizes (`wrapping_sub`, `is_err`, `read_u64`, `strict::addr`)
    //    and cuts inlined IR copying by 3x-5x.
    let pre_opt = cfg.optimize;
    let built = pool.map(bodies, move |body| {
        let sym = body.symbol.clone();
        let func = build_function(&body).map_err(|e| format!("{sym}: {e}"))?;
        let func = if pre_opt {
            kfrc_cfg::opt::optimize_function(
                func,
                &kfrc_cfg::opt::forward::NoCallees,
                OptConfig {
                    optimize: true,
                    inline: false,
                },
            )
            .0
        } else {
            func
        };
        let sum = FunctionSummary::compute(&func);
        Ok::<_, String>((sym, func, sum))
    });
    let mut s_irs: HashMap<String, kfrc_cfg::ir::Function> = HashMap::default();
    let mut summaries: HashMap<String, FunctionSummary> = HashMap::default();
    let mut work_symbols = Vec::with_capacity(built.len());
    for res in built {
        let (sym, func, sum) = res.unwrap_or_else(|e| tcx.dcx().fatal(format!("kfrc-cfg: {e}")));
        work_symbols.push(sym.clone());
        summaries.insert(sym.clone(), sum);
        s_irs.insert(sym, func);
    }
    let t_build = cfg.phase_timings.then(std::time::Instant::now);

    // Compute sole-call-site crate-internal non-address-taken callees for guaranteed
    // zero-bloat inlining (e.g., monomorphized `binary_search_by` & iterator closures!).
    let mut call_counts: HashMap<String, usize> = HashMap::default();
    for func in s_irs.values() {
        for block in &func.blocks {
            for &v in &block.insts {
                let rec = func.inst(v);
                if !rec.is_dead() && rec.op == kfrc_cfg::ir::Opcode::Call {
                    let sym = &func.callees[rec.aux as usize].symbol;
                    *call_counts.entry(sym.clone()).or_default() += 1;
                }
            }
        }
    }
    let mut sole_call_sites: HashSet<String> = HashSet::default();
    for (sym, &count) in &call_counts {
        if count == 1 && internal_symbols.contains(sym) && !address_taken.contains(sym) {
            sole_call_sites.insert(sym.clone());
        }
    }

    // 2. Optimize, layout-lower, and encode directly to x86-64 in parallel!
    let shared_irs = Arc::new(s_irs);
    let shared_sums = Arc::new(summaries);
    let shared_internal = Arc::new(internal_symbols.clone());
    let shared_addr = Arc::new(address_taken.clone());
    let shared_sole = Arc::new(sole_call_sites);
    let opt_cfg = OptConfig {
        optimize: cfg.optimize,
        inline: cfg.inline,
    };

    let compiled_results = pool.map(work_symbols, {
        let shared_irs = shared_irs.clone();
        let shared_sums = shared_sums.clone();
        let shared_internal = shared_internal.clone();
        let shared_addr = shared_addr.clone();
        let shared_sole = shared_sole.clone();
        move |sym| {
            let provider = MapCalleeProvider {
                bodies: &shared_irs,
                summaries: &shared_sums,
                sole_call_sites: Some(&shared_sole),
            };
            let func = shared_irs[&sym].clone();
            let is_internal = shared_internal.contains(&sym);
            let is_addr_taken = shared_addr.contains(&sym);
            let (encoded, shape_key, _cache_key, inlined) = kfrc_cfg::compile_prepared_function(
                func,
                &provider,
                &shared_sums,
                is_internal,
                is_addr_taken,
                pre_opt,
                opt_cfg,
            )
            .map_err(|e| format!("{sym}: {e}"))?;
            Ok::<_, String>((sym, encoded, shape_key, inlined))
        }
    });

    let mut encoded_map: HashMap<String, kfrc_body::EncodedFunction> = HashMap::default();
    let mut icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut icf_redirect: HashMap<String, String> = HashMap::default();
    let mut shape_dedup = 0usize;
    let mut total_inlined = 0u32;
    for res in compiled_results {
        let (sym, encoded, _shape_key, inlined) =
            res.unwrap_or_else(|e| tcx.dcx().fatal(format!("kfrc-cfg: {e}")));
        total_inlined += inlined;
        // Safe ICF (Issue #24 P1.5): internal, non-address-taken functions with identical
        // encoded machine bytes + relocations redirect callers to a single canonical body!
        if cfg.optimize && internal_symbols.contains(&sym) && !address_taken.contains(&sym) {
            let fp = kfrc_cfg::summary::safe_icf_fingerprint(&encoded);
            if let Some(canon) = icf_canonical.get(&fp)
                && encoded_map
                    .get(canon)
                    .is_some_and(|c| c.bytes == encoded.bytes && c.relocations == encoded.relocations)
            {
                icf_redirect.insert(sym.clone(), canon.clone());
                shape_dedup += 1;
                continue;
            }
            icf_canonical.insert(fp, sym.clone());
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
    let t_codegen = cfg.phase_timings.then(std::time::Instant::now);

    // 3. Crate-level Reachable-Relocation Dead Internal Function Elimination!
    //    Any internal helper fully inlined into its callers has zero remaining machine
    //    relocations and is omitted from `.text` completely.
    let mut live_symbols: HashSet<String> = HashSet::default();
    let mut bfs: Vec<String> = if cfg.optimize {
        root_symbols.into_iter().collect()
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

    let is_executable = tcx.crate_types().contains(&CrateType::Executable);
    let mut emitted_symbols = HashSet::default();
    let mut object_tasks = Vec::with_capacity(cgu_plans.len());
    let mut emitted_text_bytes = 0usize;
    let mut emitted_fn_count = 0usize;
    let mut omitted_internal = 0usize;

    for (name, is_primary, cgu_fns, mut data_objects) in cgu_plans {
        let mut functions = Vec::new();
        for (sym, binding) in cgu_fns {
            if !emitted_symbols.insert(sym.clone()) {
                continue;
            }
            if cfg.optimize && internal_symbols.contains(&sym) && !live_symbols.contains(&sym) {
                omitted_internal += 1;
                continue;
            }
            if let Some((adapter_fn, adapter_data)) = adapters.get(&sym) {
                emitted_text_bytes += adapter_fn.bytes.len();
                emitted_fn_count += 1;
                functions.push(ObjectFunction {
                    function: adapter_fn.clone(),
                    binding,
                });
                merge_data_objects(tcx, &mut data_objects, adapter_data.clone());
            } else if let Some(encoded) = encoded_map.get(&sym) {
                emitted_text_bytes += encoded.bytes.len();
                emitted_fn_count += 1;
                functions.push(ObjectFunction {
                    function: encoded.clone(),
                    binding,
                });
            }
        }
        if is_executable
            && let Some(wrapper) = shell_entry::entry_wrapper(tcx, is_primary, &functions)
        {
            functions.push(wrapper);
        }
        let path = outputs.temp_path_for_cgu(OutputType::Object, &name, invocation_temp);
        object_tasks.push((name, path, functions, data_objects));
    }

    let modules = pool
        .map(object_tasks, |(name, path, functions, data_objects)| {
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
        })
        .into_iter()
        .map(|res| res.unwrap_or_else(|error| tcx.dcx().fatal(error)))
        .collect();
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

    let target_cpu = tcx
        .sess
        .opts
        .cg
        .target_cpu
        .clone()
        .unwrap_or_else(|| tcx.sess.target.cpu.to_string());
    Box::new(OngoingCodegen {
        modules,
        allocator_module: allocator::codegen(tcx),
        crate_info: CrateInfo::new(tcx, target_cpu),
        measurement,
    })
}
