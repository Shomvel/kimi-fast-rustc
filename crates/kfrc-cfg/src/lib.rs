//! `kfrc-cfg`: Thin facade combining the 3-layer semantic CFG-SSA Rust backend:
//! - [`kfrc_cfg_ir`] (`ir`, `alias`, `build`, `summary`, `abi`, `verify`, `eval`, `dump`, `PassEnv`):
//!   target-independent flat 16B RPO CFG-SSA IR core and layout/ABI lowering.
//! - [`kfrc_cfg_opt`] (`opt`): target-independent optimization passes (combined lattice,
//!   fused forward reducer, idioms, memcpyopt, hot-loop quartet, i128 legalization).
//! - [`kfrc_cfg_x64`] (`codegen`, `runtime`): direct native x86-64 instruction selection,
//!   register allocation, binary encoding, and runtime stubs.

#![forbid(unsafe_code)]

pub use kfrc_cfg_ir::{
    ChaResolution, ClosedChaTable, LirFunction, LtoScope, PassEnv, SirFunction, TargetFeatureSet,
    alias, analysis, build, cha, dump, eval, ir, stage, summary, verify,
};
pub use kfrc_cfg_opt as opt;
pub use kfrc_cfg_x64 as codegen;
pub use kfrc_cfg_x64::runtime;

pub mod cross_crate;
pub mod cross_crate_codec;
pub mod pipeline;
pub mod program;

/// Layout and calling-convention lowering wired to `kfrc_cfg_opt::lowering`.
pub mod abi {
    pub use kfrc_cfg_ir::abi::*;

    /// Lower semantic S-IR into layout-explicit L-IR in place (compat wrapper for tests).
    pub fn lower_layout(
        func: &mut kfrc_cfg_ir::ir::Function,
        summaries: &kfrc_body::fx_hash::HashMap<String, kfrc_cfg_ir::summary::FunctionSummary>,
    ) -> kfrc_cfg_ir::summary::QueryDeps {
        let _ = summaries;
        kfrc_cfg_opt::lowering::lower_data_to_lir_in_place(func, true);
        kfrc_cfg_ir::summary::QueryDeps::default()
    }
}

use std::fmt;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{Body, EncodedFunction};

use crate::abi::{select_calling_conv, select_calling_conv_direct};
use crate::build::{BuildError, build_function};
use crate::codegen::{IpraClobberMask, LoweredMachine, lower_to_x86_64, lower_to_x86_64_with_ipra};
use crate::ir::Function;
use crate::opt::forward::{CalleeProvider, MapCalleeProvider, NoCallees};
use crate::opt::lowering::{lower_sir_to_lir_tracked, lower_sir_to_lir_with_config};
use crate::opt::{OptConfig, OptStats, optimize_function};
use crate::summary::{CacheKey, CodeCache, FunctionSummary, ShapeKey, TrackedQueryOracle};
use crate::verify::{VerifyError, verify_function};

#[derive(Clone, Debug)]
pub enum CompileError {
    Build(BuildError),
    Verify(VerifyError),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(e) => write!(f, "cfg build failed: {e}"),
            Self::Verify(e) => write!(f, "cfg verify failed: {e}"),
        }
    }
}

impl std::error::Error for CompileError {}

impl From<BuildError> for CompileError {
    fn from(e: BuildError) -> Self {
        Self::Build(e)
    }
}

impl From<VerifyError> for CompileError {
    fn from(e: VerifyError) -> Self {
        Self::Verify(e)
    }
}

/// Complete output and telemetry of compiling one function through `kfrc-cfg`.
#[derive(Clone, Debug)]
pub struct CompiledOutput {
    pub ir: Function,
    pub machine: LoweredMachine,
    pub opt_stats: OptStats,
    pub shape_key: ShapeKey,
    pub cache_key: CacheKey,
    pub cache_hit: bool,
}

/// Compile a single `kfrc_body::Body` end-to-end into native x86-64 machine code.
pub fn compile_body(body: &Body, cfg: OptConfig) -> Result<CompiledOutput, CompileError> {
    let mut cache = CodeCache::new();
    compile_body_with_context(
        body,
        &NoCallees,
        &HashMap::default(),
        false,
        false,
        cfg,
        &mut cache,
    )
}

fn should_verify() -> bool {
    kfrc_cfg_ir::PassEnv::get().should_verify()
}

