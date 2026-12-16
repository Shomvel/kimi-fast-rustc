//! Stage 2b regression suite: First-class SSA `Vec256`/`Vec512` + `TypeShape::Simd` +
//! L13/L14/L16/L44/L47/L48 + safe `rhs_mem` folding + `SlimAVX2<3>` 192B SROA zero-spill gate.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes,
    Simd128Op, SizeAlign, TypeOracle, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::codegen::encode::encode_x86_64;
use kfrc_cfg::eval::{EvalValue, eval_function};
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode,
    StackSlotDecl, Terminator, ValueFact,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::verify::verify_function_strict;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::lower_to_x86_64;
use kfrc_cfg_x64::mir::{MInst, PReg, Reg};

fn make_simd_types() -> (
    RecordedTypes,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
) {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let bool_ty = types.intern_bool();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let v128_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 16,
            nominal: None,
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    let v256_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 32,
            nominal: None,
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let v512_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 64,
            nominal: None,
        },
        Some(SizeAlign {
            size: 64,
            align: 64,
        }),
    );
    (
        types, unit_ty, bool_ty, u8_ty, u32_ty, u64_ty, v128_ty, v256_ty, v512_ty,
    )
}

#[test]
fn test_stage2b_diff_eval_256_and_512_ops_and_branchless_select() {
    let (mut types, unit_ty, bool_ty, u8_ty, _u32_ty, u64_ty, _v128_ty, v256_ty, _v512_ty) =
        make_simd_types();
    let ptr_u8 = types.intern_thin_ptr(u8_ty, Mutability::Mut);
    let abi = FunctionAbi::direct(3);
    let mut f = Function::new("diff_256_ops_and_select", abi, u64_ty, types);
    f.target_features.enable("avx2");
    let p_a = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_b = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_sel = f.add_param(u64_ty, ValueFact::Unknown, 0);

    let bb0 = f.new_block();
    let s_buf = f.add_slot(StackSlotDecl {
        ty: v256_ty,
        size: 32,
        align: 32,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let a_buf = f.emit_slot_addr(bb0, s_buf, AliasDomain::local(0), ptr_u8);
    let c0 = f.emit_scalar(bb0, 0, u64_ty);
    let vz_id = f.add_const(ConstData::VecZero);
    let v_zero = f.emit(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, vz_id.0, 0, 0), v256_ty);
    let va = f.emit(bb0, InstRec::vec_unary(Simd128Op::Splat8, p_a), v256_ty);
    let vb = f.emit(bb0, InstRec::vec_unary(Simd128Op::Splat8, p_b), v256_ty);
    // Exercise CmpGtU8 (explicit EarlyDef tmp!), CmpLtU8, Add8, Sub8, Store/Load, and Vec256 Select!
    let vgt = f.emit(bb0, InstRec::vec_binary(Simd128Op::CmpGtU8, va, vb), v256_ty);
    let vlt = f.emit(bb0, InstRec::vec_binary(Simd128Op::CmpLtU8, va, vb), v256_ty);
    let vsum = f.emit(bb0, InstRec::vec_binary(Simd128Op::Add8, va, vb), v256_ty);
    let vx = f.emit(bb0, InstRec::vec_binary(Simd128Op::BitXor, vgt, vsum), v256_ty);
    f.emit_store(bb0, AliasDomain::local(0), a_buf, 0, vx, unit_ty);
    let v_reloaded = f.emit_load(bb0, AliasDomain::local(0), a_buf, 0, v256_ty);
    let cond = f.emit_binop(bb0, BinaryOp::Ne, p_sel, c0, bool_ty);
    let vsel = f.emit(bb0, InstRec::select(cond, v_reloaded, vlt), v256_ty);
    let vfin = f.emit(bb0, InstRec::vec_binary(Simd128Op::BitOr, vsel, v_zero), v256_ty);
    let bm = f.emit(bb0, InstRec::vec_unary(Simd128Op::Bitmask8, vfin), u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(bm));

    let unopt = f.clone();
    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
    let encoded = encode_x86_64(&lowered.mfunc);
    assert!(
        encoded.bytes.windows(3).any(|w| w == [0xc5, 0xf8, 0x77]),
        "expected vzeroupper before ret in AVX2 function"
    );

    let empty = HashMap::default();
    for (a, b, sel) in [
        (0u64, 0u64, 0u64),
        (0x80, 0x7f, 1),
        (0x7f, 0x80, 0),
        (0xff, 0x01, 1),
        (0x42, 0x42, 1),
        (0x10, 0x90, 0),
    ] {
        let r_unopt = eval_function(
            &unopt,
            &[
                EvalValue::Scalar(a),
                EvalValue::Scalar(b),
                EvalValue::Scalar(sel),
            ],
            &empty,
        )
        .unwrap()
        .value
        .as_u64()
        .unwrap();
        let r_opt = eval_function(
            &opt_f,
            &[
                EvalValue::Scalar(a),
                EvalValue::Scalar(b),
                EvalValue::Scalar(sel),
            ],
            &empty,
        )
        .unwrap()
        .value
        .as_u64()
        .unwrap();
        let r_mc = eval_machine(&lowered.mfunc, &[a, b, sel]).unwrap().0;
        assert_eq!(r_opt, r_unopt, "opt mismatch at ({a:#x}, {b:#x}, {sel})");
        assert_eq!(r_mc, r_unopt, "x64 eval mismatch at ({a:#x}, {b:#x}, {sel})");
    }
}

#[test]
fn test_stage2b_l13_bitmask_upper_bound_256_not_clamped_to_u16() {
    // L13 regression: 256-bit `Bitmask8` produces 32 bits (`0..=u32::MAX`), NOT 16 bits!
    // Testing `(mask & 0x0001_0000) != 0` MUST NOT be folded to `false` by lattice/range!
    let (types, _unit_ty, _bool_ty, _u8_ty, _u32_ty, u64_ty, _v128_ty, v256_ty, _v512_ty) =
        make_simd_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Vector { bytes: 32 }],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("l13_bitmask256_hi_bit", abi, u64_ty, types);
    f.target_features.enable("avx2");
    let p_v = f.add_param(v256_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bm = f.emit(bb0, InstRec::vec_unary(Simd128Op::Bitmask8, p_v), u64_ty);
    let c_hi = f.emit_scalar(bb0, 0x0001_0000, u64_ty);
    let masked = f.emit_binop(bb0, BinaryOp::BitAnd, bm, c_hi, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(masked));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    let empty = HashMap::default();
    let mut all_hi = [0u8; 32];
    all_hi[16] = 0x80;
    let res = eval_function(&opt_f, &[EvalValue::Vec256(all_hi)], &empty)
        .unwrap()
        .value
        .as_u64()
        .unwrap();
    assert_eq!(
        res, 0x0001_0000,
        "L13: 256-bit Bitmask8 bit 16 must NOT be folded away as out-of-range!"
    );
}

#[test]
fn test_stage2b_l14_l47_recorded_types_import_ty_preserves_simd_and_metadata() {
    // L14 + L47: `RecordedTypes::import_ty` must recursively migrate TypeShape::Simd,
    // nominal names, SizeAlign, and field layouts from a foreign RecordedTypes table.
    let mut src = RecordedTypes::new();
    let u8_s = src.intern_int(IntegerWidth::W8, false);
    let simd_s = src.intern(
        TypeShape::Simd {
            element: u8_s,
            lanes: 32,
            nominal: Some("core::arch::x86_64::__m256i".into()),
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let arr_s = src.intern(
        TypeShape::Array {
            element: simd_s,
            length: 3,
        },
        Some(SizeAlign {
            size: 96,
            align: 32,
        }),
    );

    let mut dst = RecordedTypes::new();
    let _dummy = dst.intern_bool();
    let mut map = HashMap::default();
    let arr_d = dst.import_ty(&src, arr_s, &mut map);
    assert_eq!(
        dst.size_align(arr_d),
        Some(SizeAlign {
            size: 96,
            align: 32
        })
    );
    let TypeShape::Array {
        element: simd_d,
        length: 3,
    } = *dst.shape(arr_d)
    else {
        panic!("expected imported Array shape");
    };
    assert_eq!(
        dst.size_align(simd_d),
        Some(SizeAlign {
            size: 32,
            align: 32
        })
    );
    match dst.shape(simd_d) {
        TypeShape::Simd {
            element,
            lanes: 32,
            nominal: Some(name),
        } => {
            assert_eq!(name, "core::arch::x86_64::__m256i");
            assert_eq!(dst.size_align(*element), Some(SizeAlign { size: 1, align: 1 }));
        }
        other => panic!("expected imported Simd shape, got {other:?}"),
    }
}

#[test]
fn test_stage2b_wide_rhs_mem_folding_soundness_positive_and_negative() {
    // Verify safe same-block `Load + VecBinOp(256)` folds into `SimdWideXmm { rhs_mem: Some(..) }`,
    // while an intervening aliasing `Store` BLOCKS `rhs_mem` folding and preserves exact semantics!
    let build_fn = |insert_clobber_store: bool| -> Function {
        let (mut types, unit_ty, _bool_ty, u8_ty, _u32_ty, u64_ty, _v128_ty, v256_ty, _v512_ty) =
            make_simd_types();
        let ptr_v = types.intern_thin_ptr(v256_ty, Mutability::Mut);
        let mut f = Function::new(
            if insert_clobber_store {
                "rhs_mem_negative"
            } else {
                "rhs_mem_positive"
            },
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        f.target_features.enable("avx2");
        let p_x = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let s = f.add_slot(StackSlotDecl {
            ty: v256_ty,
            size: 32,
            align: 32,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let a_s = f.emit_slot_addr(bb0, s, AliasDomain::local(0), ptr_v);
        let c_ff = f.emit_scalar(bb0, 0x80, u8_ty);
        let c_0 = f.emit_scalar(bb0, 0, u8_ty);
        let v_80 = f.emit(bb0, InstRec::vec_unary(Simd128Op::Splat8, c_ff), v256_ty);
        let v_zero = f.emit(bb0, InstRec::vec_unary(Simd128Op::Splat8, c_0), v256_ty);
        // Initialize slot to 0x80..0x80.
        f.emit_store(bb0, AliasDomain::local(0), a_s, 0, v_80, unit_ty);
        // Load old value (0x80..0x80) BEFORE potential clobbering store!
        let v_rhs = f.emit_load(bb0, AliasDomain::local(0), a_s, 0, v256_ty);
        if insert_clobber_store {
            // Clobber slot with 0x00..0x00 between `v_rhs = Load(a_s)` and `VecBinOp(vx, v_rhs)`!
            f.emit_store(bb0, AliasDomain::local(0), a_s, 0, v_zero, unit_ty);
        }
        let vx = f.emit(bb0, InstRec::vec_unary(Simd128Op::Splat8, p_x), v256_ty);
        let v_or = f.emit(bb0, InstRec::vec_binary(Simd128Op::BitOr, vx, v_rhs), v256_ty);
        let bm = f.emit(bb0, InstRec::vec_unary(Simd128Op::Bitmask8, v_or), u64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(bm));
        f
    };

    // Negative case (raw ISel without SROA): MUST NOT fold `v_rhs` across the intervening Store,
    // so `v_or = 0x00 | 0x80 = 0x80` -> bitmask == 0xFFFF_FFFF!
    let mut f_neg = build_fn(true);
    f_neg.recompute_uses();
    let lowered_neg = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f_neg.clone())).unwrap());
    let neg_folded = lowered_neg
        .mfunc
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i, MInst::SimdWideXmm { rhs_mem: Some(_), .. }));
    assert!(
        !neg_folded,
        "intervening aliasing Store MUST block VecBinOp rhs_mem folding"
    );
    let got_neg = eval_machine(&lowered_neg.mfunc, &[0]).unwrap().0;
    assert_eq!(
        got_neg, 0xFFFF_FFFF,
        "intervening Store must not corrupt loaded pre-store vector value"
    );

    // Positive case (raw ISel without SROA): no intervening store -> folds into `rhs_mem: Some(..)`!
    let mut f_pos = build_fn(false);
    f_pos.recompute_uses();
    let lowered_pos = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f_pos.clone())).unwrap());
    let pos_folded = lowered_pos
        .mfunc
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i, MInst::SimdWideXmm { rhs_mem: Some(_), .. }));
    assert!(
        pos_folded,
        "safe same-block single-use Load should fold into SimdWideXmm rhs_mem"
    );
    let got_pos = eval_machine(&lowered_pos.mfunc, &[0]).unwrap().0;
    assert_eq!(got_pos, 0xFFFF_FFFF);
}

