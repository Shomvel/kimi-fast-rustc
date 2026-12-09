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
use kfrc_body::{
    BinaryOp, CastKind, IntegerWidth, Mutability, Simd128Op, SizeAlign, TyId, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CompileTier, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, ValueFact, ValueId, decode_binop, encode_binop, encode_cast,
    encode_simd_op as encode_simd,
};
use kfrc_cfg_ir::target_features::TargetFeatureSet;

use super::LoopOptStats;
use super::scev::{LoopScev, ScevMemAccess, TripCount, const_i64};

/// Global runtime capability flag symbol probed by CPUID multi-versioned loops (S6).
pub const CPU_CAPS_SYMBOL: &str = "__kfrc_cpu_caps";
/// Bit 1 of `__kfrc_cpu_caps`: CPU + OS XSAVE support AVX2 + BMI2.
pub const CPU_CAP_AVX2_BIT: u64 = 1 << 1;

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
        elem_ty: TyId,
        elem_bytes: u32,
        simd_op: Simd128Op,
        src0: ScevMemAccess,
        rhs: MapRhs,
        dst: ScevMemAccess,
    },
    /// `acc = acc <op> src[i]` (`u32`/`u64` associative horizontal integer reduction).
    IntReduction {
        elem_ty: TyId,
        elem_bytes: u32,
        op: BinaryOp,
        simd_op: Simd128Op,
        src: ScevMemAccess,
        acc_param_idx: usize,
        acc_init: ValueId,
        acc_next: ValueId,
    },
}

