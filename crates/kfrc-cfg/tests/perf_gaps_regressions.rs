//! Regression tests for Gap 1–6 Zen 4 runtime optimizations:
//! - Gap 1: Native 128/256-bit SIMD shuffles (`Pshufd`, `Pslldq`, `Psrldq`, `PunpcklQdq`,
//!   `PunpckhQdq`), `ScalarToVecZero`, `ExtractLane0`, and 16B lane-0/const store promotion.
//! - Gap 2: Sub-word 2B (`Option<u8>`) SROA pair-splitting & XMM `mem_cache` forwarding.
//! - Gap 4: Dominating `len >= K` BCE guards & straight-line constant `BoundsCheck` coalescing.
//! - Gap 5-6: 64-bit `MulWithOverflow` single-`MulWide` lowering & `MInst::Movsx` (`movslq`/`movsbq`).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, RecordedTypes,
    Simd128Op, SizeAlign, TypeShape,
};
use kfrc_cfg::eval::{EvalValue, eval_function};
use kfrc_cfg::ir::{
    ConstData, Function, InstRec, JumpTarget, Opcode, StackSlotDecl, Terminator,
    ValueFact, encode_binop,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::SirFunction;
use kfrc_cfg::TargetFeatureSet;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;
use kfrc_cfg_x64::mir::MInst;

#[test]
fn test_gap1_simd_shuffles_128_and_256_eval_and_encode() {
    let mut types = RecordedTypes::default();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let vec128_ty = types.intern(
        TypeShape::Simd {
            nominal: None,
            element: u8_ty,
            lanes: 16,
        },
        Some(SizeAlign { size: 16, align: 16 }),
    );
    let empty = HashMap::default();

    // Test 128-bit chain: ScalarToVecZero(a) + ScalarToVecZero(b) -> PunpcklQdq -> Pshufd(0x4E) ->
    // Pslldq(4) -> Psrldq(4) -> ExtractLane0 -> u64!
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("gap1_simd128_chain", abi, u64_ty, types.clone());
    let pa = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let pb = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    f.param_values.extend([pa, pb]);
    f.param_tys.extend([u64_ty, u64_ty]);
    let bb0 = f.new_block();
    let va = f.emit(bb0, InstRec::vec_unary(Simd128Op::ScalarToVecZero, pa), vec128_ty);
    let vb = f.emit(bb0, InstRec::vec_unary(Simd128Op::ScalarToVecZero, pb), vec128_ty);
    let packed = f.emit(bb0, InstRec::vec_binary(Simd128Op::PunpcklQdq, va, vb), vec128_ty);
    let swapped = f.emit(bb0, InstRec::vec_unary(Simd128Op::Pshufd(0x4E), packed), vec128_ty);
    let shl = f.emit(bb0, InstRec::vec_unary(Simd128Op::Pslldq(4), swapped), vec128_ty);
    let shr = f.emit(bb0, InstRec::vec_unary(Simd128Op::Psrldq(4), shl), vec128_ty);
    let lane0 = f.emit(bb0, InstRec::vec_unary(Simd128Op::ExtractLane0, shr), u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(lane0));

    let unopt = f.clone();
    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
    let lir = lower_sir_to_lir(SirFunction::new(opt_f.clone())).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert!(!lowered.encoded.bytes.is_empty(), "128-bit SIMD shuffle chain must encode");

    let a_in = 0x1122_3344_5566_7788u64;
    let b_in = 0x99AA_BBCC_DDEE_FF01u64;
    let r_ir = eval_function(
        &unopt,
        &[EvalValue::Scalar(a_in), EvalValue::Scalar(b_in)],
        &empty,
    )
    .unwrap()
    .value
    .as_u64()
    .unwrap();
    let r_opt = eval_function(
        &opt_f,
        &[EvalValue::Scalar(a_in), EvalValue::Scalar(b_in)],
        &empty,
    )
    .unwrap()
    .value
    .as_u64()
    .unwrap();
    let r_mach = eval_machine(&lowered.mfunc, &[a_in, b_in]).unwrap().0;
    assert_eq!(r_ir, b_in, "swapped low 64 bits should be b_in");
    assert_eq!(r_opt, r_ir);
    assert_eq!(r_mach, r_ir);
}

#[test]
fn low_vector_lanes_use_the_same_signed_switch_keys_as_scalar_loads() {
    for (width, splat) in [
        (IntegerWidth::W8, Simd128Op::Splat8),
        (IntegerWidth::W16, Simd128Op::Splat16),
        (IntegerWidth::W32, Simd128Op::Splat32),
    ] {
        let bits = width.bits(64);
        let n = u64::from(bits / 8);
        let mut types = RecordedTypes::new();
        let word = types.intern_int(IntegerWidth::W64, false);
        let lane = types.intern(
            TypeShape::Int {
                width,
                signed: true,
            },
            Some(SizeAlign { size: n, align: n }),
        );
        let min = u64::MAX << (bits - 1);
        for op in [Some(splat), Some(Simd128Op::ScalarToVecZero), None] {
            let abi = FunctionAbi::direct(1);
            let mut f = Function::new("signed_lane", abi, word, types.clone());
            let input = f.add_param(lane, ValueFact::Unknown, 0);
            let vector = f.intern_simd_ty(lane, (16 / n) as u16);
            let entry = f.new_block();
            let packed = if let Some(op) = op {
                InstRec::vec_unary(op, input)
            } else {
                let k = f.add_const(ConstData::Scalar(u128::MAX));
                InstRec::new(Opcode::Const, AliasDomain::NONE, k.0, 0, 0)
            };
            let v = f.emit(entry, packed, vector);
            let extract = InstRec::vec_unary(Simd128Op::ExtractLane0, v);
            let disc = f.emit(entry, extract, lane);
            let [other, negative, smallest] = [0, 1, 2].map(|value| {
                let block = f.new_block();
                let k = f.add_const(ConstData::Scalar(value));
                let r = InstRec::new(Opcode::Const, AliasDomain::NONE, k.0, 0, 0);
                let result = f.append_inst(block, r, word, ValueFact::Const(value as u64));
                f.set_term(block, Terminator::Return(Some(result)));
                JumpTarget::empty(block)
            });
            f.set_term(
                entry,
                Terminator::Switch {
                    discriminant: disc,
                    cases: vec![(u64::MAX, negative), (min, smallest)],
                    otherwise: other,
                },
            );
            f.analyze_cfg_and_uses();
            let (opt, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
            for ir in [f, opt] {
                let lir = lower_sir_to_lir(SirFunction::new(ir.clone())).unwrap();
                let m = lower_to_x86_64(&lir).mfunc;
                for (arg, expected) in [(u64::MAX, 1), (min, 2), (0, 0), (1, 0)] {
                    let want = if op.is_none() { 1 } else { expected };
                    let result =
                        eval_function(&ir, &[EvalValue::Scalar(arg)], &HashMap::default()).unwrap();
                    assert_eq!(result.value, EvalValue::Scalar(want), "{bits} {op:?} {arg}");
                    assert_eq!(
                        eval_machine(&m, &[arg]).unwrap().0,
                        want,
                        "{bits} {op:?} {arg}"
                    );
                }
            }
        }
    }
}

#[test]
fn test_gap1_half_f16c_lane0_store_promote_and_extract_eliminates_stack_roundtrip() {
    let mut types = RecordedTypes::default();
    let u16_ty = types.intern_int(IntegerWidth::W16, false);
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let f32_ty = types.intern_float(32);
    let unit_ty = types.intern_unit();
    let vec128_ty = types.intern(
        TypeShape::Simd {
            nominal: None,
            element: u8_ty,
            lanes: 16,
        },
        Some(SizeAlign { size: 16, align: 16 }),
    );
    let ptr_u8 = types.intern_thin_ptr(u8_ty, Mutability::Mut);

    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("gap1_f16_to_f32_f16c", abi, f32_ty, types.clone());
    let mut tf = TargetFeatureSet::baseline();
    tf.enable("f16c");
    f.target_features = tf;
    let p_i = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u16_ty);
    f.param_values.push(p_i);
    f.param_tys.push(u16_ty);
    let bb0 = f.new_block();
    let s1 = f.add_slot(StackSlotDecl {
        ty: vec128_ty,
        size: 16,
        align: 16,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s2 = f.add_slot(StackSlotDecl {
        ty: vec128_ty,
        size: 16,
        align: 16,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let a1 = f.emit_slot_addr(bb0, s1, AliasDomain::local(0), ptr_u8);
    let z16 = f.emit_scalar(bb0, 0, u16_ty);
    // Exact `half::f16_to_f32_x86_f16c` pattern: `[i, 0, 0, 0, 0, 0, 0, 0]` -> VcvtPh2Ps -> `[f32; 4][0]`
    f.emit_store(bb0, AliasDomain::local(0), a1, 0, p_i, unit_ty);
    for lane in 1..8u32 {
        f.emit_store(bb0, AliasDomain::local(0), a1, lane * 2, z16, unit_ty);
    }
    let v_in = f.emit_load(bb0, AliasDomain::local(0), a1, 0, vec128_ty);
    let v_out = f.emit(bb0, InstRec::vec_unary(Simd128Op::VcvtPh2Ps, v_in), vec128_ty);
    let a2 = f.emit_slot_addr(bb0, s2, AliasDomain::local(1), ptr_u8);
    f.emit_store(bb0, AliasDomain::local(1), a2, 0, v_out, unit_ty);
    let res = f.emit_load(bb0, AliasDomain::local(1), a2, 0, f32_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(res));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
    let lir = lower_sir_to_lir(SirFunction::new(opt_f.clone())).unwrap();
    let lowered = lower_to_x86_64(&lir);

    let has_mem_ops = lowered.mfunc.blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i,
                MInst::Store { .. }
                    | MInst::Load { .. }
                    | MInst::StoreXmm128 { .. }
                    | MInst::LoadXmm128 { .. }
                    | MInst::LoadFloat { .. }
                    | MInst::StoreFloat { .. }
            )
        })
    });
    assert!(
        !has_mem_ops,
        "f16_to_f32_x86_f16c should have ZERO stack loads/stores after Gap 1 optimization! got: {:?}",
        lowered.mfunc.blocks[0].insts
    );
}