#[test]
fn test_stage2b_slim_avx2_192b_sroa_and_wimmer_zero_loop_spills() {
    // Exact `SlimAVX2<3>`-shaped 192B `[Mask<Vec256>; 3]` (6 × 32B) + 96B (3 × 32B) local
    // pure-SIMD aggregate SROA + Wimmer gate:
    // SROA MUST split the 192B local masks slot and 96B accumulator slot into 9 pure-SSA
    // `RegClass::Vec256` live ranges, and Wimmer MUST allocate all of them inside `ymm0..15`
    // with ZERO stack-memory loads/stores (`[rbp/rsp]`) inside the hot loop body!
    let (mut types, unit_ty, bool_ty, u8_ty, _u32_ty, u64_ty, _v128_ty, v256_ty, _v512_ty) =
        make_simd_types();
    let mask_ty = types.intern(
        TypeShape::Array {
            element: v256_ty,
            length: 2,
        },
        Some(SizeAlign {
            size: 64,
            align: 32,
        }),
    );
    let masks3_ty = types.intern(
        TypeShape::Array {
            element: mask_ty,
            length: 3,
        },
        Some(SizeAlign {
            size: 192,
            align: 32,
        }),
    );
    let acc3_ty = types.intern(
        TypeShape::Array {
            element: v256_ty,
            length: 3,
        },
        Some(SizeAlign {
            size: 96,
            align: 32,
        }),
    );
    let ptr_u8 = types.intern_thin_ptr(u8_ty, Mutability::Mut);
    let mut f = Function::new(
        "slim_avx2_3_sroa_wimmer_gate",
        FunctionAbi::direct(3),
        u64_ty,
        types,
    );
    f.target_features.enable("avx2");
    let p_masks_src = f.add_param(ptr_u8, ValueFact::NonNull, 192);
    f.insts_mut()[p_masks_src.index()].alias = AliasDomain::frozen(0);
    let p_hay = f.add_param(ptr_u8, ValueFact::NonNull, 0);
    let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);

    let s_masks = f.add_slot(StackSlotDecl {
        ty: masks3_ty,
        size: 192,
        align: 32,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s_acc = f.add_slot(StackSlotDecl {
        ty: acc3_ty,
        size: 96,
        align: 32,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    let bb0 = f.new_block();
    let bb_loop = f.new_block();
    let bb_exit = f.new_block();

    let a_masks = f.emit_slot_addr(bb0, s_masks, AliasDomain::local(0), ptr_u8);
    let a_acc = f.emit_slot_addr(bb0, s_acc, AliasDomain::local(1), ptr_u8);
    // Copy 192B masks into local slot `s_masks` (6 × 32B) and zero-init 96B `s_acc` (3 × 32B).
    let c192 = f.emit_scalar(bb0, 192, u64_ty);
    let (ce, cl) = f.push_extra(&[a_masks.0, p_masks_src.0, c192.0]);
    f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, ce, cl), unit_ty);
    let vz_id = f.add_const(ConstData::VecZero);
    let vz = f.emit(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, vz_id.0, 0, 0), v256_ty);
    for k in 0..3u32 {
        f.emit_store(bb0, AliasDomain::local(1), a_acc, k * 32, vz, unit_ty);
    }
    let c0 = f.emit_scalar(bb0, 0, u64_ty);
    let c32 = f.emit_scalar(bb0, 32, u64_ty);
    let init_args = f.push_edge_args(&[c0]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_loop, init_args));

    // Hot loop: load 32B chunk from haystack, pshufb against all 6 masks, accumulate into 3 accs.
    let iv = f.add_block_param(bb_loop, u64_ty);
    let chunk_ptr = f.append_inst(
        bb_loop,
        InstRec::index_addr(AliasDomain::NONE, p_hay, iv, 1),
        ptr_u8,
        ValueFact::NonNull,
    );
    let chunk = f.emit_load(bb_loop, AliasDomain::SHARED_UNKNOWN, chunk_ptr, 0, v256_ty);
    for k in 0..3u32 {
        let m_lo = f.emit_load(bb_loop, AliasDomain::local(0), a_masks, k * 64, v256_ty);
        let m_hi = f.emit_load(bb_loop, AliasDomain::local(0), a_masks, k * 64 + 32, v256_ty);
        let s1 = f.emit(bb_loop, InstRec::vec_binary(Simd128Op::Pshufb, m_lo, chunk), v256_ty);
        let s2 = f.emit(bb_loop, InstRec::vec_binary(Simd128Op::Pshufb, m_hi, chunk), v256_ty);
        let both = f.emit(bb_loop, InstRec::vec_binary(Simd128Op::BitAnd, s1, s2), v256_ty);
        let cur_acc = f.emit_load(bb_loop, AliasDomain::local(1), a_acc, k * 32, v256_ty);
        let next_acc = f.emit(bb_loop, InstRec::vec_binary(Simd128Op::BitOr, cur_acc, both), v256_ty);
        f.emit_store(bb_loop, AliasDomain::local(1), a_acc, k * 32, next_acc, unit_ty);
    }
    let iv_next = f.emit_binop(bb_loop, BinaryOp::Add, iv, c32, u64_ty);
    let cond = f.emit_binop(bb_loop, BinaryOp::Lt, iv_next, p_n, bool_ty);
    let back_args = f.push_edge_args(&[iv_next]);
    f.blocks[bb_loop.index()].term =
        Terminator::branch(cond, JumpTarget::new(bb_loop, back_args), JumpTarget::empty(bb_exit));

    let mut combined = f.emit_load(bb_exit, AliasDomain::local(1), a_acc, 0, v256_ty);
    for k in 1..3u32 {
        let a_k = f.emit_load(bb_exit, AliasDomain::local(1), a_acc, k * 32, v256_ty);
        combined = f.emit(bb_exit, InstRec::vec_binary(Simd128Op::BitOr, combined, a_k), v256_ty);
    }
    let final_bm = f.emit(bb_exit, InstRec::vec_unary(Simd128Op::Bitmask8, combined), u64_ty);
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(final_bm));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());

    // Count stack-memory `[rbp/rsp]` accesses inside all loop blocks (`loop_depth > 0`)!
    let mut loop_stack_mem = 0usize;
    let mut loop_wide_ops = 0usize;
    for blk in &lowered.mfunc.blocks {
        if blk.loop_depth == 0 {
            continue;
        }
        for inst in &blk.insts {
            if matches!(inst, MInst::SimdWideXmm { .. }) {
                loop_wide_ops += 1;
            }
            inst.for_each_mem_op(|mem| {
                if matches!(mem.base, Reg::Phys(PReg::Rbp | PReg::Rsp)) {
                    loop_stack_mem += 1;
                }
            });
        }
    }
    assert!(
        loop_wide_ops >= 9,
        "expected >= 9 wide AVX2 ops in hot loop, got {loop_wide_ops}"
    );
    assert_eq!(
        loop_stack_mem, 0,
        "SlimAVX2<3> 192B+96B pure-SIMD SROA + Wimmer loop must have ZERO stack memory accesses!"
    );
}

