//! `rustc_codegen_kfrc`: the PoC shell (`docs/plan/poc/architecture.md`).
//!
//! rustc 1.94.1 runs its whole front end and mono-item collection; this
//! backend prepares polymorphic R once per eligible definition and specializes
//! it on demand. Other constructs enter the same semantic IR through a concrete
//! Typed Body. Rust values survive until explicit layout lowering.
//! It verifies the graph, lowers it with the selected machine backend, and hands one
//! object per codegen unit back to rustc's linker driver. Only this crate
//! links `rustc_*`; `kfrc-body`, `kfrc-son` and `kfrc-x86` do not.
//!
//! Anything outside the implemented subset is a fatal error naming the
//! function and construct — never a silent fallback to LLVM. Crates that
//! need unsupported features are built with the LLVM backend instead and
//! marked as such (`docs/plan/poc/scope.md`).

#![feature(rustc_private)]

extern crate rustc_abi;
extern crate rustc_ast;
extern crate rustc_codegen_ssa;
extern crate rustc_data_structures;
extern crate rustc_hir;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_symbol_mangling;
extern crate rustc_target;

// Shares the host rustc's copies of the compiler crates.
#[allow(unused_extern_crates)]
extern crate rustc_driver;
#[cfg(test)]
extern crate rustc_interface;

mod abi;
mod allocator;
mod atomic;
mod cfg_backend;
mod codegen;
mod config;
mod constants;
mod convert;
mod definitions;
mod dod_bridge;
mod emission;
mod enum_layout;
mod inline_cost;
mod machine;
mod parallel;
mod permissions;
mod profile;
mod program_data;
mod shell_entry;
mod survey;
mod type_identity;
mod volatile;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use rustc_codegen_ssa::traits::CodegenBackend;
use rustc_codegen_ssa::{CodegenResults, CompiledModule, CrateInfo, ModuleKind};
use rustc_data_structures::fx::FxIndexMap;
use rustc_middle::dep_graph::{WorkProduct, WorkProductId};
use rustc_middle::mir::mono::{MonoItem, Visibility};
use rustc_middle::ty::{Instance, TyCtxt};
use rustc_session::Session;
use rustc_session::config::{CrateType, OutputFilenames, OutputType};
use rustc_target::spec::PanicStrategy;

use codegen::CrateGraphs;
use kfrc_object::SymbolBinding;

pub struct KfrcCodegenBackend;

pub(crate) enum OngoingModules {
    Ready(Vec<CompiledModule>),
    Async(std::thread::JoinHandle<Result<Vec<CompiledModule>, String>>),
}

pub(crate) struct OngoingCodegen {
    pub(crate) modules: OngoingModules,
    pub(crate) allocator_module: Option<CompiledModule>,
    pub(crate) crate_info: CrateInfo,
    pub(crate) measurement: Option<profile::TotalMeasurement>,
}

