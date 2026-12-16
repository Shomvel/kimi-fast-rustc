//! Backend v3 Milestone 5: Cost-Driven VPlan Loop Vectorizer + Hot-Loop CPUID AVX2
//! Auto Multi-Versioning (`backend-core-upgrades.md` §2.2–2.3, Soundness Guard S6).
//!
//! Powered by `loops/scev.rs` (affine `AddRec` + `TripCount` + `ScevMemAccess`),
//! Pillar 5 `SemanticLoopHint`, and 1-byte `AliasDomain` zero-runtime-alias proofs:
//! 1. **Legality**: Single-block rotated `do-while` loop with `0..n` step-1 IV, zero calls/traps,
//!    unit-stride contiguous `Load`/`Store` accesses, and statically proven disjoint `AliasDomain`s.
//! 2. **VPlan Cost Model**: Compares scalar vs 128-bit SSE2 (`>= 1.25x`) vs 256-bit AVX2
//!    (`>= 1.50x` for CPUID multi-versioning on baseline x86-64 `Tier2Hot` loops).
//! 3. **Codegen**:
//!    - Contiguous elementwise maps (`u8`/`u16`/`u32`/`u64`: `Add`/`Sub`/`BitXor`/`BitAnd`/`BitOr`,
//!      1–2 source slices or loop-invariant scalar RHS, including in-place `dst[i] op= ...`).
//!    - Contiguous horizontal integer reductions (`u32`/`u64`: `Add`/`BitXor`/`BitOr`/`BitAnd`).
//!    - When `target_features` already has AVX2: emits 256-bit AVX2 loop directly.
//!    - When `target_features` is baseline x86-64 and `Tier2Hot` + `allow_cpuid_mv`: emits
//!      `is_feature_guard = true` block testing `byte ptr [__kfrc_cpu_caps] & 2` -> branches to
//!      256-bit AVX2 loop (`required_features = TargetFeatureSet::AVX2`, with automatic
//!      `vzeroupper` on exit to baseline) vs 128-bit SSE2 loop, converging into the scalar tail.

use kfrc_body::fx_hash::HashSet;
use kfrc_body::{BinaryOp, CastKind, Mutability, Simd128Op, TyId, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CompileTier, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, Terminator,
    ValueFact, ValueId, decode_binop, encode_cast,
};
use kfrc_cfg_ir::target_features::TargetFeatureSet;

use super::LoopOptStats;
use super::scev::{LoopScev, ScevMemAccess, TripCount, const_i64};
use super::single_block::Latch;

/// Global runtime capability flag symbol probed by CPUID multi-versioned loops (S6).
pub const CPU_CAPS_SYMBOL: &str = "__kfrc_cpu_caps";
/// Bit 1 of `__kfrc_cpu_caps`: CPU + OS XSAVE support AVX2 + BMI2.
pub const CPU_CAP_AVX2_BIT: u64 = 1 << 1;

/// The guarded successor must be the sole entry to the AVX2 region.
pub(crate) fn branch_on_avx2(f: &mut Function, b: BlockId, yes: JumpTarget, no: JumpTarget) {
    use crate::reducers::{emit_scalar_const, intern_bool, intern_ptr_u8, intern_u8};

    let byte = intern_u8(f);
    let ptr = intern_ptr_u8(f);
    let flag = intern_bool(f);
    let sym = f.intern_symbol(CPU_CAPS_SYMBOL);
    let addr = f.append_inst(
        b,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::SHARED_UNKNOWN, sym.0, 0, 0),
        ptr,
        ValueFact::NonNull,
    );
    let caps = f.emit_load(b, AliasDomain::SHARED_UNKNOWN, addr, 0, byte);
    let mask = emit_scalar_const(f, b, CPU_CAP_AVX2_BIT, byte);
    let test = f.emit_binop(b, BinaryOp::BitAnd, caps, mask, byte);
    let zero = emit_scalar_const(f, b, 0, byte);
    let cond = f.emit_binop(b, BinaryOp::Ne, test, zero, flag);
    f.blocks[b.index()].is_feature_guard = true;
    f.set_term(b, Terminator::branch(cond, yes, no));
}