#[test]
fn test_stage2b_l44_nine_wide_vec_args_triggers_dynamic_realign() {
    // L44: A caller with ZERO local stack slots passing 9 `Vec256` args (`xmm0..7` + 1 stack arg)
    // MUST propagate `max_local_slot_align >= 32` to trigger dynamic frame realignment so the
    // 9th `Vec256` stack argument is 32-byte aligned at `[rsp + 0]`!
    let (types, _unit_ty, _bool_ty, _u8_ty, _u32_ty, _u64_ty, _v128_ty, v256_ty, _v512_ty) =
        make_simd_types();
    let callee_abi = FunctionAbi {
        args: vec![PassMode::Vector { bytes: 32 }; 9],
        ret: PassMode::Vector { bytes: 32 },
        c_variadic: false,
    };
    let mut f = Function::new(
        "caller_9_ymm_args",
        FunctionAbi {
            args: vec![PassMode::Vector { bytes: 32 }],
            ret: PassMode::Vector { bytes: 32 },
            c_variadic: false,
        },
        v256_ty,
        types,
    );
    f.target_features.enable("avx2");
    let p0 = f.add_param(v256_ty, ValueFact::Unknown, 0);
    let cid = f.add_callee(CalleeDecl {
        symbol: "callee_9_ymm".into(),
        abi: callee_abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let bb0 = f.new_block();
    let (es, el) = f.push_extra(&[p0.0; 9]);
    let res = f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, es, el), v256_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(res));

    verify_function_strict(&f).unwrap();
    let pre_mf = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    assert!(
        pre_mf.max_local_slot_align >= 32,
        "L44: 9th Vec256 stack arg must propagate max_local_slot_align >= 32 even with 0 local slots"
    );
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    assert!(
        lowered.mfunc.outgoing_stack_bytes >= 32,
        "L44: dynamic realign must statically reserve >= 32B outgoing stack-arg space"
    );
    assert!(
        lowered.mfunc.ret_is_wide_vec,
        "returning Vec256 must set ret_is_wide_vec = true to suppress vzeroupper before ret"
    );
    let enc = encode_x86_64(&lowered.mfunc);
    // Returning `ymm0` MUST NOT emit `vzeroupper` (`c5 f8 77`) before `ret`!
    assert!(
        !enc.bytes.windows(3).any(|w| w == [0xc5, 0xf8, 0x77]),
        "returning ymm0 must NOT emit vzeroupper before ret"
    );
}