impl CodegenBackend for KfrcCodegenBackend {
    fn locale_resource(&self) -> &'static str {
        ""
    }

    fn name(&self) -> &'static str {
        "kfrc"
    }

    fn init(&self, sess: &Session) {
        let target = &sess.target;
        if target.llvm_target.as_ref() != "x86_64-unknown-linux-gnu" {
            sess.dcx().fatal(format!(
                "kfrc: only x86_64-unknown-linux-gnu is supported, not `{}`",
                target.llvm_target
            ));
        }
        if sess.panic_strategy() != PanicStrategy::Abort {
            sess.dcx()
                .fatal("kfrc: the PoC compiles `-Cpanic=abort` crates only (no unwind tables)");
        }
    }

    /// Same answer as cg_clif for x86-64: the ABI needs x87 and SSE2.
    fn target_config(&self, _sess: &Session) -> rustc_codegen_ssa::TargetConfig {
        let features: Vec<rustc_span::Symbol> = ["fxsr", "sse", "sse2", "x87"]
            .into_iter()
            .map(rustc_span::Symbol::intern)
            .collect();
        rustc_codegen_ssa::TargetConfig {
            target_features: features.clone(),
            unstable_target_features: features,
            has_reliable_f16: false,
            has_reliable_f16_math: false,
            has_reliable_f128: false,
            has_reliable_f128_math: false,
        }
    }

    fn codegen_crate<'tcx>(&self, tcx: TyCtxt<'tcx>) -> Box<dyn Any> {
        if let Some(directory) = std::env::var_os("KFRC_GAP_SURVEY") {
            survey::run(tcx, std::path::Path::new(&directory));
        }
        let cfg = config::get();
        if cfg.use_cfg_backend {
            return cfg_backend::codegen_crate_cfg(tcx);
        }
        let t_start = cfg.phase_timings.then(std::time::Instant::now);
        let threads = parallel::thread_limit().unwrap_or_else(|error| tcx.dcx().fatal(error));
        let pool = parallel::WorkPool::new(threads);
        let crate_name = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE);
        let measurement = profile::start_total(crate_name.as_str());
        let outputs = tcx.output_filenames(());
        let invocation_temp = tcx.sess.invocation_temp.as_deref();
        let entry_plan =
            rustc_middle::ty::print::with_no_trimmed_paths!(shell_entry::UnitEntryPlan::new(tcx));
        // Collection performs rustc's required-constant/mentioned-item checks
        // before any optimization. Emission below may omit internal functions
        // only after optimized machine/data references prove them unreachable.
        let partition = tcx.collect_and_partition_mono_items(());
        let t_collect = cfg.phase_timings.then(std::time::Instant::now);
        let entry_symbol = tcx
            .entry_fn(())
            .map(|(entry, _)| tcx.symbol_name(Instance::mono(tcx, entry)).name.to_string());
        let mut graphs = CrateGraphs::default();
        let mut graph_instances = Vec::new();
        let mut graph_symbols = BTreeSet::new();
        let mut definitions = definitions::Definitions::default();
        let mut permission_totals = permissions::PermissionTotals::default();
        let mut adapters = BTreeMap::new();
        let mut jobs = Vec::with_capacity(partition.codegen_units.len());
        let mut prepare_stream = pool.start_stream(codegen::prepare_graph);
        for cgu in partition.codegen_units {
            let mut data_objects: Vec<kfrc_body::DataObject> = Vec::new();
            let mut pending_functions = BTreeMap::new();
            let mut needed = BTreeSet::new();
            if let Some(entry) = &entry_symbol {
                needed.insert(entry.clone());
            }
            for (item, data) in cgu.items_in_deterministic_order(tcx) {
                match item {
                    MonoItem::Fn(instance) => {
                        let symbol = tcx.symbol_name(instance).name.to_string();
                        // rustc may internalize a function during CGU partitioning even
                        // when the source declaration has no explicit linkage attribute.
                        if data.linkage == rustc_hir::attrs::Linkage::Internal {
                            graphs.internal.insert(symbol.clone());
                        }
                        if !graph_symbols.contains(&symbol) && !adapters.contains_key(&symbol) {
                            if let Some(adapter) = entry_plan.as_ref().and_then(|plan| {
                                rustc_middle::ty::print::with_no_trimmed_paths!(
                                    plan.compile(tcx, instance)
                                )
                            }) {
                                adapters.insert(symbol.clone(), adapter);
                            } else {
                                match tcx.codegen_fn_attrs(instance.def_id()).inline {
                                    rustc_hir::attrs::InlineAttr::Never => {
                                        graphs.no_inline.insert(symbol.clone());
                                    }
                                    rustc_hir::attrs::InlineAttr::Always => {
                                        graphs.always_inline.insert(symbol.clone());
                                    }
                                    _ => {}
                                }
                                let graph = rustc_middle::ty::print::with_no_trimmed_paths!(
                                    prepare_instance_input(
                                        tcx,
                                        instance,
                                        &mut definitions,
                                        &mut permission_totals
                                    )
                                );
                                graph_symbols.insert(symbol.clone());
                                graph_instances.push(instance);
                                prepare_stream.push(graph);
                            }
                        }
                        let binding = match data.linkage {
                            rustc_hir::attrs::Linkage::Internal => SymbolBinding::Local,
                            rustc_hir::attrs::Linkage::LinkOnceODR
                            | rustc_hir::attrs::Linkage::WeakODR
                            | rustc_hir::attrs::Linkage::LinkOnceAny
                            | rustc_hir::attrs::Linkage::WeakAny => SymbolBinding::Weak {
                                hidden: data.visibility == Visibility::Hidden,
                            },
                            _ => SymbolBinding::Global {
                                hidden: data.visibility == Visibility::Hidden,
                            },
                        };
                        // Global symbols may be referenced from other CGUs or
                        // downstream crates. Runtime adapters are shell roots.
                        if data.linkage != rustc_hir::attrs::Linkage::Internal
                            || adapters.contains_key(&symbol)
                            || !cfg.optimize
                        {
                            needed.insert(symbol.clone());
                        }
                        pending_functions.insert(symbol, binding);
                    }
                    MonoItem::Static(def_id) => {
                        let symbol = tcx.symbol_name(Instance::mono(tcx, def_id)).name;
                        if data.linkage == rustc_hir::attrs::Linkage::Internal {
                            graphs.internal.insert(symbol.to_string());
                        }
                        let binding = match (data.linkage, data.visibility) {
                            (rustc_hir::attrs::Linkage::Internal, _) => {
                                kfrc_body::DataBinding::Local
                            }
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
                                "kfrc: static `{}` has unsupported linkage {linkage:?} and visibility {visibility:?}",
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
                                tcx.dcx().fatal(format!("kfrc: static data: {error}"))
                            });
                        merge_data_objects(tcx, &mut data_objects, builder.finish().data_objects);
                    }
                    MonoItem::GlobalAsm(_) => tcx.dcx().fatal("kfrc: global_asm! is not supported"),
                }
            }
            jobs.push(emission::CguJob {
                pending_functions,
                needed,
                data_objects,
            });
        }
        let t_extract = cfg.phase_timings.then(std::time::Instant::now);
        for (instance, result) in graph_instances.into_iter().zip(prepare_stream.finish()) {
            let graph = result.unwrap_or_else(|error| {
                rustc_middle::ty::print::with_no_trimmed_paths!(tcx.dcx().fatal(format!(
                    "kfrc: cannot compile `{instance}` ({}): {}",
                    error.symbol, error.message
                )))
            });
            graphs.bodies.insert(graph.symbol.clone(), graph);
        }
        definitions.report();
        permission_totals.report(crate_name.as_str());
        let t_prep = cfg.phase_timings.then(std::time::Instant::now);
        atomic::register(tcx, &graphs, &mut jobs, &mut adapters).unwrap_or_else(|error| {
            tcx.dcx()
                .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
        });
        volatile::register(tcx, &graphs, &mut jobs, &mut adapters).unwrap_or_else(|error| {
            tcx.dcx()
                .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
        });
        graphs
            .lift_data(&mut jobs, &mut adapters)
            .unwrap_or_else(|error| {
                tcx.dcx()
                    .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
            });
        let t_lift = cfg.phase_timings.then(std::time::Instant::now);
        profile::measure("argument_promotion_s", "crate", || {
            graphs.promote_arguments(&jobs, &adapters)
        })
        .unwrap_or_else(|error| {
            tcx.dcx()
                .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
        });
        let t_argprom = cfg.phase_timings.then(std::time::Instant::now);
        profile::measure("prepare_wrappers_s", "crate", || {
            graphs.prepare_callees(&jobs, &adapters, &pool)
        })
        .unwrap_or_else(|error| {
            tcx.dcx()
                .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
        });
        let t_cgscc = cfg.phase_timings.then(std::time::Instant::now);
        if codegen::scalar_clones::enabled() {
            profile::measure("specialize_literal_calls_s", "crate", || {
                graphs.specialize_literal_calls(&mut jobs)
            })
            .unwrap_or_else(|error| {
                tcx.dcx()
                    .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
            });
        }
        profile::measure("conditional_return_summaries_s", "crate", || {
            graphs.infer_conditional_returns()
        });
        profile::measure("function_attrs_s", "crate", || {
            graphs.infer_function_attrs()
        });
        profile::measure("apply_function_attrs_s", "crate", || {
            graphs.apply_function_attrs(&pool)
        })
        .unwrap_or_else(|error| {
            tcx.dcx()
                .fatal(format!("kfrc: {}: {}", error.symbol, error.message))
        });
        let t_attrs = cfg.phase_timings.then(std::time::Instant::now);
        let compiled = emission::compile(
            jobs,
            &pool,
            std::sync::Arc::new(graphs),
            std::sync::Arc::new(adapters),
        );
        let t_emit = cfg.phase_timings.then(std::time::Instant::now);
        let is_executable = tcx.crate_types().contains(&CrateType::Executable);
        let mut object_tasks = Vec::with_capacity(partition.codegen_units.len());
        for (cgu, result) in partition.codegen_units.iter().zip(compiled) {
            let mut compiled = result.unwrap_or_else(|error| {
                let instance =
                    cgu.items_in_deterministic_order(tcx)
                        .into_iter()
                        .find_map(|(item, _)| {
                            if let MonoItem::Fn(instance) = item
                                && tcx.symbol_name(instance).name == error.symbol
                            {
                                Some(instance)
                            } else {
                                None
                            }
                        });
                rustc_middle::ty::print::with_no_trimmed_paths!({
                    let context = instance
                        .map(|instance| format!("`{instance}` ({})", error.symbol))
                        .unwrap_or(error.symbol);
                    tcx.dcx()
                        .fatal(format!("kfrc: cannot compile {context}: {}", error.message))
                })
            });
            if config::get().specialization_stats {
                eprintln!(
                    "kfrc emission {}: functions={} internal_omitted={}",
                    cgu.name(),
                    compiled.functions.len(),
                    compiled.internal_omitted
                );
            }
            if is_executable
                && let Some(wrapper) =
                    shell_entry::entry_wrapper(tcx, cgu.is_primary(), &compiled.functions)
            {
                compiled.functions.push(wrapper);
            }
            let name = cgu.name().to_string();
            let path = outputs.temp_path_for_cgu(OutputType::Object, &name, invocation_temp);
            object_tasks.push((name, path, compiled.functions, compiled.data_objects));
        }
        let modules = pool
            .map(object_tasks, |(name, path, functions, data_objects)| {
                let bytes = profile::measure("object", &name, || {
                    kfrc_object::write_object_with_data(&functions, &data_objects)
                })
                .map_err(|error| format!("kfrc: {error}"))?;
                fs::write(&path, bytes)
                    .map_err(|error| format!("kfrc: writing {}: {error}", path.display()))?;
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
        if let (
            Some(t0),
            Some(tc),
            Some(te),
            Some(tp),
            Some(tl),
            Some(ta),
            Some(tcg),
            Some(tat),
            Some(tem),
        ) = (
            t_start, t_collect, t_extract, t_prep, t_lift, t_argprom, t_cgscc, t_attrs, t_emit,
        ) {
            let t_end = std::time::Instant::now();
            let ms = |a: std::time::Instant, b: std::time::Instant| {
                b.duration_since(a).as_secs_f64() * 1000.0
            };
            eprintln!(
                "kfrc-phases {crate_name} ({threads}T): collect={:.1}ms extract={:.1}ms prep_tail={:.1}ms lift={:.1}ms argprom={:.1}ms cgscc={:.1}ms attrs={:.1}ms emit={:.1}ms obj={:.1}ms TOTAL={:.1}ms",
                ms(t0, tc),
                ms(tc, te),
                ms(te, tp),
                ms(tp, tl),
                ms(tl, ta),
                ms(ta, tcg),
                ms(tcg, tat),
                ms(tat, tem),
                ms(tem, t_end),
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
            modules: OngoingModules::Ready(modules),
            allocator_module: allocator::codegen(tcx),
            crate_info: CrateInfo::new(tcx, target_cpu),
            measurement,
        })
    }

    fn join_codegen(
        &self,
        ongoing_codegen: Box<dyn Any>,
        sess: &Session,
        _outputs: &OutputFilenames,
    ) -> (CodegenResults, FxIndexMap<WorkProductId, WorkProduct>) {
        let ongoing = ongoing_codegen
            .downcast::<OngoingCodegen>()
            .expect("kfrc ongoing codegen");
        let modules = match ongoing.modules {
            OngoingModules::Ready(m) => m,
            OngoingModules::Async(handle) => handle
                .join()
                .unwrap_or_else(|_| Err("kfrc-cfg: async codegen thread panicked".to_owned()))
                .unwrap_or_else(|error| sess.dcx().fatal(error)),
        };
        sess.dcx().abort_if_errors();
        let result = (
            CodegenResults {
                modules,
                allocator_module: ongoing.allocator_module,
                crate_info: ongoing.crate_info,
            },
            FxIndexMap::default(),
        );
        if let Some(measurement) = ongoing.measurement {
            measurement.finish();
        }
        result
    }
}

