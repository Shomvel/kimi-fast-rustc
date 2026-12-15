//! `policy::InlinePolicy` — 3-stage disciplined inlining policy (`middle-end-reducers.md` §4):
//!
//! - **Stage A (Hard Safety Guardrails)**: strict ordered safety checks that NO numeric score
//!   or attribute can override:
//!   1. `TargetFeatureSet` subset boundary (strictly BEFORE `#[inline(always)]`!)
//!   2. Explicit `#[inline(never)]` / `#[cold]` / `cold_preserve_most` / `protect_exported_sole_wrappers`
//!   3. Direct & mutual recursion depth bound (`MAX_INLINE_DEPTH`)
//!   4. ABI / signature match (`!c_variadic`, exact argument arity) — before mutating `out`!
//!   5. Stack frame bytes (`<= 4096B`) & live `AliasDomain` slots (`<= 56`, with tiny `always_inline` exemption)
//!   6. `InlineAsm` non-numeric local label protection (exported/address-taken: forbidden even once;
//!      internal sole-call-site: at most once at depth 0)
//!   7. Cross-crate `Local` `DataObject` `unnamed_address` identity guard (before mutating `out`!)
//!   8. Forced SIMD helper override (`caller_has_target_feature && always_inline`, ONLY after #1–#7 pass)
//! - **Stage B (Hot-Priority Prescan)**: O(N) callsite priority reservation so hot loops never
//!   starve behind early ordinary calls; cold sites only allow zero-growth micro-callees (`<= 4`).
//! - **Stage C (Continuous Projected-Size Cost Model)**:
//!   `projected_insts = input_live_insts.saturating_add_signed(net_added_so_far)` eliminates the
//!   RPO prefix blind-spot; smooth quadratic `l1i_penalty(projected_insts)` above 300 guards the
//!   Zen 4 32 KB L1I cache without hard cliff thresholds.

use kfrc_body::DataBinding;
use kfrc_body::fx_hash::HashMap;
use kfrc_cfg_ir::PassEnv;
use kfrc_cfg_ir::ir::{DomTree, Function, Opcode, SlotId, ValueFact, ValueId};
use kfrc_cfg_ir::summary::{FunctionSummary, LoopProfile};

use crate::forward::CalleeProvider;

/// Maximum recursive inlining depth (direct + nested tiny-leaf inlining).
pub const MAX_INLINE_DEPTH: u8 = 2;
/// Maximum combined live stack-slot bytes allowed after inlining.
/// Cross-block call-aware stack coloring + compact slot packing reuse disjoint frames cleanly.
pub const MAX_INLINED_FRAME_BYTES: u32 = 8192;
/// Maximum combined live stack slots allowed after inlining (`AliasDomain::local` overflows safely past 63).
pub const MAX_INLINED_LIVE_SLOTS: usize = 160;
/// Exemption thresholds for tiny `#[inline(always)]` helpers (e.g. `_mm_*` / `_mm256_*` / `_mm512_*` wrappers).
pub const TINY_ALWAYS_INLINE_MAX_SLOTS: u16 = 4;
pub const TINY_ALWAYS_INLINE_MAX_SLOT_BYTES: u32 = 256;

/// Smooth quadratic L1I pressure multiplier (`middle-end-reducers.md` §4.3).
///
/// - `projected_insts <= 300` => `1.0` (no penalty)
/// - `projected_insts > 300` => smooth quadratic ramp protecting Zen 4 32 KB L1I.
#[inline]
pub fn l1i_penalty(projected_insts: usize) -> f64 {
    if projected_insts <= 300 {
        1.0
    } else {
        let excess = (projected_insts - 300) as f64 / 300.0;
        1.0 + 1.5 * excess * excess
    }
}

/// Compute `projected_insts = input_live_insts + net_added_so_far` safely without underflow.
#[inline]
pub fn projected_insts(input_live_insts: usize, net_added_so_far: i32) -> usize {
    input_live_insts.saturating_add_signed(net_added_so_far as isize)
}

/// Count real live instructions in `func` (excluding dead, `Copy`, `BlockParam`, `Assume`, `Escape`).
pub fn count_real_live_insts(func: &Function) -> usize {
    let mut n = 0usize;
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if !rec.is_dead() && is_counted_inst(rec.op) {
                n += 1;
            }
        }
    }
    n
}

/// Whether `op` counts toward real code-size accounting (`projected_insts`).
#[inline]
pub fn is_counted_inst(op: Opcode) -> bool {
    !matches!(
        op,
        Opcode::Copy
            | Opcode::BlockParam
            | Opcode::Assume
            | Opcode::Escape
            | Opcode::StorageLive
            | Opcode::StorageDead
    )
}

/// Compute `(live_slot_count, live_slot_bytes)` excluding retired slots (L48: live addressable ZSTs count).
pub fn live_slot_stats(func: &Function) -> (usize, u32) {
    let mut count = 0usize;
    let mut bytes = 0u32;
    for (si, slot) in func.slots.iter().enumerate() {
        if !func.is_slot_retired(SlotId(si as u32)) {
            count += 1;
            bytes = bytes.saturating_add(slot.size);
        }
    }
    (count, bytes)
}

/// Explicit reason a callsite was rejected by `InlinePolicy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineRejectReason {
    IncompatibleTargetFeatures,
    ExplicitNoInlineOrCold,
    RecursionOrDepthLimit,
    AbiOrArityMismatch,
    FrameOrSlotBudgetExceeded,
    ExportedNamedAsmLabel,
    DuplicateNamedAsmLabel,
    AddressSensitiveLocalData,
    ColdSlowpathBarrier,
    LoopProfileDisallowed,
    RepeatCapExceeded,
    CallerHardCapExceeded,
    CostExceedsBenefit,
    CallerBudgetExhausted,
}

/// Decision returned by `InlinePolicy::evaluate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineDecision {
    Inline {
        is_free: bool,
        is_sole: bool,
        is_tf_always_inline: bool,
        net_growth: u32,
        effective_cost: u32,
        effective_benefit: u32,
    },
    Reject(InlineRejectReason),
}

impl InlineDecision {
    #[inline]
    pub fn should_inline(self) -> bool {
        matches!(self, Self::Inline { .. })
    }
}

/// Callsite context passed into `InlinePolicy::evaluate`.
pub struct InlineSiteContext<'a> {
    pub caller: &'a Function,
    pub callee_sym: &'a str,
    pub callee_fn: &'a Function,
    pub summary: &'a FunctionSummary,
    pub args: &'a [ValueId],
    pub arg_const_mask: u8,
    pub arg_slot_mask: u8,
    pub arg_fn_mask: u8,
    pub in_loop: bool,
    pub in_cold: bool,
    pub in_rare_arm: bool,
    pub caller_has_wide_switch: bool,
    pub inline_depth: u8,
    pub repeat_count: u32,
    pub projected_insts: usize,
    pub hot_growth_used: u32,
    pub ord_growth_used: u32,
    /// Reserved growth for higher priority sites still ahead in this traversal.
    pub reserved_growth: u32,
    pub pruned_residual_preview: Option<(u32, u32)>,
}

