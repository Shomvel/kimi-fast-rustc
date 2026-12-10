mod common;
#[allow(unused_imports)]
use common::*;

#[test]
fn test_branch_dual_edge_args_and_switch_edge_args_trampolines() {
    // Regression for missing `skip_lbl` MBlock in `Branch` (when BOTH then & else carry args)
    // and unconditional edge-copy emission in `Switch` cases carrying args!
    let (types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("dual_branch_and_switch", abi, u64_ty, types);
    let p_sel = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    let p_a = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
    let p_b = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0), u64_ty, ValueFact::Unknown);
    f.param_values = vec![p_sel, p_a, p_b];
    f.param_tys = vec![u64_ty, u64_ty, u64_ty];

    let bb0 = f.new_block();
    let bb_join = f.new_block();
    let bb_sw = f.new_block();
    let bb_ret = f.new_block();

    let c10 = f.add_const(ConstData::Scalar(10));
    let c20 = f.add_const(ConstData::Scalar(20));
    let c30 = f.add_const(ConstData::Scalar(30));
    let v10 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0), u64_ty, ValueFact::Const(10));
    let v20 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c20.0, 0, 0), u64_ty, ValueFact::Const(20));
    let v30 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c30.0, 0, 0), u64_ty, ValueFact::Const(30));
    let cond = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), p_sel.0, v10.0),
        bool_ty,
        ValueFact::Unknown,
    );
    // BOTH then_target and else_target carry 2 block arguments!
    let e_then = f.push_edge_args(&[p_a, v20]);
    let e_else = f.push_edge_args(&[p_b, v30]);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget { block: bb_join, args: e_then },
        else_target: JumpTarget { block: bb_join, args: e_else },
    };

    let jp0 = f.add_block_param(bb_join, u64_ty);
    let jp1 = f.add_block_param(bb_join, u64_ty);
    let sum = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), jp0.0, jp1.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_join.index()].term = Terminator::Goto(JumpTarget { block: bb_sw, args: RangeU32::EMPTY });

    // Switch with edge args on EVERY case + otherwise!
    let sw_e0 = f.push_edge_args(&[sum]);
    let sw_e1 = f.push_edge_args(&[jp0]);
    let sw_eo = f.push_edge_args(&[jp1]);
    f.blocks[bb_sw.index()].term = Terminator::Switch {
        discriminant: p_sel,
        cases: vec![
            (0, JumpTarget { block: bb_ret, args: sw_e0 }),
            (15, JumpTarget { block: bb_ret, args: sw_e1 }),
        ],
        otherwise: JumpTarget { block: bb_ret, args: sw_eo },
    };
    let ret_p = f.add_block_param(bb_ret, u64_ty);
    f.blocks[bb_ret.index()].term = Terminator::Return(Some(ret_p));

    verify_function(&f).unwrap();
    // Lower directly WITHOUT optimization so dual-arg Branch & Switch trampolines are guaranteed exercised!
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    assert!(!lowered.encoded.bytes.is_empty());

    let empty = HashMap::default();
    for (sel, a, b, exp) in [
        (0u64, 7, 9, 27),   // sel < 10 -> (7, 20), switch 0 -> 7 + 20 = 27
        (5, 7, 9, 20),      // sel < 10 -> (7, 20), switch otherwise -> 20
        (15, 7, 9, 9),      // sel >= 10 -> (9, 30), switch 15 -> 9
        (99, 7, 9, 30),     // sel >= 10 -> (9, 30), switch otherwise -> 30
    ] {
        let r_ir = eval_function(&f, &[EvalValue::Scalar(sel), EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[sel, a, b]).unwrap();
        assert_eq!(r_ir, exp);
        assert_eq!(r_mach, exp, "dual-arg Branch/Switch mismatch for sel={sel}");
    }
}