fn merge_data_objects(
    tcx: TyCtxt<'_>,
    into: &mut Vec<kfrc_body::DataObject>,
    objects: Vec<kfrc_body::DataObject>,
) {
    for object in objects {
        if let Some(existing) = into
            .iter()
            .find(|existing| existing.symbol == object.symbol)
        {
            if existing != &object {
                tcx.dcx().fatal(format!(
                    "kfrc: conflicting definitions of data `{}`",
                    object.symbol
                ));
            }
        } else {
            into.push(object);
        }
    }
}

fn prepare_instance_input<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    definitions: &mut definitions::Definitions<'tcx>,
    permission_totals: &mut permissions::PermissionTotals,
) -> codegen::GraphJob {
    try_prepare_instance_input(tcx, instance, definitions, permission_totals).unwrap_or_else(
        |error| {
            tcx.dcx().fatal(format!(
                "kfrc: cannot compile `{instance}` ({}): {}",
                error.symbol, error.message
            ))
        },
    )
}

fn try_prepare_instance_input<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    definitions: &mut definitions::Definitions<'tcx>,
    permission_totals: &mut permissions::PermissionTotals,
) -> Result<codegen::GraphJob, codegen::CompileError> {
    let symbol = tcx.symbol_name(instance).name.to_string();
    let fail = |stage: &str, error: String| codegen::CompileError {
        symbol: symbol.clone(),
        message: format!("{stage}: {error}"),
    };
    let input = match definitions.specialize(tcx, instance) {
        Ok(Some(specialized)) => codegen::GraphInput::Specialized {
            graph: specialized.graph,
            dirty_nodes: specialized.dirty_nodes,
            local_slots: specialized.local_slots,
        },
        Ok(None) => {
            let body = convert::convert_instance(tcx, instance)
                .map_err(|error| fail("MIR conversion", error))?;
            if config::get().dump_body {
                eprintln!("{body}");
            }
            codegen::GraphInput::Body(body)
        }
        Err(error) => return Err(fail("definition specialization", error)),
    };
    // RS5.1: R carries no permissions; the S instance receives them here,
    // before its first optimization, from the instance's own rustc types.
    let permissions =
        if permissions::enabled().map_err(|error| fail("argument permissions", error))? {
            let (def_perms, calls) = profile::measure("permissions_s", &symbol, || {
                (
                    permissions::definition_permissions(tcx, instance, permission_totals),
                    permissions::callee_permissions(tcx, instance),
                )
            });
            let (arguments, field_arguments) =
                def_perms.map_err(|error| fail("argument permissions", error))?;
            Some(codegen::Permissions {
                arguments,
                field_arguments,
                calls: calls.map_err(|error| fail("call permissions", error))?,
            })
        } else {
            None
        };
    Ok(codegen::GraphJob {
        symbol,
        input,
        permissions,
    })
}

/// Entry point looked up by rustc for `-Zcodegen-backend=<path>`.
#[unsafe(no_mangle)]
pub fn __rustc_codegen_backend() -> Box<dyn CodegenBackend> {
    Box::new(KfrcCodegenBackend)
}