#[test]
fn test_gap4_const_bounds_check_coalescing_and_len_guard() {
    let mut types = RecordedTypes::default();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let unit_ty = types.intern_unit();

    // 1. Straight-line `BoundsCheck(0..7, len)` coalesces to a SINGLE `BoundsCheck(7, len)`!
    {
        let abi = FunctionAbi::direct(1);
        let mut f = Function::new("gap4_coalesce_8", abi, u64_ty, types.clone());
        let p_len = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
        f.param_values.push(p_len);
        f.param_tys.push(u64_ty);
        let bb0 = f.new_block();
        for k in 0..8u64 {
            let kv = f.emit_scalar(bb0, u128::from(k), u64_ty);
            f.emit(bb0, InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, kv.0, p_len.0), unit_ty);
        }
        f.blocks[bb0.index()].term = Terminator::Return(Some(p_len));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let bc_count: usize = opt_f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|&&v| {
                let r = opt_f.inst(v);
                !r.is_dead() && r.op == Opcode::BoundsCheck
            })
            .count();
        assert_eq!(bc_count, 1, "8 ascending const BoundsChecks must coalesce into 1");
    }

    // 2. Dominated by `if len < 8 { return 0 }`: ALL 8 BoundsChecks eliminated!
    {
        let abi = FunctionAbi::direct(1);
        let mut f = Function::new("gap4_guarded_8", abi, u64_ty, types.clone());
        let p_len = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
        f.param_values.push(p_len);
        f.param_tys.push(u64_ty);
        let bb0 = f.new_block();
        let bb_short = f.new_block();
        let bb_ok = f.new_block();
        let c8 = f.emit_scalar(bb0, 8, u64_ty);
        let is_short = f.emit_binop(bb0, BinaryOp::Lt, p_len, c8, bool_ty);
        f.blocks[bb0.index()].term =
            Terminator::branch(is_short, JumpTarget::empty(bb_short), JumpTarget::empty(bb_ok));
        let c0 = f.emit_scalar(bb_short, 0, u64_ty);
        f.blocks[bb_short.index()].term = Terminator::Return(Some(c0));
        for k in 0..8u64 {
            let kv = f.emit_scalar(bb_ok, u128::from(k), u64_ty);
            f.emit(bb_ok, InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, kv.0, p_len.0), unit_ty);
        }
        f.blocks[bb_ok.index()].term = Terminator::Return(Some(p_len));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let bc_count: usize = opt_f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|&&v| {
                let r = opt_f.inst(v);
                !r.is_dead() && r.op == Opcode::BoundsCheck
            })
            .count();
        assert_eq!(bc_count, 0, "len >= 8 guard must eliminate all 8 const BoundsChecks");
    }
}