/// Minimum scalar -> 128-bit speedup ratio (`1.25x`) in fixed-point hundredths.
const MIN_VEC128_SPEEDUP_X100: u32 = 125;
/// Minimum 128-bit -> 256-bit speedup ratio (`1.50x`) to justify CPUID multi-versioning.
const MIN_CPUID_AVX2_SPEEDUP_X100: u32 = 150;
/// Minimum known constant trip count for CPUID AVX2 multi-versioning (`backend-core-upgrades.md` §2.3).
const MIN_CPUID_AVX2_BTC: u64 = 64;

#[derive(Clone, Copy, Debug)]
struct VPlanCost {
    speedup_128_x100: u32,
    speedup_256_vs_128_x100: u32,
}

fn evaluate_vplan_cost(
    elem_bytes: u32,
    num_loads: u32,
    num_stores: u32,
    num_alu: u32,
    is_reduction: bool,
) -> VPlanCost {
    let vf128 = 16 / elem_bytes.max(1);
    let vf256 = 32 / elem_bytes.max(1);
    if vf128 < 2 {
        return VPlanCost {
            speedup_128_x100: 100,
            speedup_256_vs_128_x100: 100,
        };
    }
    let scalar_uops = (num_loads + num_stores + num_alu + 2).max(1);
    let vec128_uops = num_loads + num_stores + num_alu + 2 + u32::from(is_reduction);
    // 256-bit AVX2 doubles lane width with ~12% port/vzeroupper amortization overhead.
    let vec256_uops_x100 = (num_loads + num_stores + num_alu + 2 + u32::from(is_reduction)) * 112;

    let speedup_128_x100 = (scalar_uops * vf128 * 100) / vec128_uops.max(1);
    let speedup_256_vs_128_x100 = (vec128_uops * vf256 * 10000) / (vf128 * vec256_uops_x100).max(1);
    VPlanCost {
        speedup_128_x100,
        speedup_256_vs_128_x100,
    }
}

#[derive(Clone, Copy, Debug)]
enum MapRhs {
    Load(ScevMemAccess),
    Invariant(ValueId),
}

#[derive(Clone, Copy, Debug)]
enum VPlanKernel {
    /// `dst[i] = src0[i] <op> rhs` (where `rhs` is a second unit-stride slice or loop-invariant).
    ElementwiseMap {
        simd_op: Simd128Op,
        src0: ScevMemAccess,
        rhs: MapRhs,
        dst: ScevMemAccess,
    },
    /// `acc = acc <op> src[i]` (`u32`/`u64` associative horizontal integer reduction).
    IntReduction {
        src: ScevMemAccess,
        fold: Reduction,
        acc_next: ValueId,
    },
}

impl VPlanKernel {
    fn element(self) -> (TyId, u32) {
        let access = match self {
            Self::ElementwiseMap { dst, .. } => dst,
            Self::IntReduction { src, .. } => src,
        };
        (access.elem_ty, access.elem_bytes)
    }
}

/// Run Cost-Driven VPlan Loop Vectorization (with optional CPUID AVX2 Auto Multi-Versioning
/// on baseline `Tier2Hot` loops).
pub fn run_vplan_vectorize(
    func: &mut Function,
    vectorized_headers: &mut HashSet<BlockId>,
    allow_cpuid_mv: bool,
    stats: &mut LoopOptStats,
) -> u32 {
    if func.blocks.len() > 128 {
        return 0;
    }

    let mut total_vec = 0u32;
    for _round in 0..4 {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let mut did_one = false;

        for &bb in &dom.rpo {
            if bb == BlockId(0)
                || vectorized_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
                || func.blocks[bb.index()].required_features != 0
            {
                continue;
            }
            if try_vectorize_loop(
                func,
                &dom,
                &preds,
                bb,
                allow_cpuid_mv,
                vectorized_headers,
                stats,
            ) {
                total_vec += 1;
                did_one = true;
                break;
            }
        }
        if !did_one {
            break;
        }
    }
    total_vec
}