/// A fixed-size mutable slice of caller scratch can expose both the
/// producer's stores and the returned slice metadata. This only prices the
/// opportunity; ordinary forwarding and DSE must still prove each removal.
fn scratch_slice_credit(ctx: &InlineSiteContext<'_>) -> u32 {
    use kfrc_body::{Mutability, TypeShape};
    use kfrc_cfg_ir::pointer::{scalar_const_u64, trace_slot_offset};

    let f = ctx.caller;
    let callee = ctx.callee_fn;
    let mutable_slice = |f: &Function, ty| {
        matches!(f.types.shape(ty), TypeShape::Reference { mutability: Mutability::Mut, pointee }
            if matches!(f.types.shape(*pointee), TypeShape::Slice { .. }))
    };
    if !mutable_slice(callee, callee.return_ty) || !ctx.args.iter().any(|&v| {
        let r = f.inst(v);
        r.op == Opcode::MakeSlice && mutable_slice(f, f.ty(v))
            && scalar_const_u64(f, ValueId(r.b)).is_some_and(|len| len > 0)
            && trace_slot_offset(f, ValueId(r.a)).is_some_and(|(s, _)| {
                let slot = &f.slots[s.index()];
                !slot.is_indirect_ret && slot.size <= 16
            })
    }) {
        return 0;
    }
    callee.blocks.iter().flat_map(|b| &b.insts).filter(|&&v| {
        let r = callee.inst(v);
        !r.is_dead() && r.op == Opcode::Store
    }).take(12).count() as u32
}

/// Updating a cursor in a small local stack object
/// exposes the caller's stores to scalar replacement. In particular a
/// decoder may return after consuming one unit; its other arms do not
/// all run. Keep the normal text growth and repetition budgets.
fn local_cursor(ctx: &InlineSiteContext<'_>) -> bool {
    use kfrc_body::{Mutability, TypeShape};
    use kfrc_cfg_ir::pointer::trace_slot_offset;

    let s = ctx.summary;
    if ctx.in_loop || ctx.in_cold || ctx.in_rare_arm || ctx.repeat_count != 0
        || ctx.projected_insts > 512 || ctx.arg_slot_mask != 1 || ctx.args.len() != 1
        || s.calls_external || s.has_loops || s.no_write || s.slot_count != 0
        || s.live_insts > 80 || s.emitted_hot > 64 || s.residual_cold_cost != 0
        || s.sret_bytes != 0 || s.param_sroa_discount[0] < 8
    {
        return false;
    }
    let callee = ctx.callee_fn;
    if !matches!(callee.types.shape(callee.ty(callee.param_values[0])),
        TypeShape::Reference { mutability: Mutability::Mut, .. })
    {
        return false;
    }
    let Some((slot, 0)) = trace_slot_offset(ctx.caller, ctx.args[0]) else { return false };
    let local = &ctx.caller.slots[slot.index()];
    !local.is_indirect_ret && local.size <= 16
}

/// A short wrapper can finish constructing a by-value argument in
/// the frame of the loop that consumes it. Require a single private use,
/// an already forwarded return place, and the actual entry copy. This
/// only admits the site: normal slot promotion must prove any elision.
fn consuming_wrapper(ctx: &InlineSiteContext<'_>) -> bool {
    use kfrc_body::TypeShape;
    let s = ctx.summary;
    if !s.has_loops
        || s.is_self_recursive
        || ctx.in_loop
        || ctx.in_rare_arm
        || ctx.in_cold
        || ctx.repeat_count != 0
        || ctx.inline_depth != 0
        || ctx.caller_has_wide_switch
        || ctx.projected_insts > 48
        || s.live_insts > 320
        || s.block_count > 64
        || s.slot_count > 48
        || s.slot_bytes > 2048
        || !(16..=64).contains(&s.sret_bytes)
        || ctx.arg_slot_mask != 2
    {
        return false;
    }
    let f = ctx.caller;
    let g = ctx.callee_fn;
    let (&[ret, arg], &[_, input]) = (ctx.args, g.param_values.as_slice()) else {
        return false;
    };
    if f.param_values.first() != Some(&ret)
        || f.ty(ret) != f.return_ty
        || !matches!(f.types.shape(f.return_ty), TypeShape::PlaceAddress { .. })
        || g.param_tys.first() != Some(&g.return_ty)
        || !matches!(g.types.shape(g.return_ty), TypeShape::PlaceAddress { .. })
        || !matches!(g.types.shape(g.ty(input)), TypeShape::PlaceAddress { .. })
    {
        return false;
    }
    let addr = f.inst(arg);
    if addr.op != Opcode::SlotAddr {
        return false;
    }
    let slot = &f.slots[addr.aux as usize];
    if slot.is_indirect_ret || !(16..=64).contains(&slot.size) {
        return false;
    }
    let Some(entry) = g.blocks.first() else {
        return false;
    };
    entry.insts.iter().any(|&v| {
        let r = g.inst(v);
        if r.op != Opcode::CopyBytes || r.is_dead() || r.aux != 1 {
            return false;
        }
        let &[dst, src, count] = g.extra_slice(r.a, r.b) else {
            return false;
        };
        src == input.0
            && g.inst(ValueId(dst)).op == Opcode::SlotAddr
            && kfrc_cfg_ir::pointer::scalar_const_u64(g, ValueId(count))
                == Some(u64::from(slot.size))
    })
}

/// Shape accepted by the nested inliner, before checking the actual call's ABI
/// and other hard guardrails.
pub(crate) fn tiny_nested_leaf(s: &FunctionSummary, always_inline: bool) -> bool {
    !s.calls_external
        && s.atomic_or_leaf_dispatcher
        && !s.has_loops
        && !s.is_cold_heavy_slowpath
        && s.block_count <= 2
        && s.live_insts <= if always_inline { 24 } else { 16 }
}

/// Moving a small wrapper into its caller can make previously incompatible
/// target-feature leaf calls eligible for nested inlining. Check actual call
/// instructions; the callee declaration table can contain dead references.
fn exposes_feature_leaves(ctx: &InlineSiteContext<'_>, callees: &dyn CalleeProvider) -> bool {
    if ctx.in_cold
        || ctx.in_rare_arm
        || ctx.summary.has_loops
        || ctx.summary.live_insts > 48
        || ctx.callee_fn.blocks.len() > 2
        || !callees.is_hint_inline(ctx.callee_sym)
        || !callees.caller_has_target_features(&ctx.caller.symbol)
    {
        return false;
    }
    let mut found = false;
    for block in &ctx.callee_fn.blocks {
        for &v in &block.insts {
            let inst = ctx.callee_fn.inst(v);
            if inst.is_dead() {
                continue;
            }
            if inst.op == Opcode::CallIndirect {
                return false;
            }
            if inst.op != Opcode::Call {
                continue;
            }
            let sym = &ctx.callee_fn.callees[inst.aux as usize].symbol;
            if callees.are_target_features_compatible(ctx.callee_sym, sym)
                || !callees.are_target_features_compatible(&ctx.caller.symbol, sym)
                || !callees.may_inline(sym)
                || !callees
                    .get_summary(sym)
                    .is_some_and(|s| tiny_nested_leaf(s, callees.is_always_inline(sym)))
            {
                return false;
            }
            found = true;
        }
    }
    found
}

pub struct InlineReservations {
    sites: HashMap<u32, u32>,
    remaining: [u32; 2],
}

impl InlineReservations {
    pub(crate) fn visit(&mut self, site: ValueId, in_loop: bool) -> u32 {
        let remaining = &mut self.remaining[usize::from(in_loop)];
        if let Some(reserved) = self.sites.remove(&site.0) {
            *remaining -= reserved;
            0 // May use unspent headroom, subject to the actual total.
        } else { *remaining }
    }
}

/// Stateless 3-stage `InlinePolicy` entrypoint.
pub struct InlinePolicy;

