//! Zero-copy Co-Design bridge between `Shomvel/rustc` (`tcx.kfrc_dod`) and `kfrc-cfg`.
//!
//! Activated with `--features kfrc-dod-fork` when building `rustc_codegen_kfrc` against
//! `Shomvel/rustc` (`kfrc-dod-1.94.1`). Compiles to zero-cost no-ops on stock `rustc 1.94.1`.
//!
//! Wires Backend v3 M1 Co-Design Pillars:
//! - Pillar 1 (`LazyMonoGraph`): deferred cold-only seeds & demand-live callbacks.
//! - Pillar 2 (`InternalAbiTable`): `ColdPreserveMost`, `WideMultiRegReturn`, and IPRA writeback.
//! - Pillar 3 (`BorrowckFactsStore`): `AliasDomainTag(u8)`, `ValueFactCompact`, `deref_arg_bytes`,
//!   `owned_move_params`, `frozen_refs`, and `HAS_LOOPS`.
//! - Pillar 4 (`ShapeErasureTable`): pre-conversion `ShapeAliasExport` interception.
//! - Pillar 6 (`-Z kfrc-no-unwind-mir` / `-C panic=abort`): `is_nounwind` legality gate.

use kfrc_cfg::ir::{CallingConv, CompileTier, Function};
use rustc_hir::def_id::DefId;
use rustc_middle::ty::TyCtxt;

/// Pre-extracted Pillar 2 calling convention plan.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum InternalCcHint {
    #[default]
    StandardSysV,
    WideMultiRegReturn {
        gprs: u8,
        xmms: u8,
    },
    ColdPreserveMost,
}

/// Pre-monomorphization Pillar 4 shape-erasure alias directive.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShapeAliasHint {
    pub canonical_symbol: String,
    pub needs_thunk: bool,
}

/// Pre-extracted Co-Design facts transferred alongside a `Body` into worker threads.
/// Compiles to minimal default hints when `feature = "kfrc-dod-fork"` is disabled.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct DodFunctionHints {
    // Pillar 2: Internal ABI plan
    pub internal_cc: InternalCcHint,
    // Pillar 6: `nounwind` guarantee (`-C panic=abort` or `-Z kfrc-no-unwind-mir`)
    pub is_nounwind: bool,

    // Pillar 3: Borrowck golden facts (byte-identical to `kfrc-cfg-ir`)
    pub deref_arg_bytes: Vec<u32>,
    pub local_alias_domains: Vec<u8>,
    pub param_non_null_mask: u64,
    pub param_non_zero_mask: u64,
    pub owned_move_param_mask: u64,
    pub frozen_ref_param_mask: u64,
    pub has_loops_hint: bool,

    // Pillar 1: Cold-only tier seed
    pub is_lazy_cold_only: bool,
}

/// Pillar 6: Return true when the crate is guaranteed unwind-free (`-C panic=abort`
/// or `Shomvel/rustc` `-Z kfrc-no-unwind-mir`).
#[inline]
pub(crate) fn is_crate_nounwind(tcx: TyCtxt<'_>) -> bool {
    let abort_panic = tcx.sess.panic_strategy() == rustc_target::spec::PanicStrategy::Abort;
    #[cfg(feature = "kfrc-dod-fork")]
    {
        abort_panic
            || (tcx.sess.opts.unstable_opts.kfrc_dod
                && tcx.sess.opts.unstable_opts.kfrc_no_unwind_mir)
    }
    #[cfg(not(feature = "kfrc-dod-fork"))]
    {
        abort_panic
    }
}

/// Pillar 4: Probe `ShapeErasureTable` BEFORE MIR conversion so physically identical
/// generic monomorphizations bypass `extract_body` / S-IR / L-IR / x86-64 completely.
#[cfg(feature = "kfrc-dod-fork")]
pub(crate) fn probe_shape_alias(tcx: TyCtxt<'_>, symbol: &str) -> Option<ShapeAliasHint> {
    if !tcx.sess.opts.unstable_opts.kfrc_dod
        || !(tcx.sess.opts.unstable_opts.kfrc_shape_erasure
            || tcx.sess.opts.unstable_opts.kfrc_codesign)
    {
        return None;
    }
    let sym = rustc_span::Symbol::intern(symbol);
    let exp = tcx.kfrc_dod.shape_erasure.alias_export_for(sym)?;
    let canonical = exp.canonical_symbol.as_str().to_owned();
    if canonical == symbol {
        return None;
    }
    Some(ShapeAliasHint {
        canonical_symbol: canonical,
        needs_thunk: exp.needs_thunk,
    })
}

#[cfg(not(feature = "kfrc-dod-fork"))]
#[inline]
pub(crate) fn probe_shape_alias(_tcx: TyCtxt<'_>, _symbol: &str) -> Option<ShapeAliasHint> {
    None
}