fn try_vectorize_loop(
    func: &mut Function,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    bb: BlockId,
    allow_cpuid_mv: bool,
    vectorized_headers: &mut HashSet<BlockId>,
    stats: &mut LoopOptStats,
) -> bool {
    let Some(scev) = LoopScev::analyze(func, dom, preds, bb) else {
        return false;
    };
    // Require a rotated single-block `do-while` loop (`header == latch`) with zero calls/traps
    // and 1B `AliasDomain` zero-runtime-alias proof!
    if scev.loop_blocks.len() != 1
        || scev.latch != bb
        || scev.has_call_or_trap
        || !scev.proves_zero_runtime_alias()
    {
        return false;
    }
    let Some((iv_bp, iv_init, iv_step, bound_v)) = scev.primary_iv else {
        return false;
    };
    if iv_step != 1 || const_i64(func, iv_init) != Some(0) {
        return false;
    }
    let preheader = scev.preheader;

    let Some(latch) = Latch::read(func, bb) else {
        return false;
    };
    let exit_bb = latch.exit.block;
    let params = &func.blocks[bb.index()].params;
    let back_args = func.edge_arg_slice(latch.back.args);
    let Some(entry) = func.blocks[preheader.index()].term.unique_target(bb) else {
        return false;
    };
    let pre_init_args = func.edge_arg_slice(entry.args).to_vec();
    if params.len() != back_args.len() || params.len() != pre_init_args.len() || params.len() > 2 {
        return false;
    }
    let Some(iv_param_idx) = params.iter().position(|&p| p == iv_bp) else {
        return false;
    };

    // Require every memory access in the loop to be unit-stride with zero initial offset and
    // identical element width.
    if scev.mem_accesses.is_empty()
        || !scev
            .mem_accesses
            .iter()
            .all(|m| m.is_unit_stride && m.init_offset == 0)
    {
        return false;
    }

    // Collect loop-local definitions & LCSSA live-outs.
    let live_insts: Vec<ValueId> = func.blocks[bb.index()]
        .insts
        .iter()
        .copied()
        .filter(|&v| !func.inst(v).is_dead())
        .collect();
    if live_insts.is_empty() || live_insts.len() > 24 {
        return false;
    }
    if live_insts.iter().any(|&v| {
        matches!(
            func.inst(v).op,
            Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 | Opcode::CopyBytes
        )
    }) {
        return false;
    }

    let bb_defs = params.iter().chain(&live_insts).copied().collect();
    let Some(direct_live_outs) = latch.live_outs(func, dom, preds, &bb_defs) else {
        return false;
    };
    let exit_edge_args = func.edge_arg_slice(latch.exit.args);
    let mut live_outs = direct_live_outs;
    for &a in exit_edge_args {
        if bb_defs.contains(&a) && !live_outs.contains(&a) {
            live_outs.push(a);
        }
    }

    // Identify either ElementwiseMap or IntReduction kernel.
    let stores: Vec<ScevMemAccess> = scev
        .mem_accesses
        .iter()
        .copied()
        .filter(|m| m.is_store)
        .collect();
    let loads: Vec<ScevMemAccess> = scev
        .mem_accesses
        .iter()
        .copied()
        .filter(|m| !m.is_store)
        .collect();

    let kernel = if stores.len() == 1
        && (loads.len() == 1 || loads.len() == 2)
        && params.len() == 1
        && live_outs.is_empty()
    {
        match_elementwise_map(func, &bb_defs, stores[0], &loads)
    } else if stores.is_empty() && loads.len() == 1 && params.len() == 2 {
        let acc_param_idx = 1 - iv_param_idx;
        let acc_bp = params[acc_param_idx];
        let acc_init = pre_init_args[acc_param_idx];
        let acc_next = back_args[acc_param_idx];
        // A direct use has already proved single-predecessor dominance. An
        // explicit exit argument alone also works for a shared exit block.
        if live_outs.as_slice() == [acc_next] {
            match_int_reduction(func, loads[0], acc_param_idx, acc_bp, acc_init, acc_next)
        } else {
            None
        }
    } else {
        None
    };

    let Some(kernel) = kernel else {
        return false;
    };

    let elem_bytes = kernel.element().1;
    let (loads, stores, reduction) = match kernel {
        VPlanKernel::ElementwiseMap { rhs, .. } => {
            (if matches!(rhs, MapRhs::Load(_)) { 2 } else { 1 }, 1, false)
        }
        VPlanKernel::IntReduction { .. } => (1, 0, true),
    };
    let cost = evaluate_vplan_cost(elem_bytes, loads, stores, 1, reduction);
    if cost.speedup_128_x100 < MIN_VEC128_SPEEDUP_X100 {
        return false;
    }

    // Decide vectorization strategy:
    // - Static 256-bit AVX2 when `func.target_features.has_avx2()`.
    // - Runtime CPUID AVX2 + SSE2 multi-versioning when baseline + `Tier2Hot` + `allow_cpuid_mv`
    //   + cost >= 1.50x + trip count not known < 64.
    // - Baseline 128-bit SSE2 otherwise.
    let static_avx2 = func.target_features.has_avx2();
    let trip_too_small_for_mv =
        matches!(scev.trip_count, TripCount::KnownConst(n) if n < MIN_CPUID_AVX2_BTC);
    let can_cpuid_mv = !static_avx2
        && allow_cpuid_mv
        && func.compile_tier == CompileTier::Tier2Hot
        && !trip_too_small_for_mv
        && cost.speedup_256_vs_128_x100 >= MIN_CPUID_AVX2_SPEEDUP_X100;

    // For reductions with `exit_bb` directly using `acc_next` without a `BlockParam`,
    // promote `acc_next` into a new `BlockParam` on `exit_bb` so both scalar & vector
    // epilogues can jump to `exit_bb` with clean SSA dominance!
    let mut exit = latch.exit;
    let exit_acc_slot = if let VPlanKernel::IntReduction { acc_next, .. } = kernel {
        Some(
            exit_edge_args
                .iter()
                .position(|&a| a == acc_next)
                .unwrap_or_else(|| {
                    exit = latch.lift(func, &[acc_next]);
                    exit.args.len as usize - 1
                }),
        )
    } else {
        None
    };

    let usize_ty = func.ty(iv_bp);
    let bool_ty = func.types.intern_bool();
    let orig_depth = func.blocks[bb.index()].loop_depth;
    let final_exit_args = func.edge_arg_slice(exit.args).to_vec();

    // Create dispatch block `bb_dispatch` and retarget `preheader -> bb` to `bb_dispatch`.
    let bb_dispatch = func.new_block();
    func.blocks[bb_dispatch.index()].loop_depth = orig_depth.saturating_sub(1);
    func.blocks[preheader.index()]
        .term
        .retarget(bb, JumpTarget::empty(bb_dispatch));

    let plan = VectorLoop {
        kernel,
        orig_depth,
        usize_ty,
        bool_ty,
        bound_v,
        scalar_bb: bb,
        exit_bb,
        iv_param_idx,
        pre_init_args: &pre_init_args,
        exit_edge_args: &final_exit_args,
        exit_acc_pos: exit_acc_slot,
    };
    let mut version = |f: &mut Function, width, required| {
        let (pre, header) = plan.emit(f, width, required);
        vectorized_headers.insert(header);
        JumpTarget::empty(pre)
    };

    // With multiversioning only full AVX2 chunks need the CPU guard.
    // All paths share the final length check and scalar fallback.
    let (check, width, vector) = if can_cpuid_mv {
        let avx = version(func, 32, TargetFeatureSet::AVX2);
        let sse = version(func, 16, 0);
        let guard = func.new_block();
        let check = func.new_block();
        for block in [guard, check] {
            func.blocks[block.index()].loop_depth = orig_depth.saturating_sub(1);
        }
        let enough = plan.enough(func, bb_dispatch, 32);
        func.blocks[bb_dispatch.index()].term =
            Terminator::branch(enough, JumpTarget::empty(guard), JumpTarget::empty(check));
        branch_on_avx2(func, guard, avx, sse);
        (check, 16, sse)
    } else {
        let width = if static_avx2 { 32 } else { 16 };
        (bb_dispatch, width, version(func, width, 0))
    };
    let enough = plan.enough(func, check, width);
    let tail = func.edge(bb, &pre_init_args);
    func.blocks[check.index()].term = Terminator::branch(enough, vector, tail);

    vectorized_headers.insert(bb);
    stats.loops_vectorized += 1;
    true
}