#[test]
fn test_wave1_granlund_montgomery_const_div_rem_u32_and_u64() {
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::verify::verify_function_strict;

    let mut types = RecordedTypes::new();
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let empty = HashMap::default();

    // Test u32 Div & Rem across critical divisors (including Adler32's 65521, 7, 10, u32::MAX).
    for &d in &[1u32, 2, 3, 5, 7, 10, 100, 65521, 65536, 1_000_000, u32::MAX - 1, u32::MAX] {
        for &is_rem in &[false, true] {
            let abi = FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            };
            let mut f = Function::new("u32_divrem", abi, u32_ty, types.clone());
            let p0 = f.alloc_inst(
                InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            f.param_values.push(p0);
            f.param_tys.push(u32_ty);
            let bb0 = f.new_block();
            let cid = f.add_const(ConstData::Scalar(u128::from(d)));
            let dv = f.append_inst(
                bb0,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u32_ty,
                ValueFact::Const(u64::from(d)),
            );
            let op = if is_rem { BinaryOp::Rem } else { BinaryOp::Div };
            let mut div_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), p0.0, dv.0);
            div_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
            let res = f.append_inst(
                bb0,
                div_rec,
                u32_ty,
                ValueFact::Unknown,
            );
            f.blocks[bb0.index()].term = Terminator::Return(Some(res));
            let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
            verify_function_strict(&opt_f).unwrap();
            let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
            let has_hw_div = lowered
                .mfunc
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(i, MInst::Div { .. })));
            assert!(!has_hw_div, "u32 const div/rem by {d} should emit zero hardware Div!");

            let mut rng = 0x1234_5678_9abc_def1u64 ^ u64::from(d);
            let mut test_xs = vec![
                0u32,
                1,
                d.saturating_sub(1),
                d,
                d.saturating_add(1),
                d.saturating_mul(2).saturating_sub(1),
                65521u32.saturating_mul(65551).saturating_sub(1),
                65521u32.saturating_mul(65551),
                0x7fff_ffff,
                0x8000_0000,
                u32::MAX - 1,
                u32::MAX,
            ];
            for _ in 0..16 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                test_xs.push((rng >> 32) as u32);
            }
            for x in test_xs {
                let expected = if is_rem { u64::from(x % d) } else { u64::from(x / d) };
                let (got, _) = eval_machine(&lowered.mfunc, &[u64::from(x)]).unwrap();
                assert_eq!(
                    got as u32, expected as u32,
                    "u32 magic div/rem mismatch: x={x}, d={d}, is_rem={is_rem}"
                );
            }
        }
    }

    // Test u64 Div & Rem across critical divisors including > 2^63 and add-indicator cases (7).
    for &d in &[
        1u64,
        2,
        3,
        5,
        7,
        10,
        100,
        65521,
        1_000_000,
        0xffff_ffff,
        (1u64 << 63),
        (1u64 << 63) + 1,
        u64::MAX - 1,
        u64::MAX,
    ] {
        for &is_rem in &[false, true] {
            let abi = FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            };
            let mut f = Function::new("u64_divrem", abi, u64_ty, types.clone());
            let p0 = f.alloc_inst(
                InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            f.param_values.push(p0);
            f.param_tys.push(u64_ty);
            let bb0 = f.new_block();
            let cid = f.add_const(ConstData::Scalar(u128::from(d)));
            let dv = f.append_inst(
                bb0,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u64_ty,
                ValueFact::Const(d),
            );
            let op = if is_rem { BinaryOp::Rem } else { BinaryOp::Div };
            let mut div_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), p0.0, dv.0);
            div_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
            let res = f.append_inst(
                bb0,
                div_rec,
                u64_ty,
                ValueFact::Unknown,
            );
            f.blocks[bb0.index()].term = Terminator::Return(Some(res));
            let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
            verify_function_strict(&opt_f).unwrap();
            let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
            let has_hw_div = lowered
                .mfunc
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(i, MInst::Div { .. })));
            assert!(!has_hw_div, "u64 const div/rem by {d} should emit zero hardware Div!");

            let mut rng = 0xfeed_face_cafe_beefu64 ^ d;
            let mut test_xs = vec![
                0u64,
                1,
                d.saturating_sub(1),
                d,
                d.saturating_add(1),
                u64::MAX / 2,
                u64::MAX - 1,
                u64::MAX,
            ];
            for _ in 0..16 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                test_xs.push(rng);
            }
            for x in test_xs {
                let expected = if is_rem { x % d } else { x / d };
                let (got, _) = eval_machine(&lowered.mfunc, &[x]).unwrap();
                let ir_val = eval_function(&opt_f, &[EvalValue::Scalar(x)], &empty)
                    .unwrap()
                    .value
                    .as_u64()
                    .unwrap();
                assert_eq!(ir_val, expected);
                assert_eq!(got, expected, "u64 magic div/rem mismatch: x={x}, d={d}, is_rem={is_rem}");
            }
        }
    }
}


#[test]
fn test_wave1_i128_legalize_fastrand_wyrand_and_mulwide() {
    use kfrc_body::CastKind;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::ir::encode_cast;
    use kfrc_cfg::verify::verify_function_strict;

    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u128_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W128,
            signed: false,
        },
        Some(SizeAlign { size: 16, align: 16 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("wyrand_step", abi, u64_ty, types);
    let p0 = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let p1 = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.param_values.extend([p0, p1]);
    f.param_tys.extend([u64_ty, u64_ty]);
    let bb0 = f.new_block();
    let a128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), p0.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let b128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), p1.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let prod = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Mul), a128.0, b128.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let c64_id = f.add_const(ConstData::Scalar(64));
    let c64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let shifted = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), prod.0, c64.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let lo = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), prod.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let hi = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), shifted.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let xored = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), lo.0, hi.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(xored));

    let unopt = f.clone();
    let (opt_f, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();

    let lir = kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone()))
        .unwrap();
    let lir_has_extract = lir
        .insts()
        .iter()
        .any(|r| !r.is_dead() && r.op == Opcode::ExtractWord);
    let lir_has_u128_shr = lir.insts().iter().enumerate().any(|(i, r)| {
        !r.is_dead()
            && r.op == Opcode::BinOp
            && kfrc_cfg::ir::decode_binop(r.aux) == BinaryOp::Shr
            && lir.scalar_int_info(lir.ty(kfrc_cfg::ir::ValueId(i as u32))) == Some((128, false))
    });
    assert!(
        lir_has_extract && !lir_has_u128_shr,
        "expected i128 legalize during S-IR -> L-IR lowering to fold u128 Shr into ExtractWord"
    );

    let lowered = lower_to_x86_64(&lir);
    let has_mulwide = lowered
        .mfunc
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| matches!(i, MInst::MulWide { .. })));
    assert!(has_mulwide, "expected fused single-instruction MulWide for 64x64->128 multiply");

    let empty = HashMap::default();
    for &(a, b) in &[
        (0u64, 0u64),
        (1, 2),
        (0xa0761d6478bd642f, 0xe7037ed1a0b428db),
        (u64::MAX, u64::MAX),
        (0x1234_5678_9abc_def0, 0xfedc_ba98_7654_3210),
    ] {
        let t = u128::from(a).wrapping_mul(u128::from(b));
        let expected = (t as u64) ^ ((t >> 64) as u64);
        let r_unopt = eval_function(&unopt, &[EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[a, b]).unwrap();
        assert_eq!(r_unopt, expected);
        assert_eq!(r_opt, expected);
        assert_eq!(r_mach, expected);
    }
}


