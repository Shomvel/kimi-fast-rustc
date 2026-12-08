//! Tracked query oracle (F14 closure), semantic summaries, FuncTier classification,
//! Layout-Shape polymorphism (`ShapeKey`), and function-level content-addressed `CodeCache`.
//!
//! Absorbs Issue #24 P0.4, P0.5 (`FuncTier`), P1.2 (Shape Polymorphism), and P1.5 (CodeCache & Safe ICF).

use std::cell::RefCell;
use std::hash::{Hash, Hasher};

use kfrc_body::fx_hash::{FxHasher, HashMap};
use kfrc_body::{EncodedFunction, PassMode, RecordedTypes, SizeAlign, TyId, TypeOracle, TypeShape};

use crate::ir::{CallingConv, Function, Opcode, Terminator, ValueFact};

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
    pub may_write_memory: bool,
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
    let mut local_captured = 0u64;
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
                Opcode::HeapAlloc | Opcode::HeapFree => {
                    local_writes = true;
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
        let scan = scan_local_effects_and_captures(func);
        let param_origin = &scan.param_origin;
        let mut live_insts = 0u32;
        let mut hot_insts = 0u32;
        let mut cold_insts = 0u32;
        let mut residual_hot_cost = 0u32;
        let mut residual_cold_cost = 0u32;
        let mut param_const_discount = [0u16; 8];
        let mut param_sroa_discount = [0u16; 8];
        let mut param_devirt_discount = [0u16; 8];
        let mut loop_block_count = 0u32;
        let mut loop_body_insts = 0u32;
        let mut loop_has_simd = false;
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
        if func.abi.ret == PassMode::Indirect
            || func.slots.iter().any(|s| s.is_indirect_ret)
        {
            sret_bytes = func
                .deref_args
                .first()
                .copied()
                .filter(|&b| b > 0)
                .or_else(|| {
                    func.types
                        .size_align(func.return_ty)
                        .map(|sa| sa.size as u32)
                })
                .unwrap_or(16)
                .min(u16::MAX as u32) as u16;
        }
        let mut switches_on_param = false;

        for block in &func.blocks {
            if block.loop_depth > 0 && !block.is_cold {
                loop_block_count += 1;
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
                if block.is_cold {
                    if !is_free {
                        cold_insts += 1;
                    }
                    residual_cold_cost = residual_cold_cost.saturating_add(res_cost);
                } else {
                    if !is_free {
                        hot_insts += 1;
                    }
                    residual_hot_cost = residual_hot_cost.saturating_add(res_cost);
                    if block.loop_depth > 0 {
                        if !is_free {
                            loop_body_insts += 1;
                        }
                        if matches!(rec.op, Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3) {
                            loop_has_simd = true;
                        }
                    }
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
                            if let Some(&fn_raw) = func.extra_slice(rec.a, rec.b).first()
                                && (fn_raw as usize) < param_origin.len()
                            {
                                let orig = param_origin[fn_raw as usize];
                                if orig != 0 && (orig & (orig - 1)) == 0 {
                                    let pi = orig.trailing_zeros() as usize;
                                    if pi < 8 {
                                        param_devirt_discount[pi] =
                                            param_devirt_discount[pi].saturating_add(40).min(80);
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
                    func.fact(rv)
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
        let no_write = !may_write_memory && !has_fence_or_atomic && !calls_external;
        let param_bits = if func.param_values.len() >= 64 {
            u64::MAX
        } else {
            (1u64 << func.param_values.len()) - 1
        };
        let nocapture_mask = param_bits & !captured_params;

        let loop_profile = if !func.has_loops {
            LoopProfile::None
        } else if loop_block_count <= 6 && loop_body_insts <= 48 {
            LoopProfile::SingleSmallLoop {
                body_insts: loop_body_insts as u16,
                is_simd: loop_has_simd,
            }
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

        let is_cold_heavy_slowpath = (cold_insts > 0 && hot_insts == 0)
            || (residual_cold_cost >= 24 && residual_cold_cost > residual_hot_cost.saturating_mul(2))
            || (residual_cold_cost >= 48 && live_insts > 40);
        let mut summary = Self {
            symbol: func.symbol.clone(),
            live_insts,
            hot_insts,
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
            may_write_memory,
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
            if updated {
                sum.refresh_fingerprint();
            }
        }
    }
}

/// Canonical Layout-Shape key for Shape Polymorphism (Issue #24 P1.2: Swift Witness + Go GC-Shape).
///
/// Two distinct monomorphized functions (e.g., `Vec<*const Foo>::len` and `Vec<*const Bar>::len`,
/// or `slice_get::<u64>` and `slice_get::<i64>`) with identical physical ABI layout, slot sizes,
/// and normalized opcode/control structure share the exact same `ShapeKey` and can share one
/// compiled machine-code body via Safe ICF / alias export!
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ShapeKey {
    pub param_modes: Vec<PassMode>,
    pub param_sizes: Vec<Option<SizeAlign>>,
    pub ret_mode: PassMode,
    pub ret_size: Option<SizeAlign>,
    pub calling_conv: CallingConv,
    pub normalized_ir_hash: u64,
    pub normalized_ir_hash_hi: u64,
}

impl ShapeKey {
    pub fn compute(func: &Function) -> Self {
        let param_sizes = func
            .param_tys
            .iter()
            .map(|&ty| func.types.size_align(ty))
            .collect();
        let ret_size = func.types.size_align(func.return_ty);

        // Hash the normalized IR structure independent of nominal ADT names or symbol name,
        // using two independent seeds (128-bit digest) AND hashing EVERY operand in exact order
        // (including Call/CallIndirect/extra-slice args and Switch edge arguments).
        let mut h = FxHasher::default();
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        macro_rules! feed {
            ($x:expr) => {{
                let v = $x;
                v.hash(&mut h);
                v.hash(&mut h2);
            }};
        }
        feed!(func.calling_conv);
        func.abi.hash(&mut h);
        func.abi.hash(&mut h2);
        func.target_features.hash(&mut h);
        func.target_features.hash(&mut h2);
        feed!(func.blocks.len());
        feed!(func.slots.len());
        for slot in &func.slots {
            feed!(slot.size);
            feed!(slot.align);
            feed!(slot.alias.0);
        }
        for block in &func.blocks {
            feed!(block.params.len());
            for &pv in &block.params {
                feed!(pv.0);
                if let Some(sa) = func.types.size_align(func.ty(pv)) {
                    feed!(sa);
                }
                if let Some(bits) = func.vec_width_bits(func.ty(pv)) {
                    feed!(3u8);
                    feed!(bits);
                } else if let Some((bits, signed)) = func.scalar_int_info(func.ty(pv)) {
                    feed!(1u8);
                    feed!(bits);
                    feed!(signed);
                } else if let TypeShape::Float { bits } = func.types.shape(func.ty(pv)) {
                    feed!(2u8);
                    feed!(*bits);
                } else {
                    feed!(0u8);
                }
            }
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                feed!(v.0);
                feed!(rec.op as u8);
                feed!(rec.flags);
                feed!(rec.alias.0);
                match rec.op {
                    Opcode::Const => {
                        match &func.consts[rec.aux as usize] {
                            crate::ir::ConstData::SymbolAddress { symbol, addend } => {
                                0x5Au8.hash(&mut h);
                                0x5Au8.hash(&mut h2);
                                func.symbols[symbol.index()].hash(&mut h);
                                func.symbols[symbol.index()].hash(&mut h2);
                                addend.hash(&mut h);
                                addend.hash(&mut h2);
                            }
                            other => {
                                other.hash(&mut h);
                                other.hash(&mut h2);
                            }
                        }
                    }
                    Opcode::Call => {
                        let callee = &func.callees[rec.aux as usize];
                        callee.symbol.hash(&mut h);
                        callee.symbol.hash(&mut h2);
                        callee.abi.hash(&mut h);
                        callee.abi.hash(&mut h2);
                        feed!(callee.calling_conv);
                        feed!(callee.atomic_kind);
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::IntIntrinsic => {
                        if let Some(intr) = func.intrinsics.get(rec.aux as usize) {
                            intr.hash(&mut h);
                            intr.hash(&mut h2);
                        } else {
                            feed!(rec.aux);
                        }
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::CallIndirect => {
                        if let Some(abi) = func.indirect_abis.get(rec.aux as usize) {
                            abi.hash(&mut h);
                            abi.hash(&mut h2);
                        } else {
                            feed!(rec.aux);
                        }
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::InlineAsm => {
                        if let Some(asm) = func.inline_asms.get(rec.aux as usize) {
                            asm.hash(&mut h);
                            asm.hash(&mut h2);
                        } else {
                            feed!(rec.aux);
                        }
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::SymbolAddr | Opcode::TlsAddr => {
                        func.symbols[rec.aux as usize].hash(&mut h);
                        func.symbols[rec.aux as usize].hash(&mut h2);
                    }
                    op if op.uses_extra_slice() => {
                        feed!(rec.aux);
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    _ => {
                        feed!(rec.aux);
                        feed!(rec.a);
                        feed!(rec.b);
                    }
                }
                if let Some(sa) = func.types.size_align(func.ty(v)) {
                    feed!(sa);
                }
                if let Some(bits) = func.vec_width_bits(func.ty(v)) {
                    feed!(3u8);
                    feed!(bits);
                } else if let Some((bits, signed)) = func.scalar_int_info(func.ty(v)) {
                    feed!(1u8);
                    feed!(bits);
                    feed!(signed);
                } else if let TypeShape::Float { bits } = func.types.shape(func.ty(v)) {
                    feed!(2u8);
                    feed!(*bits);
                } else {
                    feed!(0u8);
                }
            }
            match &block.term {
                Terminator::Goto(t) => {
                    feed!(0u8);
                    feed!(t.block.0);
                    let ea = func.edge_arg_slice(t.args);
                    ea.hash(&mut h);
                    ea.hash(&mut h2);
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    feed!(1u8);
                    feed!(cond.0);
                    feed!(then_target.block.0);
                    let ta = func.edge_arg_slice(then_target.args);
                    ta.hash(&mut h);
                    ta.hash(&mut h2);
                    feed!(else_target.block.0);
                    let ea = func.edge_arg_slice(else_target.args);
                    ea.hash(&mut h);
                    ea.hash(&mut h2);
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    feed!(2u8);
                    feed!(discriminant.0);
                    feed!(cases.len());
                    for &(val, t) in cases {
                        feed!(val);
                        feed!(t.block.0);
                        let ca = func.edge_arg_slice(t.args);
                        ca.hash(&mut h);
                        ca.hash(&mut h2);
                    }
                    feed!(otherwise.block.0);
                    let oa = func.edge_arg_slice(otherwise.args);
                    oa.hash(&mut h);
                    oa.hash(&mut h2);
                }
                Terminator::Return(rv) => {
                    feed!(3u8);
                    rv.hash(&mut h);
                    rv.hash(&mut h2);
                }
                Terminator::Trap { reason } => {
                    feed!(4u8);
                    reason.hash(&mut h);
                    reason.hash(&mut h2);
                }
                Terminator::Unreachable => {
                    feed!(5u8);
                }
            }
        }

        Self {
            param_modes: func.abi.args.clone(),
            param_sizes,
            ret_mode: func.abi.ret,
            ret_size,
            calling_conv: func.calling_conv,
            normalized_ir_hash: h.finish(),
            normalized_ir_hash_hi: h2.finish(),
        }
    }
}

/// Recorded dependency closure for F14 soundness (Issue #24 P0.4).
///
/// Every layout query, niche/enum layout query, and callee summary read during
/// compilation is automatically recorded here and hashed into `CacheKey`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryDeps {
    pub layout_queries: Vec<(u32, Option<SizeAlign>)>,
    pub field_offset_queries: Vec<(u32, Option<u32>, u32, u64)>,
    pub callee_summaries: Vec<(String, u64)>,
}

/// Controlled oracle wrapper enforcing that all layout & summary reads register into `QueryDeps`.
pub struct TrackedQueryOracle<'a> {
    types: &'a RecordedTypes,
    summaries: &'a HashMap<String, FunctionSummary>,
    deps: RefCell<QueryDeps>,
}

impl<'a> TrackedQueryOracle<'a> {
    pub fn new(types: &'a RecordedTypes, summaries: &'a HashMap<String, FunctionSummary>) -> Self {
        Self {
            types,
            summaries,
            deps: RefCell::new(QueryDeps::default()),
        }
    }

    pub fn size_align(&self, ty: TyId) -> Option<SizeAlign> {
        let ans = self.types.size_align(ty);
        self.deps.borrow_mut().layout_queries.push((ty.0, ans));
        ans
    }

    pub fn field_offset(&self, ty: TyId, variant: Option<u32>, field: u32) -> u64 {
        let off = self
            .types
            
            .aggregate(ty)
            .and_then(|agg| {
                if let Some(v) = variant {
                    agg.variants.get(v as usize)?.get(field as usize)
                } else {
                    agg.fields.get(field as usize)
                }
            })
            .map_or(u64::from(field) * 8, |fl| fl.offset);
        self.deps
            .borrow_mut()
            .field_offset_queries
            .push((ty.0, variant, field, off));
        off
    }

    pub fn callee_summary(&self, symbol: &str) -> Option<&'a FunctionSummary> {
        let sum = self.summaries.get(symbol);
        let fp = sum.map_or(0, |s| s.fingerprint);
        self.deps
            .borrow_mut()
            .callee_summaries
            .push((symbol.to_owned(), fp));
        sum
    }

    pub fn finish_deps(self) -> QueryDeps {
        self.deps.into_inner()
    }
}

/// Closure-complete content-addressed cache key for one compiled function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey(pub u64);

impl CacheKey {
    pub fn compute(shape: &ShapeKey, deps: &QueryDeps, opt_enabled: bool) -> Self {
        let mut h = FxHasher::default();
        shape.hash(&mut h);
        opt_enabled.hash(&mut h);
        for &(ty, sa) in &deps.layout_queries {
            ty.hash(&mut h);
            sa.hash(&mut h);
        }
        for &(ty, var, field, off) in &deps.field_offset_queries {
            ty.hash(&mut h);
            var.hash(&mut h);
            field.hash(&mut h);
            off.hash(&mut h);
        }
        for (sym, fp) in &deps.callee_summaries {
            sym.hash(&mut h);
            fp.hash(&mut h);
        }
        Self(h.finish())
    }
}

/// Function-level content-addressed machine code cache with Shape Deduplication & Safe ICF.
#[derive(Clone, Debug, Default)]
pub struct CodeCache {
    entries: HashMap<CacheKey, EncodedFunction>,
    shape_canonical: HashMap<ShapeKey, String>,
}

impl CodeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up compiled bytes by closure-complete `CacheKey`, cloning & re-naming to `symbol`.
    pub fn get(&mut self, key: CacheKey, symbol: &str) -> Option<EncodedFunction> {
        if let Some(cached) = self.entries.get(&key) {
            let mut out = cached.clone();
            out.symbol = symbol.to_owned();
            return Some(out);
        }
        None
    }

    /// Look up whether an identical layout-shape function was already compiled (Shape Polymorphism).
    pub fn find_shape_canonical(&mut self, shape: &ShapeKey) -> Option<&str> {
        self.shape_canonical.get(shape).map(String::as_str)
    }

    pub fn insert(&mut self, key: CacheKey, shape: ShapeKey, encoded: EncodedFunction) {
        self.shape_canonical
            .entry(shape)
            .or_insert_with(|| encoded.symbol.clone());
        self.entries.insert(key, encoded);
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

/// Compute a Safe-ICF fingerprint of an encoded function's exact machine bytes + relocations.
pub fn safe_icf_fingerprint(encoded: &EncodedFunction) -> u64 {
    let mut h = FxHasher::default();
    encoded.bytes.hash(&mut h);
    encoded.align.hash(&mut h);
    for reloc in &encoded.relocations {
        reloc.offset.hash(&mut h);
        reloc.target.hash(&mut h);
        reloc.addend.hash(&mut h);
        reloc.kind.hash(&mut h);
    }
    h.finish()
}

/// Output of Parameterized Safe Function Merging (`MergeFunctions`, Issue #24 P1.2).
pub struct MergedGroup {
    pub helper: Function,
    /// `(wrapper_symbol, wrapper_function, optional_rodata_descriptor_object)`
    pub wrappers: Vec<(String, Function, Option<kfrc_body::DataObject>)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HoleValue {
    Scalar(u128),
    SymAddr(String, i64),
    Symbol(String),
}

struct CanonView<'a> {
    func: &'a Function,
    rpo: Vec<crate::ir::BlockId>,
    block_map: Vec<u32>,
    live_insts: Vec<Vec<crate::ir::ValueId>>,
    id_map: Vec<u32>,
    slot_map: Vec<u32>,
    live_slots: Vec<(u32, u32, bool)>,
    abi_arg_regs: usize,
    total_live: usize,
}

impl<'a> CanonView<'a> {
    fn build(func: &'a Function) -> Option<Self> {
        if func.calling_conv != CallingConv::SysV
            || func.abi.c_variadic
            || func.blocks.is_empty()
        {
            return None;
        }
        let mut abi_arg_regs = 0usize;
        for (i, _) in func.param_values.iter().enumerate() {
            match func.abi.args.get(i).copied().unwrap_or(PassMode::Direct) {
                PassMode::Ignore
                | PassMode::Vector { .. }
                | PassMode::IndirectOnStack => {}
                PassMode::DirectScalar(s) if s.is_float => {}
                PassMode::Pair | PassMode::ScalarPair(_) => abi_arg_regs += 2,
                _ => abi_arg_regs += 1,
            }
        }
        if abi_arg_regs > 6 {
            return None;
        }
        let rpo = func.compute_rpo();
        if rpo.is_empty() {
            return None;
        }
        let mut block_map = vec![u32::MAX; func.blocks.len()];
        for (ri, &bb) in rpo.iter().enumerate() {
            block_map[bb.index()] = ri as u32;
        }
        let mut id_map = vec![u32::MAX; func.num_insts()];
        let mut next_id = 0u32;
        for &p in &func.param_values {
            id_map[p.index()] = next_id;
            next_id += 1;
        }
        let mut slot_map = vec![u32::MAX; func.slots.len()];
        let mut live_slots: Vec<(u32, u32, bool)> = Vec::new();
        let mut live_insts = Vec::with_capacity(rpo.len());
        let mut total_live = 0usize;
        for &bb in &rpo {
            let blk = &func.blocks[bb.index()];
            for &bp in &blk.params {
                id_map[bp.index()] = next_id;
                next_id += 1;
            }
            let mut bl = Vec::with_capacity(blk.insts.len());
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::Call
                    && func.callees[rec.aux as usize].symbol == func.symbol
                {
                    // Skip directly recursive functions.
                    return None;
                }
                if rec.op == Opcode::SlotAddr {
                    let si = rec.aux as usize;
                    if si < func.slots.len() && slot_map[si] == u32::MAX {
                        let s = &func.slots[si];
                        let key = if func.is_slot_retired(crate::ir::SlotId(si as u32)) {
                            (0u32, 0u32, false)
                        } else {
                            ((s.size.max(8) + 7) & !7, s.align.max(8), s.is_indirect_ret)
                        };
                        slot_map[si] = live_slots.len() as u32;
                        live_slots.push(key);
                    }
                }
                id_map[v.index()] = next_id;
                next_id += 1;
                bl.push(v);
                total_live += 1;
            }
            live_insts.push(bl);
        }
        if total_live < 10 {
            return None;
        }
        Some(Self {
            func,
            rpo,
            block_map,
            live_insts,
            id_map,
            slot_map,
            live_slots,
            abi_arg_regs,
            total_live,
        })
    }

    fn hole_val(&self, v: crate::ir::ValueId) -> Option<HoleValue> {
        let rec = self.func.inst(v);
        let ty = self.func.ty(v);
        // L7 + Stage 2b: Float and SIMD vector constants live in Bank 1 (XMM/YMM/ZMM), not GPR holes.
        if matches!(self.func.types.shape(ty), TypeShape::Float { .. })
            || self.func.vec_width_bits(ty).is_some()
        {
            return None;
        }
        match rec.op {
            Opcode::Const => match &self.func.consts[rec.aux as usize] {
                crate::ir::ConstData::Scalar(c) => Some(HoleValue::Scalar(*c)),
                crate::ir::ConstData::SymbolAddress { symbol, addend } => Some(HoleValue::SymAddr(
                    self.func.symbols[symbol.index()].clone(),
                    *addend,
                )),
                crate::ir::ConstData::ZeroSized | crate::ir::ConstData::VecZero => None,
            },
            Opcode::SymbolAddr => Some(HoleValue::Symbol(
                self.func.symbols[rec.aux as usize].clone(),
            )),
            _ => None,
        }
    }

    fn word_class(&self, ty: TyId) -> u8 {
        if let Some(bits) = self.func.vec_width_bits(ty) {
            return match bits {
                128 => 3,
                256 => 4,
                512 => 5,
                _ => 8,
            };
        }
        // L7: Distinguish Float32/Float64 from 1-word integers!
        match self.func.types.shape(ty) {
            TypeShape::Float { bits: 32 } => return 6,
            TypeShape::Float { bits: 64 } => return 7,
            _ => {}
        }
        match self.func.types.size_align(ty).map(|sa| sa.size) {
            Some(0) => 0,
            Some(1..=8) => 1,
            Some(9..=16) => 2,
            Some(_) => 8,
            None => 9,
        }
    }

    /// Exact machine-semantic type signature for instruction `v`: captures EVERY type bit that
    /// `isel.rs` inspects (`Load`/`Store` byte width, `is_32` ALU/Cmp/Unary/CMov flags,
    /// `IntToInt` truncation mask, 2-word `Pair` width), while allowing structurally identical
    /// monomorphizations over different nominal scalar types (e.g. `i8`/`i16`/`i32`/`isize`
    /// `ParseHex` or `u8`/`u16`/`u32` helpers) to merge safely!
    fn inst_type_sig(&self, v: crate::ir::ValueId) -> (u8, u32, u32) {
        let f = self.func;
        let rec = f.inst(v);
        let ty = f.ty(v);
        let wc = self.word_class(ty);
        let is_32_val = |t: TyId| -> u32 {
            match f.scalar_int_info(t) {
                Some((32, _)) => 1,
                Some((bits, false)) if bits <= 32 => 1,
                _ => 0,
            }
        };
        match rec.op {
            Opcode::Load => {
                let w = mem_access_bytes(f, ty);
                let sext_flag =
                    u32::from(f.scalar_int_info(ty).is_some_and(|(b, s)| s && b < 64));
                (wc, w, sext_flag)
            }
            Opcode::Store => {
                let vty = f.ty(crate::ir::ValueId(rec.b));
                let w = mem_access_bytes(f, vty);
                (wc, w, 0)
            }
            Opcode::BinOp => {
                let op = crate::ir::decode_binop(rec.aux);
                let is_cmp = matches!(
                    op,
                    kfrc_body::BinaryOp::Eq
                        | kfrc_body::BinaryOp::Ne
                        | kfrc_body::BinaryOp::Lt
                        | kfrc_body::BinaryOp::Le
                        | kfrc_body::BinaryOp::Gt
                        | kfrc_body::BinaryOp::Ge
                        | kfrc_body::BinaryOp::Cmp
                );
                let lhs_ty = f.ty(crate::ir::ValueId(rec.a));
                let (flag, width_tag) = if is_cmp {
                    let f32_or_narrow = match f.scalar_int_info(lhs_ty) {
                        Some((32, _)) => 1,
                        Some((bits, false)) if bits <= 32 && !rec.is_signed() => 1,
                        _ => 0,
                    };
                    let wt = match f.types.shape(lhs_ty) {
                        TypeShape::Float { bits } => 1000 + u32::from(*bits),
                        _ => f
                            .scalar_int_info(lhs_ty)
                            .map_or(0, |(b, s)| (u32::from(b) << 1) | u32::from(s)),
                    };
                    (f32_or_narrow, wt)
                } else {
                    let f32_flag = match f.scalar_int_info(ty) {
                        Some((32, _)) => 1,
                        Some((bits, false)) if bits <= 32 => {
                            u32::from(op != kfrc_body::BinaryOp::Shr || !rec.is_signed())
                        }
                        _ => 0,
                    };
                    let wt = match f.types.shape(ty) {
                        TypeShape::Float { bits } => 1000 + u32::from(*bits),
                        _ => f
                            .scalar_int_info(ty)
                            .map_or(0, |(b, s)| (u32::from(b) << 1) | u32::from(s)),
                    };
                    (f32_flag, wt)
                };
                (wc, flag, width_tag)
            }
            Opcode::UnaryOp => {
                let wt = match f.types.shape(ty) {
                    TypeShape::Bool => 1,
                    TypeShape::Float { bits } => 1000 + u32::from(*bits),
                    _ => f
                        .scalar_int_info(ty)
                        .map_or(0, |(b, s)| (u32::from(b) << 1) | u32::from(s)),
                };
                (wc, is_32_val(ty), wt)
            }
            Opcode::Select => {
                let c_ty = f.ty(crate::ir::ValueId(rec.aux));
                let c32 = match f.scalar_int_info(c_ty) {
                    Some((32, _)) => 1,
                    Some((bits, false)) if bits <= 32 => 1,
                    _ => 0,
                };
                (wc, is_32_val(ty), c32)
            }
            Opcode::Cast => {
                // L7: Distinguish CastKind, source/dest signedness, width, and float family so
                // e.g. `f64 -> i64` and `f64 -> u64` are NEVER merged into one helper!
                let src_ty = f.ty(crate::ir::ValueId(rec.a));
                let encode_ty_sig = |t: TyId| -> u32 {
                    if let Some(bits) = f.vec_width_bits(t) {
                        return 0xC000 | u32::from(bits);
                    }
                    match f.types.shape(t) {
                        TypeShape::Float { bits } => 0x8000 | u32::from(*bits),
                        TypeShape::Bool => 0x4001,
                        TypeShape::Char => 0x4002,
                        _ => f.scalar_int_info(t).map_or_else(
                            || {
                                f.types
                                    .size_align(t)
                                    .map_or(0, |sa| 0x2000 | (sa.size.min(255) as u32))
                            },
                            |(b, s)| (u32::from(b) << 1) | u32::from(s),
                        ),
                    }
                };
                let src_sig = encode_ty_sig(src_ty);
                let dst_sig = encode_ty_sig(ty);
                let sig_a = ((rec.aux & 0xFF) << 16) | (src_sig & 0xFFFF);
                (wc, sig_a, dst_sig)
            }
            Opcode::VecUnary | Opcode::VecBinOp => {
                let src_w = f
                    .vec_width_bits(f.ty(crate::ir::ValueId(rec.a)))
                    .map_or(0, u32::from);
                (wc, src_w, rec.aux)
            }
            Opcode::VecOp3 => {
                let src_w = f
                    .extra_slice(rec.a, rec.b)
                    .first()
                    .and_then(|&id| f.vec_width_bits(f.ty(crate::ir::ValueId(id))))
                    .map_or(0, u32::from);
                (wc, src_w, rec.aux)
            }
            Opcode::Call | Opcode::CallIndirect => {
                let is_pair = f
                    .types
                    .size_align(ty)
                    .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                    && f.vec_width_bits(ty).is_none();
                (wc, u32::from(is_pair), f.vec_width_bits(ty).map_or(0, u32::from))
            }
            _ => (wc, 0, 0),
        }
    }

    fn skeleton_hash(&self) -> u64 {
        let f = self.func;
        let mut h = FxHasher::default();
        f.abi.args.hash(&mut h);
        f.abi.ret.hash(&mut h);
        f.target_features.hash(&mut h);
        self.word_class(f.return_ty).hash(&mut h);
        f.param_tys.len().hash(&mut h);
        for &pt in &f.param_tys {
            self.word_class(pt).hash(&mut h);
        }
        self.live_slots.hash(&mut h);
        self.rpo.len().hash(&mut h);
        for (ri, &bb) in self.rpo.iter().enumerate() {
            let blk = &f.blocks[bb.index()];
            (blk.params.len(), blk.is_cold, blk.loop_depth).hash(&mut h);
            for &bp in &blk.params {
                self.word_class(f.ty(bp)).hash(&mut h);
            }
            self.live_insts[ri].len().hash(&mut h);
            for &v in &self.live_insts[ri] {
                let rec = f.inst(v);
                (rec.op as u8, rec.flags).hash(&mut h);
                self.inst_type_sig(v).hash(&mut h);
                match rec.op {
                    Opcode::Const => {
                        let tag: u8 = match &f.consts[rec.aux as usize] {
                            crate::ir::ConstData::Scalar(_) => 1,
                            crate::ir::ConstData::SymbolAddress { .. } => 2,
                            crate::ir::ConstData::ZeroSized => 3,
                            crate::ir::ConstData::VecZero => 4,
                        };
                        tag.hash(&mut h);
                    }
                    Opcode::SymbolAddr => {
                        5u8.hash(&mut h);
                    }
                    Opcode::SlotAddr => {
                        let cs = self.slot_map.get(rec.aux as usize).copied().unwrap_or(u32::MAX);
                        cs.hash(&mut h);
                    }
                    Opcode::TlsAddr => {
                        f.symbols[rec.aux as usize].hash(&mut h);
                    }
                    Opcode::Call => {
                        let c = &f.callees[rec.aux as usize];
                        c.symbol.hash(&mut h);
                        c.calling_conv.hash(&mut h);
                        c.atomic_kind.hash(&mut h);
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::CallIndirect => {
                        if let Some(abi) = f.indirect_abis.get(rec.aux as usize) {
                            abi.hash(&mut h);
                        } else {
                            rec.aux.hash(&mut h);
                        }
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::InlineAsm => {
                        if let Some(asm) = f.inline_asms.get(rec.aux as usize) {
                            asm.hash(&mut h);
                        } else {
                            rec.aux.hash(&mut h);
                        }
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::IntIntrinsic => {
                        if let Some(intr) = f.intrinsics.get(rec.aux as usize) {
                            intr.hash(&mut h);
                        } else {
                            rec.aux.hash(&mut h);
                        }
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    op if op.uses_extra_slice() => {
                        rec.aux.hash(&mut h);
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::Select => {
                        self.id_map[rec.aux as usize].hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                        self.id_map[rec.b as usize].hash(&mut h);
                    }
                    Opcode::BinOp
                    | Opcode::CheckedBinOp
                    | Opcode::MakeSlice
                    | Opcode::PackWords
                    | Opcode::IndexAddr
                    | Opcode::Store
                    | Opcode::BoundsCheck
                    | Opcode::HeapAlloc
                    | Opcode::VecBinOp => {
                        rec.aux.hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                        self.id_map[rec.b as usize].hash(&mut h);
                    }
                    Opcode::Copy
                    | Opcode::Opaque
                    | Opcode::Cast
                    | Opcode::UnaryOp
                    | Opcode::FieldAddr
                    | Opcode::Load
                    | Opcode::ExtractWord
                    | Opcode::Assume
                    | Opcode::Escape
                    | Opcode::VecUnary => {
                        rec.aux.hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                    }
                    _ => {
                        rec.aux.hash(&mut h);
                        rec.a.hash(&mut h);
                        rec.b.hash(&mut h);
                    }
                }
            }
            match &blk.term {
                Terminator::Goto(t) => {
                    0u8.hash(&mut h);
                    self.block_map[t.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(t.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    1u8.hash(&mut h);
                    self.id_map[cond.index()].hash(&mut h);
                    self.block_map[then_target.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(then_target.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                    self.block_map[else_target.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(else_target.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    2u8.hash(&mut h);
                    self.id_map[discriminant.index()].hash(&mut h);
                    cases.len().hash(&mut h);
                    for &(k, t) in cases {
                        (k, self.block_map[t.block.index()]).hash(&mut h);
                        for &a in f.edge_arg_slice(t.args) {
                            self.id_map[a.index()].hash(&mut h);
                        }
                    }
                    self.block_map[otherwise.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(otherwise.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                }
                Terminator::Return(rv) => {
                    3u8.hash(&mut h);
                    rv.map(|v| self.id_map[v.index()]).hash(&mut h);
                }
                Terminator::Trap { reason } => {
                    4u8.hash(&mut h);
                    reason.hash(&mut h);
                }
                Terminator::Unreachable => {
                    5u8.hash(&mut h);
                }
            }
        }
        h.finish()
    }
}

fn exact_skeleton_diffs(a: &CanonView<'_>, b: &CanonView<'_>) -> Option<Vec<(usize, usize)>> {
    let (fa, fb) = (a.func, b.func);
    if fa.abi.args != fb.abi.args
        || fa.abi.ret != fb.abi.ret
        || fa.target_features != fb.target_features
        || a.word_class(fa.return_ty) != b.word_class(fb.return_ty)
        || fa.param_tys.len() != fb.param_tys.len()
        || a.live_slots != b.live_slots
        || a.rpo.len() != b.rpo.len()
    {
        return None;
    }
    for (&pa, &pb) in fa.param_tys.iter().zip(fb.param_tys.iter()) {
        if a.word_class(pa) != b.word_class(pb) {
            return None;
        }
    }
    let mut diffs: Vec<(usize, usize)> = Vec::new();
    for ri in 0..a.rpo.len() {
        let (ba, bb) = (&fa.blocks[a.rpo[ri].index()], &fb.blocks[b.rpo[ri].index()]);
        if ba.params.len() != bb.params.len()
            || ba.is_cold != bb.is_cold
            || ba.loop_depth != bb.loop_depth
            || a.live_insts[ri].len() != b.live_insts[ri].len()
        {
            return None;
        }
        for (&bpa, &bpb) in ba.params.iter().zip(bb.params.iter()) {
            if a.word_class(fa.ty(bpa)) != b.word_class(fb.ty(bpb)) {
                return None;
            }
        }
        for ii in 0..a.live_insts[ri].len() {
            let va = a.live_insts[ri][ii];
            let vb = b.live_insts[ri][ii];
            let ra = fa.inst(va);
            let rb = fb.inst(vb);
            if ra.op != rb.op || ra.flags != rb.flags || a.inst_type_sig(va) != b.inst_type_sig(vb)
            {
                return None;
            }
            match ra.op {
                Opcode::Const | Opcode::SymbolAddr => {
                    let ha = a.hole_val(va);
                    let hb = b.hole_val(vb);
                    if ha.is_none() && hb.is_none() {
                        // Non-hole constants (e.g., Float/VecZero/ZeroSized): must match identically.
                        let same = match ra.op {
                            Opcode::Const => {
                                match (&fa.consts[ra.aux as usize], &fb.consts[rb.aux as usize]) {
                                    (
                                        crate::ir::ConstData::Scalar(x),
                                        crate::ir::ConstData::Scalar(y),
                                    ) => x == y,
                                    (
                                        crate::ir::ConstData::ZeroSized,
                                        crate::ir::ConstData::ZeroSized,
                                    )
                                    | (
                                        crate::ir::ConstData::VecZero,
                                        crate::ir::ConstData::VecZero,
                                    ) => true,
                                    (
                                        crate::ir::ConstData::SymbolAddress {
                                            symbol: sa,
                                            addend: aa,
                                        },
                                        crate::ir::ConstData::SymbolAddress {
                                            symbol: sb,
                                            addend: ab,
                                        },
                                    ) => {
                                        aa == ab
                                            && fa.symbols[sa.index()] == fb.symbols[sb.index()]
                                    }
                                    _ => false,
                                }
                            }
                            Opcode::SymbolAddr => {
                                fa.symbols[ra.aux as usize] == fb.symbols[rb.aux as usize]
                            }
                            _ => false,
                        };
                        if !same {
                            return None;
                        }
                    } else if ha != hb {
                        let (Some(hv_a), Some(hv_b)) = (ha, hb) else {
                            return None;
                        };
                        if std::mem::discriminant(&hv_a) != std::mem::discriminant(&hv_b) {
                            return None;
                        }
                        // Ensure hole value fits in 1 register (`<= 8` bytes, non-ZST).
                        if !fa
                            .types
                            .size_align(fa.ty(va))
                            .is_some_and(|sa| sa.size >= 1 && sa.size <= 8)
                        {
                            return None;
                        }
                        diffs.push((ri, ii));
                    }
                }
                Opcode::TlsAddr => {
                    if fa.symbols[ra.aux as usize] != fb.symbols[rb.aux as usize] {
                        return None;
                    }
                }
                Opcode::Call => {
                    let ca = &fa.callees[ra.aux as usize];
                    let cb = &fb.callees[rb.aux as usize];
                    if ca.symbol != cb.symbol
                        || ca.calling_conv != cb.calling_conv
                        || ca.atomic_kind != cb.atomic_kind
                    {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::CallIndirect => {
                    if fa.indirect_abis.get(ra.aux as usize)
                        != fb.indirect_abis.get(rb.aux as usize)
                    {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::InlineAsm => {
                    if fa.inline_asms.get(ra.aux as usize) != fb.inline_asms.get(rb.aux as usize) {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::IntIntrinsic => {
                    if fa.intrinsics.get(ra.aux as usize) != fb.intrinsics.get(rb.aux as usize) {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                op if op.uses_extra_slice() => {
                    if ra.aux != rb.aux {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::Select => {
                    if a.id_map[ra.aux as usize] != b.id_map[rb.aux as usize]
                        || a.id_map[ra.a as usize] != b.id_map[rb.a as usize]
                        || a.id_map[ra.b as usize] != b.id_map[rb.b as usize]
                    {
                        return None;
                    }
                }
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::MakeSlice
                | Opcode::PackWords
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::HeapAlloc
                | Opcode::VecBinOp => {
                    if ra.aux != rb.aux
                        || a.id_map[ra.a as usize] != b.id_map[rb.a as usize]
                        || a.id_map[ra.b as usize] != b.id_map[rb.b as usize]
                    {
                        return None;
                    }
                }
                Opcode::Copy
                | Opcode::Opaque
                | Opcode::Cast
                | Opcode::UnaryOp
                | Opcode::FieldAddr
                | Opcode::Load
                | Opcode::ExtractWord
                | Opcode::Assume
                | Opcode::Escape
                | Opcode::VecUnary => {
                    if ra.aux != rb.aux || a.id_map[ra.a as usize] != b.id_map[rb.a as usize] {
                        return None;
                    }
                }
                Opcode::SlotAddr => {
                    let sa = a.slot_map.get(ra.aux as usize).copied().unwrap_or(u32::MAX);
                    let sb = b.slot_map.get(rb.aux as usize).copied().unwrap_or(u32::MAX);
                    if sa != sb {
                        return None;
                    }
                }
                _ => {
                    if (ra.aux, ra.a, ra.b) != (rb.aux, rb.a, rb.b) {
                        return None;
                    }
                }
            }
        }
        let target_eq = |ta: crate::ir::JumpTarget, tb: crate::ir::JumpTarget| -> bool {
            if a.block_map[ta.block.index()] != b.block_map[tb.block.index()] {
                return false;
            }
            let aa = fa.edge_arg_slice(ta.args);
            let ab = fb.edge_arg_slice(tb.args);
            aa.len() == ab.len()
                && aa.iter().zip(ab.iter()).all(|(&x, &y)| a.id_map[x.index()] == b.id_map[y.index()])
        };
        let term_ok = match (&ba.term, &bb.term) {
            (Terminator::Goto(ta), Terminator::Goto(tb)) => target_eq(*ta, *tb),
            (
                Terminator::Branch {
                    cond: ca,
                    then_target: ta1,
                    else_target: ea1,
                },
                Terminator::Branch {
                    cond: cb,
                    then_target: tb1,
                    else_target: eb1,
                },
            ) => a.id_map[ca.index()] == b.id_map[cb.index()] && target_eq(*ta1, *tb1) && target_eq(*ea1, *eb1),
            (
                Terminator::Switch {
                    discriminant: da,
                    cases: ca,
                    otherwise: oa,
                },
                Terminator::Switch {
                    discriminant: db,
                    cases: cb,
                    otherwise: ob,
                },
            ) => {
                a.id_map[da.index()] == b.id_map[db.index()]
                    && ca.len() == cb.len()
                    && target_eq(*oa, *ob)
                    && ca.iter().zip(cb.iter()).all(|(&(ka, ta), &(kb, tb))| ka == kb && target_eq(ta, tb))
            }
            (Terminator::Return(ra), Terminator::Return(rb)) => {
                ra.map(|v| a.id_map[v.index()]) == rb.map(|v| b.id_map[v.index()])
            }
            (Terminator::Trap { reason: ra }, Terminator::Trap { reason: rb }) => ra == rb,
            (Terminator::Unreachable, Terminator::Unreachable) => true,
            _ => false,
        };
        if !term_ok {
            return None;
        }
    }
    Some(diffs)
}

/// Parameterized Safe Function Merging (Shape Polymorphism / MergeFunctions, Issue #24 P1.2):
/// Finds groups of `>= 2` live L-IR functions with 100% identical CFG, opcodes, slots, ABI,
/// and type layouts that differ ONLY in `1..=4` scalar or symbol-address constants (such as
/// Unicode table lookups `word_category`/`sentence_category`/`grapheme_category`/`emoji_category`
/// or `XID_Start`/`XID_Continue`), outlines ONE shared internal helper taking those constants
/// as extra SysV register parameters, and rewrites each original function into a 1-block
/// sibling tail-call wrapper (`lea/mov; jmp __kfrc_merged_...`)!
pub fn merge_parameterized_functions<F: std::borrow::Borrow<Function>>(
    funcs: &HashMap<String, F>,
    live_order: &[String],
) -> Vec<MergedGroup> {
    let mut views: HashMap<String, (CanonView<'_>, u64)> = HashMap::default();
    let mut buckets: HashMap<u64, Vec<String>> = HashMap::default();
    for sym in live_order {
        if let Some(f) = funcs.get(sym)
            && let Some(view) = CanonView::build(f.borrow())
        {
            let h = view.skeleton_hash();
            buckets.entry(h).or_default().push(sym.clone());
            views.insert(sym.clone(), (view, h));
        }
    }

    let mut groups = Vec::new();
    let mut group_id = 0usize;
    let mut claimed: kfrc_body::fx_hash::HashSet<String> = kfrc_body::fx_hash::HashSet::default();

    for sym in live_order {
        if claimed.contains(sym) {
            continue;
        }
        let Some((canon_view, h)) = views.get(sym) else {
            continue;
        };
        let Some(bucket) = buckets.get(h) else {
            continue;
        };
        if bucket.len() < 2 {
            continue;
        }
        let reg_holes_cap = 6usize.saturating_sub(canon_view.abi_arg_regs);
        // Wave 1A: Never degrade hot-loop engines (e.g. `regex_automata::meta::regex::Regex::search`)
        // via parameterized `.rodata` descriptor merging or hot-path function-pointer holes!
        // Exact 0-diff cross-CGU duplicates (`diffs.is_empty()`) are STILL merged cleanly.
        let canon_fn: &Function = funcs[sym].borrow();
        let has_hot_loop = canon_fn
            .blocks
            .iter()
            .any(|b| b.loop_depth > 0 && !b.is_cold);
        let forbid_param_merge = has_hot_loop && canon_view.total_live >= 80;
        // Up to `reg_holes_cap` holes are passed directly in SysV arg regs; larger hole sets
        // (up to 16, e.g. Unicode category tables + cold panic locations) pack into one 8B-aligned
        // read-only `.rodata` descriptor passed in a single register (`leaq desc(%rip), %reg; jmp`)!
        // When `reg_holes_cap == 0` (6 ABI arg regs), we can STILL merge exact 0-hole cross-CGU
        // duplicates (`max_holes = 0`)!
        let max_holes = if reg_holes_cap == 0 || forbid_param_merge {
            0usize
        } else if canon_view.total_live >= 30 {
            16usize
        } else {
            reg_holes_cap
        };

        // Precompute any `SymbolAddr` values used directly as `CallIndirect` function pointers
        // in non-cold blocks so we never turn hot direct/known calls into indirect `.rodata` loads.
        let mut hot_call_sym_vals: kfrc_body::fx_hash::HashSet<crate::ir::ValueId> =
            Default::default();
        if max_holes > 0 {
            for b in &canon_fn.blocks {
                if b.is_cold {
                    continue;
                }
                for &v in &b.insts {
                    let rec = canon_fn.inst(v);
                    if !rec.is_dead() && rec.op == Opcode::CallIndirect {
                        if let Some(&fn_raw) = canon_fn.extra_slice(rec.a, rec.b).first() {
                            hot_call_sym_vals.insert(crate::ir::ValueId(fn_raw));
                        }
                    }
                }
            }
        }

        // Collect all unclaimed members in this bucket whose diff union fits in `<= max_holes`!
        let mut members: Vec<String> = vec![sym.clone()];
        let mut union_diffs: Vec<(usize, usize)> = Vec::new();

        for cand in bucket {
            if cand == sym || claimed.contains(cand) {
                continue;
            }
            let Some((cand_view, _)) = views.get(cand) else {
                continue;
            };
            let Some(diffs) = exact_skeleton_diffs(canon_view, cand_view) else {
                continue;
            };
            if diffs.is_empty() {
                // Exact 0-diff cross-CGU duplicate (including address-taken vtable functions!):
                // joins this group with zero extra holes!
                members.push(cand.clone());
                continue;
            }
            if max_holes == 0 {
                continue;
            }
            // Reject parameterized merging if any diff sits inside a hot loop or turns a hot
            // callee pointer into a descriptor hole (non-loop generic monomorphizations like
            // `grep_searcher` / `grep_printer` still merge cleanly for `.text` density!).
            let diff_hurts_hot_path = diffs.iter().any(|&(ri, ii)| {
                let bb = canon_view.rpo[ri];
                let blk = &canon_fn.blocks[bb.index()];
                let v = canon_view.live_insts[ri][ii];
                (!blk.is_cold && blk.loop_depth > 0) || hot_call_sym_vals.contains(&v)
            });
            if diff_hurts_hot_path {
                continue;
            }
            let mut trial_union = union_diffs.clone();
            for pos in diffs {
                if !trial_union.contains(&pos) {
                    trial_union.push(pos);
                }
            }
            // Deduplicate positions that carry identical hole values across ALL current members!
            let mut logical_count = 0usize;
            let mut seen_tuples: Vec<Vec<HoleValue>> = Vec::new();
            let mut all_valid = true;
            for &(bi, ii) in &trial_union {
                let mut tuple = Vec::with_capacity(members.len() + 1);
                for m in &members {
                    let mv = &views[m].0;
                    let Some(hv) = mv.hole_val(mv.live_insts[bi][ii]) else {
                        all_valid = false;
                        break;
                    };
                    tuple.push(hv);
                }
                if !all_valid {
                    break;
                }
                let Some(hv) = cand_view.hole_val(cand_view.live_insts[bi][ii]) else {
                    all_valid = false;
                    break;
                };
                tuple.push(hv);
                if !seen_tuples.contains(&tuple) {
                    seen_tuples.push(tuple);
                    logical_count += 1;
                }
            }
            if all_valid && logical_count >= 1 && logical_count <= max_holes {
                union_diffs = trial_union;
                members.push(cand.clone());
            }
        }

        if members.len() < 2 {
            continue;
        }

        // Map each `(bi, ii)` in `union_diffs` to its deduplicated logical hole index `0..H`.
        let mut seen_tuples: Vec<Vec<HoleValue>> = Vec::new();
        let mut pos_to_hole: Vec<(usize, usize, usize)> = Vec::new();
        let mut hole_rep_pos: Vec<(usize, usize)> = Vec::new();
        for &(bi, ii) in &union_diffs {
            let tuple: Vec<HoleValue> = members
                .iter()
                .map(|m| {
                    let mv = &views[m].0;
                    mv.hole_val(mv.live_insts[bi][ii]).unwrap()
                })
                .collect();
            let hidx = if let Some(p) = seen_tuples.iter().position(|t| t == &tuple) {
                p
            } else {
                let p = seen_tuples.len();
                seen_tuples.push(tuple);
                hole_rep_pos.push((bi, ii));
                p
            };
            pos_to_hole.push((bi, ii, hidx));
        }
        let num_holes = hole_rep_pos.len();
        if num_holes > max_holes {
            continue;
        }

        let use_desc_table = num_holes > reg_holes_cap;
        // Only merge when the body is big enough to easily outweigh `members.len()` thunks!
        let min_live = if num_holes == 0 {
            10
        } else if use_desc_table {
            40 + num_holes * 2
        } else {
            22 + num_holes * 3
        };
        if canon_view.total_live < min_live {
            continue;
        }

        for m in &members {
            claimed.insert(m.clone());
        }

        // Build shared internal helper from `canon`!
        let mut name_hasher = FxHasher::default();
        sym.hash(&mut name_hasher);
        let helper_sym = format!("__kfrc_merged_{:016x}_{group_id}", name_hasher.finish());
        group_id += 1;

        let mut helper = canon_view.func.clone();
        helper.symbol = helper_sym.clone();
        helper.calling_conv = CallingConv::SysV;
        // Clear all constant/range facts so `canon`-specific facts never leak into other members!
        for fact in helper.facts_mut() {
            *fact = ValueFact::Unknown;
        }
        if use_desc_table {
            // Append ONE descriptor-pointer parameter (`*const u64`) and replace each hole
            // instruction with `Load(desc_param, offset = hidx * 8)`!
            let u64_ty = helper.types.intern_shape(TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            });
            let ptr_ty = helper.types.intern_shape(TypeShape::RawPointer {
                pointee: u64_ty,
                mutability: kfrc_body::Mutability::Not,
            });
            let desc_param = helper.add_param(ptr_ty, ValueFact::NonNull, (num_holes * 8) as u32);
            helper.abi.args.push(PassMode::Direct);
            for &(bi, ii, hidx) in &pos_to_hole {
                let inst_v = canon_view.live_insts[bi][ii];
                *helper.inst_mut(inst_v) = crate::ir::InstRec::new(
                    Opcode::Load,
                    crate::alias::AliasDomain::NONE,
                    (hidx * 8) as u32,
                    desc_param.0,
                    0,
                );
            }
        } else {
            let mut hole_params = Vec::with_capacity(num_holes);
            for &(bi, ii) in &hole_rep_pos {
                let hole_ty = helper.ty(canon_view.live_insts[bi][ii]);
                let pv = helper.add_param(hole_ty, ValueFact::Unknown, 0);
                helper.abi.args.push(PassMode::Direct);
                hole_params.push(pv);
            }
            for &(bi, ii, hidx) in &pos_to_hole {
                let inst_v = canon_view.live_insts[bi][ii];
                *helper.inst_mut(inst_v) = crate::ir::InstRec::new(
                    Opcode::Copy,
                    crate::alias::AliasDomain::NONE,
                    0,
                    hole_params[hidx].0,
                    0,
                );
            }
        }
        helper.analyze_cfg_and_escapes();
        helper.recompute_uses();

        // Build 1-block sibling tail-call wrapper for every member (including `canon`)!
        let mut wrappers = Vec::with_capacity(members.len());
        for (mi, m_sym) in members.iter().enumerate() {
            let orig = views[m_sym].0.func;
            let mut w = Function::new(
                orig.symbol.clone(),
                orig.abi.clone(),
                orig.return_ty,
                orig.types.clone(),
            );
            w.calling_conv = CallingConv::SysV;
            w.data_objects = orig.data_objects.clone();
            w.target_features = orig.target_features.clone();

            let mut call_args: Vec<u32> = Vec::with_capacity(orig.param_values.len() + num_holes);
            for (pi, &pty) in orig.param_tys.iter().enumerate() {
                let pv = w.alloc_inst(
                    crate::ir::InstRec::new(
                        Opcode::Param,
                        crate::alias::AliasDomain::NONE,
                        pi as u32,
                        0,
                        0,
                    ),
                    pty,
                    ValueFact::Unknown,
                );
                w.param_values.push(pv);
                w.param_tys.push(pty);
                call_args.push(pv.0);
            }
            let entry = w.new_block();
            let desc_obj = if use_desc_table {
                let desc_sym = format!(".Lkfrc_mdesc_{helper_sym}_{mi}");
                let mut bytes = vec![0u8; num_holes * 8];
                let mut relocs = Vec::new();
                for hi in 0..num_holes {
                    let off = hi * 8;
                    match &seen_tuples[hi][mi] {
                        HoleValue::Scalar(c) => {
                            bytes[off..off + 8].copy_from_slice(&(*c as u64).to_le_bytes());
                        }
                        HoleValue::SymAddr(s, addend) => {
                            relocs.push(kfrc_body::DataRelocation {
                                offset: off as u64,
                                target: s.clone(),
                                addend: *addend,
                            });
                        }
                        HoleValue::Symbol(s) => {
                            relocs.push(kfrc_body::DataRelocation {
                                offset: off as u64,
                                target: s.clone(),
                                addend: 0,
                            });
                        }
                    }
                }
                let sid = w.intern_symbol(&desc_sym);
                let u64_ty = w.types.intern_shape(TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W64,
                    signed: false,
                });
                let ptr_ty = w.types.intern_shape(TypeShape::RawPointer {
                    pointee: u64_ty,
                    mutability: kfrc_body::Mutability::Not,
                });
                let desc_v = w.append_inst(
                    entry,
                    crate::ir::InstRec::new(
                        Opcode::SymbolAddr,
                        crate::alias::AliasDomain::NONE,
                        sid.0,
                        0,
                        0,
                    ),
                    ptr_ty,
                    ValueFact::NonNull,
                );
                call_args.push(desc_v.0);
                Some(kfrc_body::DataObject {
                    symbol: desc_sym,
                    binding: kfrc_body::DataBinding::Local,
                    bytes,
                    align: 8,
                    writable: false,
                    thread_local: false,
                    unnamed_address: true,
                    relocations: relocs,
                })
            } else {
                for (hi, &(bi, ii)) in hole_rep_pos.iter().enumerate() {
                    let hole_ty = orig.ty(views[m_sym].0.live_insts[bi][ii]);
                    let hv = &seen_tuples[hi][mi];
                    let arg_v = match hv {
                        HoleValue::Scalar(c) => {
                            let cid = w.add_const(crate::ir::ConstData::Scalar(*c));
                            w.append_inst(
                                entry,
                                crate::ir::InstRec::new(
                                    Opcode::Const,
                                    crate::alias::AliasDomain::NONE,
                                    cid.0,
                                    0,
                                    0,
                                ),
                                hole_ty,
                                ValueFact::Const(*c as u64),
                            )
                        }
                        HoleValue::SymAddr(s, addend) => {
                            let sid = w.intern_symbol(s);
                            let cid = w.add_const(crate::ir::ConstData::SymbolAddress {
                                symbol: sid,
                                addend: *addend,
                            });
                            w.append_inst(
                                entry,
                                crate::ir::InstRec::new(
                                    Opcode::Const,
                                    crate::alias::AliasDomain::NONE,
                                    cid.0,
                                    0,
                                    0,
                                ),
                                hole_ty,
                                ValueFact::NonNull,
                            )
                        }
                        HoleValue::Symbol(s) => {
                            let sid = w.intern_symbol(s);
                            w.append_inst(
                                entry,
                                crate::ir::InstRec::new(
                                    Opcode::SymbolAddr,
                                    crate::alias::AliasDomain::NONE,
                                    sid.0,
                                    0,
                                    0,
                                ),
                                hole_ty,
                                ValueFact::NonNull,
                            )
                        }
                    };
                    call_args.push(arg_v.0);
                }
                None
            };
            let callee_id = w.add_callee(crate::ir::CalleeDecl {
                symbol: helper_sym.clone(),
                abi: helper.abi.clone(),
                calling_conv: CallingConv::SysV,
                atomic_kind: None,
            });
            let (args_start, args_len) = w.push_extra(&call_args);
            let call_v = w.append_inst(
                entry,
                crate::ir::InstRec::new(
                    Opcode::Call,
                    crate::alias::AliasDomain::NONE,
                    callee_id.0,
                    args_start,
                    args_len,
                ),
                orig.return_ty,
                ValueFact::Unknown,
            );
            let is_unit_ret = orig.abi.ret == PassMode::Ignore
                || matches!(
                    orig.types.shape(orig.return_ty),
                    TypeShape::Unit | TypeShape::Never
                );
            w.blocks[entry.index()].term = Terminator::Return(if is_unit_ret {
                None
            } else {
                Some(call_v)
            });
            w.analyze_cfg_and_escapes();
            w.recompute_uses();
            wrappers.push((m_sym.clone(), w, desc_obj));
        }

        groups.push(MergedGroup { helper, wrappers });
    }

    groups
}