/// The scalar loop and its exits are identical for all emitted vector widths.
struct VectorLoop<'a> {
    kernel: VPlanKernel,
    orig_depth: u16,
    usize_ty: TyId,
    bool_ty: TyId,
    bound_v: ValueId,
    scalar_bb: BlockId,
    exit_bb: BlockId,
    iv_param_idx: usize,
    pre_init_args: &'a [ValueId],
    exit_edge_args: &'a [ValueId],
    exit_acc_pos: Option<usize>,
}

impl VectorLoop<'_> {
    fn enough(&self, f: &mut Function, block: BlockId, width: u32) -> ValueId {
        let lanes = width / self.kernel.element().1;
        let step = f.emit_scalar(block, u128::from(lanes), self.usize_ty);
        f.emit_binop(block, BinaryOp::Ge, self.bound_v, step, self.bool_ty)
    }

    fn emit(
        &self,
        func: &mut Function,
        width_bytes: u32,
        required_features: u64,
    ) -> (BlockId, BlockId) {
        let Self {
            kernel,
            orig_depth,
            usize_ty,
            bool_ty,
            bound_v,
            ..
        } = *self;
        let (elem_ty, elem_bytes) = kernel.element();
        let lanes = width_bytes / elem_bytes;
        let vec_ty = func.intern_simd_ty(elem_ty, lanes as u16);
        let vec_ptr_mut = func.types.intern_thin_ptr(vec_ty, Mutability::Mut);
        let vec_ptr_const = func.types.intern_thin_ptr(vec_ty, Mutability::Not);

        let bb_pre = func.new_block();
        let bb_hdr = func.new_block();
        let bb_epi = func.new_block();
        for &b in &[bb_pre, bb_hdr, bb_epi] {
            func.blocks[b.index()].required_features = required_features;
        }
        func.blocks[bb_pre.index()].loop_depth = orig_depth.saturating_sub(1);
        func.blocks[bb_hdr.index()].loop_depth = orig_depth;
        func.blocks[bb_epi.index()].loop_depth = orig_depth.saturating_sub(1);

        // Preheader constants: `vec_end = bound_v & !(lanes - 1)`, `zero = 0`, `step = lanes`.
        let mask_val = !u64::from(lanes - 1);
        let mask_v = func.emit_scalar(bb_pre, u128::from(mask_val), usize_ty);
        let vec_end = func.emit_binop(bb_pre, BinaryOp::BitAnd, bound_v, mask_v, usize_ty);
        let zero_iv = func.emit_scalar(bb_pre, 0, usize_ty);
        let step_v = func.emit_scalar(bb_pre, u128::from(lanes), usize_ty);

        let splat = |f: &mut Function, scalar| {
            emit_splat_vec(f, bb_pre, scalar, elem_ty, elem_bytes, width_bytes, vec_ty)
        };
        let load = |f: &mut Function, access: ScevMemAccess, iv| {
            let addr = emit_vec_elem_ptr(f, bb_hdr, access, iv, vec_ptr_const);
            f.emit_load(bb_hdr, access.alias, addr, 0, vec_ty)
        };

        let (iv, reduction) = match kernel {
            VPlanKernel::ElementwiseMap {
                simd_op,
                src0,
                rhs,
                dst,
            } => {
                // Emit any invariant splat before allocating the loop parameter.
                let invariant = match rhs {
                    MapRhs::Invariant(value) => Some(splat(func, value)),
                    MapRhs::Load(_) => None,
                };
                let iv = func.add_block_param(bb_hdr, usize_ty);
                func.blocks[bb_pre.index()].term = Terminator::Goto(func.edge(bb_hdr, &[zero_iv]));
                let lhs = load(func, src0, iv);
                let rhs = match rhs {
                    MapRhs::Load(src1) => load(func, src1, iv),
                    MapRhs::Invariant(_) => invariant.unwrap(),
                };
                let result = func.emit(bb_hdr, InstRec::vec_binary(simd_op, lhs, rhs), vec_ty);
                let addr = emit_vec_elem_ptr(func, bb_hdr, dst, iv, vec_ptr_mut);
                let unit = func.types.intern_unit();
                func.emit_store(bb_hdr, dst.alias, addr, 0, result, unit);
                (iv, None)
            }
            VPlanKernel::IntReduction { src, fold, .. } => {
                // Identity vector: zero for Add/Xor/Or, all ones for And.
                let init = if fold.op == BinaryOp::BitAnd {
                    let ones = func.emit_scalar(bb_pre, u128::from(u64::MAX), elem_ty);
                    splat(func, ones)
                } else {
                    let zero = func.add_const(ConstData::VecZero);
                    func.emit(
                        bb_pre,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, zero.0, 0, 0),
                        vec_ty,
                    )
                };
                let iv = func.add_block_param(bb_hdr, usize_ty);
                let acc = func.add_block_param(bb_hdr, vec_ty);
                func.blocks[bb_pre.index()].term =
                    Terminator::Goto(func.edge(bb_hdr, &[zero_iv, init]));
                let value = load(func, src, iv);
                let next = func.emit(
                    bb_hdr,
                    InstRec::vec_binary(fold.simd_op, acc, value),
                    vec_ty,
                );
                (iv, Some((next, fold)))
            }
        };

        let next_iv = func.emit_binop(bb_hdr, BinaryOp::Add, iv, step_v, usize_ty);
        let cont = func.emit_binop(bb_hdr, BinaryOp::Lt, next_iv, vec_end, bool_ty);
        let back = match reduction {
            Some((acc, ..)) => func.edge(bb_hdr, &[next_iv, acc]),
            None => func.edge(bb_hdr, &[next_iv]),
        };
        func.blocks[bb_hdr.index()].term =
            Terminator::branch(cont, back, JumpTarget::empty(bb_epi));

        let result = if let Some((acc, fold)) = reduction {
            Some((
                fold.acc_param_idx,
                fold.finish(func, bb_epi, acc, width_bytes, elem_ty, elem_bytes),
            ))
        } else {
            None
        };
        let has_tail = func.emit_binop(bb_epi, BinaryOp::Lt, next_iv, bound_v, bool_ty);
        // Patch only the freshly allocated edge ranges. The scalar preheader
        // and the other vector version still need their original arguments.
        let tail = func.edge(self.scalar_bb, self.pre_init_args);
        let exit = func.edge(self.exit_bb, self.exit_edge_args);
        let args = &mut func.edge_args[tail.args.as_usize_range()];
        args[self.iv_param_idx] = next_iv;
        if let Some((idx, value)) = result {
            args[idx] = value;
            if let Some(pos) = self.exit_acc_pos {
                func.edge_args[exit.args.as_usize_range()][pos] = value;
            }
        }
        func.blocks[bb_epi.index()].term = Terminator::branch(has_tail, tail, exit);

        (bb_pre, bb_hdr)
    }
}