#[test]
fn test_wave_f6_r11_aliasing_and_shared_types_overlay() {
    use kfrc_body::fx_hash::HashMap;
    use kfrc_body::{EnumLayout, FieldLayout, TagEncoding};
    use kfrc_cfg::codegen::encode::encode_x86_64;
    use kfrc_cfg::codegen::isel::{AluOp, MBlock, MFunc, MInst, PReg, Reg};
    use kfrc_cfg::ir::ValueId;
    use std::sync::Arc;

    let add_param = |f: &mut Function, ty: TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. Shared-base `Arc<RecordedTypes>` overlay: verify niche enum (`Option<&u8>`) lowering,
    //    overlay `intern_shape` (no TyId collision with base!), and machine execution.
    {
        let mut base = RecordedTypes::new();
        let u8_ty = base.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = base.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = base.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_u8 = base.intern(
            TypeShape::PlaceAddress { pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let opt_ptr = base.intern(
            TypeShape::Adt { name: "Option<&u8>".into() },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        base.enums.insert(
            opt_ptr,
            EnumLayout {
                tag: Some(FieldLayout { ty: u64_ty, offset: 0 }),
                encoding: TagEncoding::Niche {
                    untagged_variant: 1,
                    niche_variants: 0..=0,
                    niche_start: 0,
                },
            },
        );
        base.record_semantic_enum(opt_ptr, vec![0, 1]);
        base.record_aggregate(
            opt_ptr,
            AggregateLayout {
                fields: vec![],
                variants: vec![vec![], vec![FieldLayout { ty: ptr_u8, offset: 0 }]],
            },
        );
        let base_arc = Arc::new(base);
        let mut overlay = RecordedTypes::with_base(Arc::clone(&base_arc));
        let new_ty = overlay.intern_shape(TypeShape::PlaceAddress { pointee: u64_ty });
        assert!(new_ty.0 >= overlay.base_len());
        assert!(overlay.enum_layout(opt_ptr).is_some());

        let mut f = Function::new(
            "shared_base_niche_option",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            overlay,
        );
        let p_is_some = add_param(&mut f, bool_ty);
        let p_val = add_param(&mut f, ptr_u8);
        let bb0 = f.new_block();
        let bb_some = f.new_block();
        let bb_none = f.new_block();
        let bb_join = f.new_block();
        let opt_param = f.add_block_param(bb_join, opt_ptr);

        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: p_is_some,
            then_target: JumpTarget { block: bb_some, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_none, args: RangeU32::EMPTY },
        };
        let (s_some, l_some) = f.push_extra(&[p_val.0]);
        let v_some = f.append_inst(
            bb_some,
            InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, s_some, l_some),
            opt_ptr,
            ValueFact::KnownVariant(1),
        );
        let a_some = f.push_edge_args(&[v_some]);
        f.blocks[bb_some.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: a_some });

        let v_none = f.append_inst(
            bb_none,
            InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 0, 0, 0),
            opt_ptr,
            ValueFact::KnownVariant(0),
        );
        let a_none = f.push_edge_args(&[v_none]);
        f.blocks[bb_none.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: a_none });

        let disc = f.append_inst(
            bb_join,
            InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt_param.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let payload = f.append_inst(
            bb_join,
            InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, opt_param.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let out = f.append_inst(
            bb_join,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), disc.0, payload.0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_join.index()].term = Terminator::Return(Some(out));

        let (mut opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let _ = kfrc_cfg::abi::lower_layout(&mut opt_f, &HashMap::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        assert_eq!(eval_machine(&lowered.mfunc, &[1, 41]).unwrap().0, 42);
        assert_eq!(eval_machine(&lowered.mfunc, &[0, 41]).unwrap().0, 0);
    }

    // 2. `encode.rs` R11 aliasing regression: `AluRR(Sub)` / `AluOverflow(Sub)` / `ShrdImm` / `FloatToInt`
    {
        let mf = MFunc {
            symbol: "r11_alias_encode_check".into(),
            blocks: vec![MBlock {
                label: 0,
                insts: vec![
                    MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Phys(PReg::R11),
                        lhs: Reg::Phys(PReg::Rsi),
                        rhs: Reg::Phys(PReg::R11),
                        is_32: false,
                    },
                    MInst::AluOverflow {
                        is_sub: true,
                        signed: false,
                        is_32: false,
                        dst: Reg::Phys(PReg::R11),
                        ovf: Reg::Phys(PReg::Rax),
                        lhs: Reg::Phys(PReg::Rdi),
                        rhs: Reg::Phys(PReg::R11),
                    },
                    MInst::ShrdImm {
                        dst: Reg::Phys(PReg::R11),
                        lo: Reg::Phys(PReg::Rdi),
                        hi: Reg::Phys(PReg::R11),
                        imm: 7,
                    },
                    MInst::FloatToIntXmm {
                        src_is_f32: false,
                        dst_bits: 64,
                        dst_signed: false,
                        dst: Reg::Phys(PReg::R11),
                        src: kfrc_cfg_x64::mir::XmmOperand::phys(0),
                        tmp_xmm1: Some(kfrc_cfg_x64::mir::XmmOperand::phys(1)),
                        tmp_xmm2: Some(kfrc_cfg_x64::mir::XmmOperand::phys(2)),
                    },
                    MInst::Ret {
                        ret_regs: Vec::new(),
                        ret_xmms: Vec::new(),
                    },
                ],
                is_cold: false,
                loop_depth: 0,
                is_diverging: false,
            }],
            vreg_count: 0,
            vreg_classes: Vec::new(),
            remat_consts: HashMap::default(),
            reg_hints: HashMap::default(),
            entry_bindings: HashMap::default(),
            entry_bindings_xmm: HashMap::default(),
            local_frame_bytes: 0,
            used_callee_saved: Vec::new(),
            total_frame_bytes: 0,
            has_calls: false,
            rbp_as_gpr: false,
            target_features: kfrc_cfg_ir::target_features::TargetFeatureSet::default(),
            func_allows_avx: false,
            ret_is_wide_vec: false,
            max_local_slot_align: 8,
            outgoing_stack_bytes: 0,
            calling_conv: kfrc_cfg::ir::CallingConv::SysV,
            is_nounwind: false,
            section_tier: kfrc_body::CodeSectionTier::Normal,
        };
        let enc = encode_x86_64(&mf);
        assert!(
            enc.bytes.windows(6).any(|w| w == [0x49, 0xF7, 0xDB, 0x49, 0x01, 0xF3]),
            "expected zero-scratch `neg r11; add r11, rsi` for Sub(d=r11, l=rsi, r=r11)"
        );
        assert!(
            !enc.bytes.windows(3).any(|w| w == [0x4D, 0x29, 0xDB]),
            "must NOT emit self-cancelling `sub r11, r11`"
        );
        assert!(
            enc.bytes.windows(5).any(|w| w == [0x49, 0x0F, 0xBA, 0xEB, 0x3F]),
            "expected `btsq $63, %r11` for unsigned u64 FloatToInt into R11"
        );
    }
}