fn map_int_binop_to_simd(op: BinaryOp, elem_bytes: u32) -> Option<Simd128Op> {
    match op {
        BinaryOp::Add | BinaryOp::AddUnchecked => match elem_bytes {
            1 => Some(Simd128Op::Add8),
            2 => Some(Simd128Op::Add16),
            4 => Some(Simd128Op::Add32),
            8 => Some(Simd128Op::Add64),
            _ => None,
        },
        BinaryOp::Sub | BinaryOp::SubUnchecked => match elem_bytes {
            1 => Some(Simd128Op::Sub8),
            2 => Some(Simd128Op::Sub16),
            4 => Some(Simd128Op::Sub32),
            8 => Some(Simd128Op::Sub64),
            _ => None,
        },
        BinaryOp::BitXor => Some(Simd128Op::BitXor),
        BinaryOp::BitAnd => Some(Simd128Op::BitAnd),
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => Some(Simd128Op::BitOr),
        _ => None,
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
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let candidates: Vec<BlockId> = dom.rpo.clone();
        let mut did_one = false;

        for bb in candidates {
            if bb == BlockId(0)
                || vectorized_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
                || func.blocks[bb.index()].required_features != 0
            {
                continue;
            }
            if try_vectorize_loop(func, &dom, &preds, bb, allow_cpuid_mv, vectorized_headers, stats)
            {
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

    // Verify latch branches cleanly `(back_t -> bb, exit_t -> exit_bb)`.
    let Terminator::Branch {
        then_target,
        else_target,
        ..
    } = func.blocks[bb.index()].term
    else {
        return false;
    };
    let (back_t, exit_t) = if then_target.block == bb && else_target.block != bb {
        (then_target, else_target)
    } else if else_target.block == bb && then_target.block != bb {
        (else_target, then_target)
    } else {
        return false;
    };
    let exit_bb = exit_t.block;
    let params = func.blocks[bb.index()].params.clone();
    let back_args = func.edge_arg_slice(back_t.args).to_vec();
    let Some(pre_init_args) = get_single_edge_args(func, preheader, bb) else {
        return false;
    };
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

    let mut bb_defs: HashSet<ValueId> = HashSet::default();
    for &p in &params {
        bb_defs.insert(p);
    }
    for &iv in &live_insts {
        bb_defs.insert(iv);
    }

    let exit_sole_pred = preds[exit_bb.index()]
        .iter()
        .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
        .all(|&p| p == bb);
    let mut direct_live_outs: Vec<ValueId> = Vec::new();
    let mut escapes_bad = false;
    for (bi, blk) in func.blocks.iter().enumerate() {
        let ob = BlockId(bi as u32);
        if ob == bb || bi >= dom.rpo_pos.len() || dom.rpo_pos[bi] == u32::MAX {
            continue;
        }
        let dom_by_exit = exit_sole_pred && dom.dominates(exit_bb, ob);
        let mut check_op = |op: ValueId| {
            if bb_defs.contains(&op) {
                if !dom_by_exit {
                    escapes_bad = true;
                } else if !direct_live_outs.contains(&op) {
                    direct_live_outs.push(op);
                }
            }
        };
        for &iv in &blk.insts {
            if !func.inst(iv).is_dead() {
                func.for_each_operand(iv, &mut check_op);
            }
        }
        match blk.term {
            Terminator::Return(Some(rv)) => check_op(rv),
            Terminator::Branch { cond, .. } => check_op(cond),
            Terminator::Switch { discriminant, .. } => check_op(discriminant),
            _ => {}
        }
        blk.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                check_op(a);
            }
        });
        if escapes_bad {
            return false;
        }
    }
    // Check `bb`'s own exit edge args too.
    let exit_edge_args = func.edge_arg_slice(exit_t.args).to_vec();
    let mut live_outs = direct_live_outs.clone();
    for &a in &exit_edge_args {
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
        let acc_via_exit_param =
            direct_live_outs.is_empty() && exit_edge_args.contains(&acc_next);
        if live_outs.len() == 1
            && live_outs[0] == acc_next
            && (exit_sole_pred || acc_via_exit_param)
        {
            match_int_reduction(
                func,
                loads[0],
                acc_param_idx,
                acc_bp,
                acc_init,
                acc_next,
            )
        } else {
            None
        }
    } else {
        None
    };

    let Some(kernel) = kernel else {
        return false;
    };

    // Verify all instructions in `bb` are accounted for (no hidden extra stores/side effects).
    let (elem_bytes, num_loads, num_stores, is_reduction) = match kernel {
        VPlanKernel::ElementwiseMap {
            elem_bytes, rhs, ..
        } => (
            elem_bytes,
            if matches!(rhs, MapRhs::Load(_)) { 2 } else { 1 },
            1,
            false,
        ),
        VPlanKernel::IntReduction { elem_bytes, .. } => (elem_bytes, 1, 0, true),
    };

    let cost = evaluate_vplan_cost(elem_bytes, num_loads, num_stores, 1, is_reduction);
    if cost.speedup_128_x100 < MIN_VEC128_SPEEDUP_X100 {
        return false;
    }

    // Decide vectorization strategy:
    // - Static 256-bit AVX2 when `func.target_features.has_avx2()`.
    // - Runtime CPUID AVX2 + SSE2 multi-versioning when baseline + `Tier2Hot` + `allow_cpuid_mv`
    //   + cost >= 1.50x + trip count not known < 64.
    // - Baseline 128-bit SSE2 otherwise.
    let static_avx2 = func.target_features.has_avx2();
    let trip_too_small_for_mv = matches!(scev.trip_count, TripCount::KnownConst(n) if n < MIN_CPUID_AVX2_BTC);
    let can_cpuid_mv = !static_avx2
        && allow_cpuid_mv
        && func.compile_tier == CompileTier::Tier2Hot
        && !trip_too_small_for_mv
        && cost.speedup_256_vs_128_x100 >= MIN_CPUID_AVX2_SPEEDUP_X100;

    // For reductions with `exit_bb` directly using `acc_next` without a `BlockParam`,
    // promote `acc_next` into a new `BlockParam` on `exit_bb` so both scalar & vector
    // epilogues can jump to `exit_bb` with clean SSA dominance!
    let exit_acc_slot = if let VPlanKernel::IntReduction {
        elem_ty, acc_next, ..
    } = kernel
    {
        if let Some(pos) = exit_edge_args.iter().position(|&a| a == acc_next) {
            Some((pos, false))
        } else {
            let merged_bp = func.add_block_param(exit_bb, elem_ty);
            replace_uses_outside_block(func, bb, acc_next, merged_bp);
            let mut new_exit_args = exit_edge_args.clone();
            new_exit_args.push(acc_next);
            let new_range = func.push_edge_args(&new_exit_args);
            patch_edge_args(func, bb, exit_bb, new_range);
            Some((new_exit_args.len() - 1, true))
        }
    } else {
        None
    };

    let usize_ty = func.ty(iv_bp);
    let bool_ty = func
        .types
        .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let orig_depth = func.blocks[bb.index()].loop_depth;
    let final_exit_args = get_single_edge_args(func, bb, exit_bb).unwrap_or_default();

    // Create dispatch block `bb_dispatch` and retarget `preheader -> bb` to `bb_dispatch`.
    let bb_dispatch = func.new_block();
    func.blocks[bb_dispatch.index()].loop_depth = orig_depth.saturating_sub(1);
    retarget_single_edge(func, preheader, bb, bb_dispatch, RangeU32::EMPTY);

    if static_avx2 {
        let (bb_v256_pre, v256_hdr) = emit_vplan_loop(
            func,
            kernel,
            256,
            0, // Already statically AVX2!
            orig_depth,
            usize_ty,
            bool_ty,
            bound_v,
            bb,
            exit_bb,
            iv_param_idx,
            &pre_init_args,
            &final_exit_args,
            exit_acc_slot.map(|(p, _)| p),
        );
        vectorized_headers.insert(v256_hdr);

        let lanes256 = 32 / elem_bytes;
        let c_l = func.add_const(ConstData::Scalar(u128::from(lanes256)));
        let l_v = func.append_inst(
            bb_dispatch,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c_l.0, 0, 0),
            usize_ty,
            ValueFact::Const(u64::from(lanes256)),
        );
        let enough = func.append_inst(
            bb_dispatch,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ge),
                bound_v.0,
                l_v.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let tail_args = func.push_edge_args(&pre_init_args);
        func.blocks[bb_dispatch.index()].term = Terminator::Branch {
            cond: enough,
            then_target: JumpTarget {
                block: bb_v256_pre,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb,
                args: tail_args,
            },
        };
    } else if can_cpuid_mv {
        // S6 CPUID Multi-Versioning:
        // bb_dispatch: if bound_v >= lanes256 -> bb_guard else bb_chk128
        // bb_guard (`is_feature_guard = true`): if (__kfrc_cpu_caps & 2) != 0 -> bb_v256_pre else bb_v128_pre
        // bb_chk128: if bound_v >= lanes128 -> bb_v128_pre else bb (scalar tail)
        let (bb_v256_pre, v256_hdr) = emit_vplan_loop(
            func,
            kernel,
            256,
            TargetFeatureSet::AVX2,
            orig_depth,
            usize_ty,
            bool_ty,
            bound_v,
            bb,
            exit_bb,
            iv_param_idx,
            &pre_init_args,
            &final_exit_args,
            exit_acc_slot.map(|(p, _)| p),
        );
        let (bb_v128_pre, v128_hdr) = emit_vplan_loop(
            func,
            kernel,
            128,
            0,
            orig_depth,
            usize_ty,
            bool_ty,
            bound_v,
            bb,
            exit_bb,
            iv_param_idx,
            &pre_init_args,
            &final_exit_args,
            exit_acc_slot.map(|(p, _)| p),
        );
        vectorized_headers.insert(v256_hdr);
        vectorized_headers.insert(v128_hdr);

        let bb_guard = func.new_block();
        func.blocks[bb_guard.index()].loop_depth = orig_depth.saturating_sub(1);
        func.blocks[bb_guard.index()].is_feature_guard = true;

        let bb_chk128 = func.new_block();
        func.blocks[bb_chk128.index()].loop_depth = orig_depth.saturating_sub(1);

        // bb_dispatch: bound_v >= lanes256
        let lanes256 = 32 / elem_bytes;
        let c256 = func.add_const(ConstData::Scalar(u128::from(lanes256)));
        let l256_v = func.append_inst(
            bb_dispatch,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c256.0, 0, 0),
            usize_ty,
            ValueFact::Const(u64::from(lanes256)),
        );
        let ge256 = func.append_inst(
            bb_dispatch,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ge),
                bound_v.0,
                l256_v.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_dispatch.index()].term = Terminator::Branch {
            cond: ge256,
            then_target: JumpTarget {
                block: bb_guard,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_chk128,
                args: RangeU32::EMPTY,
            },
        };

        // bb_guard: load byte ptr [__kfrc_cpu_caps], test bit 1 (AVX2 + BMI2)
        let u8_ty = func.types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let ptr_u8_ty = func.types.intern(
            TypeShape::RawPointer {
                pointee: u8_ty,
                mutability: Mutability::Not,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let caps_sym = func.intern_symbol(CPU_CAPS_SYMBOL);
        let caps_addr = func.append_inst(
            bb_guard,
            InstRec::new(Opcode::SymbolAddr, AliasDomain::SHARED_UNKNOWN, caps_sym.0, 0, 0),
            ptr_u8_ty,
            ValueFact::NonNull,
        );
        let caps_byte = func.append_inst(
            bb_guard,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, caps_addr.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let c_mask = func.add_const(ConstData::Scalar(u128::from(CPU_CAP_AVX2_BIT)));
        let mask_v = func.append_inst(
            bb_guard,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c_mask.0, 0, 0),
            u8_ty,
            ValueFact::Const(CPU_CAP_AVX2_BIT),
        );
        let masked = func.append_inst(
            bb_guard,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::BitAnd),
                caps_byte.0,
                mask_v.0,
            ),
            u8_ty,
            ValueFact::Unknown,
        );
        let c_zero = func.add_const(ConstData::Scalar(0));
        let zero_u8 = func.append_inst(
            bb_guard,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c_zero.0, 0, 0),
            u8_ty,
            ValueFact::Const(0),
        );
        let has_avx2 = func.append_inst(
            bb_guard,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                masked.0,
                zero_u8.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_guard.index()].term = Terminator::Branch {
            cond: has_avx2,
            then_target: JumpTarget {
                block: bb_v256_pre,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_v128_pre,
                args: RangeU32::EMPTY,
            },
        };

        // bb_chk128: bound_v >= lanes128
        let lanes128 = 16 / elem_bytes;
        let c128 = func.add_const(ConstData::Scalar(u128::from(lanes128)));
        let l128_v = func.append_inst(
            bb_chk128,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c128.0, 0, 0),
            usize_ty,
            ValueFact::Const(u64::from(lanes128)),
        );
        let ge128 = func.append_inst(
            bb_chk128,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ge),
                bound_v.0,
                l128_v.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let tail_args = func.push_edge_args(&pre_init_args);
        func.blocks[bb_chk128.index()].term = Terminator::Branch {
            cond: ge128,
            then_target: JumpTarget {
                block: bb_v128_pre,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb,
                args: tail_args,
            },
        };
    } else {
        // Baseline 128-bit SSE2 VPlan loop.
        let (bb_v128_pre, v128_hdr) = emit_vplan_loop(
            func,
            kernel,
            128,
            0,
            orig_depth,
            usize_ty,
            bool_ty,
            bound_v,
            bb,
            exit_bb,
            iv_param_idx,
            &pre_init_args,
            &final_exit_args,
            exit_acc_slot.map(|(p, _)| p),
        );
        vectorized_headers.insert(v128_hdr);

        let lanes128 = 16 / elem_bytes;
        let c128 = func.add_const(ConstData::Scalar(u128::from(lanes128)));
        let l128_v = func.append_inst(
            bb_dispatch,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c128.0, 0, 0),
            usize_ty,
            ValueFact::Const(u64::from(lanes128)),
        );
        let enough = func.append_inst(
            bb_dispatch,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ge),
                bound_v.0,
                l128_v.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let tail_args = func.push_edge_args(&pre_init_args);
        func.blocks[bb_dispatch.index()].term = Terminator::Branch {
            cond: enough,
            then_target: JumpTarget {
                block: bb_v128_pre,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb,
                args: tail_args,
            },
        };
    }

    vectorized_headers.insert(bb);
    stats.loops_vectorized += 1;
    true
}