#[derive(Clone, Copy, Debug)]
struct Reduction {
    acc_param_idx: usize,
    acc_init: ValueId,
    op: BinaryOp,
    simd_op: Simd128Op,
}

impl Reduction {
    fn finish(
        self,
        func: &mut Function,
        bb_epi: BlockId,
        acc: ValueId,
        width_bytes: u32,
        elem_ty: TyId,
        elem_bytes: u32,
    ) -> ValueId {
        let Self {
            op,
            simd_op,
            acc_init,
            ..
        } = self;
        // Reduce wide lanes to 128 bits, then fold to one 32- or 64-bit lane.
        let narrow = func.intern_simd_ty(elem_ty, (16 / elem_bytes) as u16);
        let unary = |f: &mut Function, op, v| f.emit(bb_epi, InstRec::vec_unary(op, v), narrow);
        let combine =
            |f: &mut Function, a, b| f.emit(bb_epi, InstRec::vec_binary(simd_op, a, b), narrow);
        let mut folded = acc;
        if width_bytes == 32 {
            let lo = unary(func, Simd128Op::Extract128(0), acc);
            let hi = unary(func, Simd128Op::Extract128(1), acc);
            folded = combine(func, lo, hi);
        }
        for shift in [8, 4] {
            if shift >= elem_bytes {
                let hi = unary(func, Simd128Op::Psrldq(shift as u8), folded);
                folded = combine(func, folded, hi);
            }
        }
        let lane = func.emit(
            bb_epi,
            InstRec::vec_unary(Simd128Op::ExtractLane0, folded),
            elem_ty,
        );
        func.emit_binop(bb_epi, op, acc_init, lane, elem_ty)
    }
}