#[test]
fn test_inline_asm_end_to_end_and_encoders() {
    use kfrc_body::{
        AsmOperand, AsmOptions, AsmReg, AsmRegClass, AsmRegSpec, AsmTemplatePiece,
        BlockId as BodyBlockId, Body, BodyBuilder, InlineAsmStmt, LocalDecl, Mutability, Operand,
        Place, Terminator as BodyTerm,
    };
    use kfrc_cfg::build::build_function;
    use kfrc_cfg_x64::inline_asm_encode::encode_inline_asm;

    // 1. Full pipeline test: `cpuid` (`mov {0:r}, rbx; cpuid; xchg {0:r}, rbx`) through
    //    `Body -> build_function -> optimize_function -> verify_function_strict -> lower_to_x86_64`.
    {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let mut b = BodyBuilder::new(
            "test_cpuid_asm",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        let ret = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: Some("ret".into()),
        });
        let leaf = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Not,
            name: Some("leaf".into()),
        });
        let sub = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Not,
            name: Some("sub".into()),
        });
        let out_eax = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let out_ecx = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let out_edx = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        b.set_arg_count(2);
        b.finish_block(
            BodyTerm::InlineAsm(Box::new(InlineAsmStmt {
                template: vec![
                    AsmTemplatePiece::Str("mov ".into()),
                    AsmTemplatePiece::Placeholder {
                        operand_idx: 0,
                        modifier: Some('r'),
                    },
                    AsmTemplatePiece::Str(", rbx\ncpuid\nxchg ".into()),
                    AsmTemplatePiece::Placeholder {
                        operand_idx: 0,
                        modifier: Some('r'),
                    },
                    AsmTemplatePiece::Str(", rbx".into()),
                ],
                operands: vec![
                    AsmOperand::Out {
                        reg: AsmRegSpec::Class(AsmRegClass::Reg),
                        late: false,
                        place: Some(Place::local(ret)),
                        ty: Some(u32_ty),
                    },
                    AsmOperand::InOut {
                        reg: AsmRegSpec::Explicit(AsmReg::Gpr(0)),
                        late: false,
                        in_val: Operand::Copy(Place::local(leaf)),
                        out_place: Some(Place::local(out_eax)),
                        in_ty: u32_ty,
                        out_ty: Some(u32_ty),
                    },
                    AsmOperand::InOut {
                        reg: AsmRegSpec::Explicit(AsmReg::Gpr(1)),
                        late: false,
                        in_val: Operand::Copy(Place::local(sub)),
                        out_place: Some(Place::local(out_ecx)),
                        in_ty: u32_ty,
                        out_ty: Some(u32_ty),
                    },
                    AsmOperand::Out {
                        reg: AsmRegSpec::Explicit(AsmReg::Gpr(2)),
                        late: true,
                        place: Some(Place::local(out_edx)),
                        ty: Some(u32_ty),
                    },
                ],
                options: AsmOptions {
                    nomem: true,
                    nostack: true,
                    preserves_flags: true,
                    ..AsmOptions::default()
                },
                target: Some(BodyBlockId(1)),
                unwind: kfrc_body::UnwindAction::Unreachable,
            })),
            false,
        );
        b.finish_block(BodyTerm::Return, false);
        let body: Body = b.finish();

        let ir = build_function(&body).expect("build_function should support InlineAsm");
        kfrc_cfg::verify::verify_function_strict(&ir).unwrap();
        let (mut opt_f, _) = optimize_function(ir, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let _ = kfrc_cfg::abi::lower_layout(&mut opt_f, &HashMap::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        // Must contain `cpuid` (`0F A2`) and must NOT emit `mov rbx, rbx` (`48 89 DB`).
        assert!(
            lowered.encoded.bytes.windows(2).any(|w| w == [0x0F, 0xA2]),
            "expected cpuid bytes `0F A2` in {:02X?}",
            lowered.encoded.bytes
        );
        assert!(
            !lowered.encoded.bytes.windows(3).any(|w| w == [0x48, 0x89, 0xDB]),
            "must never allocate `rbx` for `out(reg)` in cpuid!"
        );
    }

    // 2. Fast zero-subprocess native encoders (`syscall`, `div`, `test+cmovnz`, `vfmadd213sd`).
    {
        let (b, r) = encode_inline_asm("syscall", false);
        assert_eq!(b, vec![0x0F, 0x05]);
        assert!(r.is_empty());

        let (b, r) = encode_inline_asm("div rcx", false);
        assert_eq!(b, vec![0x48, 0xF7, 0xF1]);
        assert!(r.is_empty());

        let (b, r) = encode_inline_asm("test sil, sil\ncmovnz rax, rdx", false);
        assert_eq!(b, vec![0x40, 0x84, 0xF6, 0x48, 0x0F, 0x45, 0xC2]);
        assert!(r.is_empty());

        let (b, r) = encode_inline_asm("vfmadd213sd xmm0, xmm1, xmm2", false);
        assert_eq!(b, vec![0xC4, 0xE2, 0xF1, 0xA9, 0xC2]);
        assert!(r.is_empty());
    }

    // 3. General cached ELF64 assembler fallback (`lock cmpxchg16b` + `call ext_sym`).
    {
        let (b, r) = encode_inline_asm("lock cmpxchg16b [rdi]\ncall ext_asm_helper", false);
        assert!(
            b.windows(5).any(|w| w == [0xF0, 0x48, 0x0F, 0xC7, 0x0F]),
            "expected `lock cmpxchg16b [rdi]` bytes in {:02X?}",
            b
        );
        assert_eq!(r.len(), 1, "expected 1 relocation for `call ext_asm_helper`");
        assert_eq!(r[0].target, "ext_asm_helper");
        assert_eq!(r[0].kind, kfrc_body::CodeRelocationKind::Call);
    }

    // 4. Regression test: a VReg live strictly across `MInst::InlineAsm` must NEVER be allocated
    //    to any register in `asm.clobber_mask` (catches `pop_avoiding` bypassing `is_reg_allowed`!).
    {
        use kfrc_cfg_x64::mir::{MBlock, MFunc, MInlineAsm, MInst, PReg, Reg, VReg};
        use kfrc_cfg_x64::regalloc::allocate_registers;

        let mut mf = MFunc {
            symbol: "inline_asm_clobber_guard".into(),
            blocks: vec![MBlock {
                label: 0,
                insts: vec![
                    MInst::Mov {
                        dst: Reg::Virt(VReg(0)),
                        src: Reg::Phys(PReg::Rdi),
                    },
                    MInst::InlineAsmRendered(Box::new(MInlineAsm {
                        rendered: "div rcx".into(),
                        att_syntax: false,
                        preserves_flags: false,
                        in_gprs: Vec::new(),
                        in_xmms: Vec::new(),
                        out_gprs: Vec::new(),
                        out_xmms: Vec::new(),
                        clobber_mask: (1 << (PReg::Rax as u8))
                            | (1 << (PReg::Rcx as u8))
                            | (1 << (PReg::Rdx as u8)),
                        xmm_clobber_mask: 0,
                    })),
                    MInst::Mov {
                        dst: Reg::Phys(PReg::Rax),
                        src: Reg::Virt(VReg(0)),
                    },
                    MInst::Ret {
                        ret_regs: vec![PReg::Rax],
                        ret_xmms: Vec::new(),
                    },
                ],
                is_cold: false,
                loop_depth: 0,
                is_diverging: false,
            }],
            vreg_count: 1,
            vreg_classes: vec![kfrc_cfg_x64::wimmer::RegClass::Int],
            remat_consts: HashMap::default(),
            reg_hints: HashMap::default(),
            entry_bindings: HashMap::default(),
            entry_bindings_xmm: HashMap::default(),
            local_frame_bytes: 0,
            used_callee_saved: Vec::new(),
            total_frame_bytes: 0,
            has_calls: true,
            rbp_as_gpr: false,
            target_features: kfrc_cfg_ir::target_features::TargetFeatureSet::default(),
            func_allows_avx: false,
            ret_is_wide_vec: false,
            max_local_slot_align: 8,
            outgoing_stack_bytes: 0,
            calling_conv: kfrc_cfg::ir::CallingConv::SysV,
            is_nounwind: false,
            section_tier: kfrc_body::CodeSectionTier::Normal,
        };
        allocate_registers(&mut mf);
        // The final `Mov { dst: Rax, src }` after `InlineAsm` must NOT read `Rax`/`Rcx`/`Rdx`!
        let asm_pos = mf.blocks[0]
            .insts
            .iter()
            .position(|i| matches!(i, MInst::InlineAsmRendered(_)))
            .expect("InlineAsm must remain");
        let after = &mf.blocks[0].insts[asm_pos + 1..];
        let mut bad = false;
        for inst in after {
            if let MInst::Mov {
                dst: Reg::Phys(PReg::Rax),
                src: Reg::Phys(s),
            } = *inst
                && matches!(s, PReg::Rax | PReg::Rcx | PReg::Rdx)
            {
                bad = true;
            }
        }
        assert!(
            !bad,
            "VReg live across InlineAsm must never be allocated to clobbered Rax/Rcx/Rdx: {:?}",
            mf.blocks[0].insts
        );
    }
}


