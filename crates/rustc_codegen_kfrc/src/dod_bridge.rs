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

use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::ir::{CallingConv, CompileTier, Function};
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, TyCtxt, TypingEnv};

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
    /// True when the function uses a hidden `sret` pointer at `func.param_values[0]`.
    pub has_sret: bool,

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
    // Pillar 5: Structured slice/loop hints (`SemanticOpsStore`)
    pub semantic_loops: Vec<kfrc_body::SemanticLoopHint>,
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

/// Extract Pillar 3 borrow/ownership/freeze facts directly from monomorphized MIR + `tcx`.
/// Runs on BOTH stock `rustc 1.94.1` AND cross-crate monomorphizations under `Shomvel/rustc`
/// (where `def_id.as_local()` is `None` so `borrowck_facts` is not populated).
fn populate_mir_borrow_facts<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    hints: &mut DodFunctionHints,
) {
    let mir = tcx.instance_mir(instance.def);
    let typing_env = TypingEnv::fully_monomorphized();

    if !hints.has_loops_hint {
        for (bb_idx, bb_data) in mir.basic_blocks.iter_enumerated() {
            if bb_data
                .terminator()
                .successors()
                .any(|succ| succ.as_usize() <= bb_idx.as_usize())
            {
                hints.has_loops_hint = true;
                break;
            }
        }
    }

    let Ok(def_args) = crate::abi::definition_args(tcx, instance, mir) else {
        return;
    };
    let fill_local_domains = hints.local_alias_domains.is_empty();
    if fill_local_domains {
        hints
            .local_alias_domains
            .resize(1 + def_args.parts.len(), AliasDomain::NONE.0);
    }
    if hints.deref_arg_bytes.len() < def_args.parts.len() {
        hints.deref_arg_bytes.resize(def_args.parts.len(), 0);
    }

    let mut next_unique = 0u32;
    let mut next_frozen = 0u32;
    for (arg_i, part) in def_args.parts.iter().take(64).enumerate() {
        let ty = part.ty;
        let bit = 1u64 << arg_i;
        match *ty.kind() {
            ty::Ref(_, inner, mir::Mutability::Not) => {
                hints.param_non_null_mask |= bit;
                if inner.is_freeze(tcx, typing_env) {
                    hints.frozen_ref_param_mask |= bit;
                    if fill_local_domains {
                        hints.local_alias_domains[arg_i + 1] = AliasDomain::frozen(next_frozen).0;
                        next_frozen = next_frozen.saturating_add(1);
                    }
                } else if fill_local_domains {
                    hints.local_alias_domains[arg_i + 1] = AliasDomain::SHARED_UNKNOWN.0;
                }
                if inner.is_sized(tcx, typing_env)
                    && let Ok(layout) = tcx.layout_of(typing_env.as_query_input(inner))
                {
                    let bytes = layout.size.bytes().min(u64::from(u32::MAX)) as u32;
                    if bytes > hints.deref_arg_bytes[arg_i] {
                        hints.deref_arg_bytes[arg_i] = bytes;
                    }
                }
            }
            ty::Ref(_, inner, mir::Mutability::Mut) => {
                hints.param_non_null_mask |= bit;
                if fill_local_domains {
                    if inner.is_unpin(tcx, typing_env) {
                        hints.local_alias_domains[arg_i + 1] = AliasDomain::unique(next_unique).0;
                        next_unique = next_unique.saturating_add(1);
                    } else {
                        hints.local_alias_domains[arg_i + 1] = AliasDomain::SHARED_UNKNOWN.0;
                    }
                }
                if inner.is_sized(tcx, typing_env)
                    && let Ok(layout) = tcx.layout_of(typing_env.as_query_input(inner))
                {
                    let bytes = layout.size.bytes().min(u64::from(u32::MAX)) as u32;
                    if bytes > hints.deref_arg_bytes[arg_i] {
                        hints.deref_arg_bytes[arg_i] = bytes;
                    }
                }
            }
            ty::RawPtr(_, _) => {
                if fill_local_domains {
                    hints.local_alias_domains[arg_i + 1] = AliasDomain::SHARED_UNKNOWN.0;
                }
            }
            _ => {
                if let Some(inner) = ty.boxed_ty()
                    && inner.is_sized(tcx, typing_env)
                    && let Ok(layout) = tcx.layout_of(typing_env.as_query_input(inner))
                    && layout.size.bytes() > 0
                {
                    hints.param_non_null_mask |= bit;
                    let bytes = layout.size.bytes().min(u64::from(u32::MAX)) as u32;
                    if bytes > hints.deref_arg_bytes[arg_i] {
                        hints.deref_arg_bytes[arg_i] = bytes;
                    }
                    let is_global_alloc = match ty.kind() {
                        ty::Adt(_, fargs) => {
                            fargs.len() < 2
                                || crate::type_identity::name(tcx, fargs.type_at(1))
                                    == "alloc::alloc::Global"
                        }
                        _ => true,
                    };
                    if is_global_alloc && inner.is_unpin(tcx, typing_env) {
                        hints.owned_move_param_mask |= bit;
                        if fill_local_domains {
                            hints.local_alias_domains[arg_i + 1] =
                                AliasDomain::unique(next_unique).0;
                            next_unique = next_unique.saturating_add(1);
                        }
                    } else if fill_local_domains {
                        hints.local_alias_domains[arg_i + 1] = AliasDomain::SHARED_UNKNOWN.0;
                    }
                }
            }
        }
    }
}

