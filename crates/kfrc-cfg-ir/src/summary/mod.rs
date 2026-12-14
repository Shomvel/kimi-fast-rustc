//! Semantic summaries, FuncTier classification, interprocedural fnattrs,
//! layout-shape polymorphism (`ShapeKey` / `CodeCache`), and parameterized function merging.

mod cache;
mod merge;

pub use self::cache::{CacheKey, CodeCache, QueryDeps, ShapeKey, TrackedQueryOracle, safe_icf_fingerprint};
pub use self::merge::{MergedGroup, merge_parameterized_functions};

use std::hash::{Hash, Hasher};

use kfrc_body::fx_hash::{FxHasher, HashMap};
use kfrc_body::{PassMode, TyId, TypeOracle};

use crate::ir::{ConstData, Function, Opcode, Terminator, ValueFact, ValueId};

/// Hot/cold compilation tier (inspired by TPDE & `forge` `FuncFlags`, Issue #24 P0.5).
///
/// 80%–90% of Rust functions have no loops and small bodies; they take the ultra-fast
/// `FastScalar` codegen lane (single-pass linear scan + minimal passes), reserving
/// heavy loop optimizations and SSA tree-scan/chordal coloring for `HotLoop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FuncTier {
    /// Loop-free or cold function: skips Phase 2 loop passes and uses fast linear-scan RegAlloc.
    FastScalar,
    /// Contains loops or marked hot: enables Phase 2 (BCE, LICM, Perceus, Vectorization)
    /// and SSA tree-scan/chordal register allocation with constant rematerialization.
    HotLoop,
}

/// Loop structure profile of a function for disciplined loop-containing callee inlining.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoopProfile {
    /// Loop-free function.
    None,
    /// Compact single/small loop (e.g. `memchr` SSE2 kernel, `udivmod` tiny loop).
    SingleSmallLoop { body_insts: u16, is_simd: bool },
    /// Multiple headers, but a small total body; never eligible as a single loop.
    CompactLoopRegion { body_insts: u16 },
    /// Multiple loops or large loop body.
    MultiOrLargeLoop,
}

/// Comparison predicate for a conditional fast-exit summary (Blueprint §4.1 ③).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FastExitCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl FastExitCmp {
    #[inline]
    pub fn invert(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Lt => Self::Ge,
            Self::Le => Self::Gt,
            Self::Gt => Self::Le,
            Self::Ge => Self::Lt,
        }
    }

    #[inline]
    pub fn swap(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }

    #[inline]
    pub fn eval(self, a: u64, b: u64, signed: bool) -> bool {
        if signed {
            let (sa, sb) = (a as i64, b as i64);
            match self {
                Self::Eq => sa == sb,
                Self::Ne => sa != sb,
                Self::Lt => sa < sb,
                Self::Le => sa <= sb,
                Self::Gt => sa > sb,
                Self::Ge => sa >= sb,
            }
        } else {
            match self {
                Self::Eq => a == b,
                Self::Ne => a != b,
                Self::Lt => a < b,
                Self::Le => a <= b,
                Self::Gt => a > b,
                Self::Ge => a >= b,
            }
        }
    }
}

/// Right-hand operand of a conditional fast-exit summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FastExitRhs {
    Const(u64),
    Param { idx: u8, word: Option<u8> },
}

/// Parameter-relation conditional fast-exit summary (Blueprint Stage 3 ③ / §4.1 ③):
/// proves that if `op(param[lhs_param](.lhs_word), rhs)` holds at function entry,
/// the callee executes zero side effects and immediately returns `Const(ret_val)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FastExitRule {
    pub lhs_param: u8,
    pub lhs_word: Option<u8>,
    pub rhs: FastExitRhs,
    pub op: FastExitCmp,
    pub signed: bool,
    pub ret_val: u64,
}

/// Lightweight summary computed in one linear pass over S-IR (used for on-the-fly
/// partial-evaluation inlining, call-effect reasoning, and F14 cache keys).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionSummary {
    pub symbol: String,
    pub live_insts: u32,
    pub hot_insts: u32,
    /// Estimated emitted scalar instructions before call-site simplification.
    /// Independent of latency: e.g. a divide occupies one instruction.
    pub emitted_hot: u32,
    pub emitted_cold: u32,
    /// Machine-weighted residual work units for hot (non-cold) blocks (`NetBenefitInliner`).
    pub residual_hot_cost: u32,
    /// Machine-weighted residual work units for cold blocks (weighted by alpha=0.25 at callsites).
    pub residual_cold_cost: u32,
    /// Size in bytes of indirect `sret` return buffer (param 0) when `PassMode::Indirect`.
    pub sret_bytes: u16,
    /// Number of ABI argument registers consumed by direct/pair parameters.
    pub abi_param_regs: u8,
    /// GHC-style constant/variant argument discount per parameter index (`0..8`).
    pub param_const_discount: [u16; 8],
    /// LLVM/Graal-style SROA & escape-elimination discount when caller passes a local slot (`0..8`).
    pub param_sroa_discount: [u16; 8],
    /// Devirtualization discount when parameter `i` feeds `CallIndirect` (`0..8`).
    pub param_devirt_discount: [u16; 8],
    /// Classified loop shape (replaces coarse all-or-nothing `has_loops` gating).
    pub loop_profile: LoopProfile,
    /// True if the callee is cold or dominated by cold slow-path code (e.g. `RawVec::grow_one`,
    /// error formatting/panic handlers) and should not be absorbed across hot->cold boundaries.
    pub is_cold_heavy_slowpath: bool,
    pub block_count: u32,
    pub has_loops: bool,
    pub is_pure: bool,
    pub calls_external: bool,
    /// True if all calls inside this function are lightweight atomic/panic intrinsics
    /// (e.g. `core::sync::atomic::fence` / `atomic_compare_exchange`), never general sub-calls.
    pub atomic_or_leaf_dispatcher: bool,
    /// True if any `Switch` directly depends on a function parameter (e.g. `Ordering`
    /// or `radix` dispatch), making constant-argument partial-evaluation inlining collapse heavily.
    pub switches_on_param: bool,
    /// Joined interprocedural `ValueFact` across all return values (e.g., `Const`, `UnsignedRange`,
    /// `NonNull`, `KnownVariant`) propagated upward to callers at zero compile cost.
    pub return_fact: ValueFact,
    /// Parameter-relation conditional fast-exit summary (`if lhs <cmp> rhs { return Const(v); }`).
    pub fast_exit: Option<FastExitRule>,
    /// If the function simply returns parameter `i` unchanged (identity wrapper).
    pub passthrough_param: Option<u32>,
    /// Interprocedural `fnattr` summary (inspired by `forge-opt/src/fnattr.rs`):
    /// True if the function writes NO caller-visible memory (local slot writes excluded).
    pub no_write: bool,
    /// Bitmask of parameters (`bit i == 1`) proven NOT captured/escaped by this function.
    pub nocapture_mask: u64,
    /// True if the function cannot trap, panic, or call an unwinding function.
    pub nounwind: bool,
    /// Number of live (non-retired) local stack slots (L48: live addressable ZSTs count).
    pub slot_count: u16,
    /// Total byte size of live (non-retired) local stack slots.
    pub slot_bytes: u32,
    /// True if this function uses C variadic ABI (`...`).
    pub c_variadic: bool,
    /// True if any live `InlineAsm` template defines a non-numeric local label (e.g. `.Lfoo:`),
    /// which would cause assembler duplicate-symbol errors if duplicated in the same `.o`.
    pub has_non_numeric_asm_labels: bool,
    /// True if any live non-atomic direct `Call` in this function targets `&func.symbol` itself.
    pub is_self_recursive: bool,
    /// True if any live non-atomic direct `Call` in this function targets another `drop_in_place`
    /// or `::drop` destructor (distinguishes recursive/compound drop glue from leaf drops like `String`).
    pub calls_drop_glue: bool,
    /// Deterministic structural hash of this summary for F14 dependency keys.
    pub fingerprint: u64,
}