#[test]
fn a_shared_comparison_branches_on_its_own_flags() {
    let mut types = RecordedTypes::new();
    let boolean = types.intern_shape(TypeShape::Bool);
    for signed in [false, true] {
        let word = types.intern_shape(TypeShape::Int { width: IntegerWidth::W64, signed });
        for switch in [false, true] {
            for clobber in [false, true] {
                let abi = FunctionAbi::direct(2);
                let mut f = Function::new("shared", abi, boolean, types.clone());
                let [x, y] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
                let [entry, yes, no] = [(); 3].map(|_| f.new_block());
                let cond = f.emit(entry, InstRec::binop(BinaryOp::Lt, signed, x.0, y.0), boolean);
                let fallback = if clobber {
                    f.emit(entry, InstRec::binop(BinaryOp::Lt, signed, y.0, x.0), boolean)
                } else {
                    let c = f.add_const(ConstData::Scalar(0));
                    f.append_inst(
                        entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                        boolean, ValueFact::Const(0),
                    )
                };
                let edge = |block| JumpTarget::empty(block);
                f.set_term(entry, if switch {
                    Terminator::Switch {
                        discriminant: cond, cases: vec![(0, edge(no))], otherwise: edge(yes),
                    }
                } else {
                    Terminator::branch(cond, edge(yes), edge(no))
                });
                f.set_term(yes, Terminator::Return(Some(cond)));
                f.set_term(no, Terminator::Return(Some(fallback)));
                f.analyze_cfg_and_uses();
                let lir = kfrc_cfg_ir::LirFunction::try_seal(f).unwrap();
                let m = lower_to_x86_64(&lir).mfunc;
                for (a, b) in [(0, 0), (1, 2), (2, 1), (u64::MAX, 1), (0, 1 << 63)] {
                    let less = if signed { (a as i64) < (b as i64) } else { a < b };
                    let expected = less || (clobber && a != b);
                    assert_eq!(eval_machine(&m, &[a, b]).unwrap().0, u64::from(expected));
                }
            }
        }
    }
}