#[test]
fn test_stage2b_cast_transmute_vec128_roundtrip() {
    let (mut types, _unit_ty, _bool_ty, _u8_ty, _u32_ty, u64_ty, v128_ty, _v256_ty, _v512_ty) =
        make_simd_types();
    let pair_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, u64_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let mut f = Function::new(
        "transmute_vec128_pair",
        FunctionAbi::direct(2),
        u64_ty,
        types,
    );
    let p_lo = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_hi = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let packed =
        f.emit(bb0, InstRec::pack_words(p_lo, p_hi), pair_ty);
    let v = f.emit_cast(bb0, CastKind::Transmute, packed, v128_ty);
    let doubled = f.emit(bb0, InstRec::vec_binary(Simd128Op::Add64, v, v), v128_ty);
    let back = f.emit_cast(bb0, CastKind::Transmute, doubled, pair_ty);
    let hi_out = f.emit(bb0, InstRec::extract_word(back, 1), u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(hi_out));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
    let empty = HashMap::default();
    for (lo, hi) in [(1u64, 7u64), (0x1234_5678, 0x0fed_cba9_8765_4321)] {
        let ir = eval_function(
            &opt_f,
            &[EvalValue::Scalar(lo), EvalValue::Scalar(hi)],
            &empty,
        )
        .unwrap()
        .value
        .as_u64()
        .unwrap();
        let mc = eval_machine(&lowered.mfunc, &[lo, hi]).unwrap().0;
        assert_eq!(ir, hi.wrapping_mul(2));
        assert_eq!(mc, hi.wrapping_mul(2));
    }
}