#[cfg(feature = "kfrc-dod-fork")]
pub(crate) fn extract_dod_hints<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    symbol: &str,
    has_sret: bool,
) -> DodFunctionHints {
    use rustc_middle::rustc_kfrc_dod::{FuncFlags, InternalCallingConv, ValueFactCompact};

    let mut hints = DodFunctionHints {
        is_nounwind: is_crate_nounwind(tcx),
        has_sret,
        ..DodFunctionHints::default()
    };

    // Respect `-Z kfrc-dod=no` for clean A/B ablation (Backend v3 S9).
    if !tcx.sess.opts.unstable_opts.kfrc_dod {
        populate_mir_borrow_facts(tcx, instance, &mut hints);
        return hints;
    }

    let def_id = instance.def_id();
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
    // Enrich cross-crate / monomorphized generic instances with exact `tcx` freeze/Box facts.
    populate_mir_borrow_facts(tcx, instance, &mut hints);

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
pub(crate) fn extract_dod_hints<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    _symbol: &str,
    has_sret: bool,
) -> DodFunctionHints {
    let mut hints = DodFunctionHints {
        is_nounwind: is_crate_nounwind(tcx),
        has_sret,
        ..DodFunctionHints::default()
    };
    populate_mir_borrow_facts(tcx, instance, &mut hints);
    hints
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
    let sret_off = usize::from(hints.has_sret);
    if !hints.deref_arg_bytes.is_empty() {
        let needed = hints.deref_arg_bytes.len() + sret_off;
        if func.deref_args.len() < needed {
            func.deref_args.resize(needed, 0);
        }
        for (i, &src) in hints.deref_arg_bytes.iter().enumerate() {
            let dst = &mut func.deref_args[i + sret_off];
            if src > *dst {
                *dst = src;
            }
        }
    }
    // Pillar 3: Zero-copy BorrowckSemanticFacts (`owned_move_params`, `frozen_ref_params`,
    // bit-identical 1-byte `AliasDomain(u8)` table) -> feeds Phase 1 PEA & Loop Perceus.
    let shift_mask = |m: u64| if sret_off == 0 { m } else { m << 1 };
    func.owned_move_params |= shift_mask(hints.owned_move_param_mask);
    func.frozen_ref_params |= shift_mask(hints.frozen_ref_param_mask);
    if !hints.local_alias_domains.is_empty() {
        func.local_alias_domains = hints.local_alias_domains.clone();
    }
    if !hints.semantic_loops.is_empty() {
        func.semantic_loops = hints.semantic_loops.clone();
    }
    func.propagate_param_alias_domains();
    let non_null_mask = shift_mask(hints.param_non_null_mask);
    let non_zero_mask = shift_mask(hints.param_non_zero_mask);
    if non_null_mask != 0 || non_zero_mask != 0 {
        for (pi, &pv) in func.param_values.iter().take(64).enumerate() {
            if pv.index() < func.inst_table.len()
                && matches!(func.inst_table.fact(pv), kfrc_cfg::ir::ValueFact::Unknown)
            {
                if (non_null_mask & (1u64 << pi)) != 0 {
                    func.inst_table
                        .set_fact(pv, kfrc_cfg::ir::ValueFact::NonNull);
                } else if (non_zero_mask & (1u64 << pi)) != 0 {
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
