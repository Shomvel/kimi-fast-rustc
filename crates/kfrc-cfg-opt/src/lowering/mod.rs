//! Unique one-way lowering boundary: L1 [`SirFunction`] → L2 [`LirFunction`].
//!
//! Pipeline:
//! 1. `abi_lower::lower_abi_and_semantics`: lowers all S-IR-only opcodes (`MakeVariant`,
//!    `Discriminant`, `VariantPayload`, `Field`, `UpdateField`, `MakeAggregate`, slices,
//!    `BoundsCheck`, `HeapAlloc`, 3-arg `HeapFree`, `Assume`, `Escape`) directly against
//!    `&RecordedTypes` (zero `TrackedQueryOracle` / `RefCell<QueryDeps>` overhead).
//! 2. `legalize::legalize_i128`: legalizes 128-bit integer ops into 64-bit `(lo, hi)` pairs.
//! 3. `post_lir::run_post_lir`: 3-step L2 cleanup (`lir_cleanup` → `cleanup_layout_cfg` → `fsched`).
//! 4. `LirFunction::try_seal`: unconditional L-IR verification & sealing gate (L49).

pub mod abi_lower;
mod cached_field;
mod checked_tuple;
mod guarded_args;
mod result_layout;
pub mod post_lir;
mod sret_edge;
mod stored_guard;
mod range_pair;
mod range_table;
mod ordered_scan;
mod ordering_join;
mod scan_range;
mod loop_offset;
mod loop_step;
mod step_join;
mod pair_guard;
mod byte_scan;
mod cold_store;
mod select_guard;
mod stored_select;
mod peel_checked;
mod wide_return;

use kfrc_body::fx_hash::HashMap;
use kfrc_cfg_ir::ir::{Function, Opcode};
use kfrc_cfg_ir::summary::{FunctionSummary, QueryDeps, TrackedQueryOracle};
use kfrc_cfg_ir::verify::VerifyError;
use kfrc_cfg_ir::{LirFunction, PassEnv, SirFunction};

/// Primary production lowering entry: converts an L1 `SirFunction` into a verified,
/// sealed L2 `LirFunction` with zero `TrackedQueryOracle` allocation.
pub fn lower_sir_to_lir(sir: SirFunction) -> Result<LirFunction, VerifyError> {
    lower_sir_to_lir_with_config(sir, true)
}

/// Convert an L1 `SirFunction` into a verified, sealed L2 `LirFunction`, controlling
/// whether optional `fsched` (`sink_increments` + list scheduling) runs (`optimize = true`
/// at `-O1..3`, `false` at `-O0`). `sink_constants` always runs unconditionally.
pub fn lower_sir_to_lir_with_config(
    sir: SirFunction,
    optimize: bool,
) -> Result<LirFunction, VerifyError> {
    let mut data = sir.into_inner();
    lower_data_to_lir_in_place(&mut data, optimize);
    LirFunction::try_seal(data)
}

/// Single-function `CodeCache` adapter: records layout/summary queries into `QueryDeps`
/// before lowering and sealing into `LirFunction`.
pub fn lower_sir_to_lir_tracked(
    sir: SirFunction,
    summaries: &HashMap<String, FunctionSummary>,
    optimize: bool,
) -> Result<(LirFunction, QueryDeps), VerifyError> {
    let mut data = sir.into_inner();
    let deps = record_function_query_deps(&data, summaries);
    lower_data_to_lir_in_place(&mut data, optimize);
    let lir = LirFunction::try_seal(data)?;
    Ok((lir, deps))
}

/// Lower raw `Function` data in place to L-IR form without sealing (internal helper).
pub fn lower_data_to_lir_in_place(data: &mut Function, optimize: bool) {
    let env = PassEnv::get();
    if optimize && !env.is_disabled("cold_result") {
        result_layout::mark_err_returns(data);
    }
    if optimize && !env.is_disabled("sret_edge") {
        sret_edge::sink_result_lanes(data);
    }
    if optimize && !env.is_disabled("wide_return_copy") {
        wide_return::forward(data);
    }
    if optimize && !env.is_disabled("range_table") {
        range_table::fold(data);
    }
    abi_lower::lower_abi_and_semantics(data);
    // legalize_i128 already checks whether any 128-bit value is present.
    if !env.is_disabled("legalize") {
        let leg = crate::legalize::legalize_i128(data);
        if leg.ops_legalized > 0 {
            env.post_pass(data, "legalize");
        }
    }
    // Backend v3 M1: Tier 0 (`ColdGlue`) bypasses `fsched` list scheduling while still running
    // mandatory L-IR cleanup and passing `LirFunction::try_seal`.
    let run_post_opt = optimize && data.compile_tier != kfrc_cfg_ir::ir::CompileTier::Tier0Cold;
    post_lir::run_post_lir(data, run_post_opt);
}

/// Record layout/offset/callee-summary dependencies for single-function `CodeCache` invalidation.
fn record_function_query_deps(
    func: &Function,
    summaries: &HashMap<String, FunctionSummary>,
) -> QueryDeps {
    let oracle = TrackedQueryOracle::new(&func.types, summaries);
    let _ = oracle.size_align(func.return_ty);
    for &pty in &func.param_tys {
        let _ = oracle.size_align(pty);
    }
    for blk in &func.blocks {
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::MakeVariant => {
                    let ty = func.ty(v);
                    let _ = oracle.size_align(ty);
                    for f in 0..rec.b {
                        let _ = oracle.field_offset(ty, Some(rec.aux), f);
                    }
                }
                Opcode::Discriminant => {
                    let _ = oracle.size_align(func.ty(kfrc_cfg_ir::ir::ValueId(rec.a)));
                }
                Opcode::VariantPayload => {
                    let src_ty = func.ty(kfrc_cfg_ir::ir::ValueId(rec.a));
                    let _ = oracle.size_align(src_ty);
                    let _ = oracle.field_offset(src_ty, Some(rec.aux), rec.b);
                }
                Opcode::Field | Opcode::UpdateField => {
                    let src_ty = func.ty(kfrc_cfg_ir::ir::ValueId(rec.a));
                    let _ = oracle.size_align(src_ty);
                    let _ = oracle.field_offset(src_ty, None, rec.aux);
                }
                Opcode::MakeAggregate => {
                    let ty = func.ty(v);
                    let _ = oracle.size_align(ty);
                    for f in 0..rec.b {
                        let _ = oracle.field_offset(ty, None, f);
                    }
                }
                Opcode::Call => {
                    if let Some(c) = func.callees.get(rec.aux as usize) {
                        let _ = oracle.callee_summary(&c.symbol);
                    }
                }
                _ => {}
            }
        }
    }
    oracle.finish_deps()
}