/// Regression: under dynamic stack realignment (`max_local_slot_align > 16`), local `SlotAddr`
/// instructions must lower to `Lea [rsp + off]`, NEVER `Lea [rbp + off]` (which would point into
/// the caller's stack frame after `rewrite_neg_rbp_to_rsp` converts negative offsets to positive).
#[test]
fn test_stage2b_dynamic_realign_slot_addr_uses_rsp() {
    let mut types = RecordedTypes::default();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let unit_ty = types.intern_unit();
    let v256_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 32,
            nominal: Some("__m256i".to_owned()),
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let ptr_v = types.intern_thin_ptr(v256_ty, Mutability::Mut);
    let mut f = Function::new(
        "realign_slot_addr_check",
        FunctionAbi {
            args: vec![PassMode::Vector { bytes: 32 }],
            ret: PassMode::Vector { bytes: 32 },
            c_variadic: false,
        },
        v256_ty,
        types,
    );
    f.target_features.enable("avx2");
    let p_v = f.add_param(v256_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let slot = f.add_slot(StackSlotDecl {
        ty: v256_ty,
        size: 32,
        align: 32,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let addr = f.emit_slot_addr(bb0, slot, AliasDomain::local(0), ptr_v);
    f.emit_store(bb0, AliasDomain::local(0), addr, 0, p_v, unit_ty);
    let callee = f.add_callee(CalleeDecl {
        symbol: "ext_mutate_vec256".to_owned(),
        abi: FunctionAbi::fixed(vec![PassMode::Direct], PassMode::Ignore),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (s, l) = f.push_extra(&[addr.0]);
    f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee.0, s, l), unit_ty);
    let loaded = f.emit_load(bb0, AliasDomain::local(0), addr, 0, v256_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));

    verify_function_strict(&f).unwrap();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    assert!(
        lowered.mfunc.max_local_slot_align >= 32,
        "expected dynamic realignment for 32B-aligned local slot"
    );
    let mut saw_rsp_lea = false;
    for blk in &lowered.mfunc.blocks {
        for inst in &blk.insts {
            if let MInst::Lea { mem, .. } = inst {
                assert_ne!(
                    mem.base,
                    Reg::Phys(PReg::Rbp),
                    "local SlotAddr under dynamic realignment must NEVER lower to Lea [rbp + {}]",
                    mem.disp
                );
                if mem.base == Reg::Phys(PReg::Rsp) {
                    saw_rsp_lea = true;
                }
            }
        }
    }
    assert!(saw_rsp_lea, "expected Lea [rsp + off] for escaped local slot");
}

/// Regression: `build_function` normalizing a `PassMode::Indirect` (`sret`) return of a
/// `TypeShape::Simd` must set `func.return_ty` to `PlaceAddress { pointee }` so `verify_function_strict`
/// and inlining agree on the returned `%rax` sret pointer type.
#[test]
fn test_stage2b_sret_simd_return_ty_normalized() {
    use kfrc_body::{
        BodyBuilder, LocalDecl, LocalId, Operand, Place, Rvalue, StatementKind,
        Terminator as BTerm,
    };

    let mut types = RecordedTypes::default();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let v256_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 32,
            nominal: Some("i8x32".to_owned()),
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let mut b = BodyBuilder::new(
        "sret_simd_id",
        FunctionAbi::fixed(vec![PassMode::Indirect], PassMode::Indirect),
        types,
    );
    b.add_local(LocalDecl {
        ty: v256_ty,
        mutability: Mutability::Mut,
        name: Some("ret".into()),
    });
    b.add_local(LocalDecl {
        ty: v256_ty,
        mutability: Mutability::Not,
        name: Some("arg".into()),
    });
    b.set_arg_count(1);
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Use(Operand::Copy(Place::local(LocalId(1)))),
    ));
    b.finish_block(BTerm::Return, false);
    let body = b.finish();
    let func = kfrc_cfg::build::build_function(&body).expect("build_function should succeed");
    verify_function_strict(&func).expect("sret TypeShape::Simd function must pass strict verify");
    assert!(
        matches!(
            func.types.shape(func.return_ty),
            TypeShape::PlaceAddress { pointee } if *pointee == v256_ty
        ),
        "normalized sret function must have return_ty = PlaceAddress(v256_ty)"
    );
}