/// Emit a complete `(bb_vpre, bb_vhdr, bb_vepi)` VPlan vector loop at `width_bits` (`128` or `256`).
#[allow(clippy::too_many_arguments)]
fn emit_vplan_loop(
    func: &mut Function,
    kernel: VPlanKernel,
    width_bits: u32,
    required_features: u64,
    orig_depth: u16,
    usize_ty: TyId,
    bool_ty: TyId,
    bound_v: ValueId,
    scalar_bb: BlockId,
    exit_bb: BlockId,
    iv_param_idx: usize,
    pre_init_args: &[ValueId],
    exit_edge_args: &[ValueId],
    exit_acc_pos: Option<usize>,
) -> (BlockId, BlockId) {
    let width_bytes = width_bits / 8;
    let elem_bytes = match kernel {
        VPlanKernel::ElementwiseMap { elem_bytes, .. }
        | VPlanKernel::IntReduction { elem_bytes, .. } => elem_bytes,
    };
    let elem_ty = match kernel {
        VPlanKernel::ElementwiseMap { elem_ty, .. }
        | VPlanKernel::IntReduction { elem_ty, .. } => elem_ty,
    };
    let lanes = width_bytes / elem_bytes;
    let vec_ty = func.intern_simd_ty(elem_ty, lanes as u16);
    let vec_ptr_mut = func.types.intern(
        TypeShape::RawPointer {
            pointee: vec_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let vec_ptr_const = func.types.intern(
        TypeShape::RawPointer {
            pointee: vec_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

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
    let c_mask = func.add_const(ConstData::Scalar(u128::from(mask_val)));
    let mask_v = func.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_mask.0, 0, 0),
        usize_ty,
        ValueFact::Const(mask_val),
    );
    let vec_end = func.append_inst(
        bb_pre,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitAnd),
            bound_v.0,
            mask_v.0,
        ),
        usize_ty,
        ValueFact::Unknown,
    );
    let c_zero = func.add_const(ConstData::Scalar(0));
    let zero_iv = func.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_zero.0, 0, 0),
        usize_ty,
        ValueFact::Const(0),
    );
    let c_step = func.add_const(ConstData::Scalar(u128::from(lanes)));
    let step_v = func.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_step.0, 0, 0),
        usize_ty,
        ValueFact::Const(u64::from(lanes)),
    );

    match kernel {
        VPlanKernel::ElementwiseMap {
            simd_op,
            src0,
            rhs,
            dst,
            ..
        } => {
            let splat_rhs = match rhs {
                MapRhs::Invariant(inv) => Some(emit_splat_vec(
                    func, bb_pre, inv, elem_ty, elem_bytes, width_bits, vec_ty,
                )),
                MapRhs::Load(_) => None,
            };

            let viv = func.add_block_param(bb_hdr, usize_ty);
            let pre_args = func.push_edge_args(&[zero_iv]);
            func.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget {
                block: bb_hdr,
                args: pre_args,
            });

            // Load src0 vector
            let p0 = emit_vec_elem_ptr(func, bb_hdr, src0.base_ptr, viv, elem_bytes, src0.alias, vec_ptr_const);
            let v0 = func.append_inst(
                bb_hdr,
                InstRec::new(Opcode::Load, src0.alias, 0, p0.0, 0),
                vec_ty,
                ValueFact::Unknown,
            );
            let v1 = match rhs {
                MapRhs::Load(src1) => {
                    let p1 = emit_vec_elem_ptr(func, bb_hdr, src1.base_ptr, viv, elem_bytes, src1.alias, vec_ptr_const);
                    func.append_inst(
                        bb_hdr,
                        InstRec::new(Opcode::Load, src1.alias, 0, p1.0, 0),
                        vec_ty,
                        ValueFact::Unknown,
                    )
                }
                MapRhs::Invariant(_) => splat_rhs.unwrap(),
            };
            let vres = func.append_inst(
                bb_hdr,
                InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, encode_simd(simd_op), v0.0, v1.0),
                vec_ty,
                ValueFact::Unknown,
            );
            let pd = emit_vec_elem_ptr(func, bb_hdr, dst.base_ptr, viv, elem_bytes, dst.alias, vec_ptr_mut);
            let unit_ty = func
                .types
                .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
            func.append_inst(
                bb_hdr,
                InstRec::new(Opcode::Store, dst.alias, 0, pd.0, vres.0),
                unit_ty,
                ValueFact::Unknown,
            );

            let viv_next = func.append_inst(
                bb_hdr,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Add),
                    viv.0,
                    step_v.0,
                ),
                usize_ty,
                ValueFact::Unknown,
            );
            let cont = func.append_inst(
                bb_hdr,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Lt),
                    viv_next.0,
                    vec_end.0,
                ),
                bool_ty,
                ValueFact::Unknown,
            );
            let back_args = func.push_edge_args(&[viv_next]);
            func.blocks[bb_hdr.index()].term = Terminator::Branch {
                cond: cont,
                then_target: JumpTarget {
                    block: bb_hdr,
                    args: back_args,
                },
                else_target: JumpTarget {
                    block: bb_epi,
                    args: RangeU32::EMPTY,
                },
            };

            // Epilogue: if viv_next < bound_v -> scalar tail, else -> exit_bb!
            let has_tail = func.append_inst(
                bb_epi,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Lt),
                    viv_next.0,
                    bound_v.0,
                ),
                bool_ty,
                ValueFact::Unknown,
            );
            let mut tail_args_v = pre_init_args.to_vec();
            tail_args_v[iv_param_idx] = viv_next;
            let tail_args = func.push_edge_args(&tail_args_v);
            let exit_args = func.push_edge_args(exit_edge_args);
            func.blocks[bb_epi.index()].term = Terminator::Branch {
                cond: has_tail,
                then_target: JumpTarget {
                    block: scalar_bb,
                    args: tail_args,
                },
                else_target: JumpTarget {
                    block: exit_bb,
                    args: exit_args,
                },
            };
        }
        VPlanKernel::IntReduction {
            op,
            simd_op,
            src,
            acc_param_idx,
            acc_init,
            ..
        } => {
            // Identity vector for accumulator: 0 for Add/Xor/Or, all-ones for And.
            let init_vacc = if op == BinaryOp::BitAnd {
                let c_all1 = func.add_const(ConstData::Scalar(u128::from(u64::MAX)));
                let ones_sc = func.append_inst(
                    bb_pre,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c_all1.0, 0, 0),
                    elem_ty,
                    ValueFact::Const(u64::MAX),
                );
                emit_splat_vec(func, bb_pre, ones_sc, elem_ty, elem_bytes, width_bits, vec_ty)
            } else {
                let cz = func.add_const(ConstData::VecZero);
                func.append_inst(
                    bb_pre,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cz.0, 0, 0),
                    vec_ty,
                    ValueFact::Unknown,
                )
            };

            let viv = func.add_block_param(bb_hdr, usize_ty);
            let vacc = func.add_block_param(bb_hdr, vec_ty);
            let pre_args = func.push_edge_args(&[zero_iv, init_vacc]);
            func.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget {
                block: bb_hdr,
                args: pre_args,
            });

            let p0 = emit_vec_elem_ptr(func, bb_hdr, src.base_ptr, viv, elem_bytes, src.alias, vec_ptr_const);
            let vload = func.append_inst(
                bb_hdr,
                InstRec::new(Opcode::Load, src.alias, 0, p0.0, 0),
                vec_ty,
                ValueFact::Unknown,
            );
            let vacc_next = func.append_inst(
                bb_hdr,
                InstRec::new(
                    Opcode::VecBinOp,
                    AliasDomain::NONE,
                    encode_simd(simd_op),
                    vacc.0,
                    vload.0,
                ),
                vec_ty,
                ValueFact::Unknown,
            );
            let viv_next = func.append_inst(
                bb_hdr,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Add),
                    viv.0,
                    step_v.0,
                ),
                usize_ty,
                ValueFact::Unknown,
            );
            let cont = func.append_inst(
                bb_hdr,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Lt),
                    viv_next.0,
                    vec_end.0,
                ),
                bool_ty,
                ValueFact::Unknown,
            );
            let back_args = func.push_edge_args(&[viv_next, vacc_next]);
            func.blocks[bb_hdr.index()].term = Terminator::Branch {
                cond: cont,
                then_target: JumpTarget {
                    block: bb_hdr,
                    args: back_args,
                },
                else_target: JumpTarget {
                    block: bb_epi,
                    args: RangeU32::EMPTY,
                },
            };

            // Horizontal reduction of `vacc_next` in `bb_epi` -> `acc_after = acc_init op reduced`.
            let vec128_ty = func.intern_simd_ty(elem_ty, (16 / elem_bytes) as u16);
            let v128 = if width_bits == 256 {
                let lo = func.append_inst(
                    bb_epi,
                    InstRec::new(
                        Opcode::VecUnary,
                        AliasDomain::NONE,
                        encode_simd(Simd128Op::Extract128(0)),
                        vacc_next.0,
                        0,
                    ),
                    vec128_ty,
                    ValueFact::Unknown,
                );
                let hi = func.append_inst(
                    bb_epi,
                    InstRec::new(
                        Opcode::VecUnary,
                        AliasDomain::NONE,
                        encode_simd(Simd128Op::Extract128(1)),
                        vacc_next.0,
                        0,
                    ),
                    vec128_ty,
                    ValueFact::Unknown,
                );
                func.append_inst(
                    bb_epi,
                    InstRec::new(
                        Opcode::VecBinOp,
                        AliasDomain::NONE,
                        encode_simd(simd_op),
                        lo.0,
                        hi.0,
                    ),
                    vec128_ty,
                    ValueFact::Unknown,
                )
            } else {
                vacc_next
            };

            // Fold high 64 bits into low 64 bits (`Psrldq(8)`).
            let hi64 = func.append_inst(
                bb_epi,
                InstRec::new(
                    Opcode::VecUnary,
                    AliasDomain::NONE,
                    encode_simd(Simd128Op::Psrldq(8)),
                    v128.0,
                    0,
                ),
                vec128_ty,
                ValueFact::Unknown,
            );
            let mut folded = func.append_inst(
                bb_epi,
                InstRec::new(
                    Opcode::VecBinOp,
                    AliasDomain::NONE,
                    encode_simd(simd_op),
                    v128.0,
                    hi64.0,
                ),
                vec128_ty,
                ValueFact::Unknown,
            );
            if elem_bytes == 4 {
                let hi32 = func.append_inst(
                    bb_epi,
                    InstRec::new(
                        Opcode::VecUnary,
                        AliasDomain::NONE,
                        encode_simd(Simd128Op::Psrldq(4)),
                        folded.0,
                        0,
                    ),
                    vec128_ty,
                    ValueFact::Unknown,
                );
                folded = func.append_inst(
                    bb_epi,
                    InstRec::new(
                        Opcode::VecBinOp,
                        AliasDomain::NONE,
                        encode_simd(simd_op),
                        folded.0,
                        hi32.0,
                    ),
                    vec128_ty,
                    ValueFact::Unknown,
                );
            }
            let lane0 = func.append_inst(
                bb_epi,
                InstRec::new(
                    Opcode::VecUnary,
                    AliasDomain::NONE,
                    encode_simd(Simd128Op::ExtractLane0),
                    folded.0,
                    0,
                ),
                elem_ty,
                ValueFact::Unknown,
            );
            let acc_after = func.append_inst(
                bb_epi,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(op),
                    acc_init.0,
                    lane0.0,
                ),
                elem_ty,
                ValueFact::Unknown,
            );

            let has_tail = func.append_inst(
                bb_epi,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Lt),
                    viv_next.0,
                    bound_v.0,
                ),
                bool_ty,
                ValueFact::Unknown,
            );
            let mut tail_args_v = pre_init_args.to_vec();
            tail_args_v[iv_param_idx] = viv_next;
            tail_args_v[acc_param_idx] = acc_after;
            let tail_args = func.push_edge_args(&tail_args_v);

            let mut exit_args_v = exit_edge_args.to_vec();
            if let Some(pos) = exit_acc_pos {
                exit_args_v[pos] = acc_after;
            }
            let exit_args = func.push_edge_args(&exit_args_v);
            func.blocks[bb_epi.index()].term = Terminator::Branch {
                cond: has_tail,
                then_target: JumpTarget {
                    block: scalar_bb,
                    args: tail_args,
                },
                else_target: JumpTarget {
                    block: exit_bb,
                    args: exit_args,
                },
            };
        }
    }

    (bb_pre, bb_hdr)
}