impl InlinePolicy {
    /// Stage B: lightweight O(N) callsite priority prescan so hot loops (`loop_depth > 0`)
    /// reserve growth budget ahead of ordinary non-loop calls. Cold blocks are skipped.
    pub fn prescan_call_priorities(
        input: &Function,
        dom: &DomTree,
        callees: &dyn CalleeProvider,
        inline_cfg: &PassEnv,
    ) -> Option<InlineReservations> {
        let mut cands: Vec<(u64, u32, u32, bool)> = Vec::new(); // (priority, old_v, net_growth, in_loop)
        for &old_bb in &dom.rpo {
            let blk = &input.blocks[old_bb.index()];
            if blk.infrequent() {
                continue;
            }
            let in_loop = blk.loop_depth > 0;
            for &old_v in &blk.insts {
                let rec = input.inst(old_v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let sym = &input.callees[rec.aux as usize].symbol;
                if sym == &input.symbol
                    || callees.is_no_inline(sym)
                    || !callees.are_target_features_compatible(&input.symbol, sym)
                {
                    continue;
                }
                let Some(sum) = callees.get_summary(sym) else {
                    continue;
                };
                if callees.is_sole_call_site(sym) {
                    continue;
                }
                let raw_args = input.extra_slice(rec.a, rec.b);
                let mut cmask = 0u8;
                let mut smask = 0u8;
                let mut fmask = 0u8;
                for (ai, &raw) in raw_args.iter().take(8).enumerate() {
                    let av = ValueId(raw);
                    if matches!(
                        input.fact(av),
                        ValueFact::Const(_) | ValueFact::KnownVariant(_)
                    ) {
                        cmask |= 1u8 << ai;
                    }
                    let arec = input.inst(av);
                    if arec.op == Opcode::SlotAddr || arec.alias.is_local() {
                        smask |= 1u8 << ai;
                    }
                    if arec.op == Opcode::SymbolAddr
                        || (arec.op == Opcode::Const
                            && matches!(
                                input.consts.get(arec.aux as usize),
                                Some(kfrc_cfg_ir::ir::ConstData::SymbolAddress { addend: 0, .. })
                            ))
                        || (matches!(arec.op, Opcode::MakeSlice | Opcode::PackWords)
                            && (input.inst(ValueId(arec.b)).op == Opcode::SymbolAddr
                                || (input.inst(ValueId(arec.b)).op == Opcode::Const
                                    && matches!(
                                        input.consts.get(input.inst(ValueId(arec.b)).aux as usize),
                                        Some(kfrc_cfg_ir::ir::ConstData::SymbolAddress {
                                            addend: 0,
                                            ..
                                        })
                                    ))))
                    {
                        fmask |= 1u8 << ai;
                    }
                }
                let (ng, sav) = sum.call_site_net_growth(cmask, smask, fmask, in_loop);
                if ng == 0 {
                    continue;
                }
                let temp_w: u64 = if in_loop {
                    8u64 << blk.loop_depth.min(3)
                } else {
                    1
                };
                let attr_boost: u64 = if callees.is_always_inline(sym) {
                    4
                } else if callees.is_hint_inline(sym) {
                    2
                } else {
                    1
                };
                let prio = (temp_w * attr_boost * u64::from(sav + 1) * 16) / u64::from(ng + 4);
                cands.push((prio, old_v.0, ng, in_loop));
            }
        }
        if cands.len() < 2 {
            return None;
        }
        cands.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let mut hot_used = 0u32;
        let mut ord_used = 0u32;
        let mut approved = HashMap::default();
        for &(_, raw_v, ng, in_loop) in &cands {
            if in_loop {
                if hot_used + ng <= inline_cfg.inline_hot_total {
                    hot_used += ng;
                    approved.insert(raw_v, ng);
                }
            } else if ord_used + ng <= inline_cfg.inline_ord_total {
                ord_used += ng;
                approved.insert(raw_v, ng);
            }
        }
        Some(InlineReservations { sites: approved, remaining: [ord_used, hot_used] })
    }

    /// Stage A hard safety guardrails only (also used by nested tiny-leaf inlining).
    pub fn check_hard_guardrails(
        caller: &Function,
        callee_sym: &str,
        callee_fn: &Function,
        summary: &FunctionSummary,
        args: &[ValueId],
        inline_depth: u8,
        repeat_count: u32,
        callees: &dyn CalleeProvider,
    ) -> Result<usize, InlineRejectReason> {
        // #1. Target feature subset boundary (strictly BEFORE `#[inline(always)]`!)
        if !callees.are_target_features_compatible(&caller.symbol, callee_sym) {
            return Err(InlineRejectReason::IncompatibleTargetFeatures);
        }

        // #2. Explicit no-inline / cold / preserve_most / exported sole wrapper protection
        if callees.is_no_inline(callee_sym)
            || callees.is_cold_preserve_most(callee_sym)
            || callees.protect_exported_sole_wrappers(callee_sym)
        {
            return Err(InlineRejectReason::ExplicitNoInlineOrCold);
        }

        // #3. Direct & mutual recursion depth protection
        if callee_sym == caller.symbol || inline_depth > MAX_INLINE_DEPTH {
            return Err(InlineRejectReason::RecursionOrDepthLimit);
        }

        // #4. ABI / signature match (BEFORE any `out.slots` or `out.data_objects` mutation!)
        if callee_fn.abi.c_variadic
            || summary.c_variadic
            || args.len() != callee_fn.param_values.len()
        {
            return Err(InlineRejectReason::AbiOrArityMismatch);
        }

        // #5. Stack frame bytes & live `AliasDomain` slot guardrail
        let (caller_live_slots, caller_slot_bytes) = live_slot_stats(caller);
        let is_always_inline = callees.is_always_inline(callee_sym);
        let caller_has_tf = callees.caller_has_target_features(&caller.symbol);
        let tiny_always_exemption = is_always_inline
            && summary.slot_count <= TINY_ALWAYS_INLINE_MAX_SLOTS
            && summary.slot_bytes <= TINY_ALWAYS_INLINE_MAX_SLOT_BYTES;
        // `#[target_feature]` callers inlining `#[inline(always)]` SIMD wrappers (e.g.
        // `aho-corasick::Slim::candidate`, `Mask::members4`, `httparse` AVX2 helpers) carry
        // transient un-SROA'd vector MIR temporaries that SROA promotes to Bank-1 registers
        // immediately after inlining; refusing to inline them leaves non-AVX2 helpers calling
        // `_mm256_*` out-of-line on every 32-byte chunk (10x slowdown).
        let tf_simd_exemption = caller_has_tf
            && (is_always_inline
                || (callees.is_hint_inline(callee_sym)
                    && (callees.is_sole_call_site(callee_sym) || !summary.has_loops)))
            && summary.slot_bytes <= 2048;
        let lift_budget = !PassEnv::get().is_disabled("lift_inline_slot_budget");
        let max_frame_bytes = if lift_budget {
            MAX_INLINED_FRAME_BYTES
        } else {
            4096
        };
        let max_live_slots = if lift_budget {
            if !PassEnv::get().is_disabled("wave6_inline_slots") {
                MAX_INLINED_LIVE_SLOTS
            } else {
                96
            }
        } else {
            56
        };
        let combined_bytes = caller_slot_bytes.saturating_add(summary.slot_bytes);
        if summary.slot_bytes > 0
            && combined_bytes > max_frame_bytes
            && !tiny_always_exemption
            && !(tf_simd_exemption && combined_bytes <= max_frame_bytes.saturating_mul(2))
        {
            return Err(InlineRejectReason::FrameOrSlotBudgetExceeded);
        }
        let combined_slots = caller_live_slots.saturating_add(usize::from(summary.slot_count));
        let always_leaf_slot_exemption = is_always_inline
            && !summary.has_loops
            && summary.slot_bytes <= 256
            && combined_slots <= max_live_slots.saturating_add(32);
        if summary.slot_count > 0
            && combined_slots > max_live_slots
            && !tiny_always_exemption
            && !tf_simd_exemption
            && !always_leaf_slot_exemption
        {
            return Err(InlineRejectReason::FrameOrSlotBudgetExceeded);
        }

        // #6. `InlineAsm` non-numeric local label protection:
        // - If callee is NOT internal (exported/address-taken/retained): FORBID even once!
        // - If callee IS internal: allow ONLY on sole-call-site with repeat_count == 0 at depth 0.
        if summary.has_non_numeric_asm_labels {
            let is_sole = callees.is_sole_call_site(callee_sym);
            let is_internal = callees.is_internal_callee(callee_sym) || is_sole;
            if !is_internal {
                return Err(InlineRejectReason::ExportedNamedAsmLabel);
            }
            if !is_sole || repeat_count > 0 || inline_depth > 0 {
                return Err(InlineRejectReason::DuplicateNamedAsmLabel);
            }
        }

        // #7. Cross-crate `Local` `DataObject` `unnamed_address` identity guard (BEFORE mutating `out`!)
        for obj in &callee_fn.data_objects {
            if caller.data_objects.iter().any(|o| o.symbol == obj.symbol) {
                continue;
            }
            if obj.binding == DataBinding::Local
                && (!obj.unnamed_address
                    || obj.writable
                    || obj.thread_local)
            {
                return Err(InlineRejectReason::AddressSensitiveLocalData);
            }
        }

        Ok(caller_live_slots)
    }

    /// Full 3-stage evaluation: Stage A guardrails -> #8 forced SIMD override -> Stage B/C cost model.
    pub fn evaluate(
        ctx: &InlineSiteContext<'_>,
        callees: &dyn CalleeProvider,
        inline_cfg: &PassEnv,
    ) -> InlineDecision {
        // Stage A (#1–#7): hard safety guardrails
        let caller_live_slots = match Self::check_hard_guardrails(
            ctx.caller,
            ctx.callee_sym,
            ctx.callee_fn,
            ctx.summary,
            ctx.args,
            ctx.inline_depth,
            ctx.repeat_count,
            callees,
        ) {
            Ok(slots) => slots,
            Err(reason) => return InlineDecision::Reject(reason),
        };

        let summary = ctx.summary;
        let in_loop = ctx.in_loop;
        let in_cold = ctx.in_cold;
        let in_rare_arm = ctx.in_rare_arm;
        let is_always_inline = callees.is_always_inline(ctx.callee_sym);
        let is_hint_inline = callees.is_hint_inline(ctx.callee_sym);
        let caller_has_tf = callees.caller_has_target_features(&ctx.caller.symbol);
        let is_tf_always_inline = caller_has_tf && is_always_inline && !in_cold;
        let is_sole = callees.is_sole_call_site(ctx.callee_sym);
        let incoming = callees.incoming_calls(ctx.callee_sym);
        let call_sites_total = incoming.map_or(1, |i| i.sites);
        if in_loop && call_sites_total > 1 && !is_always_inline
            && !summary.has_loops && summary.sret_bytes > 0 && ctx.arg_const_mask == 0
            && !inline_cfg.is_disabled("prefix_lut")
            && !inline_cfg.is_disabled("prefix_lut_wrapper")
            && crate::reducers::prefix_lut::wraps_search(ctx.callee_fn, callees)
        {
            return InlineDecision::Reject(InlineRejectReason::LoopProfileDisallowed);
        }
        let caller_in_hot_loop = callees
            .incoming_calls(&ctx.caller.symbol)
            .is_some_and(|i| i.in_hot_loop);
        let inherited_hot = !in_loop && !in_cold && !in_rare_arm && caller_in_hot_loop;
        let hot_loop_small_arm = !inline_cfg.is_disabled("inherited_hot_budget")
            && !in_loop
            && !in_cold
            && in_rare_arm
            && caller_in_hot_loop
            && !summary.has_loops
            && !summary.calls_external
            && summary.live_insts <= 36;
        let is_drop_glue = ctx.callee_sym.contains("drop_in_place");
        let caller_is_drop_glue = ctx.caller.symbol.contains("drop_in_place");
        // Wave 20 (`inline_recursion_guard`): Prevent exponential/bloat inlining of:
        // 1) Self-recursive callees (`median3_rec`, `Value::serialize`) into loops, repeated
        //    callsites, or non-trivial bodies;
        // 2) Compound/recursive `drop_in_place` destructors (calling nested `drop_in_place`/`::drop`)
        //    when called from another `drop_in_place` or when large/looping, while still allowing
        //    non-drop callers to inline small enum/struct drops (`Option`/`Ast::Literal`/`Version`)
        //    so known-variant / inline-tag fast exits fold away to zero calls!
        if !inline_cfg.is_disabled("inline_recursion_guard") && !is_always_inline {
            if summary.is_self_recursive
                && (in_loop
                    || ctx.repeat_count > 0
                    || summary.live_insts > 48
                    || summary.block_count > 10
                    || summary.has_loops)
            {
                return InlineDecision::Reject(InlineRejectReason::RecursionOrDepthLimit);
            }
            if is_drop_glue
                && summary.calls_drop_glue
                && ((caller_is_drop_glue
                    && (summary.live_insts > 36 || summary.block_count > 8 || summary.has_loops))
                    || summary.live_insts > 96
                    || summary.block_count > 18
                    || summary.has_loops)
            {
                return InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit);
            }
        }
        // Slice/Vec drop loops (`drop_in_place::<[T]>`) calling large/looping element destructors
        // (`drop_in_place::<T>`) must not receive hot-loop inlining amplification and clone huge
        // recursive enum drop trees into every slice destructor, while still allowing small
        // straight-line leaf drops (e.g. `String`, `Comparator`).
        if !inline_cfg.is_disabled("drop_glue_loop_cap")
            && caller_is_drop_glue
            && is_drop_glue
            && in_loop
            && !is_always_inline
            && (summary.live_insts > 48 || summary.block_count > 8 || summary.has_loops)
        {
            return InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit);
        }