/// Compile a single `Body` with crate-wide callee summaries, internal ABI eligibility,
/// and function-level content-addressed `CodeCache`.
pub fn compile_body_with_context(
    body: &Body,
    callees: &dyn CalleeProvider,
    summaries: &HashMap<String, FunctionSummary>,
    is_internal: bool,
    is_address_taken: bool,
    cfg: OptConfig,
    cache: &mut CodeCache,
) -> Result<CompiledOutput, CompileError> {
    let verify = should_verify();
    let mut func = build_function(body)?;
    if verify {
        verify_function(&func)?;
    }

    // Choose optimal calling convention (SysV vs InternalFast vs DualChannelResult).
    let oracle_cc = TrackedQueryOracle::new(&body.types, summaries);
    func.calling_conv = select_calling_conv(&func, is_internal, is_address_taken, &oracle_cc);
    let _cc_deps = oracle_cc.finish_deps();

    // Optimize in S-IR.
    let (opt_func, opt_stats) = optimize_function(func, callees, cfg);
    if verify {
        verify_function(&opt_func)?;
    }

    // Lower S-IR → verified sealed L-IR through TrackedQueryOracle (CodeCache F14 closure).
    let (lir_func, layout_deps) =
        lower_sir_to_lir_tracked(SirFunction::new(opt_func), summaries, cfg.optimize)?;

    let shape_key = ShapeKey::compute(&lir_func);
    let cache_key = CacheKey::compute(&shape_key, &layout_deps, cfg.optimize);

    if let Some(cached_encoded) = cache.get(cache_key, &body.symbol) {
        let mfunc = codegen::isel::select_instructions(&lir_func);
        return Ok(CompiledOutput {
            ir: lir_func.into_unsealed(),
            machine: LoweredMachine {
                mfunc,
                encoded: cached_encoded,
                regalloc: Default::default(),
                ipra_clobber: IpraClobberMask::conservative_sysv(),
            },
            opt_stats,
            shape_key,
            cache_key,
            cache_hit: true,
        });
    }

    let machine = lower_to_x86_64(&lir_func);
    cache.insert(cache_key, shape_key.clone(), machine.encoded.clone());

    Ok(CompiledOutput {
        ir: lir_func.into_unsealed(),
        machine,
        opt_stats,
        shape_key,
        cache_key,
        cache_hit: false,
    })
}

/// Crate-wide compilation output supporting interprocedural partial-evaluation inlining,
/// internal ABI selection, Shape Polymorphism deduplication, and function-level `CodeCache`.
#[derive(Clone, Debug, Default)]
pub struct CrateCompileReport {
    pub encoded: HashMap<String, EncodedFunction>,
    pub shape_deduplicated: usize,
    pub cache_hits: u64,
    pub calls_inlined: u32,
    pub total_text_bytes: usize,
}

/// Optimize and lower a prepared S-IR `Function` into a verified, sealed L2 [`LirFunction`]
/// (thread-safe, zero `TrackedQueryOracle` allocation on the main path).
pub fn optimize_and_lower_prepared_function(
    func: Function,
    callees: &dyn CalleeProvider,
    summaries: &HashMap<String, FunctionSummary>,
    is_internal: bool,
    is_address_taken: bool,
    pre_optimized: bool,
    cfg: OptConfig,
) -> Result<(LirFunction, u32), CompileError> {
    optimize_and_lower_prepared_function_with_cha(
        func,
        callees,
        summaries,
        is_internal,
        is_address_taken,
        pre_optimized,
        cfg,
        None,
    )
}