#[test]
fn test_wave2_rsp_fixed_frame_and_loop_slot_coloring() {
    use kfrc_cfg::codegen::isel::{MInst, PReg, Reg};

    // 1. Fixed-frame RSP addressing frees `%rbp` as 14th GPR when local stack slots are tiny
    //    and there are no incoming stack arguments or dynamic RSP adjustments; `eval_machine`
    //    must match `eval_function` bit-exact across inputs!
    {
        let (mut types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
        let ptr_u64 = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Mut,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "wave2_rsp_fixed_frame",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_a = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let p_b = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let slot = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let saddr = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_u64,
            ValueFact::NonNull,
        );
        let sum = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                p_a.0,
                p_b.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, saddr.0, sum.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let ld = f.append_inst(
            bb0,
            InstRec::new(Opcode::Load, AliasDomain::local(0), 0, saddr.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let out = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::BitXor),
                ld.0,
                p_a.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(out));

        // Lower directly (bypassing SROA) so the local stack slot stays live in machine IR.
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
        assert!(
            lowered.mfunc.rbp_as_gpr,
            "tiny local-frame function without stack args should use RSP fixed frame (`rbp_as_gpr == true`)"
        );
        assert!(lowered.mfunc.total_frame_bytes >= 8);
        let uses_rsp_mem = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(
                i,
                MInst::Store { mem, .. } | MInst::Load { mem, .. }
                    if mem.base == Reg::Phys(PReg::Rsp) && mem.disp >= 0
            )
        });
        assert!(uses_rsp_mem, "local slot must be addressed via [rsp + non_neg_disp]");
        for (a, b) in [(7u64, 13u64), (0xdead_beef, 0x1234_5678), (u64::MAX, 1)] {
            let want = a.wrapping_add(b) ^ a;
            let got = eval_machine(&lowered.mfunc, &[a, b]).unwrap().0;
            assert_eq!(got, want);
        }
        let encoded = kfrc_cfg::codegen::encode::encode_x86_64(&lowered.mfunc);
        assert!(!encoded.bytes.is_empty());
    }

    // 2. Precise loop-local stack slot coloring: two sibling written-before-read slots inside
    //    mutually exclusive loop branches share stack bytes while a loop-carried slot remains
    //    disjoint across back-edges (`eval_machine` bit-exact against `eval_function`)!
    {
        let (mut types, u64_ty, bool_ty, unit_ty) = make_u64_types();
        let ptr_u64 = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Mut,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "wave2_precise_loop_slot_coloring",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let s_acc = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_even = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let s_odd = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(2),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_hdr = f.new_block();
        let bb_even = f.new_block();
        let bb_odd = f.new_block();
        let bb_latch = f.new_block();
        let bb_exit = f.new_block();

        let a_acc = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_acc.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let a_even = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_even.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let a_odd = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(2), s_odd.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c3_id = f.add_const(ConstData::Scalar(3));
        let c5_id = f.add_const(ConstData::Scalar(5));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c3 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c3_id.0, 0, 0), u64_ty, ValueFact::Const(3));
        let c5 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c5_id.0, 0, 0), u64_ty, ValueFact::Const(5));
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_acc.0, c0.0), unit_ty, ValueFact::Unknown);
        let init_e = f.push_edge_args(&[c0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: init_e });

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let bit = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let is_even = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), bit.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond: is_even,
            then_target: JumpTarget { block: bb_even, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_odd, args: RangeU32::EMPTY },
        };

        let ev_v = f.append_inst(bb_even, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c3.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_even, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, a_even.0, ev_v.0), unit_ty, ValueFact::Unknown);
        let ev_ld = f.append_inst(bb_even, InstRec::new(Opcode::Load, AliasDomain::local(1), 0, a_even.0, 0), u64_ty, ValueFact::Unknown);
        let ev_edge = f.push_edge_args(&[ev_ld]);
        f.blocks[bb_even.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: ev_edge });

        let od_v = f.append_inst(bb_odd, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Mul), iv.0, c5.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_odd, InstRec::new(Opcode::Store, AliasDomain::local(2), 0, a_odd.0, od_v.0), unit_ty, ValueFact::Unknown);
        let od_ld = f.append_inst(bb_odd, InstRec::new(Opcode::Load, AliasDomain::local(2), 0, a_odd.0, 0), u64_ty, ValueFact::Unknown);
        let od_edge = f.push_edge_args(&[od_ld]);
        f.blocks[bb_odd.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: od_edge });

        let delta = f.add_block_param(bb_latch, u64_ty);
        let cur_acc = f.append_inst(bb_latch, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_acc.0, 0), u64_ty, ValueFact::Unknown);
        let next_acc = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur_acc.0, delta.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_latch, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_acc.0, next_acc.0), unit_ty, ValueFact::Unknown);
        let iv_next = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let more = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let back = f.push_edge_args(&[iv_next]);
        f.blocks[bb_latch.index()].term = Terminator::Branch {
            cond: more,
            then_target: JumpTarget { block: bb_hdr, args: back },
            else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
        };

        let final_acc = f.append_inst(bb_exit, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_acc.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(final_acc));

        // Lower directly so all 3 local slots remain in isel slot coloring.
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
        assert!(
            lowered.mfunc.local_frame_bytes <= 24,
            "s_even (16B) and s_odd (16B) should color into the same 16B interval alongside 8B s_acc (got {}B)",
            lowered.mfunc.local_frame_bytes
        );
        let empty: HashMap<String, &Function> = HashMap::default();
        for n in [1u64, 5, 17] {
            let want = eval_function(&f, &[EvalValue::Scalar(n)], &empty).unwrap().value.as_u64().unwrap();
            let got = eval_machine(&lowered.mfunc, &[n]).unwrap().0;
            assert_eq!(got, want, "loop slot coloring mismatch for n={n}");
        }
    }

    // 3. Regression test for `slots.rs` `Load`/`Store` `rec.aux` byte offset in `slot_written_before_read`:
    //    a 16B slot written at offset 0 and read at offset 8 inside one loop block MUST NOT be
    //    classified as `slot_written_before_read` (offset 8 is loop-carried!), so a sibling loop
    //    block's temporary slot MUST NOT share its bytes!
    {
        let (mut types, u64_ty, bool_ty, unit_ty) = make_u64_types();
        let pair_ty = types.intern(
            TypeShape::Array { element: u64_ty, length: 2 },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let ptr_u64 = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "wave2_slot_aux_offset_loop_carried",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let s_pair = f.add_slot(StackSlotDecl {
            ty: pair_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_sib = f.add_slot(StackSlotDecl {
            ty: pair_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_hdr = f.new_block();
        let bb_use_pair = f.new_block();
        let bb_use_sib = f.new_block();
        let bb_latch = f.new_block();
        let bb_exit = f.new_block();

        let a_pair = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_pair.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let a_sib = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_sib.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c99_id = f.add_const(ConstData::Scalar(99));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c99 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c99_id.0, 0, 0), u64_ty, ValueFact::Const(99));
        let init_e = f.push_edge_args(&[c0, c0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: init_e });

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let acc = f.add_block_param(bb_hdr, u64_ty);
        let bit = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let is_even = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), bit.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond: is_even,
            then_target: JumpTarget { block: bb_use_pair, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_use_sib, args: RangeU32::EMPTY },
        };

        // In `bb_use_pair` (sole block touching `s_pair`!): write offset 0, read offset 8 (aux=8!),
        // then write updated value to offset 8. Offset 8 carries state across iterations!
        f.append_inst(bb_use_pair, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_pair.0, iv.0), unit_ty, ValueFact::Unknown);
        let prev_hi = f.append_inst(bb_use_pair, InstRec::new(Opcode::Load, AliasDomain::local(0), 8, a_pair.0, 0), u64_ty, ValueFact::Unknown);
        let next_hi = f.append_inst(bb_use_pair, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), prev_hi.0, c1.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_use_pair, InstRec::new(Opcode::Store, AliasDomain::local(0), 8, a_pair.0, next_hi.0), unit_ty, ValueFact::Unknown);
        let pe = f.push_edge_args(&[next_hi]);
        f.blocks[bb_use_pair.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: pe });

        // Sibling branch writes 99 to both halves of `s_sib` (must NOT clobber `s_pair`+8!).
        f.append_inst(bb_use_sib, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, a_sib.0, c99.0), unit_ty, ValueFact::Unknown);
        f.append_inst(bb_use_sib, InstRec::new(Opcode::Store, AliasDomain::local(1), 8, a_sib.0, c99.0), unit_ty, ValueFact::Unknown);
        let sib_ld = f.append_inst(bb_use_sib, InstRec::new(Opcode::Load, AliasDomain::local(1), 8, a_sib.0, 0), u64_ty, ValueFact::Unknown);
        let se = f.push_edge_args(&[sib_ld]);
        f.blocks[bb_use_sib.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: se });

        let delta = f.add_block_param(bb_latch, u64_ty);
        let next_acc = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc.0, delta.0), u64_ty, ValueFact::Unknown);
        let iv_next = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let more = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let back = f.push_edge_args(&[iv_next, next_acc]);
        let done = f.push_edge_args(&[next_acc]);
        f.blocks[bb_latch.index()].term = Terminator::Branch {
            cond: more,
            then_target: JumpTarget { block: bb_hdr, args: back },
            else_target: JumpTarget { block: bb_exit, args: done },
        };
        let ret_v = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(ret_v));

        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
        assert!(
            lowered.mfunc.local_frame_bytes >= 32,
            "loop-carried `s_pair` (aux=8 read before write) must NOT share stack bytes with `s_sib` (got {}B)",
            lowered.mfunc.local_frame_bytes
        );
        // On n=6: even iters 0,2,4 increment `s_pair[1]` (0->1->2->3 = 6), odd iters 1,3,5 add 99*3 = 297 -> total 303!
        assert_eq!(eval_machine(&lowered.mfunc, &[6]).unwrap().0, 303);
    }

    // 4. Regression test for `LatticeVal::join` on `variant_mask`: joining a known enum variant
    //    (`variant_mask != 0`) with an unconstrained value (`variant_mask == 0`, e.g. from `Load`/`Call`)
    //    MUST clear `variant_mask` to `0` instead of preserving `KnownVariant(0)`!
    {
        use kfrc_cfg::opt::lattice::LatticeVal;
        let v0 = LatticeVal::variant(0);
        let unknown_var = LatticeVal::range(0, 1);
        let joined = v0.join(unknown_var);
        assert_eq!(
            joined.as_single_variant(),
            None,
            "joining KnownVariant(0) with unconstrained range (variant_mask=0) must not claim single variant"
        );
        let joined_rev = unknown_var.join(v0);
        assert_eq!(joined_rev.as_single_variant(), None);
        // Joining two distinct known variants keeps both bits (not single variant).
        assert_eq!(v0.join(LatticeVal::variant(1)).as_single_variant(), None);
        // Joining identical known variants preserves the single variant.
        assert_eq!(v0.join(LatticeVal::variant(0)).as_single_variant(), Some(0));
    }
}