        let (mut net_growth, savings) = summary.call_site_net_growth(
            ctx.arg_const_mask,
            ctx.arg_slot_mask,
            ctx.arg_fn_mask,
            in_loop,
        );
        if let Some((ph, pc)) = ctx.pruned_residual_preview {
            let pruned_growth = (ph + pc / 4).saturating_sub(savings);
            if pruned_growth < net_growth {
                net_growth = pruned_growth;
            }
        }

        // Stage A #8: Forced override ONLY after #1–#7 all passed!
        // `caller_has_target_feature && always_inline` SIMD helpers (e.g. `_mm256_*` wrappers).
        if is_tf_always_inline && summary.live_insts <= 600 && ctx.projected_insts <= 4800 {
            return InlineDecision::Inline {
                is_free: true,
                is_sole,
                is_tf_always_inline: true,
                net_growth,
                effective_cost: net_growth,
                effective_benefit: 600,
            };
        }

        let is_tiny_always_inline = is_always_inline
            && !summary.has_loops
            && !summary.is_cold_heavy_slowpath
            && if in_loop || caller_has_tf {
                summary.live_insts <= 48 && summary.block_count <= 4
            } else {
                summary.live_insts <= 32
                    && summary.block_count <= 4
                    && summary.residual_cold_cost <= 12
            };

        let effective_cold_heavy_slowpath = if let Some((ph, pc)) = ctx.pruned_residual_preview {
            (pc > 0 && ph == 0)
                || (pc >= 24 && pc > ph.saturating_mul(2))
                || (summary.is_cold_heavy_slowpath && pc >= 48 && ph.saturating_add(pc) > 40)
        } else {
            summary.is_cold_heavy_slowpath
        };

        let is_tiny_hot_fast_exit = in_loop
            && !in_cold
            && !summary.has_loops
            && summary.residual_hot_cost <= 14
            && summary.live_insts <= 48;

        // Cold/slow-path barrier
        let slowpath_blocked = effective_cold_heavy_slowpath
            && !in_cold
            && !is_always_inline
            && !is_tiny_hot_fast_exit
            && !(is_sole && ctx.projected_insts <= 80 && summary.live_insts <= 40);
        if slowpath_blocked {
            return InlineDecision::Reject(InlineRejectReason::ColdSlowpathBarrier);
        }

        let is_fast_exit_hint = in_loop
            && !in_cold
            && is_hint_inline
            && !summary.is_cold_heavy_slowpath
            && summary.residual_hot_cost <= 28
            && summary.live_insts <= 96
            && summary.block_count <= 20
            && (summary.fast_exit.is_some() || summary.atomic_or_leaf_dispatcher);