/// Optimize and lower a prepared S-IR `Function` with optional Pillar 7 [`ClosedChaTable`].
#[allow(clippy::too_many_arguments)]
pub fn optimize_and_lower_prepared_function_with_cha(
    func: Function,
    callees: &dyn CalleeProvider,
    _summaries: &HashMap<String, FunctionSummary>,
    is_internal: bool,
    is_address_taken: bool,
    pre_optimized: bool,
    cfg: OptConfig,
    cha: Option<&ClosedChaTable>,
) -> Result<(LirFunction, u32), CompileError> {
    let stage = if pre_optimized {
        Preparation::Ready
    } else {
        Preparation::Initial
    };
    let (lir, inlined, _) = lower_prepared(
        func,
        callees,
        is_internal,
        is_address_taken,
        stage,
        cfg,
        cha,
    )?;
    Ok((lir, inlined))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Preparation {
    Initial,
    Ready,
    ChangedByIpa,
}

fn lower_prepared(
    mut func: Function,
    callees: &dyn CalleeProvider,
    is_internal: bool,
    is_address_taken: bool,
    stage: Preparation,
    cfg: OptConfig,
    cha: Option<&ClosedChaTable>,
) -> Result<(LirFunction, u32, bool), CompileError> {
    func.calling_conv = select_calling_conv_direct(&func, is_internal, is_address_taken);

    let has_inlineable_call = cfg.inline
        && func
            .callees
            .iter()
            .any(|c| c.symbol != func.symbol && callees.may_inline(&c.symbol));
    let fn_flags = func.compute_flags();
    let needs_deferred_passes = cfg.run_loops
        && (fn_flags.has_any(
            crate::ir::FuncFlags::HAS_LOOPS
                | crate::ir::FuncFlags::HAS_BOUNDS_CHECK
                | crate::ir::FuncFlags::HAS_HEAP_OPS
                | crate::ir::FuncFlags::HAS_I128
                | crate::ir::FuncFlags::HAS_SWITCH
                | crate::ir::FuncFlags::HAS_COPY_BYTES,
        ) || (fn_flags.has(crate::ir::FuncFlags::HAS_MEMOPS)
            && func.blocks.iter().any(|b| b.insts.len() >= 12)));

    let full = stage == Preparation::Initial || has_inlineable_call || needs_deferred_passes;
    let revisit = !full
        && stage == Preparation::ChangedByIpa
        && cfg.optimize
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("forward");
    let (opt_func, calls_inlined) = if full {
        let (f, stats) = crate::opt::optimize_function_with_cha(func, callees, cfg, cha);
        (f, stats.forward.calls_inlined)
    } else if revisit {
        (crate::opt::simplify_after_ipa(func, callees), 0)
    } else {
        (func, 0)
    };
    if (full || revisit) && should_verify() {
        verify_function(&opt_func)?;
    }

    let lir = lower_sir_to_lir_with_config(SirFunction::new(opt_func), cfg.optimize)?;
    Ok((lir, calls_inlined, revisit))
}

/// Lower a verified, sealed L2 [`LirFunction`] directly to encoded x86-64 bytes.
pub fn encode_lowered_function(func: &LirFunction) -> EncodedFunction {
    lower_to_x86_64(func).encoded
}

/// Lower a verified, sealed L2 [`LirFunction`] using bottom-up IPRA callee clobber masks,
/// returning both the encoded x86-64 function and its own post-RA [`IpraClobberMask`].
pub fn encode_lowered_function_with_ipra(
    func: &LirFunction,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
) -> (EncodedFunction, IpraClobberMask) {
    let lowered = lower_to_x86_64_with_ipra(func, callee_ipra);
    (lowered.encoded, lowered.ipra_clobber)
}

/// Compile a single pre-built (and optionally pre-optimized) S-IR `Function` with shared
/// crate-wide context (thread-safe). Skips redundant S-IR optimization when `pre_optimized`
/// is true and the function contains no inlineable direct calls!
pub fn compile_prepared_function(
    func: Function,
    callees: &dyn CalleeProvider,
    summaries: &HashMap<String, FunctionSummary>,
    is_internal: bool,
    is_address_taken: bool,
    pre_optimized: bool,
    cfg: OptConfig,
) -> Result<(EncodedFunction, ShapeKey, CacheKey, u32), CompileError> {
    let (lir_func, calls_inlined) = optimize_and_lower_prepared_function(
        func,
        callees,
        summaries,
        is_internal,
        is_address_taken,
        pre_optimized,
        cfg,
    )?;
    let shape_key = ShapeKey::compute(&lir_func);
    let cache_key = CacheKey::compute(&shape_key, &Default::default(), cfg.optimize);
    let machine = lower_to_x86_64(&lir_func);
    Ok((machine.encoded, shape_key, cache_key, calls_inlined))
}

/// Compile an entire set of crate bodies together using `kfrc-cfg`.
pub fn compile_crate(
    bodies: &[Body],
    internal_symbols: &HashSet<String>,
    address_taken: &HashSet<String>,
    cfg: OptConfig,
    cache: &mut CodeCache,
) -> Result<CrateCompileReport, CompileError> {
    let verify = should_verify();
    // 1. Build S-IR and lightweight Semantic Summaries for all functions in parallel-ready pass.
    let mut s_irs: HashMap<String, Function> = HashMap::default();
    let mut summaries: HashMap<String, FunctionSummary> = HashMap::default();
    for body in bodies {
        let f = build_function(body)?;
        if verify {
            verify_function(&f)?;
        }
        let sum = FunctionSummary::compute(&f);
        summaries.insert(body.symbol.clone(), sum);
        s_irs.insert(body.symbol.clone(), f);
    }

    crate::summary::compute_module_fnattrs(&s_irs, &mut summaries);

    let env = crate::PassEnv::get();
    if cfg.optimize {
        let mut ipcp_arg_touched = false;
        if !env.is_disabled("ipcp") {
            let st = crate::opt::module_opt::run_module_ipcp(
                &mut s_irs,
                internal_symbols,
                address_taken,
            );
            for sym in st.touched_funcs {
                if let Some(f) = s_irs.get(&sym) {
                    summaries.insert(sym, FunctionSummary::compute(f));
                    ipcp_arg_touched = true;
                }
            }
        }
        if !env.is_disabled("argfacts") {
            let st = crate::opt::module_opt::run_module_argfacts(
                &mut s_irs,
                internal_symbols,
                address_taken,
            );
            for sym in st.touched_funcs {
                if let Some(f) = s_irs.get(&sym) {
                    summaries.insert(sym, FunctionSummary::compute(f));
                    ipcp_arg_touched = true;
                }
            }
        }
        if ipcp_arg_touched {
            crate::summary::compute_module_fnattrs(&s_irs, &mut summaries);
        }
    }

    let provider = MapCalleeProvider {
        bodies: &s_irs,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
        incoming: None,
    };

    let mut report = CrateCompileReport::default();

    // 2. Optimize, layout-lower, deduplicate shapes, and encode each function.
    for body in bodies {
        let is_internal = internal_symbols.contains(&body.symbol);
        let is_addr_taken = address_taken.contains(&body.symbol);

        let mut func = s_irs[&body.symbol].clone();
        let oracle_cc = TrackedQueryOracle::new(&body.types, &summaries);
        func.calling_conv = select_calling_conv(&func, is_internal, is_addr_taken, &oracle_cc);
        let _ = oracle_cc.finish_deps();

        let (opt_func, opt_stats) = optimize_function(func, &provider, cfg);
        if verify {
            verify_function(&opt_func)?;
        }
        report.calls_inlined += opt_stats.forward.calls_inlined;

        let (mut lir_func, deps) =
            lower_sir_to_lir_tracked(SirFunction::new(opt_func), &summaries, cfg.optimize)?;

        if cfg.optimize && !env.is_disabled("fastpath") {
            let mut unsealed = lir_func.into_unsealed();
            if let Some(slow_fn) = crate::opt::module_opt::try_split_fastpath(&mut unsealed) {
                lir_func = LirFunction::try_seal(unsealed)?;
                let slow_lir = LirFunction::try_seal(slow_fn)?;
                let slow_machine = lower_to_x86_64(&slow_lir);
                report.total_text_bytes += slow_machine.encoded.bytes.len();
                report
                    .encoded
                    .insert(slow_lir.symbol.clone(), slow_machine.encoded);
            } else {
                lir_func = LirFunction::try_seal(unsealed)?;
            }
        }

        let shape_key = ShapeKey::compute(&lir_func);
        let cache_key = CacheKey::compute(&shape_key, &deps, cfg.optimize);

        // Check exact CacheKey first, then Layout-Shape polymorphism canonical body!
        let encoded = if let Some(hit) = cache.get(cache_key, &body.symbol) {
            report.cache_hits += 1;
            hit
        } else if let Some(canon_sym) = cache.find_shape_canonical(&shape_key).map(str::to_owned)
            && let Some(canon_code) = report.encoded.get(&canon_sym)
        {
            report.shape_deduplicated += 1;
            let mut aliased = canon_code.clone();
            aliased.symbol = body.symbol.clone();
            cache.insert(cache_key, shape_key, aliased.clone());
            aliased
        } else {
            let machine = lower_to_x86_64(&lir_func);
            cache.insert(cache_key, shape_key, machine.encoded.clone());
            machine.encoded
        };

        report.total_text_bytes += encoded.bytes.len();
        report.encoded.insert(body.symbol.clone(), encoded);
    }

    Ok(report)
}
