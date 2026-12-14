//! `rustc_codegen_kfrc`: rustc 1.94.1 front end + `kfrc-cfg` semantic CFG-SSA backend.
//!
//! rustc runs its front end and mono-item collection; this backend converts
//! monomorphized MIR into `kfrc-body` Typed Bodies, optimizes and lowers them
//! directly to x86-64 machine code through `kfrc-cfg`, and hands ELF relocatable
//! objects emitted by `kfrc-object` back to rustc's linker driver. Only this
//! crate links `rustc_*`; `kfrc-body`, `kfrc-cfg`, and `kfrc-object` do not.
//!
//! Anything outside the implemented subset is a fatal error naming the
//! function and construct — never a silent fallback to LLVM.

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
mod config;
mod constants;
mod convert;
mod dod_bridge;
mod emission;
mod enum_layout;
mod inmem_lto;
mod parallel;
mod profile;
mod shell_entry;
mod survey;
mod type_identity;
mod volatile;

use std::any::Any;

use rustc_codegen_ssa::traits::CodegenBackend;
use rustc_codegen_ssa::{CodegenResults, CompiledModule, CrateInfo};
use rustc_data_structures::fx::FxIndexMap;
use rustc_middle::dep_graph::{WorkProduct, WorkProductId};
use rustc_middle::ty::TyCtxt;
use rustc_session::Session;
use rustc_session::config::OutputFilenames;
use rustc_target::spec::PanicStrategy;

pub struct KfrcCodegenBackend;

pub(crate) enum OngoingModules {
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

    /// Reports effective x86-64 target features derived from `-C target-cpu` and
    /// `-C target-feature` (falling back to x86-64 SysV baseline `fxsr/sse/sse2/x87`).
    fn target_config(&self, sess: &Session) -> rustc_codegen_ssa::TargetConfig {
        let tf = kfrc_cfg::TargetFeatureSet::from_cpu_and_features(
            sess.opts.cg.target_cpu.as_deref(),
            &sess.opts.cg.target_feature,
        );
        let features: Vec<rustc_span::Symbol> = tf
            .enabled_rustc_feature_names()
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
        if let Some(directory) = config::get().gap_survey.as_deref() {
            survey::run(tcx, directory);
        }
        cfg_backend::codegen_crate_cfg(tcx)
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

/// Entry point looked up by rustc for `-Zcodegen-backend=<path>`.
#[unsafe(no_mangle)]
pub fn __rustc_codegen_backend() -> Box<dyn CodegenBackend> {
    Box::new(KfrcCodegenBackend)
}