#[test]
fn test_gap5_6_mul_overflow_single_mulwide_and_movsx_sign_extend() {
    let mut types = RecordedTypes::default();
    let i32_ty = types.intern_int(IntegerWidth::W32, true);
    let i64_ty = types.intern_int(IntegerWidth::W64, true);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let tup_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, bool_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );

    // 1. i32 -> i64 sign-extend must emit single `MInst::Movsx { src_bits: 32 }` and eval bit-exact!
    {
        let abi = FunctionAbi::direct(1);
        let mut f = Function::new("gap6_sext_i32_to_i64", abi, i64_ty, types.clone());
        let p0 = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), i32_ty);
        f.param_values.push(p0);
        f.param_tys.push(i32_ty);
        let bb0 = f.new_block();
        let ext = f.emit_cast(bb0, CastKind::IntToInt, p0, i64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(ext));

        let lir = lower_sir_to_lir(SirFunction::new(f)).unwrap();
        let lowered = lower_to_x86_64(&lir);
        let has_movsx = lowered.mfunc.blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i, MInst::Movsx { src_bits: 32, .. }));
        assert!(
            has_movsx,
            "expected MInst::Movsx(32) for i32->i64, got {:?}",
            lowered.mfunc.blocks[0].insts
        );
        for x in [0i32, 1, -1, i32::MIN, i32::MAX] {
            let res = eval_machine(&lowered.mfunc, &[x as u32 as u64]).unwrap().0;
            assert_eq!(res, (x as i64) as u64);
        }
    }

    // 2. 64-bit `MulWithOverflow` must emit ONE `MulWide` (zero separate `MulHi`)!
    {
        let abi = FunctionAbi::direct(2);
        let mut f = Function::new("gap5_u64_mul_ovf", abi, u64_ty, types.clone());
        let pa = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
        let pb = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
        f.param_values.extend([pa, pb]);
        f.param_tys.extend([u64_ty, u64_ty]);
        let bb0 = f.new_block();
        let ovf_pair = f.emit(
            bb0,
            InstRec::new(Opcode::CheckedBinOp, AliasDomain::NONE, encode_binop(BinaryOp::MulWithOverflow), pa.0, pb.0),
            tup_ty,
        );
        let prod = f.emit(bb0, InstRec::extract_word(ovf_pair, 0), u64_ty);
        let ovf = f.emit(bb0, InstRec::extract_word(ovf_pair, 1), u64_ty);
        // Exercise both plain boolean and switch terminators, with and without
        // a second user of the overflow bit on the taken edge.
        for op in [BinaryOp::MulWithOverflow, BinaryOp::AddWithOverflow] {
            for (switch, shared, uses_result) in [
                (false, false, true), (true, false, true), (false, true, true),
                (false, false, false), (true, false, false),
            ] {
                let mut branch = f.clone();
                branch.inst_mut(ovf_pair).aux = encode_binop(op);
                let on_carry = branch.new_block();
                let on_clear = branch.new_block();
                let target = |block| JumpTarget::empty(block);
                branch.blocks[bb0.index()].term = if switch {
                    Terminator::Switch {
                        discriminant: ovf,
                        cases: vec![(0, target(on_clear))],
                        otherwise: target(on_carry),
                    }
                } else {
                    Terminator::branch(ovf, target(on_carry), target(on_clear))
                };
                let fallback = if shared {
                    ovf
                } else if uses_result {
                    let k = if switch { 0 } else { 0x8000_0000_0000_0003u64 };
                    let c = branch.add_const(ConstData::Scalar(k.into()));
                    branch.append_inst(
                        bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                        u64_ty, ValueFact::Const(k),
                    )
                } else {
                    pb
                };
                branch.blocks[on_carry.index()].term = Terminator::Return(Some(fallback));
                // With no numeric result or boolean materialization, only Jcc
                // observes the arithmetic. The flag producer must survive DCE.
                branch.blocks[on_clear.index()].term = Terminator::Return(Some(if uses_result { prod } else { pa }));
                if uses_result && !shared {
                    // Ordinary SIR lowering can sink the constant past Jcc.
                    // Exercise the encoder with it still inside the live CF range.
                    let mut direct = branch.clone();
                    direct.analyze_cfg_and_uses();
                    let lir = kfrc_cfg_ir::LirFunction::try_seal(direct).unwrap();
                    let lowered = lower_to_x86_64(&lir);
                    let body = &lowered.mfunc.blocks[0].insts;
                    let producer = body.iter().position(|i| matches!(i,
                        MInst::MulWide { .. } | MInst::AddCarry { .. })).unwrap();
                    let jump = body.iter().position(|i| matches!(i, MInst::Jcc { .. })).unwrap();
                    assert!(body[producer + 1..jump].iter().any(|i| matches!(i, MInst::MovImm { .. })), "{body:?}");
                    if switch {
                        // mov r32, 0 (B8+rd), never xor r32, r32 while CF is live.
                        assert!(lowered.encoded.bytes.windows(5).any(|w|
                            matches!(w, [0xb8..=0xbf, 0, 0, 0, 0])), "{:02x?}", lowered.encoded.bytes);
                    }
                }
                let lir = lower_sir_to_lir(SirFunction::new(branch)).unwrap();
                let lowered = lower_to_x86_64(&lir);
                let entry = &lowered.mfunc.blocks[0].insts;
                use kfrc_cfg_x64::mir::CondCode;
                assert!(entry.iter().any(|i| matches!(i, MInst::Jcc { cc: CondCode::B | CondCode::Ae, .. })), "{entry:?}");
                assert_eq!(entry.iter().any(|i| matches!(i, MInst::SetCc { .. })), shared);
                if !uses_result {
                    assert!(entry.iter().any(|i| matches!((op, i),
                        (BinaryOp::MulWithOverflow, MInst::MulWide { .. })
                        | (BinaryOp::AddWithOverflow, MInst::AddCarry { .. })
                    )), "flag-only {op:?} (switch={switch}) lost its producer: {entry:?}");
                }
                for (a, b) in [(0, 0), (1, u64::MAX), (2, u64::MAX), (1 << 32, 1 << 32), (u64::MAX, u64::MAX), (4, 3)] {
                    let (x, carry) = if op == BinaryOp::MulWithOverflow { u64::overflowing_mul(a, b) } else { u64::overflowing_add(a, b) };
                    let want = match (carry, shared, uses_result, switch) {
                        (true, true, _, _) => 1,
                        (true, _, false, _) => b,
                        (true, _, _, true) => 0,
                        (true, _, _, false) => 0x8000_0000_0000_0003,
                        (false, _, true, _) => x,
                        _ => a,
                    };
                    assert_eq!(eval_machine(&lowered.mfunc, &[a, b]).unwrap().0, want);
                }
            }
        }
        // An immediate ADD must set CF even when only the branch needs
        // the result. Half-open signed imm32 boundaries must fall back to RR.
        for k in [
            1u64,
            127,
            128,
            i32::MAX as u64,
            1 << 31,
            u32::MAX as u64,
            u64::MAX,
            (-128i64) as u64,
            i32::MIN as u64,
            (i32::MIN as u64) - 1,
        ] {
            for flipped in [false, true] {
                let mut branch = f.clone();
                let c = branch.add_const(ConstData::Scalar(k.into()));
                let val = branch.alloc_inst(
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                    u64_ty,
                    ValueFact::Const(k),
                );
                branch.blocks[0].insts.insert(0, val);
                let (x, y) = if flipped { (val, pa) } else { (pa, val) };
                *branch.inst_mut(ovf_pair) = InstRec::new(
                    Opcode::CheckedBinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::AddWithOverflow),
                    x.0,
                    y.0,
                );
                let on_carry = branch.new_block();
                let on_clear = branch.new_block();
                let edge = |block| JumpTarget::empty(block);
                branch.set_term(bb0, Terminator::branch(ovf, edge(on_carry), edge(on_clear)));
                branch.set_term(on_carry, Terminator::Return(Some(pb)));
                branch.set_term(
                    on_clear,
                    Terminator::Return(Some(if flipped { pa } else { prod })),
                );
                let lir = lower_sir_to_lir(SirFunction::new(branch)).unwrap();
                let lowered = lower_to_x86_64(&lir);
                let entry = &lowered.mfunc.blocks[0].insts;
                assert_eq!(
                    entry.iter().any(|i| matches!(i, MInst::AddCarryImm { .. })),
                    i32::try_from(k as i64).is_ok(),
                    "{entry:?}"
                );
                for a in [0, 1, !k, (!k).wrapping_add(1), u64::MAX] {
                    let (sum, carry) = a.overflowing_add(k);
                    let want = if carry {
                        42
                    } else if flipped {
                        a
                    } else {
                        sum
                    };
                    assert_eq!(
                        eval_machine(&lowered.mfunc, &[a, 42]).unwrap().0,
                        want,
                        "a={a} k={k} flipped={flipped}"
                    );
                }
            }
        }
        let mix = f.emit_binop(bb0, BinaryOp::BitXor, prod, ovf, u64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(mix));

        let lir = lower_sir_to_lir(SirFunction::new(f)).unwrap();
        let lowered = lower_to_x86_64(&lir);
        let mul_wide_cnt = lowered.mfunc.blocks[0]
            .insts
            .iter()
            .filter(|i| matches!(i, MInst::MulWide { .. }))
            .count();
        let mul_hi_cnt = lowered.mfunc.blocks[0]
            .insts
            .iter()
            .filter(|i| matches!(i, MInst::MulHi { .. }))
            .count();
        assert_eq!(mul_wide_cnt, 1, "64-bit MulWithOverflow must use 1 MulWide");
        assert_eq!(mul_hi_cnt, 0, "64-bit MulWithOverflow must NOT emit separate MulHi");
        for (a, b) in [(3u64, 7u64), (u64::MAX, 2u64), (1u64 << 32, 1u64 << 32)] {
            let (p, o) = a.overflowing_mul(b);
            let res = eval_machine(&lowered.mfunc, &[a, b]).unwrap().0;
            assert_eq!(res, p ^ u64::from(o));
        }
    }
}
