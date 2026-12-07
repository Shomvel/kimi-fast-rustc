//! Zero-copy Co-Design bridge between `Shomvel/rustc` (`tcx.kfrc_dod`) and `kfrc-cfg`.
//!
//! Activated with `--features kfrc-dod-fork` when building `rustc_codegen_kfrc` against
//! `Shomvel/rustc` (`kfrc-dod-1.94.1`). Compiles to zero-cost no-ops on stock `rustc 1.94.1`.

use kfrc_cfg::ir::Function;
use rustc_hir::def_id::DefId;
use rustc_middle::ty::TyCtxt;

/// Pre-extracted Co-Design facts transferred alongside a `Body` into worker threads.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct DodFunctionHints {
    pub deref_arg_bytes: Vec<u32>,
    pub param_non_null_mask: u64,
    pub param_non_zero_mask: u64,
    pub is_cold_preserve_most: bool,
    pub is_wide_return_no_sret: bool,
    pub proven_in_bounds_count: u32,
    pub has_loops_hint: bool,
}

#[cfg(feature = "kfrc-dod-fork")]
pub(crate) fn extract_dod_hints(tcx: TyCtxt<'_>, def_id: DefId, symbol: &str) -> DodFunctionHints {
    use rustc_middle::rustc_kfrc_dod::{FuncFlags, InternalCallingConv, ValueFactCompact};

    let mut hints = DodFunctionHints::default();

    // Pillar 3: Zero-copy BorrowckSemanticFacts (AliasDomain, ValueFact, deref_args, FuncFlags).
    if let Some(local_def_id) = def_id.as_local() {
        if let Some(facts) = tcx.kfrc_dod.borrowck_facts.get(local_def_id) {
            hints.deref_arg_bytes = facts.deref_arg_bytes;
            hints.has_loops_hint = facts.func_flags.has(FuncFlags::HAS_LOOPS);
            for (i, vf) in facts.local_value_facts.iter().skip(1).take(64).enumerate() {
                if vf.is_non_null() {
                    hints.param_non_null_mask |= 1u64 << i;
                }
                if (vf.0 & ValueFactCompact::NON_ZERO) != 0 {
                    hints.param_non_zero_mask |= 1u64 << i;
                }
            }
        }
        // Pillar 5: ProvenInBounds & structured slice/iterator loop witnesses.
        if let Some(sem) = tcx.kfrc_dod.semantic_ops.get(local_def_id) {
            hints.proven_in_bounds_count = sem.proven_in_bounds.len() as u32;
        }
    }

    // Pillar 2: Internal ABI plan (`WideMultiRegReturn`, `ColdPreserveMost`).
    let sym = rustc_span::Symbol::intern(symbol);
    if let Some(plan) = tcx.kfrc_dod.internal_abi.get_plan_by_sym(sym) {
        hints.is_cold_preserve_most = plan.calling_conv == InternalCallingConv::ColdPreserveMost;
        hints.is_wide_return_no_sret =
            plan.calling_conv == InternalCallingConv::WideMultiRegReturn && plan.eliminates_sret;
    }

    hints
}

#[cfg(not(feature = "kfrc-dod-fork"))]
#[inline]
pub(crate) fn extract_dod_hints(
    _tcx: TyCtxt<'_>,
    _def_id: DefId,
    _symbol: &str,
) -> DodFunctionHints {
    DodFunctionHints::default()
}

/// Apply frontend-proven Pillar 3 & Pillar 5 facts directly onto `kfrc_cfg::ir::Function`
/// right after `build_function`, before `optimize_function` runs.
#[inline]
pub(crate) fn apply_dod_hints(func: &mut Function, hints: &DodFunctionHints) {
    if hints.has_loops_hint {
        func.has_loops = true;
    }
    if !hints.deref_arg_bytes.is_empty() {
        if func.deref_args.len() < hints.deref_arg_bytes.len() {
            func.deref_args.resize(hints.deref_arg_bytes.len(), 0);
        }
        for (dst, &src) in func.deref_args.iter_mut().zip(hints.deref_arg_bytes.iter()) {
            if src > *dst {
                *dst = src;
            }
        }
    }
    if hints.param_non_null_mask != 0 || hints.param_non_zero_mask != 0 {
        for (pi, &pv) in func.param_values.iter().take(64).enumerate() {
            let idx = pv.index();
            if idx < func.facts.len() && matches!(func.facts[idx], kfrc_cfg::ir::ValueFact::Unknown)
            {
                if (hints.param_non_null_mask & (1u64 << pi)) != 0 {
                    func.facts[idx] = kfrc_cfg::ir::ValueFact::NonNull;
                } else if (hints.param_non_zero_mask & (1u64 << pi)) != 0 {
                    func.facts[idx] = kfrc_cfg::ir::ValueFact::UnsignedRange {
                        min: 1,
                        max: u64::MAX,
                    };
                }
            }
        }
    }
}

/// Pillar 2 bottom-up IPRA callback: write back exact physical clobber mask into `Shomvel/rustc`.
#[cfg(feature = "kfrc-dod-fork")]
#[inline]
pub(crate) fn record_ipra_clobber(
    tcx: TyCtxt<'_>,
    symbol: &str,
    gpr_mask: u16,
    xmm_mask: u16,
    is_leaf: bool,
    stack_frame_bytes: u32,
) {
    use rustc_middle::rustc_kfrc_dod::IpraClobberMask;
    let sym = rustc_span::Symbol::intern(symbol);
    tcx.kfrc_dod.internal_abi.record_ipra_clobber(
        sym,
        IpraClobberMask {
            gpr_mask,
            xmm_mask,
            clobbers_flags: true,
            is_leaf,
            stack_frame_bytes,
        },
    );
}

#[cfg(not(feature = "kfrc-dod-fork"))]
#[inline]
#[allow(dead_code)]
pub(crate) fn record_ipra_clobber(
    _tcx: TyCtxt<'_>,
    _symbol: &str,
    _gpr_mask: u16,
    _xmm_mask: u16,
    _is_leaf: bool,
    _stack_frame_bytes: u32,
) {
}