#[test]
fn switches_keep_distinct_arguments_for_the_same_join() {
    use kfrc_cfg::codegen::isel::MInst;
    for (keys, bitmap, table) in [
        (vec![0, 3, 9, 12, 63], true, false),
        (vec![10, 12, 13, 14, 16, 17, 18, 19], false, true),
        (vec![2, 300, 1000, 1001, 5000, 8000, 10000, 30000, u64::MAX], false, false),
    ] {
        let (types, ty, _, _) = make_u64_types();
        let abi = FunctionAbi { args: vec![PassMode::Direct; 3], ret: PassMode::Direct, c_variadic: false };
        let mut f = Function::new("edge_switch", abi, ty, types);
        let p: Vec<_> = (0..3)
            .map(|i| f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, i, 0, 0), ty, ValueFact::Unknown))
            .collect();
        f.param_values = p.clone();
        f.param_tys = vec![ty; 3];
        let entry = f.new_block();
        let join = f.new_block();
        let result = f.add_block_param(join, ty);
        f.blocks[join.index()].term = Terminator::Return(Some(result));
        let cases = keys
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                (k, JumpTarget { block: join, args: f.push_edge_args(&[p[if bitmap || i % 2 == 0 { 1 } else { 2 }]]) })
            })
            .collect();
        let otherwise = JumpTarget { block: join, args: f.push_edge_args(&[p[0]]) };
        f.blocks[entry.index()].term = Terminator::Switch { discriminant: p[0], cases, otherwise };
        let lir = kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f)).unwrap();
        let lowered = lower_to_x86_64(&lir);
        let insts = || lowered.mfunc.blocks.iter().flat_map(|b| &b.insts);
        assert_eq!(insts().any(|i| matches!(i, MInst::Bt { .. })), bitmap);
        assert_eq!(insts().any(|i| matches!(i, MInst::JumpTable { .. })), table);
        for k in keys.iter().flat_map(|k| [k.wrapping_sub(1), *k, k.wrapping_add(1)]) {
            let want = keys.iter().position(|&x| x == k).map_or(k, |i| if bitmap || i % 2 == 0 { 123 } else { 456 });
            assert_eq!(eval_machine(&lowered.mfunc, &[k, 123, 456]).unwrap().0, want, "selector {k}");
        }
    }
}