struct LocalEffectScan {
    param_origin: Vec<u64>,
    local_writes: bool,
    local_traps: bool,
    local_captured: u64,
    has_fence_or_atomic: bool,
    has_general_call: bool,
    has_any_call: bool,
    /// Non-atomic direct call sites: `(callee_idx_in_func, arg_param_origin_masks)`.
    direct_calls: Vec<(usize, Vec<u64>)>,
}

/// Shared local effect & parameter-capture scanner used by both `FunctionSummary::compute`
/// and interprocedural `compute_module_fnattrs` (single source of truth).
///
/// L24 + L43: Uses a two-pass fixpoint so `param_origin` converges across intra-block
/// derivations (`FieldAddr`, `IndexAddr`, `Copy`, `PtrToPtr`, `Select`, `SlicePtr`,
/// `Field`, `VariantPayload`, `ExtractWord`), non-RPO blocks, diamonds, and loop
/// back-edges (`BlockParam`) BEFORE evaluating `Return`, `Store`, `Opaque`, and `Call`
/// captures.
fn scan_local_effects_and_captures(func: &Function) -> LocalEffectScan {
    let n_insts = func.num_insts();
    let mut param_origin = vec![0u64; n_insts];
    for (pi, &p) in func.param_values.iter().enumerate() {
        if pi < 64 && p.index() < n_insts {
            param_origin[p.index()] = 1u64 << pi;
        }
    }

    let origin_of = |po: &[u64], raw: u32| -> u64 {
        let idx = raw as usize;
        if idx < po.len() { po[idx] } else { 0 }
    };

    // Pass 1: Propagate `param_origin` to a fixpoint over all blocks and CFG edges.
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let prop = match rec.op {
                    Opcode::Copy
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::SlicePtr
                    | Opcode::Field
                    | Opcode::VariantPayload
                    | Opcode::ExtractWord
                    | Opcode::Opaque => origin_of(&param_origin, rec.a),
                    Opcode::Cast
                        if crate::ir::decode_cast(rec.aux) == kfrc_body::CastKind::PtrToPtr =>
                    {
                        origin_of(&param_origin, rec.a)
                    }
                    Opcode::Select => {
                        origin_of(&param_origin, rec.a) | origin_of(&param_origin, rec.b)
                    }
                    _ => 0,
                };
                if prop != 0 {
                    let old = param_origin[v.index()];
                    let next = old | prop;
                    if next != old {
                        param_origin[v.index()] = next;
                        changed = true;
                    }
                }
            }
            block.term.for_each_target(|t| {
                let args = func.edge_arg_slice(t.args);
                let params = &func.blocks[t.block.index()].params;
                for (&arg, &bp) in args.iter().zip(params.iter()) {
                    let m = origin_of(&param_origin, arg.0);
                    if m != 0 && bp.index() < n_insts {
                        let old = param_origin[bp.index()];
                        let next = old | m;
                        if next != old {
                            param_origin[bp.index()] = next;
                            changed = true;
                        }
                    }
                }
            });
        }
    }

    // Pass 2: Evaluate writes, traps, and captures using the converged `param_origin`.
    let mut local_writes = false;
    let mut local_traps = false;
    // Any parameter passed by owned move (`Box<T>`) transfers heap-deallocation ownership
    // to the callee, so a caller must NEVER stack-promote it across a non-inlined call!
    let mut local_captured = func.owned_move_params;
    let mut has_fence_or_atomic = false;
    let mut has_general_call = false;
    let mut has_any_call = false;
    let mut direct_calls = Vec::new();

    for block in &func.blocks {
        if matches!(block.term, Terminator::Trap { .. }) {
            local_traps = true;
        }
        if let Terminator::Return(Some(rv)) = block.term {
            local_captured |= origin_of(&param_origin, rv.0);
        }
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Cast => {
                    if crate::ir::decode_cast(rec.aux) != kfrc_body::CastKind::PtrToPtr {
                        local_captured |= origin_of(&param_origin, rec.a);
                    }
                }
                Opcode::Opaque => {
                    local_captured |= origin_of(&param_origin, rec.a);
                }
                Opcode::Store => {
                    if !rec.alias.is_local() {
                        local_writes = true;
                    }
                    local_captured |= origin_of(&param_origin, rec.b);
                }
                Opcode::CopyBytes => {
                    if !rec.alias.is_local() {
                        local_writes = true;
                    }
                }
                Opcode::HeapAlloc => {
                    local_writes = true;
                }
                Opcode::HeapFree => {
                    local_writes = true;
                    // `HeapFree(ptr, sz, al)` consumes/deallocates `ptr`: it MUST capture `ptr`
                    // so callers never stack-promote a heap allocation passed into a freeing callee!
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        local_captured |= origin_of(&param_origin, raw);
                    }
                }
                Opcode::BoundsCheck => local_traps = true,
                Opcode::BinOp | Opcode::CheckedBinOp => {
                    if rec.is_pinned() {
                        local_traps = true;
                    }
                    local_captured |=
                        origin_of(&param_origin, rec.a) | origin_of(&param_origin, rec.b);
                }
                Opcode::UnaryOp => {
                    local_captured |= origin_of(&param_origin, rec.a);
                }
                Opcode::Call => {
                    has_any_call = true;
                    let callee = &func.callees[rec.aux as usize];
                    let arg_masks: Vec<u64> = func
                        .extra_slice(rec.a, rec.b)
                        .iter()
                        .map(|&raw| origin_of(&param_origin, raw))
                        .collect();
                    if callee.atomic_kind.is_some() {
                        local_writes = true;
                        has_fence_or_atomic = true;
                        for &m in &arg_masks {
                            local_captured |= m;
                        }
                    } else {
                        let sym = &callee.symbol;
                        if !sym.contains("panicking")
                            && !sym.contains("slice_index_fail")
                            && !sym.contains("index_order_fail")
                            && !sym.contains("index_end_fail")
                        {
                            has_general_call = true;
                        }
                        direct_calls.push((rec.aux as usize, arg_masks));
                    }
                }
                Opcode::CallIndirect | Opcode::InlineAsm => {
                    has_any_call = true;
                    has_general_call = true;
                    local_writes = true;
                    local_traps = true;
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        local_captured |= origin_of(&param_origin, raw);
                    }
                }
                Opcode::MakeAggregate | Opcode::MakeVariant => {
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        local_captured |= origin_of(&param_origin, raw);
                    }
                }
                Opcode::MakeSlice | Opcode::PackWords | Opcode::UpdateField => {
                    local_captured |=
                        origin_of(&param_origin, rec.a) | origin_of(&param_origin, rec.b);
                }
                Opcode::Escape => {
                    local_captured |= origin_of(&param_origin, rec.a);
                }
                Opcode::IntIntrinsic | Opcode::FloatIntrinsic | Opcode::VecOp3 => {
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        local_captured |= origin_of(&param_origin, raw);
                    }
                }
                Opcode::VecUnary => {
                    local_captured |= origin_of(&param_origin, rec.a);
                }
                Opcode::VecBinOp => {
                    local_captured |=
                        origin_of(&param_origin, rec.a) | origin_of(&param_origin, rec.b);
                }
                Opcode::Param
                | Opcode::BlockParam
                | Opcode::Const
                | Opcode::SymbolAddr
                | Opcode::TlsAddr
                | Opcode::Copy
                | Opcode::Select
                | Opcode::Field
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::SlicePtr
                | Opcode::SliceLen
                | Opcode::SlotAddr
                | Opcode::StorageLive
                | Opcode::StorageDead
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::Load
                | Opcode::Assume
                | Opcode::ExtractWord => {}
            }
        }
    }

    LocalEffectScan {
        param_origin,
        local_writes,
        local_traps,
        local_captured,
        has_fence_or_atomic,
        has_general_call,
        has_any_call,
        direct_calls,
    }
}

