//! Opt-in `KFRC_BACKEND=cfg` pipeline driving `kfrc-cfg` directly from rustc MIR.
//!
//! Bypasses Sea-of-Nodes (`kfrc-son`) and Cranelift (`kfrc-cranelift`) completely:
//! `rustc MIR -> kfrc_body::Body -> kfrc-cfg (flat RPO CFG-SSA + fused opt + direct x86-64) -> kfrc-object (ELF)`.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use kfrc_body::fx_hash::HashSet;
use kfrc_cfg::opt::OptConfig;
use kfrc_cfg::summary::CodeCache;
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_codegen_ssa::{CompiledModule, CrateInfo, ModuleKind};
use rustc_middle::mir::mono::{MonoItem, Visibility};
use rustc_middle::ty::{Instance, TyCtxt};
use rustc_session::config::{CrateType, OutputType};

use crate::{OngoingCodegen, allocator, config, constants, convert, merge_data_objects, profile, shell_entry};

pub(crate) fn codegen_crate_cfg<'tcx>(tcx: TyCtxt<'tcx>) -> Box<dyn Any> {
    let cfg = config::get();
    let t_start = cfg.phase_timings.then(std::time::Instant::now);
    let crate_name = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE);
    let measurement = profile::start_total(crate_name.as_str());
    let outputs = tcx.output_filenames(());
    let invocation_temp = tcx.sess.invocation_temp.as_deref();
    let entry_plan =
        rustc_middle::ty::print::with_no_trimmed_paths!(shell_entry::UnitEntryPlan::new(tcx));
    let partition = tcx.collect_and_partition_mono_items(());

    let mut bodies = Vec::new();
    let mut seen_symbols = BTreeSet::new();
    let mut internal_symbols = HashSet::default();
    let mut adapters = BTreeMap::new();
    let mut cgu_plans = Vec::with_capacity(partition.codegen_units.len());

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
                        _ => SymbolBinding::Global {
                            hidden: data.visibility == Visibility::Hidden,
                        },
                    };
                    cgu_fns.insert(symbol.clone(), binding);

                    if seen_symbols.insert(symbol.clone()) {
                        if let Some(adapter) = entry_plan.as_ref().and_then(|plan| {
                            rustc_middle::ty::print::with_no_trimmed_paths!(
                                plan.compile(tcx, instance)
                            )
                        }) {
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
                    merge_data_objects(tcx, &mut data_objects, builder.finish().data_objects);
                }
                MonoItem::GlobalAsm(_) => tcx.dcx().fatal("kfrc-cfg: global_asm! is not supported"),
            }
        }
        cgu_plans.push((cgu.name().to_string(), cgu.is_primary(), cgu_fns, data_objects));
    }

    // Conservatively treat symbols referenced in data relocations as address-taken.
    let mut address_taken = HashSet::default();
    for (_, _, _, data_objects) in &cgu_plans {
        for obj in data_objects {
            for reloc in &obj.relocations {
                address_taken.insert(reloc.target.clone());
            }
        }
    }

    let mut code_cache = CodeCache::new();
    let opt_cfg = OptConfig {
        optimize: cfg.optimize,
        inline: cfg.inline,
    };
    let report = kfrc_cfg::compile_crate(
        &bodies,
        &internal_symbols,
        &address_taken,
        opt_cfg,
        &mut code_cache,
    )
    .unwrap_or_else(|error| tcx.dcx().fatal(format!("kfrc-cfg: {error}")));

    let is_executable = tcx.crate_types().contains(&CrateType::Executable);
    let mut emitted_symbols = HashSet::default();
    let mut modules = Vec::with_capacity(cgu_plans.len());

    for (name, is_primary, cgu_fns, mut data_objects) in cgu_plans {
        let mut functions = Vec::new();
        for (sym, binding) in cgu_fns {
            if !emitted_symbols.insert(sym.clone()) {
                continue;
            }
            if let Some((adapter_fn, adapter_data)) = adapters.get(&sym) {
                functions.push(ObjectFunction {
                    function: adapter_fn.clone(),
                    binding,
                });
                merge_data_objects(tcx, &mut data_objects, adapter_data.clone());
            } else if let Some(encoded) = report.encoded.get(&sym) {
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
        let bytes = kfrc_object::write_object_with_data(&functions, &data_objects)
            .unwrap_or_else(|error| tcx.dcx().fatal(format!("kfrc-cfg: {error}")));
        fs::write(&path, bytes)
            .unwrap_or_else(|error| tcx.dcx().fatal(format!("kfrc-cfg: writing {}: {error}", path.display())));
        modules.push(CompiledModule {
            name,
            kind: ModuleKind::Regular,
            object: Some(path),
            dwarf_object: None,
            bytecode: None,
            assembly: None,
            llvm_ir: None,
            links_from_incr_cache: Vec::new(),
        });
    }

    if let Some(t0) = t_start {
        eprintln!(
            "kfrc-cfg {crate_name}: fns={} inlined={} shape_dedup={} cache_hits={} text={}B total={:.1}ms",
            report.encoded.len(),
            report.calls_inlined,
            report.shape_deduplicated,
            report.cache_hits,
            report.total_text_bytes,
            t0.elapsed().as_secs_f64() * 1000.0,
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