fn emit_vec_elem_ptr(
    func: &mut Function,
    bb: BlockId,
    access: ScevMemAccess,
    idx: ValueId,
    vec_ptr_ty: TyId,
) -> ValueId {
    let ScevMemAccess {
        base_ptr,
        elem_bytes,
        alias,
        ..
    } = access;
    let elem_ptr = func.append_inst(
        bb,
        InstRec::index_addr(alias, base_ptr, idx, elem_bytes),
        func.ty(base_ptr),
        ValueFact::NonNull,
    );
    func.append_inst(
        bb,
        InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::PtrToPtr),
            elem_ptr.0,
            0,
        ),
        vec_ptr_ty,
        ValueFact::NonNull,
    )
}

fn emit_splat_vec(
    func: &mut Function,
    bb: BlockId,
    scalar_val: ValueId,
    elem_ty: TyId,
    elem_bytes: u32,
    width_bytes: u32,
    vec_ty: TyId,
) -> ValueId {
    let op = crate::util::splat_op_for(elem_bytes);
    let splat = InstRec::vec_unary(op, scalar_val);
    if width_bytes == 16 || op == Simd128Op::Splat8 {
        return func.emit(bb, splat, vec_ty);
    }
    // Wider word/dword/qword splats duplicate a 128-bit lane.
    let vec128_ty = func.intern_simd_ty(elem_ty, (16 / elem_bytes) as u16);
    let lo = func.emit(bb, splat, vec128_ty);
    let wide = func.emit(
        bb,
        InstRec::vec_unary(Simd128Op::ZeroExt128To256, lo),
        vec_ty,
    );
    func.emit(
        bb,
        InstRec::vec_binary(Simd128Op::Insert128(1), wide, lo),
        vec_ty,
    )
}