impl FunctionSummary {
    pub fn compute(func: &Function) -> Self {
        Self::compute_with_callees(func, |_| None)
    }

    /// Publish a freshly optimized wrapper using already proven callee effects.
    /// This does not imply purity, termination, or absence of traps.
    pub fn compute_with_callees<'a>(
        func: &Function,
        lookup: impl Fn(&str) -> Option<&'a Self>,
    ) -> Self {
        let scan = scan_local_effects_and_captures(func);
        let param_origin = &scan.param_origin;
        let mut live_insts = 0u32;
        let mut hot_insts = 0u32;
        let mut cold_insts = 0u32;
        let mut residual_hot_cost = 0u32;
        let mut residual_cold_cost = 0u32;
        let mut structural_cold_cost = 0u32;
        let mut param_const_discount = [0u16; 8];
        let mut param_sroa_discount = [0u16; 8];
        let mut param_devirt_discount = [0u16; 8];
        let mut emitted = [0u32; 2];
        let mut loop_body_insts = 0u32;
        let mut loop_has_simd = false;
        let mut loop_blocks = 0usize;
        let mut param_derived = vec![false; func.num_insts()];
        let mut param_derived_mask: Vec<u8> = vec![0u8; func.num_insts()];
        for (pi, &p) in func.param_values.iter().enumerate() {
            if p.index() < param_derived.len() {
                param_derived[p.index()] = true;
                if pi < 8 {
                    param_derived_mask[p.index()] = 1u8 << pi;
                }
            }
        }
        let mut sret_bytes = 0u16;
        let mut abi_param_regs = 0u8;
        for mode in &func.abi.args {
            match *mode {
                PassMode::Ignore => {}
                PassMode::Pair | PassMode::ScalarPair(_) => {
                    abi_param_regs = abi_param_regs.saturating_add(2);
                }
                _ => {
                    abi_param_regs = abi_param_regs.saturating_add(1);
                }
            }
        }
        if !crate::PassEnv::get().is_disabled("summary_sret_size")
            && let Some(sz) = crate::abi::sret_return_size(func)
            && sz > 0
        {
            sret_bytes = sz.min(u64::from(u16::MAX)) as u16;
        } else if func.abi.ret == PassMode::Indirect
            || func.slots.iter().any(|s| s.is_indirect_ret)
        {
            sret_bytes = func
                .deref_args
                .first()
                .copied()
                .filter(|&b| b > 0)
                .or_else(|| {
                    let ret_ty = match func.types.shape(func.return_ty) {
                        kfrc_body::TypeShape::PlaceAddress { pointee } => *pointee,
                        _ => func.return_ty,
                    };
                    func.types.size_align(ret_ty).map(|sa| sa.size as u32)
                })
                .unwrap_or(16)
                .min(u16::MAX as u32) as u16;
        }
        let mut switches_on_param = false;

        for block in &func.blocks {
            // Count dispatch separately; gotos can fall through after layout.
            let branch_insts = match &block.term {
                Terminator::Branch { .. } => 1,
                Terminator::Switch { cases, .. } => cases.len().min(4) as u32,
                _ => 0,
            };
            let count = &mut emitted[usize::from(block.infrequent())];
            *count += branch_insts;
            if block.loop_depth > 0 && !block.infrequent() {
                loop_blocks += 1;
                loop_body_insts += branch_insts;
            }
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                live_insts += 1;
                // Don't charge zero-cost `Copy` or identity `Cast`s against machine hot-inst budgets.
                let is_free = matches!(
                    rec.op,
                    Opcode::Copy
                        | Opcode::Assume
                        | Opcode::Escape
                        | Opcode::StorageLive
                        | Opcode::StorageDead
                )
                    || (rec.op == Opcode::Cast
                        && matches!(
                            crate::ir::decode_cast(rec.aux),
                            kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                        ));
                let res_cost: u32 = match rec.op {
                    Opcode::Copy
                    | Opcode::Assume
                    | Opcode::Escape
                    | Opcode::StorageLive
                    | Opcode::StorageDead
                    | Opcode::PackWords
                    | Opcode::ExtractWord
                    | Opcode::MakeSlice
                    | Opcode::SlicePtr
                    | Opcode::SliceLen
                    | Opcode::Const
                    | Opcode::Param
                    | Opcode::BlockParam
                    | Opcode::SlotAddr => 0,
                    Opcode::Cast
                        if matches!(
                            crate::ir::decode_cast(rec.aux),
                            kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                        ) =>
                    {
                        0
                    }
                    Opcode::Load => {
                        let sz = mem_access_bytes(func, func.ty(v));
                        sz.div_ceil(8).clamp(1, 4)
                    }
                    Opcode::Store => {
                        let sz = mem_access_bytes(func, func.ty(crate::ir::ValueId(rec.b)));
                        sz.div_ceil(8).clamp(1, 4)
                    }
                    Opcode::CopyBytes => 4,
                    Opcode::Call => {
                        let callee = &func.callees[rec.aux as usize];
                        if callee.atomic_kind.is_some() {
                            2
                        } else {
                            4 + rec.b.min(6)
                        }
                    }
                    Opcode::CallIndirect => 6 + rec.b.min(6),
                    Opcode::InlineAsm => 4 + rec.b.min(6),
                    Opcode::BinOp => match crate::ir::decode_binop(rec.aux) {
                        kfrc_body::BinaryOp::Div | kfrc_body::BinaryOp::Rem => 3,
                        _ => 1,
                    },
                    Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 => 1,
                    _ => 1,
                };
                let emitted_insts = match rec.op {
                    Opcode::BinOp => 1,
                    Opcode::Call | Opcode::CallIndirect => 1 + rec.b.min(6) / 2,
                    _ => res_cost,
                };
                *count = count.saturating_add(emitted_insts);
                if block.is_cold {
                    if !is_free {
                        cold_insts += 1;
                    }
                    structural_cold_cost = structural_cold_cost.saturating_add(res_cost);
                } else {
                    if !is_free {
                        hot_insts += 1;
                    }

                    if block.loop_depth > 0 {
                        if !block.infrequent() { loop_body_insts += emitted_insts; }
                        if matches!(rec.op, Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3) {
                            loop_has_simd = true;
                        }
                    }
                }
                if block.infrequent() {
                    residual_cold_cost = residual_cold_cost.saturating_add(res_cost);
                } else {
                    residual_hot_cost = residual_hot_cost.saturating_add(res_cost);
                }
                // Accumulate per-parameter SROA & devirt & const-divisor discounts!
                if !block.is_cold {
                    match rec.op {
                        Opcode::Load => {
                            let orig = if (rec.a as usize) < param_origin.len() {
                                param_origin[rec.a as usize]
                            } else {
                                0
                            };
                            if orig != 0 && (orig & (orig - 1)) == 0 {
                                let pi = orig.trailing_zeros() as usize;
                                if pi < 8 {
                                    let w = mem_access_bytes(func, func.ty(v)).div_ceil(8).clamp(1, 4) as u16;
                                    param_sroa_discount[pi] =
                                        param_sroa_discount[pi].saturating_add(w * 2).min(24);
                                }
                            }
                        }
                        Opcode::Store => {
                            let orig = if (rec.a as usize) < param_origin.len() {
                                param_origin[rec.a as usize]
                            } else {
                                0
                            };
                            if orig != 0 && (orig & (orig - 1)) == 0 {
                                let pi = orig.trailing_zeros() as usize;
                                if pi < 8 {
                                    let w = mem_access_bytes(func, func.ty(crate::ir::ValueId(rec.b)))
                                        .div_ceil(8)
                                        .clamp(1, 4) as u16;
                                    param_sroa_discount[pi] =
                                        param_sroa_discount[pi].saturating_add(w * 2).min(24);
                                }
                            }
                        }
                        Opcode::CallIndirect => {
                            if let Some(&fn_raw) = func.extra_slice(rec.a, rec.b).first() {
                                // Walk through vtable loads & fat-pointer metadata extraction
                                // (`SliceLen`/`ExtractWord`/`FieldAddr`/`Load`/`Cast`/`Copy`)
                                // so `&mut dyn FnMut` / `&dyn Trait` parameters (e.g.
                                // `hashbrown::RawTableInner::find_inner`) get full devirt credit!
                                let mut cur = fn_raw as usize;
                                let mut orig = 0u64;
                                for _ in 0..6 {
                                    if cur >= param_origin.len() {
                                        break;
                                    }
                                    if param_origin[cur] != 0 {
                                        orig = param_origin[cur];
                                        break;
                                    }
                                    let r = func.inst(crate::ir::ValueId(cur as u32));
                                    match r.op {
                                        Opcode::Copy
                                        | Opcode::Load
                                        | Opcode::FieldAddr
                                        | Opcode::SliceLen
                                        | Opcode::SlicePtr
                                        | Opcode::ExtractWord
                                        | Opcode::Field => {
                                            cur = r.a as usize;
                                        }
                                        Opcode::Cast
                                            if matches!(
                                                crate::ir::decode_cast(r.aux),
                                                kfrc_body::CastKind::PtrToPtr
                                                    | kfrc_body::CastKind::Transmute
                                            ) =>
                                        {
                                            cur = r.a as usize;
                                        }
                                        _ => break,
                                    }
                                }
                                if orig != 0 && (orig & (orig - 1)) == 0 {
                                    let pi = orig.trailing_zeros() as usize;
                                    if pi < 8 {
                                        let bonus = if block.loop_depth > 0 { 80 } else { 60 };
                                        param_devirt_discount[pi] =
                                            param_devirt_discount[pi].saturating_add(bonus).min(160);
                                    }
                                }
                            }
                        }
                        Opcode::BinOp
                            if matches!(
                                crate::ir::decode_binop(rec.aux),
                                kfrc_body::BinaryOp::Div
                                    | kfrc_body::BinaryOp::Rem
                                    | kfrc_body::BinaryOp::Shl
                                    | kfrc_body::BinaryOp::Shr
                            ) =>
                        {
                            if (rec.b as usize) < param_derived_mask.len() {
                                let m = param_derived_mask[rec.b as usize];
                                if m != 0 && (m & (m - 1)) == 0 {
                                    let pi = m.trailing_zeros() as usize;
                                    let bonus = match crate::ir::decode_binop(rec.aux) {
                                        kfrc_body::BinaryOp::Div | kfrc_body::BinaryOp::Rem => 10,
                                        _ => 3,
                                    };
                                    param_const_discount[pi] =
                                        param_const_discount[pi].saturating_add(bonus).min(48);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                match rec.op {
                    Opcode::Copy
                    | Opcode::Cast
                    | Opcode::Discriminant
                    | Opcode::ExtractWord
                    | Opcode::UnaryOp => {
                        if (rec.a as usize) < param_derived.len() && param_derived[rec.a as usize] {
                            param_derived[v.index()] = true;
                            param_derived_mask[v.index()] |= param_derived_mask[rec.a as usize];
                        }
                    }
                    Opcode::BinOp => {
                        let la = (rec.a as usize) < param_derived.len()
                            && param_derived[rec.a as usize];
                        let rb = (rec.b as usize) < param_derived.len()
                            && param_derived[rec.b as usize];
                        if la || rb {
                            param_derived[v.index()] = true;
                            if la {
                                param_derived_mask[v.index()] |= param_derived_mask[rec.a as usize];
                            }
                            if rb {
                                param_derived_mask[v.index()] |= param_derived_mask[rec.b as usize];
                            }
                        }
                    }
                    _ => {}
                }
            }
            match &block.term {
                Terminator::Switch {
                    discriminant,
                    cases,
                    ..
                } if discriminant.index() < param_derived.len()
                    && param_derived[discriminant.index()] =>
                {
                    switches_on_param = true;
                    let m = param_derived_mask[discriminant.index()];
                    if m != 0 && (m & (m - 1)) == 0 {
                        let pi = m.trailing_zeros() as usize;
                        // Switching on a constant parameter eliminates `(N-1)/N` of the switch arms!
                        let arms = cases.len().max(2) as u16;
                        let est = (arms * 6).min(64);
                        param_const_discount[pi] =
                            param_const_discount[pi].saturating_add(est).min(96);
                    }
                }
                Terminator::Branch { cond, .. }
                    if !block.is_cold && cond.index() < param_derived_mask.len() =>
                {
                    let m = param_derived_mask[cond.index()];
                    if m != 0 && (m & (m - 1)) == 0 {
                        let pi = m.trailing_zeros() as usize;
                        param_const_discount[pi] =
                            param_const_discount[pi].saturating_add(8).min(64);
                    }
                }
                _ => {}
            }
        }

        // Check return properties (identity param passthrough and return facts).
        let mut ret_param: Option<Option<u32>> = None;
        let mut ret_fact: Option<ValueFact> = None;
        let ret_is_float = matches!(func.types.shape(func.return_ty), kfrc_body::TypeShape::Float { .. });
        for block in &func.blocks {
            if let Terminator::Return(Some(rv)) = block.term {
                let rf = if ret_is_float {
                    ValueFact::Unknown
                } else {
                    extract_block_return_fact(func, block, rv)
                };
                ret_fact = Some(match ret_fact {
                    None => rf,
                    Some(prev) => join_return_facts(prev, rf),
                });
                let rec = func.inst(rv);
                let pp = if rec.op == Opcode::Param {
                    Some(rec.aux)
                } else {
                    None
                };
                ret_param = match ret_param {
                    None => Some(pp),
                    Some(prev) if prev == pp => Some(prev),
                    Some(_) => Some(None),
                };
            }
        }

        let mut captured_params = scan.local_captured;
        for (_, arg_masks) in &scan.direct_calls {
            for &m in arg_masks {
                captured_params |= m;
            }
        }
        let calls_external = scan.has_any_call;
        let may_write_memory = scan.local_writes || !scan.direct_calls.is_empty();
        let may_trap = scan.local_traps || !scan.direct_calls.is_empty();
        let has_fence_or_atomic = scan.has_fence_or_atomic;
        let has_general_call = scan.has_general_call;
        let is_pure = !may_write_memory && !may_trap && !calls_external;
        let no_write = !scan.local_writes && !has_fence_or_atomic
            && scan.direct_calls.iter().all(|(id, _)| {
                lookup(&func.callees[*id].symbol).is_some_and(|s| s.no_write)
            });
        let param_bits = if func.param_values.len() >= 64 {
            u64::MAX
        } else {
            (1u64 << func.param_values.len()) - 1
        };
        let nocapture_mask = param_bits & !captured_params;

        let loop_profile = if !func.has_loops {
            LoopProfile::None
        } else if func.single_natural_loop && loop_body_insts <= 48 {
            LoopProfile::SingleSmallLoop {
                body_insts: loop_body_insts as u16,
                is_simd: loop_has_simd,
            }
        } else if !func.single_natural_loop && (1..=6).contains(&loop_blocks) && loop_body_insts <= 48 {
            LoopProfile::CompactLoopRegion { body_insts: loop_body_insts as u16 }
        } else {
            LoopProfile::MultiOrLargeLoop
        };
        // Only grant `param_sroa_discount` for parameters that are NOT captured/escaped
        // (except param 0 when it is an indirect `sret` return buffer)!
        for pi in 0..8 {
            let is_sret0 = pi == 0 && sret_bytes > 0;
            if !is_sret0 && (nocapture_mask & (1u64 << pi)) == 0 {
                param_sroa_discount[pi] /= 2;
            }
        }

        let mut live_slot_count = 0u32;
        let mut live_slot_bytes = 0u32;
        for (si, slot) in func.slots.iter().enumerate() {
            if !func.is_slot_retired(crate::ir::SlotId(si as u32)) {
                live_slot_count = live_slot_count.saturating_add(1);
                live_slot_bytes = live_slot_bytes.saturating_add(slot.size);
            }
        }
        let has_non_numeric_asm_labels = func_has_non_numeric_asm_labels(func);
        let mut is_self_recursive = false;
        let mut calls_drop_glue = false;
        for &(ci, _) in &scan.direct_calls {
            if let Some(cdecl) = func.callees.get(ci) {
                if cdecl.symbol == func.symbol {
                    is_self_recursive = true;
                }
                if cdecl.symbol.contains("drop_in_place") || cdecl.symbol.contains("::drop") {
                    calls_drop_glue = true;
                }
            }
        }

        let is_cold_heavy_slowpath = (cold_insts > 0 && hot_insts == 0)
            || (residual_cold_cost >= 24 && residual_cold_cost > residual_hot_cost.saturating_mul(2))
            || (structural_cold_cost >= 48 && live_insts > 40);
        let mut summary = Self {
            symbol: func.symbol.clone(),
            live_insts,
            hot_insts,
            emitted_hot: emitted[0],
            emitted_cold: emitted[1],
            residual_hot_cost,
            residual_cold_cost,
            sret_bytes,
            abi_param_regs,
            param_const_discount,
            param_sroa_discount,
            param_devirt_discount,
            loop_profile,
            is_cold_heavy_slowpath,
            block_count: func.blocks.len() as u32,
            has_loops: func.has_loops,
            is_pure,
            calls_external,
            atomic_or_leaf_dispatcher: !has_general_call,
            switches_on_param,
            return_fact: ret_fact.unwrap_or(ValueFact::Unknown),
            fast_exit: if sret_bytes == 0 {
                compute_fast_exit_rule(func)
            } else {
                None
            },
            // Only mark a function as an identity `passthrough_param` wrapper if it is genuinely
            // pure, loop-free, and trivial (`hot_insts <= 8`) — NEVER a side-effecting `sret`
            // function that writes to `*param_0` and returns `param_0` in `%rax`!
            passthrough_param: if is_pure && !func.has_loops && hot_insts <= 8 {
                ret_param.flatten()
            } else {
                None
            },
            no_write,
            nocapture_mask,
            nounwind: !may_trap && !calls_external,
            slot_count: live_slot_count.min(u16::MAX as u32) as u16,
            slot_bytes: live_slot_bytes,
            c_variadic: func.abi.c_variadic,
            has_non_numeric_asm_labels,
            is_self_recursive,
            calls_drop_glue,
            fingerprint: 0,
        };
        let mut h = FxHasher::default();
        summary.hash(&mut h);
        summary.fingerprint = h.finish();
        summary
    }

    /// Rehash `fingerprint` after interprocedural `fnattr` refinement.
    pub fn refresh_fingerprint(&mut self) {
        self.fingerprint = 0;
        let mut h = FxHasher::default();
        self.hash(&mut h);
        self.fingerprint = h.finish();
    }
}

/// Detect whether any `InlineAsm` template in `func` defines a non-numeric assembly label
/// (e.g. `.Lfoo:`, `skip_loop:`, `my_sym:`), which cannot be safely duplicated within the
/// same object file. Purely numeric GAS directional labels (`1:`, `2:`) are allowed.
pub fn func_has_non_numeric_asm_labels(func: &Function) -> bool {
    for asm in &func.inline_asms {
        let mut combined = String::new();
        for piece in &asm.template {
            if let kfrc_body::AsmTemplatePiece::Str(s) = piece {
                combined.push_str(s);
            } else {
                combined.push(' ');
            }
        }
        for stmt in combined.split(['\n', ';']) {
            let trimmed = stmt.trim_start();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.starts_with("//")
                || trimmed.starts_with("/*")
            {
                continue;
            }
            if let Some(colon) = trimmed.find(':') {
                let label = &trimmed[..colon];
                if !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'))
                    && !label.bytes().all(|b| b.is_ascii_digit())
                {
                    return true;
                }
            }
        }
    }
    false
}

fn compute_fast_exit_rule(func: &Function) -> Option<FastExitRule> {
    let b0 = func.blocks.first()?;
    if b0.insts.len() > 32 {
        return None;
    }
    let is_pure_entry_op = |op: Opcode, aux: u32| -> bool {
        match op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::Copy
            | Opcode::SliceLen
            | Opcode::ExtractWord
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::UnaryOp
            | Opcode::Cast
            | Opcode::Select
            | Opcode::Assume => true,
            Opcode::BinOp => !crate::ir::decode_binop(aux).may_trap(),
            _ => false,
        }
    };
    for &v in &b0.insts {
        let r = func.inst(v);
        if !r.is_dead() && !is_pure_entry_op(r.op, r.aux) {
            return None;
        }
    }
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = b0.term
    else {
        return None;
    };

    let const_val = |v: crate::ir::ValueId| -> Option<u64> {
        if !v.is_valid() || v.index() >= func.num_insts() {
            return None;
        }
        if let ValueFact::Const(c) = func.fact(v) {
            return Some(c);
        }
        let r = func.inst(v);
        if r.op == Opcode::Const
            && let crate::ir::ConstData::Scalar(c) = func.consts[r.aux as usize]
        {
            return Some(c as u64);
        }
        None
    };

    let pure_const_return = |tgt: crate::ir::JumpTarget| -> Option<u64> {
        let tb = &func.blocks[tgt.block.index()];
        if tb.insts.len() > 8 {
            return None;
        }
        for &v in &tb.insts {
            let r = func.inst(v);
            if !r.is_dead() && !is_pure_entry_op(r.op, r.aux) {
                return None;
            }
        }
        let Terminator::Return(Some(rv)) = tb.term else {
            return None;
        };
        if let Some(c) = const_val(rv) {
            return Some(c);
        }
        let rrec = func.inst(rv);
        if rrec.op == Opcode::BlockParam {
            let args = func.edge_arg_slice(tgt.args);
            if let Some(&arg) = args.get(rrec.aux as usize) {
                return const_val(arg);
            }
        }
        None
    };

    let (ret_val, on_then) = if let Some(c) = pure_const_return(then_target) {
        (c, true)
    } else if let Some(c) = pure_const_return(else_target) {
        (c, false)
    } else {
        return None;
    };

    let crec = func.inst(cond);
    if crec.is_dead() || crec.op != Opcode::BinOp {
        return None;
    }
    let base_cmp = match crate::ir::decode_binop(crec.aux) {
        kfrc_body::BinaryOp::Eq => FastExitCmp::Eq,
        kfrc_body::BinaryOp::Ne => FastExitCmp::Ne,
        kfrc_body::BinaryOp::Lt => FastExitCmp::Lt,
        kfrc_body::BinaryOp::Le => FastExitCmp::Le,
        kfrc_body::BinaryOp::Gt => FastExitCmp::Gt,
        kfrc_body::BinaryOp::Ge => FastExitCmp::Ge,
        _ => return None,
    };
    let mut op = if on_then { base_cmp } else { base_cmp.invert() };
    let signed = crec.is_signed();

    let trace_param = |mut v: crate::ir::ValueId| -> Option<(u8, Option<u8>)> {
        let mut word: Option<u8> = None;
        for _ in 0..4 {
            if !v.is_valid() || v.index() >= func.num_insts() {
                return None;
            }
            let r = func.inst(v);
            match r.op {
                Opcode::Copy => v = crate::ir::ValueId(r.a),
                Opcode::Param => {
                    let pi = u8::try_from(r.aux).ok()?;
                    return Some((pi, word));
                }
                Opcode::SliceLen if word.is_none() => {
                    word = Some(1);
                    v = crate::ir::ValueId(r.a);
                }
                Opcode::ExtractWord if word.is_none() && r.aux <= 1 => {
                    word = Some(r.aux as u8);
                    v = crate::ir::ValueId(r.a);
                }
                // L15: Map logical `Field` index to physical ABI pair word ONLY when verified
                // against exact `abi_pair` and `field_offset` (never assume `r.aux == word`).
                Opcode::Field if word.is_none() => {
                    let src_v = crate::ir::ValueId(r.a);
                    let src_ty = func.ty(src_v);
                    let dst_ty = func.ty(v);
                    let [f0, f1] = func.types.abi_pair(src_ty)?;
                    let off = crate::abi::field_byte_offset_in(&func.types, src_ty, None, r.aux)?;
                    let dst_sz = func.types.size_align(dst_ty)?.size;
                    let f0_sz = func.types.size_align(f0.ty).map_or(8, |sa| sa.size);
                    let f1_sz = func.types.size_align(f1.ty).map_or(8, |sa| sa.size);
                    if off == f0.offset && dst_sz == f0_sz {
                        word = Some(0);
                        v = src_v;
                    } else if off == f1.offset && dst_sz == f1_sz {
                        word = Some(1);
                        v = src_v;
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        None
    };

    let a = crate::ir::ValueId(crec.a);
    let b = crate::ir::ValueId(crec.b);
    // L5: Exclude IEEE-754 float comparisons and sign-extend narrow signed constants (`i8`/`i16`/`i32`).
    if matches!(func.types.shape(func.ty(a)), kfrc_body::TypeShape::Float { .. })
        || matches!(func.types.shape(func.ty(b)), kfrc_body::TypeShape::Float { .. })
    {
        return None;
    }
    let sext_if_signed = |val: u64| -> Option<u64> {
        if !signed {
            return Some(val);
        }
        let (bits, true) = func.scalar_int_info(func.ty(a))? else {
            return None;
        };
        if bits < 64 {
            let sh = 64 - bits;
            Some((((val as i64) << sh) >> sh) as u64)
        } else {
            Some(val)
        }
    };
    let (lhs_param, lhs_word, rhs) = if let Some((pi, pw)) = trace_param(a) {
        if let Some(c) = const_val(b) {
            (pi, pw, FastExitRhs::Const(sext_if_signed(c)?))
        } else if let Some((pj, qj)) = trace_param(b) {
            if signed && func.scalar_int_info(func.ty(a)).is_none() {
                return None;
            }
            (pi, pw, FastExitRhs::Param { idx: pj, word: qj })
        } else {
            return None;
        }
    } else if let Some((pi, pw)) = trace_param(b)
        && let Some(c) = const_val(a)
    {
        op = op.swap();
        (pi, pw, FastExitRhs::Const(sext_if_signed(c)?))
    } else {
        return None;
    };

    Some(FastExitRule {
        lhs_param,
        lhs_word,
        rhs,
        op,
        signed,
        ret_val,
    })
}

fn resolve_return_value(func: &Function, block: &crate::ir::BlockData, mut v: ValueId) -> ValueId {
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            break;
        }
        let rec = func.inst(v);
        if rec.op == Opcode::Copy {
            v = ValueId(rec.a);
            continue;
        }
        // Trace 1-hop same-block `Store(SlotAddr(sid), sv) -> Load(SlotAddr(sid))` when no
        // intervening memory write or call occurs between the store and load (common for
        // un-promoted MIR `_0 = Result::Ok(())` return slots prior to SROA).
        if rec.op == Opcode::Load && rec.aux == 0 {
            let ptr = ValueId(rec.a);
            if ptr.is_valid()
                && ptr.index() < func.num_insts()
                && func.inst(ptr).op == Opcode::SlotAddr
            {
                let sid = func.inst(ptr).aux;
                if let Some(load_pos) = block.insts.iter().rposition(|&iv| iv == v) {
                    let mut found = None;
                    for &prev in block.insts[..load_pos].iter().rev() {
                        let prec = func.inst(prev);
                        if prec.is_dead() {
                            continue;
                        }
                        if prec.op == Opcode::Store && prec.aux == 0 {
                            let sp = ValueId(prec.a);
                            if sp.is_valid()
                                && sp.index() < func.num_insts()
                                && func.inst(sp).op == Opcode::SlotAddr
                                && func.inst(sp).aux == sid
                            {
                                let sv = ValueId(prec.b);
                                if func.ty(sv) == func.ty(v) {
                                    found = Some(sv);
                                }
                                break;
                            }
                        }
                        if matches!(
                            prec.op,
                            Opcode::Store
                                | Opcode::CopyBytes
                                | Opcode::Call
                                | Opcode::CallIndirect
                                | Opcode::InlineAsm
                                | Opcode::HeapFree
                        ) {
                            break;
                        }
                    }
                    if let Some(sv) = found {
                        v = sv;
                        continue;
                    }
                }
            }
        }
        break;
    }
    v
}

fn extract_block_return_fact(func: &Function, block: &crate::ir::BlockData, rv: ValueId) -> ValueFact {
    let f_direct = func.fact(rv);
    if f_direct != ValueFact::Unknown {
        return f_direct;
    }
    let resolved = resolve_return_value(func, block, rv);
    let f_res = func.fact(resolved);
    if f_res != ValueFact::Unknown {
        return f_res;
    }
    if !resolved.is_valid() || resolved.index() >= func.num_insts() {
        return ValueFact::Unknown;
    }
    let rec = func.inst(resolved);
    match rec.op {
        Opcode::MakeVariant => ValueFact::KnownVariant(rec.aux),
        Opcode::Const => {
            if let Some(ConstData::Scalar(c)) = func.consts.get(rec.aux as usize)
                && *c <= u128::from(u64::MAX)
                && !matches!(
                    func.types.shape(func.ty(resolved)),
                    kfrc_body::TypeShape::Float { .. }
                )
            {
                ValueFact::Const(*c as u64)
            } else {
                ValueFact::Unknown
            }
        }
        _ => ValueFact::Unknown,
    }
}

fn join_return_facts(a: ValueFact, b: ValueFact) -> ValueFact {
    if a == b {
        return a;
    }
    match (a, b) {
        (ValueFact::Const(x), ValueFact::Const(y)) => ValueFact::UnsignedRange {
            min: x.min(y),
            max: x.max(y),
        },
        (ValueFact::Const(x), ValueFact::UnsignedRange { min, max })
        | (ValueFact::UnsignedRange { min, max }, ValueFact::Const(x)) => ValueFact::UnsignedRange {
            min: min.min(x),
            max: max.max(x),
        },
        (
            ValueFact::UnsignedRange { min: a0, max: a1 },
            ValueFact::UnsignedRange { min: b0, max: b1 },
        ) => ValueFact::UnsignedRange {
            min: a0.min(b0),
            max: a1.max(b1),
        },
        (ValueFact::NonNull, ValueFact::Const(c)) | (ValueFact::Const(c), ValueFact::NonNull)
            if c != 0 =>
        {
            ValueFact::NonNull
        }
        (ValueFact::NonNull, ValueFact::UnsignedRange { min, .. })
        | (ValueFact::UnsignedRange { min, .. }, ValueFact::NonNull)
            if min >= 1 =>
        {
            ValueFact::NonNull
        }
        _ => ValueFact::Unknown,
    }
}

impl FunctionSummary {

    /// Compute `(net_growth, savings_plus_discount)` in residual machine work units for a callsite.
    ///
    /// - `arg_const_mask`: bit `i` set if argument `i` (`0..8`) is `Const` or `KnownVariant`.
    /// - `arg_slot_mask`: bit `i` set if argument `i` (`0..8`) is an unescaped local `SlotAddr` / `sret`.
    /// - `arg_fn_mask`: bit `i` set if argument `i` (`0..8`) is a statically known function symbol.
    pub fn call_site_net_growth(
        &self,
        arg_const_mask: u8,
        arg_slot_mask: u8,
        arg_fn_mask: u8,
        callsite_in_loop: bool,
    ) -> (u32, u32) {
        let sret_words = u32::from(self.sret_bytes).div_ceil(8);
        let call_boundary_savings = 4
            + u32::from(self.abi_param_regs) / 2
            + sret_words
            + if callsite_in_loop { 3 } else { 0 };
        let mut discount = 0u32;
        for i in 0..8 {
            let bit = 1u8 << i;
            if (arg_const_mask & bit) != 0 {
                discount += u32::from(self.param_const_discount[i]);
            }
            if (arg_slot_mask & bit) != 0 {
                discount += u32::from(self.param_sroa_discount[i]);
            }
            if (arg_fn_mask & bit) != 0 {
                discount += u32::from(self.param_devirt_discount[i]);
            }
        }
        let raw_cost = self.residual_hot_cost + self.residual_cold_cost / 4;
        let total_savings = call_boundary_savings + discount;
        (raw_cost.saturating_sub(total_savings), total_savings)
    }

}

/// Module-level greatest-fixpoint interprocedural `fnattr` solver (inspired by
/// `forge-opt/src/fnattr.rs`).
///
/// Refines `no_write`, `nocapture_mask`, and `nounwind` across direct call edges
/// inside the crate so `forward.rs` `mem_cache`, escape tracking, and `loops.rs` LICM/promote
/// stay alive across calls to non-writing / non-capturing helpers.
pub fn compute_module_fnattrs(
    irs: &HashMap<String, Function>,
    summaries: &mut HashMap<String, FunctionSummary>,
) {
    struct LocalFacts {
        symbol: String,
        /// Call edges `(callee_idx, arg_param_origin_masks)`
        calls: Vec<(usize, Vec<u64>)>,
        local_writes: bool,
        local_traps: bool,
        local_captured: u64,
        param_bits: u64,
    }

    let syms: Vec<String> = irs.keys().cloned().collect();
    if syms.is_empty() {
        return;
    }
    let mut sym_to_idx: HashMap<&str, usize> = HashMap::default();
    for (i, s) in syms.iter().enumerate() {
        sym_to_idx.insert(s.as_str(), i);
    }

    let mut locals: Vec<LocalFacts> = Vec::with_capacity(syms.len());
    for sym in &syms {
        let func = &irs[sym];
        let scan = scan_local_effects_and_captures(func);
        let mut local_writes = scan.local_writes;
        let mut local_traps = scan.local_traps;
        let mut local_captured = scan.local_captured;
        let mut calls = Vec::new();
        for (callee_idx, arg_masks) in scan.direct_calls {
            let callee = &func.callees[callee_idx];
            if let Some(&target_idx) = sym_to_idx.get(callee.symbol.as_str()) {
                calls.push((target_idx, arg_masks));
            } else {
                // Unknown external call: conservative write, trap, capture all args.
                local_writes = true;
                local_traps = true;
                for &m in &arg_masks {
                    local_captured |= m;
                }
            }
        }
        let param_bits = if func.param_values.len() >= 64 {
            u64::MAX
        } else {
            (1u64 << func.param_values.len()) - 1
        };
        locals.push(LocalFacts {
            symbol: sym.clone(),
            calls,
            local_writes,
            local_traps,
            local_captured,
            param_bits,
        });
    }

    // Greatest fixpoint: start optimistic from local facts, monotonically clear bits across calls.
    let n = locals.len();
    let mut no_write: Vec<bool> = locals.iter().map(|l| !l.local_writes).collect();
    let mut nounwind: Vec<bool> = locals.iter().map(|l| !l.local_traps).collect();
    let mut nocapture: Vec<u64> = locals
        .iter()
        .map(|l| l.param_bits & !l.local_captured)
        .collect();

    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..n {
            for &(ci, ref arg_masks) in &locals[i].calls {
                if no_write[i] && !no_write[ci] {
                    no_write[i] = false;
                    changed = true;
                }
                if nounwind[i] && !nounwind[ci] {
                    nounwind[i] = false;
                    changed = true;
                }
                let c_nc = nocapture[ci];
                let mut newly_cap = 0u64;
                for (ai, &am) in arg_masks.iter().enumerate() {
                    if am != 0 && (ai >= 64 || (c_nc & (1u64 << ai)) == 0) {
                        newly_cap |= am;
                    }
                }
                let next_nc = nocapture[i] & !newly_cap;
                if next_nc != nocapture[i] {
                    nocapture[i] = next_nc;
                    changed = true;
                }
            }
        }
    }

    // Interprocedural tail-return `return_fact` propagation (`ipa_return_fact`):
    // propagates proven single-variant / constant return facts (e.g. `<Vec<u8> as Write>::write_all`
    // -> `<&mut Vec<u8> as Write>::write_all` -> `Formatter::write_*` all unconditionally returning
    // `Ok(())`) so callers fold dead `Err` branches and price infallible wrappers accurately.
    let mut prop_ret_facts: Vec<ValueFact> = syms
        .iter()
        .map(|s| summaries.get(s).map_or(ValueFact::Unknown, |sum| sum.return_fact))
        .collect();
    if !crate::PassEnv::get().is_disabled("ipa_return_fact") {
        #[derive(Clone, Copy)]
        enum RetSource {
            Fixed(ValueFact),
            FromCall(usize),
        }
        let mut ret_sources: Vec<Option<Vec<RetSource>>> = vec![None; n];
        for (i, sym) in syms.iter().enumerate() {
            if prop_ret_facts[i] != ValueFact::Unknown {
                continue;
            }
            let func = &irs[sym];
            if matches!(
                func.types.shape(func.return_ty),
                kfrc_body::TypeShape::Float { .. }
            ) {
                continue;
            }
            let mut srcs = Vec::new();
            let mut ok = true;
            let mut has_call_dep = false;
            for block in &func.blocks {
                match block.term {
                    Terminator::Return(Some(rv)) => {
                        let local_f = extract_block_return_fact(func, block, rv);
                        if local_f != ValueFact::Unknown {
                            srcs.push(RetSource::Fixed(local_f));
                            continue;
                        }
                        let resolved = resolve_return_value(func, block, rv);
                        let rec = func.inst(resolved);
                        if rec.op == Opcode::Call
                            && func.ty(resolved) == func.return_ty
                            && let Some(cdecl) = func.callees.get(rec.aux as usize)
                            && let Some(&ci) = sym_to_idx.get(cdecl.symbol.as_str())
                            && let Some(cfunc) = irs.get(&syms[ci])
                            && cfunc.abi.ret == func.abi.ret
                            && cfunc.types.size_align(cfunc.return_ty)
                                == func.types.size_align(func.return_ty)
                        {
                            srcs.push(RetSource::FromCall(ci));
                            has_call_dep = true;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    Terminator::Return(None) => {
                        ok = false;
                        break;
                    }
                    _ => {}
                }
            }
            if ok && has_call_dep && !srcs.is_empty() {
                ret_sources[i] = Some(srcs);
            }
        }
        for _ in 0..16 {
            let mut rchanged = false;
            for i in 0..n {
                let Some(srcs) = &ret_sources[i] else {
                    continue;
                };
                if prop_ret_facts[i] != ValueFact::Unknown {
                    continue;
                }
                let mut acc: Option<ValueFact> = None;
                let mut all_ready = true;
                for s in srcs {
                    let f = match *s {
                        RetSource::Fixed(vf) => vf,
                        RetSource::FromCall(ci) => prop_ret_facts[ci],
                    };
                    if f == ValueFact::Unknown {
                        all_ready = false;
                        break;
                    }
                    acc = Some(match acc {
                        None => f,
                        Some(prev) => join_return_facts(prev, f),
                    });
                }
                if all_ready
                    && let Some(joined) = acc
                    && joined != ValueFact::Unknown
                {
                    prop_ret_facts[i] = joined;
                    rchanged = true;
                }
            }
            if !rchanged {
                break;
            }
        }
    }

    for (i, l) in locals.iter().enumerate() {
        if let Some(sum) = summaries.get_mut(&l.symbol) {
            let mut updated = false;
            if sum.no_write != no_write[i] {
                sum.no_write = no_write[i];
                updated = true;
            }
            if sum.nounwind != nounwind[i] {
                sum.nounwind = nounwind[i];
                updated = true;
            }
            if sum.nocapture_mask != nocapture[i] {
                sum.nocapture_mask = nocapture[i];
                updated = true;
            }
            if sum.return_fact == ValueFact::Unknown && prop_ret_facts[i] != ValueFact::Unknown {
                sum.return_fact = prop_ret_facts[i];
                updated = true;
            }
            if updated {
                sum.refresh_fingerprint();
            }
        }
    }
}


/// Exact byte width that `isel.rs` loads or stores for `ty` (shared single source of truth
/// for both ISel and parameterized function merging).
pub fn mem_access_bytes(func: &Function, ty: TyId) -> u32 {
    if let Some(bits) = func.vec_width_bits(ty) {
        return u32::from(bits / 8);
    }
    let sa = func.types.size_align(ty).map_or(8, |s| s.size);
    if sa == 0 {
        0
    } else if sa > 8 && sa <= 16 {
        sa as u32
    } else if let Some((bits, _)) = func.scalar_int_info(ty) {
        (bits.div_ceil(8)).clamp(1, 8) as u32
    } else {
        sa.min(8) as u32
    }
}