fn emit_vec_elem_ptr(
    func: &mut Function,
    bb: BlockId,
    base_ptr: ValueId,
    idx: ValueId,
    elem_bytes: u32,
    alias: AliasDomain,
    vec_ptr_ty: TyId,
) -> ValueId {
    let elem_ptr = func.append_inst(
        bb,
        InstRec::new(Opcode::IndexAddr, alias, elem_bytes, base_ptr.0, idx.0),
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
    width_bits: u32,
    vec_ty: TyId,
) -> ValueId {
    let splat_op = match elem_bytes {
        1 => Simd128Op::Splat8,
        2 => Simd128Op::Splat16,
        4 => Simd128Op::Splat32,
        8 => Simd128Op::Splat64,
        _ => unreachable!(),
    };
    if width_bits == 128 || splat_op == Simd128Op::Splat8 {
        return func.append_inst(
            bb,
            InstRec::new(
                Opcode::VecUnary,
                AliasDomain::NONE,
                encode_simd(splat_op),
                scalar_val.0,
                0,
            ),
            vec_ty,
            ValueFact::Unknown,
        );
    }
    // 256-bit AVX2 for 16/32/64-bit splats: `v128 = Splat(scalar)` + `ZeroExt128To256` + `Insert128(1)`.
    let vec128_ty = func.intern_simd_ty(elem_ty, (16 / elem_bytes) as u16);
    let v128 = func.append_inst(
        bb,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(splat_op),
            scalar_val.0,
            0,
        ),
        vec128_ty,
        ValueFact::Unknown,
    );
    let zext = func.append_inst(
        bb,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::ZeroExt128To256),
            v128.0,
            0,
        ),
        vec_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Insert128(1)),
            zext.0,
            v128.0,
        ),
        vec_ty,
        ValueFact::Unknown,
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
    let simd_op = map_int_binop_to_simd(op, dst.elem_bytes)?;
    let a = ValueId(val_rec.a);
    let b = ValueId(val_rec.b);

    let find_load = |v: ValueId| -> Option<ScevMemAccess> {
        loads
            .iter()
            .copied()
            .find(|m| m.inst == v && m.elem_ty == dst.elem_ty && m.elem_bytes == dst.elem_bytes)
    };

    if loads.len() == 2 {
        let l0 = find_load(a)?;
        let l1 = find_load(b)?;
        if l0.inst == l1.inst {
            return None;
        }
        return Some(VPlanKernel::ElementwiseMap {
            elem_ty: dst.elem_ty,
            elem_bytes: dst.elem_bytes,
            simd_op,
            src0: l0,
            rhs: MapRhs::Load(l1),
            dst,
        });
    }

    // 1 load + 1 loop-invariant scalar operand.
    if let Some(l0) = find_load(a)
        && !bb_defs.contains(&b)
        && func.ty(b) == dst.elem_ty
    {
        return Some(VPlanKernel::ElementwiseMap {
            elem_ty: dst.elem_ty,
            elem_bytes: dst.elem_bytes,
            simd_op,
            src0: l0,
            rhs: MapRhs::Invariant(b),
            dst,
        });
    }
    if let Some(l0) = find_load(b)
        && !bb_defs.contains(&a)
        && func.ty(a) == dst.elem_ty
        && is_commutative_int_op(op)
    {
        return Some(VPlanKernel::ElementwiseMap {
            elem_ty: dst.elem_ty,
            elem_bytes: dst.elem_bytes,
            simd_op,
            src0: l0,
            rhs: MapRhs::Invariant(a),
            dst,
        });
    }
    None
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
    let simd_op = map_int_binop_to_simd(op, src.elem_bytes)?;
    let a = ValueId(rec.a);
    let b = ValueId(rec.b);
    if (a == acc_bp && b == src.inst) || (b == acc_bp && a == src.inst) {
        Some(VPlanKernel::IntReduction {
            elem_ty: src.elem_ty,
            elem_bytes: src.elem_bytes,
            op,
            simd_op,
            src,
            acc_param_idx,
            acc_init,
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

fn get_single_edge_args(func: &Function, src: BlockId, dst: BlockId) -> Option<Vec<ValueId>> {
    let mut found = None;
    let mut count = 0usize;
    func.blocks[src.index()].term.for_each_target(|t| {
        if t.block == dst {
            count += 1;
            found = Some(func.edge_arg_slice(t.args).to_vec());
        }
    });
    if count == 1 { found } else { None }
}

fn retarget_single_edge(
    func: &mut Function,
    src: BlockId,
    old_dst: BlockId,
    new_dst: BlockId,
    new_args: RangeU32,
) {
    let mut term = std::mem::replace(&mut func.blocks[src.index()].term, Terminator::Unreachable);
    let patch = |t: &mut JumpTarget| {
        if t.block == old_dst {
            t.block = new_dst;
            t.args = new_args;
        }
    };
    match &mut term {
        Terminator::Goto(t) => patch(t),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            patch(then_target);
            patch(else_target);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for (_, t) in cases {
                patch(t);
            }
            patch(otherwise);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    func.blocks[src.index()].term = term;
}

fn patch_edge_args(func: &mut Function, src: BlockId, dst: BlockId, new_args: RangeU32) {
    let mut term = std::mem::replace(&mut func.blocks[src.index()].term, Terminator::Unreachable);
    let patch = |t: &mut JumpTarget| {
        if t.block == dst {
            t.args = new_args;
        }
    };
    match &mut term {
        Terminator::Goto(t) => patch(t),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            patch(then_target);
            patch(else_target);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for (_, t) in cases {
                patch(t);
            }
            patch(otherwise);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    func.blocks[src.index()].term = term;
}

fn replace_uses_outside_block(
    func: &mut Function,
    skip_bb: BlockId,
    old_v: ValueId,
    new_v: ValueId,
) {
    let map_raw = |raw: u32| if raw == old_v.0 { new_v.0 } else { raw };
    let n_blks = func.blocks.len();
    for bi in 0..n_blks {
        if BlockId(bi as u32) == skip_bb {
            continue;
        }
        let insts_len = func.blocks[bi].insts.len();
        for ii in 0..insts_len {
            let v = func.blocks[bi].insts[ii];
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Call
                | Opcode::CallIndirect
                | Opcode::MakeAggregate
                | Opcode::MakeVariant
                | Opcode::IntIntrinsic
                | Opcode::FloatIntrinsic
                | Opcode::VecOp3
                | Opcode::CopyBytes
                | Opcode::InlineAsm
                | Opcode::HeapFree => {
                    let s = rec.a as usize;
                    let e = s + rec.b as usize;
                    for slot in &mut func.extra[s..e] {
                        *slot = map_raw(*slot);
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
                | Opcode::VecBinOp
                | Opcode::UpdateField => {
                    let mut r = rec;
                    r.a = map_raw(r.a);
                    r.b = map_raw(r.b);
                    *func.inst_mut(v) = r;
                }
                Opcode::Select => {
                    let mut r = rec;
                    r.aux = map_raw(r.aux);
                    r.a = map_raw(r.a);
                    r.b = map_raw(r.b);
                    *func.inst_mut(v) = r;
                }
                Opcode::Copy
                | Opcode::Opaque
                | Opcode::Cast
                | Opcode::UnaryOp
                | Opcode::FieldAddr
                | Opcode::Load
                | Opcode::ExtractWord
                | Opcode::Field
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::SlicePtr
                | Opcode::SliceLen
                | Opcode::Assume
                | Opcode::Escape
                | Opcode::VecUnary => {
                    let mut r = rec;
                    r.a = map_raw(r.a);
                    *func.inst_mut(v) = r;
                }
                Opcode::Param
                | Opcode::BlockParam
                | Opcode::Const
                | Opcode::SlotAddr
                | Opcode::SymbolAddr
                | Opcode::TlsAddr
                | Opcode::StorageLive
                | Opcode::StorageDead => {}
            }
        }
        let mut term = std::mem::replace(&mut func.blocks[bi].term, Terminator::Unreachable);
        match &mut term {
            Terminator::Return(Some(rv)) if *rv == old_v => *rv = new_v,
            Terminator::Branch { cond, .. } if *cond == old_v => *cond = new_v,
            Terminator::Switch { discriminant, .. } if *discriminant == old_v => {
                *discriminant = new_v;
            }
            _ => {}
        }
        let mut ranges = Vec::new();
        term.for_each_target(|t| ranges.push(t.args));
        for r in ranges {
            let s = r.start as usize;
            let e = s + r.len as usize;
            for a in &mut func.edge_args[s..e] {
                if *a == old_v {
                    *a = new_v;
                }
            }
        }
        func.blocks[bi].term = term;
    }
}