        let has_devirt = !in_cold
            && (0..8).any(|i| {
                ((ctx.arg_fn_mask >> i) & 1) != 0 && summary.param_devirt_discount[i] > 0
            });

        // This bound is in IR instructions (not weighted work units). Measure the
        // prospective body, including the callee replacing the call instruction.
        let wide_prune = !inline_cfg.is_disabled("inline_const_prune_wide");
        let sole_rebalance = !inline_cfg.is_disabled("inline_sole_rebalance");
        let effective_live_insts = if wide_prune
            && let Some((ph, pc)) = ctx.pruned_residual_preview
        {
            ph.saturating_add(pc).min(summary.live_insts)
        } else {
            summary.live_insts
        };
        let merged_insts = ctx
            .projected_insts
            .saturating_add(effective_live_insts.saturating_sub(1) as usize);
        let pruned_small_loop = wide_prune
            && !in_cold
            && !in_rare_arm
            && !is_drop_glue
            && merged_insts <= 640
            && ctx
                .pruned_residual_preview
                .is_some_and(|(ph, pc)| ph <= 28 && pc <= 48);
        let bounded_simd = matches!(
            summary.loop_profile,
            LoopProfile::SingleSmallLoop {
                body_insts: 0..=48,
                is_simd: true
            }
        ) && is_hint_inline;
        // Moving a destructor traversal into other drop glue turns every nested
        // destructor into an apparent hot-loop site on the next forward round.
        let small_loop_candidate = !in_cold
            && !in_rare_arm
            && !is_drop_glue
            && merged_insts <= 400
            && (bounded_simd
                || matches!(
                    summary.loop_profile,
                    LoopProfile::SingleSmallLoop {
                        body_insts: 0..=40,
                        ..
                    }
                ))
            && (is_hint_inline || incoming.is_some_and(|i| i.private && i.sites <= 3));
        let bounded_loop = in_loop
            && merged_insts <= 400
            && !in_rare_arm
            && matches!(summary.loop_profile, LoopProfile::SingleSmallLoop { body_insts, .. } if body_insts <= 40);
        // A small Result producer writing caller scratch can expose the
        // discriminant after nested readers inline. Require the same net
        // growth as a free site, even if the loop has many callers.
        let local_result_loop = !in_cold && !in_rare_arm && !in_loop
            && net_growth <= 4 && summary.residual_cold_cost <= 12
            && ctx.arg_slot_mask & 1 != 0
            && (1..=16).contains(&summary.sret_bytes)
            && summary.live_insts <= 24 && summary.block_count <= 10
            && summary.slot_bytes <= 48 && merged_insts <= 600
            && matches!(summary.loop_profile, LoopProfile::SingleSmallLoop { .. })
            && matches!(ctx.callee_fn.types.shape(ctx.callee_fn.return_ty),
                kfrc_body::TypeShape::PlaceAddress { pointee }
                    if ctx.callee_fn.types.semantic().result_err(*pointee).is_some());
        let forwards_state = is_sole && !is_drop_glue && !caller_is_drop_glue
            && !inline_cfg.is_disabled("inline_consuming_wrapper") && consuming_wrapper(ctx);
        let loop_allowed = match summary.loop_profile {
            LoopProfile::None => true,
            LoopProfile::SingleSmallLoop {
                body_insts,
                is_simd,
            } => {
                if in_cold {
                    false
                } else if is_fast_exit_hint {
                    true
                } else if has_devirt && body_insts <= 80 && summary.live_insts <= 200 {
                    true
                } else if is_sole {
                    let sole_proj_cap = if caller_has_tf {
                        2400
                    } else if sole_rebalance && in_loop {
                        1600
                    } else if sole_rebalance && inherited_hot && is_hint_inline {
                        1000
                    } else {
                        700
                    };
                    ctx.projected_insts <= sole_proj_cap
                        || (in_loop && body_insts <= 48)
                } else if in_loop {
                    small_loop_candidate
                        || pruned_small_loop
                        || is_simd
                        || body_insts <= 32
                        || (is_hint_inline && body_insts <= 48 && summary.live_insts <= 80)
                        || (is_hint_inline
                            && call_sites_total <= 2
                            && body_insts <= 64
                            && summary.live_insts <= 120)
                } else {
                    net_growth == 0
                        || local_result_loop
                        || pruned_small_loop
                        || (merged_insts <= 400
                            && (small_loop_candidate
                                || (is_always_inline && (is_simd || body_insts <= 40))))
                }
            }
            LoopProfile::MultiOrLargeLoop | LoopProfile::CompactLoopRegion { .. } => {
                // A compact multi-header region is not a single loop: don't let
                // it inherit ordinary-site admission or a speculative fusion
                // bonus. At an actual hot loop, price its entire cloned region.
                let compact_hot = matches!(summary.loop_profile, LoopProfile::CompactLoopRegion { .. })
                    && in_loop && !in_rare_arm && merged_insts <= 400;
                let sole_multi_proj_cap = if sole_rebalance { 1400 } else { 700 };
                !in_cold
                    && (forwards_state || compact_hot || is_fast_exit_hint
                        || (has_devirt && summary.live_insts <= 260)
                        || (is_sole
                            && ((in_loop
                                && ctx.projected_insts <= sole_multi_proj_cap
                                && summary.live_insts <= 320)
                                || (!in_loop
                                    && ctx.projected_insts <= 100
                                    && summary.live_insts <= 200)))
                        || (is_always_inline && summary.live_insts <= 180))
            }
        };
        if !loop_allowed {
            return InlineDecision::Reject(InlineRejectReason::LoopProfileDisallowed);
        }

        let is_tiny_leaf = !summary.calls_external
            && summary.atomic_or_leaf_dispatcher
            && !summary.has_loops
            && !summary.is_cold_heavy_slowpath
            && if in_loop || caller_has_tf {
                summary.live_insts <= 20
                    && summary.block_count <= 5
                    && summary.residual_cold_cost <= 12
            } else {
                summary.live_insts <= 10
                    && summary.block_count <= 3
                    && summary.residual_cold_cost <= 6
            };

        // Wave 2-B: Micro-inline bypass for tiny non-cold, loop-free leaf/reader helpers
        // (`<= 24` live insts, `<= 4` blocks, `<= 8` residual cold cost, 0 external calls — e.g.
        // `serde_json::SliceRead::{peek, eat_char, discard}`, `semver` cursor helpers) so large
        // parsers (> 3600 insts) never get truncated behind call frames while staying strictly
        // bounded by Stage A safety guardrails (target features, frame/slot caps, recursion).
        let is_micro_reader = !in_cold
            && !summary.calls_external
            && !summary.has_loops
            && !effective_cold_heavy_slowpath
            && summary.live_insts <= 24
            && summary.block_count <= 4
            && summary.residual_cold_cost <= 8
            && (is_hint_inline
                || is_always_inline
                || (in_loop && summary.atomic_or_leaf_dispatcher && summary.live_insts <= 20));

        // Tiny call-free, loop-free `sret` leaf helpers (e.g. `checked_mul().ok_or(...)` writing
        // a 16B+ indirect return value into a caller local slot with `<= 18` live insts and
        // `<= 16` emitted hot insts) cost as much or more at the call boundary (`call` + `sret`
        // staging slot + tag unpack) than when inlined.
        let is_tiny_sret_leaf = !inline_cfg.is_disabled("inline_tiny_leaf_sret")
            && !in_cold
            && !is_drop_glue
            && !summary.calls_external
            && !summary.has_loops
            && !effective_cold_heavy_slowpath
            && summary.sret_bytes >= 16
            && (ctx.arg_slot_mask & 1) != 0
            && summary.live_insts <= 18
            && summary.block_count <= 4
            && summary.emitted_hot <= 16
            && summary.residual_cold_cost <= 12
            && summary.slot_count <= 2
            && ctx.repeat_count < 24
            && ctx.projected_insts <= 1600;