#[test]
fn dense_value_switches_select_default_and_preserve_signed_constants() {
    use kfrc_cfg::codegen::isel::MInst;
    for (values, format) in [
        ([0, 1, 1, 0, 1], None),
        ([0, 201, 2, 3, 92], Some((1, false))),
        ([0, (-3i64) as u64, 17, 9, 30], Some((1, true))),
        ([0, 65000, 321, 33, 3000], Some((2, false))),
        ([0, 0x8333_aaaa, 17000, 19, 2], Some((4, false))),
        ([0, u64::MAX - 2, 1 << 52, 39, 900000], Some((8, false))),
    ] {
        let (types, ty, _, _) = make_u64_types();
        let mut f = Function::new(
            "value_switch",
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            ty,
            types,
        );
        let p = f.add_param(ty, ValueFact::Unknown, 0);
        let entry = f.new_block();
        let targets: Vec<_> = values
            .iter()
            .map(|&v| {
                let b = f.new_block();
                let c = f.add_const(ConstData::Scalar(v.into()));
                let val = f.append_inst(
                    b,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                    ty,
                    ValueFact::Const(v),
                );
                f.blocks[b.index()].term = Terminator::Return(Some(val));
                JumpTarget { block: b, args: RangeU32::EMPTY }
            })
            .collect();
        let keys = [20u64, 22, 23, 25];
        let cases = keys.iter().copied().zip(targets.iter().copied()).collect();
        f.blocks[entry.index()].term = Terminator::Switch { discriminant: p, cases, otherwise: targets[4] };
        f.recompute_uses();
        let lowered =
            lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f)).unwrap());
        let insts = || lowered.mfunc.blocks.iter().flat_map(|b| &b.insts);
        match format {
            Some((w, signed)) => {
                assert!(insts().any(|i| matches!(i,MInst::LeaTable{align,..} if *align==w)));
                assert_eq!(insts().any(|i| matches!(i,MInst::LoadSx{src_bytes,..} if *src_bytes==w)), signed);
            }
            None => assert!(insts().any(|i| matches!(i, MInst::Bt { .. }))),
        }
        for k in (18..=27).chain([u64::MAX]) {
            let expected = keys.iter().position(|&x| x == k).map_or(values[4], |i| values[i]);
            assert_eq!(eval_machine(&lowered.mfunc, &[k]).unwrap().0, expected, "selector {k}");
        }
    }
}