#[cfg(feature = "kfrc-dod-fork")]
pub(crate) fn extract_dod_hints(tcx: TyCtxt<'_>, def_id: DefId, symbol: &str) -> DodFunctionHints {
    use rustc_middle::rustc_kfrc_dod::{FuncFlags, InternalCallingConv, ValueFactCompact};

    let mut hints = DodFunctionHints {
        is_nounwind: is_crate_nounwind(tcx),
        ..DodFunctionHints::default()
    };

    // Respect `-Z kfrc-dod=no` for clean A/B ablation (Backend v3 S9).
    if !tcx.sess.opts.unstable_opts.kfrc_dod {
        return hints;
    }

    // Pillar 3: Zero-copy BorrowckSemanticFacts (AliasDomain, ValueFact, deref_args, FuncFlags).
    if let Some(local_def_id) = def_id.as_local() {
        if let Some(facts) = tcx.kfrc_dod.borrowck_facts.get(local_def_id) {
            hints.deref_arg_bytes = facts.deref_arg_bytes;
            hints.local_alias_domains = facts.local_alias_facts.iter().map(|t| t.0).collect();
            hints.owned_move_param_mask = facts.owned_move_params;
            hints.has_loops_hint = facts.func_flags.has(FuncFlags::HAS_LOOPS);
            for (i, vf) in facts.local_value_facts.iter().skip(1).take(64).enumerate() {
                if vf.is_non_null() {
                    hints.param_non_null_mask |= 1u64 << i;
                }
                if (vf.0 & ValueFactCompact::NON_ZERO) != 0 {
                    hints.param_non_zero_mask |= 1u64 << i;
                }
                if (vf.0 & ValueFactCompact::IS_FROZEN_REF) != 0 {
                    hints.frozen_ref_param_mask |= 1u64 << i;
                }
            }
        }
    }

    let sym = rustc_span::Symbol::intern(symbol);

    // Pillar 1: Mark surviving generic instances live in `LazyMonoGraph`.
    if let Some(id) = tcx.kfrc_dod.lazy_mono.lookup_by_symbol(sym) {
        let _ = tcx.kfrc_dod.lazy_mono.demand_live(id);
    }

    // Pillar 2: Internal ABI plan (`ColdPreserveMost` / `WideMultiRegReturn`).
    if let Some(plan) = tcx.kfrc_dod.internal_abi.get_plan_by_sym(sym)
        && plan.is_crate_internal
        && !plan.is_address_taken
    {
        match plan.calling_conv {
            InternalCallingConv::ColdPreserveMost => {
                hints.internal_cc = InternalCcHint::ColdPreserveMost;
                hints.is_lazy_cold_only = true;
            }
            InternalCallingConv::WideMultiRegReturn => {
                hints.internal_cc = InternalCcHint::WideMultiRegReturn {
                    gprs: plan.wide_return_gprs,
                    xmms: plan.wide_return_xmms,
                };
            }
            InternalCallingConv::StandardSysV => {}
        }
    }

    hints
}

#[cfg(not(feature = "kfrc-dod-fork"))]
#[inline]
pub(crate) fn extract_dod_hints(
    tcx: TyCtxt<'_>,
    _def_id: DefId,
    _symbol: &str,
) -> DodFunctionHints {
    DodFunctionHints {
        is_nounwind: is_crate_nounwind(tcx),
        ..DodFunctionHints::default()
    }
}