        let must_price_loop = small_loop_candidate && !in_loop && !is_sole && net_growth != 0;
        let is_free_site = !must_price_loop
            && ((net_growth <= 4 && summary.residual_cold_cost <= 12)
                || (summary.passthrough_param.is_some() && summary.live_insts <= 6)
                || is_tiny_always_inline
                || is_tiny_leaf
                || is_tiny_sret_leaf
                || (is_micro_reader && ctx.repeat_count < if in_loop { 16 } else { 8 })
                || exposes_feature_leaves(ctx, callees));

        // Repeated short literal comparisons can share a length dispatch.
        // Give a small boolean helper the free-site budget after the
        // ordinary repeat cap. The short equality reducer proves each
        // individual replacement separately, including its zero-only uses.
        let short_compare = !in_cold
            && !in_loop
            && !summary.has_loops
            && (4..64).contains(&ctx.repeat_count)
            && !inline_cfg.is_disabled("length_dispatch")
            && !inline_cfg.is_disabled("slice_cmp")
            && ctx.projected_insts <= 1200
            && summary.live_insts <= 32
            && matches!(ctx.callee_fn.types.shape(ctx.callee_fn.return_ty), kfrc_body::TypeShape::Bool)
            && ctx.args.len() == 2
            && ctx.args.iter().any(|&v| {
                let r = ctx.caller.inst(v);
                r.op == Opcode::MakeSlice && matches!(
                    kfrc_cfg_ir::pointer::scalar_const_u64(ctx.caller, ValueId(r.b)), Some(1..=8)
                )
            })
            && ctx.callee_fn.blocks.iter().flat_map(|b| &b.insts).any(|&v| {
                let r = ctx.callee_fn.inst(v);
                !r.is_dead()
                    && r.op == Opcode::Call
                    && r.alias == kfrc_cfg_ir::alias::AliasDomain::READONLY_CONST
                    && matches!(ctx.callee_fn.callees[r.aux as usize].symbol.as_str(), "memcmp" | "bcmp")
            });
        let is_free_site = is_free_site || short_compare || forwards_state;
        let is_const_return_enum = !inline_cfg.is_disabled("const_return_inline_credit")
            && !in_cold
            && !summary.has_loops
            && !effective_cold_heavy_slowpath
            && summary.live_insts <= 48
            && summary.slot_count <= 2
            && matches!(
                summary.return_fact,
                ValueFact::Const(_) | ValueFact::KnownVariant(_)
            )
            && (ctx
                .callee_fn
                .types
                .enum_layout(ctx.callee_fn.return_ty)
                .is_some()
                || ctx
                    .callee_fn
                    .types
                    .semantic_discriminants(ctx.callee_fn.return_ty)
                    .is_some());
        let is_const_return_bool = !inline_cfg.is_disabled("const_return_inline_credit")
            && !in_cold
            && !summary.has_loops
            && !effective_cold_heavy_slowpath
            && summary.live_insts <= 32
            && summary.slot_count <= 1
            && matches!(summary.return_fact, ValueFact::Const(_))
            && matches!(
                ctx.callee_fn.types.shape(ctx.callee_fn.return_ty),
                kfrc_body::TypeShape::Bool
            );

        // Per-caller repeat cap
        let repeat_max = if is_micro_reader {
            if in_loop { 16 } else { 8 }
        } else if in_loop {
            8
        } else if is_const_return_enum && summary.live_insts <= 32 && summary.slot_count == 0 {
            8
        } else {
            4
        };
        if !is_tiny_leaf
            && !is_tiny_sret_leaf
            && !short_compare
            && ctx.repeat_count >= repeat_max
            && summary.live_insts > 10
            && net_growth > 2
        {
            return InlineDecision::Reject(InlineRejectReason::RepeatCapExceeded);
        }

        // Caller hard cap using `projected_insts` (eliminates prefix blind-spot!)
        let sole_monotonic = !inline_cfg.is_disabled("sole_inline_monotonic");
        let caller_hard_cap = if is_micro_reader {
            if in_loop || caller_has_tf { 6000 } else { 5200 }
        } else if is_tiny_sret_leaf {
            1600
        } else if caller_has_tf && is_tiny_leaf {
            4800
        } else if is_sole {
            if in_loop {
                if caller_has_tf || (sole_monotonic && is_always_inline) {
                    2800
                } else if sole_rebalance {
                    2400
                } else if sole_monotonic {
                    1600
                } else {
                    1200
                }
            } else if sole_rebalance && inherited_hot && is_hint_inline {
                1600
            } else if sole_monotonic && is_free_site {
                if caller_has_tf { 2400 } else { 1200 }
            } else {
                900
            }
        } else if is_free_site {
            if in_loop || caller_has_tf { 2400 } else { 1200 }
        } else if in_loop {
            if caller_has_tf || is_always_inline {
                2800
            } else {
                1600
            }
        } else if sole_rebalance
            && inherited_hot
            && is_hint_inline
            && !summary.has_loops
            && !is_drop_glue
            && summary.live_insts <= 96
        {
            1400
        } else {
            900
        };
        if ctx.projected_insts > caller_hard_cap {
            return InlineDecision::Reject(InlineRejectReason::CallerHardCapExceeded);
        }