#[test]
fn stack_calls_share_one_outgoing_area_and_keep_rbp_allocatable() {
    use kfrc_cfg::ir::CalleeDecl;
    use kfrc_cfg_x64::mir::{MInst, PReg, Reg};

    let (types, u64_ty, _, _) = make_u64_types();
    let abi = |n| FunctionAbi {
        args: vec![PassMode::Direct; n], ret: PassMode::Direct, c_variadic: false,
    };
    let mut f = Function::new("two_stack_calls", abi(1), u64_ty, types);
    let entry = f.new_block();
    let mut v = f.add_param(u64_ty, ValueFact::Unknown, 0);
    for n in [11, 7] {
        let callee = f.add_callee(CalleeDecl {
            symbol: format!("consume_{n}"), abi: abi(n),
            calling_conv: CallingConv::SysV, atomic_kind: None,
        });
        let (start, len) = f.push_extra(&vec![v.0; n]);
        v = f.append_inst(entry, InstRec::new(Opcode::Call, AliasDomain::NONE, callee.0, start, len),
            u64_ty, ValueFact::Unknown);
    }
    f.blocks[entry.index()].term = Terminator::Return(Some(v));
    let lir = kfrc_cfg::LirFunction::try_seal(f).unwrap();
    let machine = lower_to_x86_64(&lir).mfunc;
    // Five stack arguments occupy 40 bytes; the second call reuses the
    // 48-byte aligned reservation. The ordinary body never adjusts rsp.
    assert_eq!(machine.outgoing_stack_bytes, 48);
    assert!(machine.rbp_as_gpr);
    let insts = machine.blocks.iter().flat_map(|b| &b.insts);
    assert_eq!(insts.clone().filter(|i| matches!(i, MInst::CallDirect { .. })).count(), 2);
    assert!(!insts.clone().any(|i| matches!(i, MInst::AluRI { dst: Reg::Phys(PReg::Rsp), .. })));
    for offset in [0, 8, 16, 24, 32] {
        assert!(insts.clone().any(|i| matches!(i, MInst::Store { mem, bytes: 8, .. }
            if mem.base == Reg::Phys(PReg::Rsp) && mem.disp == offset)));
    }
}

#[test]
fn reduced_membership_switch_uses_bt_without_wrapping_out_of_range_keys() {
    use kfrc_cfg::codegen::isel::MInst;
    let (types, ty, _, _) = make_u64_types();
    let abi = FunctionAbi { args: vec![PassMode::Direct; 3], ret: PassMode::Direct, c_variadic: false };
    let mut f = Function::new("membership", abi, ty, types);
    let key = f.add_param(ty, ValueFact::Unknown, 0);
    let yes = f.add_param(ty, ValueFact::Unknown, 0);
    let no = f.add_param(ty, ValueFact::Unknown, 0);
    let entry = f.new_block();
    let hit = f.new_block();
    let miss = f.new_block();
    f.blocks[hit.index()].term = Terminator::Return(Some(yes));
    f.blocks[miss.index()].term = Terminator::Return(Some(no));
    let jt = |block| JumpTarget { block, args: RangeU32::EMPTY };
    let keys = [13, 22, 76];
    f.blocks[entry.index()].term = Terminator::Switch {
        discriminant: key,
        cases: keys.map(|k| (k, jt(hit))).to_vec(),
        otherwise: jt(miss),
    };
    assert_eq!(kfrc_cfg_opt::reducers::run_switch_lut(&mut f), 1);
    assert!(f.blocks.iter().all(|b| !matches!(b.term, Terminator::Switch { .. })));
    f.recompute_uses();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f)).unwrap());
    assert!(lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MInst::Bt { .. })));
    for k in (0..150).chain([u64::MAX]) {
        assert_eq!(eval_machine(&lowered.mfunc, &[k, 17, 29]).unwrap().0, if keys.contains(&k) { 17 } else { 29 });
    }
}