fn match_elementwise_map(
    func: &Function,
    bb_defs: &HashSet<ValueId>,
    dst: ScevMemAccess,
    loads: &[ScevMemAccess],
) -> Option<VPlanKernel> {
    if !matches!(dst.elem_bytes, 1 | 2 | 4 | 8)
        || !matches!(func.types.shape(dst.elem_ty), TypeShape::Int { .. })
    {
        return None;
    }
    let st_rec = func.inst(dst.inst);
    let val_v = ValueId(st_rec.b);
    let val_rec = func.inst(val_v);
    if val_rec.is_dead() || val_rec.op != Opcode::BinOp || func.ty(val_v) != dst.elem_ty {
        return None;
    }
    let op = decode_binop(val_rec.aux);
    let simd_op = crate::util::map_binop_to_simd(op, dst.elem_bytes)?;
    let a = ValueId(val_rec.a);
    let b = ValueId(val_rec.b);

    let find_load = |v: ValueId| -> Option<ScevMemAccess> {
        loads
            .iter()
            .copied()
            .find(|m| m.inst == v && m.elem_ty == dst.elem_ty && m.elem_bytes == dst.elem_bytes)
    };

    let invariant = |v| !bb_defs.contains(&v) && func.ty(v) == dst.elem_ty;
    let (src0, rhs) = if loads.len() == 2 {
        let lhs = find_load(a)?;
        let rhs = find_load(b)?;
        if lhs.inst == rhs.inst {
            return None;
        }
        (lhs, MapRhs::Load(rhs))
    } else if let Some(load) = find_load(a)
        && invariant(b)
    {
        (load, MapRhs::Invariant(b))
    } else if let Some(load) = find_load(b)
        && invariant(a)
        && is_commutative_int_op(op)
    {
        (load, MapRhs::Invariant(a))
    } else {
        return None;
    };
    Some(VPlanKernel::ElementwiseMap {
        simd_op,
        src0,
        rhs,
        dst,
    })
}

fn match_int_reduction(
    func: &Function,
    src: ScevMemAccess,
    acc_param_idx: usize,
    acc_bp: ValueId,
    acc_init: ValueId,
    acc_next: ValueId,
) -> Option<VPlanKernel> {
    if !matches!(src.elem_bytes, 4 | 8)
        || !matches!(func.types.shape(src.elem_ty), TypeShape::Int { .. })
        || func.ty(acc_bp) != src.elem_ty
    {
        return None;
    }
    let rec = func.inst(acc_next);
    if rec.is_dead() || rec.op != Opcode::BinOp || func.ty(acc_next) != src.elem_ty {
        return None;
    }
    let op = decode_binop(rec.aux);
    if !is_commutative_int_op(op) {
        return None;
    }
    let simd_op = crate::util::map_binop_to_simd(op, src.elem_bytes)?;
    let a = ValueId(rec.a);
    let b = ValueId(rec.b);
    if (a == acc_bp && b == src.inst) || (b == acc_bp && a == src.inst) {
        Some(VPlanKernel::IntReduction {
            src,
            fold: Reduction {
                acc_param_idx,
                acc_init,
                op,
                simd_op,
            },
            acc_next,
        })
    } else {
        None
    }
}

fn is_commutative_int_op(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add
            | BinaryOp::AddUnchecked
            | BinaryOp::BitXor
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitOrDisjoint
    )
}