        // Stage B cold-site rule: zero-growth micro-callees only (`<= 4`), never consume hot budget.
        if in_cold {
            let cold_ok = is_free_site
                || (is_sole && summary.live_insts <= 16 && summary.block_count <= 3)
                || net_growth <= 4;
            return if cold_ok {
                InlineDecision::Inline {
                    is_free: true,
                    is_sole,
                    is_tf_always_inline: false,
                    net_growth,
                    effective_cost: net_growth,
                    effective_benefit: 6,
                }
            } else {
                InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit)
            };
        }

        if is_free_site {
            return InlineDecision::Inline {
                is_free: true,
                is_sole,
                is_tf_always_inline: false,
                net_growth,
                effective_cost: net_growth,
                effective_benefit: net_growth.max(4),
            };
        }

        // Stage C: Continuous Projected-Size Cost Model
        //   benefit = call_overhead + const_sroa_discount + loop_bonus + sole_bonus + attr_bonus
        //   cost    = effective_hot_cost * l1i_penalty(projected_insts) + cold_penalty
        // P2: Do not let quadratic `l1i_penalty` crush sole-call-site or `#[target_feature]`
        // `#[inline]` SIMD helpers inside hot loops (e.g. `sha2::sha512::x86_avx2::sha512_update_x_avx2`).
        // Sample at the midpoint of this expansion: the marginal front-end cost
        // depends on the resulting body as well as the size before the call.
        let raw_penalty = l1i_penalty(ctx.projected_insts.saturating_add(
            (summary.emitted_hot as usize).saturating_sub(savings as usize) / 2));
        let hot_loop_always_leaf = in_loop
            && !in_cold
            && is_always_inline
            && !summary.has_loops
            && !effective_cold_heavy_slowpath
            && summary.live_insts <= 260;
        let hot_loop_leaf_hint = hot_loop_always_leaf
            || (in_loop
                && !in_cold
                && !summary.has_loops
                && !effective_cold_heavy_slowpath
                && is_hint_inline
                && summary.live_insts <= 160
                && (call_sites_total <= 3
                    || incoming.is_some_and(|i| i.distinct_callers <= 2)));
        let const_pruned_hot_leaf = in_loop
            && !in_cold
            && !summary.has_loops
            && !effective_cold_heavy_slowpath
            && ctx.pruned_residual_preview.is_some_and(|(ph, pc)| {
                ph < summary.residual_hot_cost.saturating_mul(3) / 4
                    || pc < summary.residual_cold_cost / 2
            });
        let penalty = if has_devirt
            || const_pruned_hot_leaf
            || hot_loop_always_leaf
            || (caller_has_tf && is_hint_inline && (in_loop || is_sole))
        {
            raw_penalty.min(1.25)
        } else if (is_sole && in_loop) || hot_loop_leaf_hint {
            raw_penalty.min(1.5)
        } else {
            raw_penalty
        };
        let effective_hot_cost = ctx
            .pruned_residual_preview
            .map(|(ph, _)| ph.min(summary.residual_hot_cost))
            .unwrap_or(summary.residual_hot_cost);
        let effective_cold_cost = ctx
            .pruned_residual_preview
            .map(|(_, pc)| pc.min(summary.residual_cold_cost))
            .unwrap_or(summary.residual_cold_cost);
        let cold_penalty = (effective_cold_cost as f64) * 0.25;
        // Charge only the new live slots above the low-pressure region. Retired
        // slots and a caller's pre-existing frame incur no marginal cost.
        let added_slots = usize::from(summary.slot_count);
        let pressured_slots = added_slots.saturating_sub(12usize.saturating_sub(caller_live_slots));
        let loop_factor = if small_loop_candidate && !in_loop && !is_sole {
            1.35
        } else {
            1.0
        };
        let frame_pressure = |slots: usize| {
            // Increase the per-slot charge smoothly from zero at 12 slots to
            // four at 36 slots. Charge the difference between the two frames.
            let excess = slots.saturating_sub(12) as f64;
            excess.min(24.0).powi(2) / 12.0 + (excess - 24.0).max(0.0) * 4.0
        };
        let frame_cost =
            frame_pressure(caller_live_slots + added_slots) - frame_pressure(caller_live_slots);
        // The callee already executes out of line. Price extra instruction footprint
        // separately from dynamic work that disappears at the call boundary. The
        // latter is a throughput proxy, not a CPU-specific timing prediction.
        let remaining = |emitted: u32, after: u32, before: u32| {
            f64::from(emitted) * if before == 0 { 1.0 } else { f64::from(after) / f64::from(before) }
        };
        let hot_ins = remaining(summary.emitted_hot, effective_hot_cost, summary.residual_hot_cost);
        let cold_ins = remaining(summary.emitted_cold, effective_cold_cost, summary.residual_cold_cost);
        let footprint = hot_ins + cold_ins * 0.25;
        // One shared out-of-line body occupies space regardless of its call
        // count. Charge the fraction of an additional copy at an ordinary
        // site, and charge repetition within the actual loop at hot sites.
        let copies = if in_loop { 1 + ctx.repeat_count as usize } else { call_sites_total.max(1) };
        let duplication = if is_sole { 0.0 } else { 1.0 - 1.0 / copies as f64 };
        let growth = (footprint - f64::from(savings)).max(0.0);
        // A loop can repeatedly materialize a small aggregate only to
        // dispatch on its tag. For an acyclic producer with a single
        // direct site, charge the average hot path plus a footprint
        // allowance. No profile is available, so retain half of each
        // estimate, and still reserve the full copy below.
        let mut hot_work = f64::from(effective_hot_cost);
        if in_loop && !in_cold && !in_rare_arm && !is_drop_glue
            && ctx.repeat_count == 0 && ctx.inline_depth == 0
            && incoming.is_some_and(|i| i.sites == 1)
            && (1..=32).contains(&summary.sret_bytes) && ctx.arg_slot_mask & 1 != 0
            && !summary.has_loops && !summary.is_self_recursive && !summary.calls_drop_glue
            && summary.slot_count <= 8 && summary.live_insts <= 192
            && merged_insts <= 512 && ctx.pruned_residual_preview.is_none()
            && hot_work > hot_ins && !inline_cfg.is_disabled("inline_path_cost")
            && let Some(path) = kfrc_cfg_ir::summary::mean_hot_path(ctx.callee_fn)
        {
            hot_work = hot_work.min((path + hot_ins) * 0.5);
        }
        if local_cursor(ctx) && !inline_cfg.is_disabled("inline_cursor")
            && let Some(path) = kfrc_cfg_ir::summary::mean_hot_path(ctx.callee_fn)
        {
            hot_work = hot_work.min(path);
        }
        // A small result producer reached through a hot caller can fill
        // several mutually exclusive error payloads. Charge the executed
        // path, not all payloads on every invocation. Keep the physical
        // duplication charge and reserve the complete clone below.
        if inherited_hot && !is_drop_glue && ctx.repeat_count == 0 && ctx.inline_depth == 0
            && incoming.is_some_and(|i| i.private && i.distinct_callers == 1 && i.sites <= 2)
            && ctx.arg_slot_mask & 1 != 0 && (24..=48).contains(&summary.sret_bytes)
            && !summary.has_loops && !summary.is_self_recursive && !summary.calls_drop_glue
            && summary.slot_count == 0 && summary.live_insts <= 80 && summary.block_count <= 24
            && summary.residual_cold_cost <= 12 && merged_insts <= 768
            && ctx.pruned_residual_preview.is_none() && !inline_cfg.is_disabled("inline_result_path")
            && let Some(path) = kfrc_cfg_ir::summary::mean_hot_path(ctx.callee_fn)
        {
            hot_work = hot_work.min(path);
        }
        let local_cost = hot_work * penalty + cold_penalty;
        // The small-loop premium and the fanout premium price the same cloned
        // body. Use the larger premium, then add the independent frame cost.
        // Cold instructions execute less often but occupy the full text when
        // cloned. For shared, non-specialized sites keep that physical growth
        // in the budget, separate from eliminated load/divide/call latency.
        if !is_sole {
            let boundary_ins = 2 + u32::from(summary.abi_param_regs.min(6)) / 2;
            let cloned = (hot_ins + cold_ins).round() as u32;
            let physical = cloned.saturating_sub(boundary_ins);
            net_growth = net_growth.max(physical);
        }
        let cost = local_cost + ((loop_factor - 1.0) * local_cost).max(duplication * growth)
            + frame_cost + if is_sole { 0.0 } else { cold_ins * 0.25 * duplication };
        let sret_bonus = if summary.sret_bytes >= 16 && !effective_cold_heavy_slowpath {
            let words = f64::from(summary.sret_bytes.div_ceil(8));
            // A compact straight-line producer can eliminate the return slot
            // outright. Its cost includes address setup, not just copied words.
            let scalarization = if !summary.has_loops && summary.block_count <= 8 {
                24.0 / call_sites_total.max(1) as f64
            } else { 0.0 };
            (words * if in_loop { 4.0 } else { 2.0 } + scalarization)
                .min(if in_loop { 48.0 } else { 32.0 })
        } else { 0.0 };
        // A small inner loop in a compact consumer can share loop state after
        // inlining; keep the credit proportional to the savings at this site.
        let loop_fusion = bounded_loop
            && incoming.is_some_and(|uses| uses.distinct_callers <= 2)
            && merged_insts <= 160
            && matches!(
                summary.loop_profile,
                LoopProfile::SingleSmallLoop {
                    body_insts: 0..=12,
                    ..
                }
            );
        let devirt_bonus: f64 = if has_devirt { 120.0 } else { 0.0 };

        let non_sole_benefit: f64 = if in_loop {
            let tf_hint_simd_bonus = if caller_has_tf
                && is_hint_inline
                && !summary.has_loops
                && !summary.is_cold_heavy_slowpath
                && summary.live_insts <= 320
            {
                180.0
            } else {
                0.0
            };
            (inline_cfg.inline_hot as f64)
                + (savings as f64)
                + tf_hint_simd_bonus
                + devirt_bonus
                + if hot_loop_always_leaf {
                    180.0
                } else if is_always_inline {
                    80.0
                } else if hot_loop_leaf_hint && is_hint_inline {
                    80.0
                } else if is_hint_inline {
                    32.0
                } else {
                    0.0
                }
        } else {
            f64::from(inline_cfg.inline_ordinary)
                + f64::from(savings)
                + if inherited_hot {
                    12.0
                } else if hot_loop_small_arm {
                    32.0
                } else {
                    0.0
                }
                + devirt_bonus
                + if is_always_inline { 20.0 } else if is_hint_inline { 12.0 } else { 0.0 }
        };

        let mut benefit: f64 = if is_sole {
            let pressure = (ctx.caller_has_wide_switch || merged_insts > 250)
                && (effective_cold_cost >= 12
                    || summary.calls_external
                    || pressured_slots >= 3
                    || summary.slot_bytes >= 256);
            let is_rare_or_drop = !in_loop && (in_rare_arm || (is_drop_glue && summary.live_insts > 14));
            let sole_base = if is_rare_or_drop {
                32.0
            } else if pressure {
                if in_loop { 80.0 } else { 60.0 }
            } else if in_loop {
                260.0
            } else {
                180.0
            };
            let sole_benefit = sole_base + (savings as f64) + devirt_bonus;
            // Monotonicity invariant (`sole_inline_monotonic`): being the sole call site of an
            // internal callee (zero code duplication, out-of-line body deleted by GlobalDCE) must
            // never receive lower inlining benefit than the identical call site would receive if
            // the callee had multiple callers (e.g. when IPCP already devirtualized an indirect
            // call inside a hot-loop sole callee, erasing `devirt_bonus` under `pressure`).
            if sole_monotonic && !is_rare_or_drop {
                sole_benefit.max(non_sole_benefit)
            } else {
                sole_benefit
            }
        } else {
            non_sole_benefit
        };

        // One call and return retire on every invocation. ABI argument moves
        // and proven const/SROA specializations can also shorten dependencies;
        // do not credit the latency of instructions that survive inlining.
        let boundary_instructions = 2 + u32::from(summary.abi_param_regs.min(6)) / 2;
        let mut cycles_saved = boundary_instructions + 2;
        for i in 0..8 {
            if ctx.arg_slot_mask & (1 << i) != 0 {
                let words = u32::from(summary.param_sroa_discount[i]) / 2;
                cycles_saved += words;
                // A leaf that updates a nonescaping caller local can
                // expose store-to-load dependencies to scalar replacement.
                // Credit at most one extra cycle per affected word, only
                // for hot sites with no new slots or loop bodies to clone.
                if (inherited_hot || in_loop) && !in_rare_arm && !in_cold
                    && summary.nocapture_mask & (1 << i) != 0
                    && !summary.no_write && !summary.has_loops
                    && summary.atomic_or_leaf_dispatcher && summary.slot_count == 0
                {
                    cycles_saved += words;
                }
            }
            if ctx.arg_const_mask & (1 << i) != 0 {
                cycles_saved += u32::from(summary.param_const_discount[i]) / 2;
            }
        }
        let heat = if in_rare_arm { 0.25 } else if in_loop { 1.0 }
            else if inherited_hot { 0.75 } else { 0.5 };
        benefit += heat * f64::from(cycles_saved.saturating_sub(boundary_instructions)) + sret_bonus;
        // A small loop-free callee that unconditionally returns a single enum/Result variant
        // (e.g. `Vec<u8>::write_all` always returning `Ok(())`) or constant `bool` folds away the
        // caller's error/tag branch, error constructor call, and Result stack slot upon inlining.
        if is_const_return_enum && !in_rare_arm {
            benefit += 16.0;
        } else if is_const_return_bool && !in_rare_arm {
            benefit += 8.0;
        }
        if inherited_hot && !summary.has_loops && summary.slot_count == 0
            && !summary.no_write && ctx.arg_const_mask != 0 && ctx.repeat_count == 0
        {
            benefit += f64::from(scratch_slice_credit(ctx));
        }
        if loop_fusion {
            benefit += f64::from(savings.min(24)) * 0.5;
        }
        if in_loop && in_rare_arm && ctx.repeat_count > 0 && merged_insts > 160 {
            benefit = benefit.min(f64::from(inline_cfg.inline_ordinary) + f64::from(savings));
        }

        if !in_loop {
            if in_rare_arm {
                let rare_cap = if hot_loop_small_arm {
                    52.0 + (savings as f64)
                } else {
                    6.0 + (savings as f64)
                };
                benefit = benefit.min(rare_cap);
            }
            if is_drop_glue && summary.live_insts > 14 {
                benefit = benefit.min(6.0 + (savings as f64));
            }
        }
        // Sole-call-site total footprint bound (prevents huge callers from absorbing huge sole helpers)
        if is_sole {
            let sole_total_cap = if caller_has_tf && (in_loop || is_hint_inline) {
                3200
            } else if sole_rebalance && in_loop {
                2400
            } else if sole_rebalance && inherited_hot && is_hint_inline {
                2000
            } else {
                1400
            };
            let sole_loop_live_cap = if caller_has_tf && is_hint_inline {
                360
            } else {
                320
            };
            let sole_ok = ctx.projected_insts + (summary.live_insts as usize) <= sole_total_cap
                && if in_loop {
                    summary.live_insts <= sole_loop_live_cap && summary.block_count <= 48
                } else if in_rare_arm || (is_drop_glue && summary.live_insts > 14) {
                    summary.live_insts <= 32 && summary.block_count <= 6
                } else if caller_has_tf && is_hint_inline {
                    summary.live_insts <= 320 && summary.block_count <= 48
                } else if sole_rebalance && inherited_hot && is_hint_inline {
                    summary.live_insts <= 240 && summary.block_count <= 40
                } else {
                    summary.live_insts <= 180 && summary.block_count <= 36
                };
            if !sole_ok {
                return InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit);
            }
        }

        // Compare continuous cost vs benefit (projected_insts-scaled L1I penalty!)
        if inline_cfg.inline_stats {
            eprintln!(
                "inline_score caller={} callee={} inherited_hot={} sites={} distinct={} loop={:?} live={} hot={} cold={} slots={}+{} merged={} emitted={footprint:.1} boundary_ins={boundary_instructions} saved_cycles_est={cycles_saved} duplication={duplication:.2} cost={cost:.1} benefit={benefit:.1}",
                ctx.caller.symbol,
                ctx.callee_sym,
                inherited_hot,
                call_sites_total,
                incoming.map_or(0, |i| i.distinct_callers),
                summary.loop_profile,
                summary.live_insts,
                effective_hot_cost,
                effective_cold_cost,
                caller_live_slots,
                added_slots,
                merged_insts,
            );
        }
        if cost > benefit {
            return InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit);
        }

        // Prescan ranks the sites, but cannot grant extra space after an
        // earlier expansion consumed the reservation. Check actual headroom.
        if !is_sole {
            let (used, limit) = if in_loop {
                (ctx.hot_growth_used, inline_cfg.inline_hot_total)
            } else if (inherited_hot || hot_loop_small_arm)
                && !summary.has_loops
                && !inline_cfg.is_disabled("inherited_hot_budget")
            {
                let ord_cap = if sole_rebalance && inherited_hot && is_hint_inline && !is_drop_glue {
                    256
                } else {
                    192
                };
                (
                    ctx.ord_growth_used,
                    inline_cfg.inline_ord_total.saturating_mul(3).min(ord_cap),
                )
            } else {
                (ctx.ord_growth_used, inline_cfg.inline_ord_total)
            };
            if net_growth > limit.saturating_sub(used).saturating_sub(ctx.reserved_growth) {
                return InlineDecision::Reject(InlineRejectReason::CallerBudgetExhausted);
            }
        }

        InlineDecision::Inline {
            is_free: false,
            is_sole,
            is_tf_always_inline: false,
            net_growth,
            effective_cost: cost.round() as u32,
            effective_benefit: benefit.round() as u32,
        }
    }
}