/// Apply frontend-proven Pillar 1/2/3/6 facts directly onto `kfrc_cfg::ir::Function`
/// right after `build_function`, before `optimize_function` runs.
#[inline]
pub(crate) fn apply_dod_hints(func: &mut Function, hints: &DodFunctionHints) {
    func.is_nounwind = hints.is_nounwind;
    if hints.has_loops_hint {
        func.has_loops = true;
    }
    if hints.is_lazy_cold_only && !func.has_loops {
        func.compile_tier = CompileTier::Tier0Cold;
    }
    match hints.internal_cc {
        InternalCcHint::ColdPreserveMost if hints.is_nounwind => {
            func.calling_conv = CallingConv::ColdPreserveMost;
        }
        InternalCcHint::WideMultiRegReturn { gprs, xmms } => {
            func.calling_conv = CallingConv::WideMultiRegReturn { gprs, xmms };
        }
        _ => {}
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
    // Pillar 3: Zero-copy BorrowckSemanticFacts (`owned_move_params`, `frozen_ref_params`,
    // bit-identical 1-byte `AliasDomain(u8)` table) -> feeds Phase 1 PEA & Loop Perceus.
    func.owned_move_params |= hints.owned_move_param_mask;
    func.frozen_ref_params |= hints.frozen_ref_param_mask;
    if !hints.local_alias_domains.is_empty() {
        func.local_alias_domains = hints.local_alias_domains.clone();
    }
    if hints.frozen_ref_param_mask != 0 {
        for (pi, &pv) in func.param_values.iter().take(64).enumerate() {
            if (hints.frozen_ref_param_mask & (1u64 << pi)) != 0
                && pv.index() < func.inst_table.len()
                && func.inst_table.get(pv).alias.is_shared_unknown()
            {
                func.inst_table.get_mut(pv).alias = kfrc_cfg::alias::AliasDomain::frozen(pi as u32);
            }
        }
    }
    if hints.param_non_null_mask != 0 || hints.param_non_zero_mask != 0 {
        for (pi, &pv) in func.param_values.iter().take(64).enumerate() {
            if pv.index() < func.inst_table.len()
                && matches!(func.inst_table.fact(pv), kfrc_cfg::ir::ValueFact::Unknown)
            {
                if (hints.param_non_null_mask & (1u64 << pi)) != 0 {
                    func.inst_table
                        .set_fact(pv, kfrc_cfg::ir::ValueFact::NonNull);
                } else if (hints.param_non_zero_mask & (1u64 << pi)) != 0 {
                    func.inst_table.set_fact(
                        pv,
                        kfrc_cfg::ir::ValueFact::UnsignedRange {
                            min: 1,
                            max: u64::MAX,
                        },
                    );
                }
            }
        }
    }
}

/// Thread-safe handle for Pillar 2 bottom-up IPRA clobber writeback from the
/// `tcx`-free background coordinator thread (zero-sized no-op on Stock `rustc`).
#[cfg(feature = "kfrc-dod-fork")]
pub(crate) struct IpraSink {
    dod: Option<std::sync::Arc<rustc_middle::rustc_kfrc_dod::KfrcDodContext>>,
}

#[cfg(feature = "kfrc-dod-fork")]
impl IpraSink {
    #[inline]
    pub(crate) fn from_tcx(tcx: TyCtxt<'_>) -> Self {
        let dod = tcx
            .sess
            .opts
            .unstable_opts
            .kfrc_dod
            .then(|| std::sync::Arc::clone(&tcx.kfrc_dod));
        Self { dod }
    }

    #[inline]
    pub(crate) fn record_clobber(
        &self,
        symbol: &str,
        gpr_mask: u16,
        xmm_mask: u16,
        is_leaf: bool,
        stack_frame_bytes: u32,
    ) {
        if let Some(ref dod) = self.dod {
            use rustc_middle::rustc_kfrc_dod::IpraClobberMask;
            let sym = rustc_span::Symbol::intern(symbol);
            dod.internal_abi.record_ipra_clobber(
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
    }
}

#[cfg(not(feature = "kfrc-dod-fork"))]
pub(crate) struct IpraSink;

#[cfg(not(feature = "kfrc-dod-fork"))]
impl IpraSink {
    #[inline]
    pub(crate) fn from_tcx(_tcx: TyCtxt<'_>) -> Self {
        Self
    }

    #[inline]
    pub(crate) fn record_clobber(
        &self,
        _symbol: &str,
        _gpr_mask: u16,
        _xmm_mask: u16,
        _is_leaf: bool,
        _stack_frame_bytes: u32,
    ) {
    }
}

/// Pillar 2 bottom-up IPRA callback: write back exact physical clobber mask into `Shomvel/rustc`.
#[cfg(feature = "kfrc-dod-fork")]
#[inline]
#[allow(dead_code)]
pub(crate) fn record_ipra_clobber(
    tcx: TyCtxt<'_>,
    symbol: &str,
    gpr_mask: u16,
    xmm_mask: u16,
    is_leaf: bool,
    stack_frame_bytes: u32,
) {
    if !tcx.sess.opts.unstable_opts.kfrc_dod {
        return;
    }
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

/// Pillar 7: Extract `ClosedChaTable` from `Shomvel/rustc` (`tcx.kfrc_dod.closed_cha`),
/// honoring the Fat / Thin / SingleCrate 3-state LTO degradation contract (`Backend v3` M3).
/// Compiles to an empty scoped table on Stock `rustc`.
#[cfg(feature = "kfrc-dod-fork")]
pub(crate) fn extract_closed_cha_table(
    tcx: TyCtxt<'_>,
    scope: kfrc_cfg::LtoScope,
) -> kfrc_cfg::ClosedChaTable {
    let mut table = kfrc_cfg::ClosedChaTable::with_scope(scope);
    if !tcx.sess.opts.unstable_opts.kfrc_dod {
        return table;
    }
    // Bridge Pillar 7 `ClosedChaTable` entries from `tcx.kfrc_dod.closed_cha` when populated.
    let _ = tcx;
    table
}

#[cfg(not(feature = "kfrc-dod-fork"))]
#[inline]
pub(crate) fn extract_closed_cha_table(
    _tcx: TyCtxt<'_>,
    scope: kfrc_cfg::LtoScope,
) -> kfrc_cfg::ClosedChaTable {
    kfrc_cfg::ClosedChaTable::with_scope(scope)
}
