//! Stage 3 regression suite:
//! - Hard `verify_sir` / `verify_lir` invariants (bounds, bank compat, float facts, PINNED, L30)
//! - `simd_legality` feature gate in `verify_lir` (and NOT in `verify_sir` for `#[inline(always)]` helpers)
//! - L49 unconditional `LirFunction::try_seal` & re-seal after `into_unsealed()` edits
//! - Unsigned `BoundsCheck` mid-block CFG split (including `u64::MAX` unsigned check)
//! - L15 16B Niche `Option<&str>`, reordered struct, compact `{ u32, u32 }`, 3-field `MakeAggregate`,
//!   `UpdateField`, and `Field` on `TypeShape::Simd`
//! - L46 fallible `HeapAlloc` (`__rust_alloc` / `__rust_alloc_zeroed`), 3-arg `HeapFree` (`__rust_dealloc`),
//!   Perceus `(size, align)` + zeroed rejection, `heap2stack` derived-pointer escape, `heapfwd` soundness
//! - `legalize_i128` + `post_lir::lir_cleanup` dead half-word & `ExtractWord(PackWords)` folding

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    AggregateLayout, BinaryOp, CastKind, EnumLayout, FieldLayout, FunctionAbi, IntegerWidth,
    Mutability, PassMode, RecordedTypes, Simd128Op, SizeAlign, TagEncoding, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::codegen::eval::eval_machine;
use kfrc_cfg::codegen::lower_to_x86_64;
use kfrc_cfg::eval::{EvalError, EvalValue, eval_function};
use kfrc_cfg::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, TrapKind, ValueFact, encode_binop, encode_cast, encode_simd_op, inst_flags,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::verify::verify_sir_data;
use kfrc_cfg::{LirFunction, SirFunction, TargetFeatureSet};

fn make_base_types() -> (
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
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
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
    let u128_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W128,
            signed: false,
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    let f64_ty = types.intern(
        TypeShape::Float { bits: 64 },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    (
        types, unit, bool_ty, u8_ty, u32_ty, u64_ty, u128_ty, f64_ty, ptr_ty,
    )
}

#[test]
fn test_stage3_verifier_hard_invariants_negative_cases() {
    let (mut types, unit_ty, bool_ty, u8_ty, _u32_ty, u64_ty, _u128_ty, f64_ty, _ptr_ty) =
        make_base_types();
    let v128_ty = types.intern(
        TypeShape::Simd {
            lanes: 2,
            element: u64_ty,
            nominal: None,
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    let abi_1 = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // 1. Out-of-bounds TyId
    {
        let mut f = Function::new("oob_ty", abi_1.clone(), u64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bad = f.append_inst(
            bb0,
            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, p0.0, 0),
            kfrc_body::TyId(9999),
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(bad));
        assert!(
            verify_sir_data(&f).is_err(),
            "out-of-bounds TyId must fail verify_sir"
        );
    }

    // 2. Invalid BinaryOp discriminant
    {
        let mut f = Function::new("bad_binop", abi_1.clone(), u64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bad = f.append_inst(
            bb0,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, 255, p0.0, p0.0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(bad));
        assert!(
            verify_sir_data(&f).is_err(),
            "invalid BinaryOp discriminant must fail verify_sir"
        );
    }

    // 3. Duplicate Switch key
    {
        let mut f = Function::new("dup_switch", abi_1.clone(), u64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bb1 = f.new_block();
        f.blocks[bb0.index()].term = Terminator::Switch {
            discriminant: p0,
            cases: vec![
                (
                    1,
                    JumpTarget {
                        block: bb1,
                        args: RangeU32::EMPTY,
                    },
                ),
                (
                    1,
                    JumpTarget {
                        block: bb1,
                        args: RangeU32::EMPTY,
                    },
                ),
            ],
            otherwise: JumpTarget {
                block: bb1,
                args: RangeU32::EMPTY,
            },
        };
        f.blocks[bb1.index()].term = Terminator::Return(Some(p0));
        assert!(
            verify_sir_data(&f).is_err(),
            "duplicate Switch key must fail verify_sir"
        );
    }

    // 4. Cross-bank Copy (Int -> Float)
    {
        let mut f = Function::new("cross_bank_copy", abi_1.clone(), f64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bad = f.append_inst(
            bb0,
            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, p0.0, 0),
            f64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(bad));
        assert!(
            verify_sir_data(&f).is_err(),
            "Int->Float bare Copy must fail verify_sir"
        );
    }

    // 5. PackWords / ExtractWord on TypeShape::Simd rejected
    {
        let mut f = Function::new("pack_simd", abi_1.clone(), u64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let _bad = f.append_inst(
            bb0,
            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, p0.0, p0.0),
            v128_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(p0));
        assert!(
            verify_sir_data(&f).is_err(),
            "PackWords producing Simd must fail verify_sir"
        );
    }

    // 6. Float value with UnsignedRange or NonNull fact rejected
    for bad_fact in [
        ValueFact::NonNull,
        ValueFact::UnsignedRange { min: 1, max: 10 },
    ] {
        let mut f = Function::new("bad_float_fact", abi_1.clone(), f64_ty, types.clone());
        let p0 = f.add_param(f64_ty, bad_fact, 0);
        let bb0 = f.new_block();
        f.blocks[bb0.index()].term = Terminator::Return(Some(p0));
        assert!(
            verify_sir_data(&f).is_err(),
            "Float with {bad_fact:?} must fail verify_sir"
        );
    }

    // 7. Unpinned integer BinOp(Div/Rem/DivExact) rejected; unpinned float BinOp(Div) accepted
    {
        let mut f = Function::new("unpinned_int_div", abi_1.clone(), u64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bad = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Div),
                p0.0,
                p0.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(bad));
        assert!(
            verify_sir_data(&f).is_err(),
            "unpinned integer Div must fail verify_sir"
        );
    }
    {
        let mut f = Function::new("unpinned_float_div", abi_1.clone(), f64_ty, types.clone());
        let p0 = f.add_param(f64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let ok = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Div),
                p0.0,
                p0.0,
            ),
            f64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(ok));
        assert!(
            verify_sir_data(&f).is_ok(),
            "IEEE-754 float Div does not trap and must pass verify_sir without PINNED"
        );
    }

    // 8. L30: Opcode::Cast with inst_flags::SIGNED rejected
    {
        let mut f = Function::new("signed_cast", abi_1.clone(), u8_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let mut rec = InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            p0.0,
            0,
        );
        rec.flags |= inst_flags::SIGNED;
        let bad = f.append_inst(bb0, rec, u8_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(bad));
        assert!(
            verify_sir_data(&f).is_err(),
            "L30: Cast with inst_flags::SIGNED must fail verify_sir"
        );
    }

    // 9. S-IR-only opcode passes verify_sir but is rejected by LirFunction::try_seal
    {
        let mut f = Function::new("sir_assume", abi_1, u64_ty, types.clone());
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let c0 = f.add_const(ConstData::Scalar(0));
        let v0 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        let cond = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                p0.0,
                v0.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, cond.0, 0),
            unit_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(p0));
        assert!(verify_sir_data(&f).is_ok(), "Assume is valid in S-IR");
        assert!(
            LirFunction::try_seal(f).is_err(),
            "Assume is S-IR-only and must be rejected by LirFunction::try_seal"
        );
    }
}

#[test]
fn test_stage3_simd_legality_gate_allows_sir_inline_always_helper_and_blocks_illegal_lir() {
    let (mut types, _unit, _bool, _u8, _u32, u64_ty, _u128, _f64, _ptr) = make_base_types();
    let u64x4_ty = types.intern(
        TypeShape::Simd {
            lanes: 4,
            element: u64_ty,
            nominal: None,
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Vector { bytes: 32 }, PassMode::Vector { bytes: 32 }],
        ret: PassMode::Vector { bytes: 32 },
        c_variadic: false,
    };

    // Baseline SSE2-only helper containing an AVX2 256-bit VecBinOp (like httparse #[inline(always)] helper).
    let mut helper = Function::new("httparse_avx2_helper", abi, u64x4_ty, types);
    helper.target_features = TargetFeatureSet::default(); // baseline x86-64 (SSE2 only, no AVX2)
    let a = helper.add_param(u64x4_ty, ValueFact::Unknown, 0);
    let b = helper.add_param(u64x4_ty, ValueFact::Unknown, 0);
    let bb0 = helper.new_block();
    let sum = helper.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd_op(Simd128Op::Add64),
            a.0,
            b.0,
        ),
        u64x4_ty,
        ValueFact::Unknown,
    );
    helper.blocks[bb0.index()].term = Terminator::Return(Some(sum));

    // Must PASS S-IR verification (so #[inline(always)] helpers survive before inlining!)
    assert!(
        verify_sir_data(&helper).is_ok(),
        "baseline helper with 256-bit AVX2 op must pass verify_sir before inlining"
    );

    // Must FAIL L-IR lowering / verification when compiled standalone without AVX2!
    let standalone_err = lower_sir_to_lir(SirFunction::new(helper.clone()));
    assert!(
        standalone_err.is_err(),
        "256-bit AVX2 VecBinOp in baseline-feature function must fail verify_lir simd_legality gate"
    );

    // Once target_features includes AVX2 (as after inlining into an AVX2 caller), L-IR sealing succeeds!
    helper.target_features = TargetFeatureSet::from_cpu_and_features(Some("x86-64-v3"), "");
    let lir = lower_sir_to_lir(SirFunction::new(helper))
        .expect("256-bit AVX2 VecBinOp must pass verify_lir with AVX2 features");
    let _lowered = lower_to_x86_64(&lir);
}

#[test]
fn test_stage3_l49_unconditional_seal_and_reseal_after_unsealed_edit() {
    let (types, unit_ty, _bool, u8_ty, _u32, u64_ty, _u128, _f64, _ptr) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("l49_target", abi, u64_ty, types);
    let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb1 = f.new_block();
    let bp = f.add_block_param(bb1, u64_ty);
    let edge = f.push_edge_args(&[p0]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget {
        block: bb1,
        args: edge,
    });
    f.blocks[bb1.index()].term = Terminator::Return(Some(bp));

    // Initial seal succeeds.
    let sealed = LirFunction::try_seal(f).expect("valid L-IR must seal");

    // 1. Unseal, inject an S-IR-only opcode (`Escape`), attempt re-seal -> must FAIL unconditionally!
    let mut bad_op = sealed.clone().into_unsealed();
    bad_op.append_inst(
        BlockId(0),
        InstRec::new(Opcode::Escape, AliasDomain::NONE, 0, p0.0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    assert!(
        LirFunction::try_seal(bad_op).is_err(),
        "L49: injected S-IR opcode after unseal must fail unconditional try_seal"
    );

    // 2. Unseal, corrupt edge arg type (pass u64 to u8 BlockParam), attempt re-seal -> must FAIL unconditionally!
    let mut bad_edge = sealed.clone().into_unsealed();
    bad_edge.set_ty(bp, u8_ty);
    assert!(
        LirFunction::try_seal(bad_edge).is_err(),
        "L49: mismatched edge arg type after unseal must fail unconditional try_seal"
    );

    // 3. Untouched valid sealed function lowers cleanly to x86-64.
    let lowered = lower_to_x86_64(&sealed);
    let (got, _) = eval_machine(&lowered.mfunc, &[42]).unwrap();
    assert_eq!(got, 42);
}

#[test]
fn test_stage3_unsigned_bounds_check_mid_block_cfg_split() {
    let (types, unit_ty, _bool, _u8, _u32, u64_ty, _u128, _f64, _ptr) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("bounds_split", abi, u64_ty, types);
    let idx = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let len = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    // Mid-block BoundsCheck followed by `idx + 100`.
    let mut bc = InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, idx.0, len.0);
    bc.flags |= inst_flags::PINNED;
    f.append_inst(bb0, bc, unit_ty, ValueFact::Unknown);
    let c100 = f.add_const(ConstData::Scalar(100));
    let v100 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c100.0, 0, 0),
        u64_ty,
        ValueFact::Const(100),
    );
    let sum = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            idx.0,
            v100.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(sum));

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("BoundsCheck lowering must seal");
    assert!(
        lir.insts()
            .iter()
            .all(|r| r.is_dead() || r.op != Opcode::BoundsCheck),
        "L-IR must have zero BoundsCheck opcodes"
    );
    assert!(
        lir.blocks
            .iter()
            .any(|b| matches!(b.term, Terminator::Trap { reason: TrapKind::BoundsCheck })),
        "lowered L-IR must contain cold Trap(BoundsCheck) block"
    );

    let lowered = lower_to_x86_64(&lir);
    let empty = HashMap::default();

    // In-bounds cases: idx=0,3 with len=4
    for (i, l) in [(0u64, 4u64), (3, 4)] {
        let ir_res = eval_function(&lir, &[EvalValue::Scalar(i), EvalValue::Scalar(l)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (mach_res, _) = eval_machine(&lowered.mfunc, &[i, l]).unwrap();
        assert_eq!(ir_res, i + 100);
        assert_eq!(mach_res, i + 100);
    }

    // Out-of-bounds cases: idx == len AND idx == u64::MAX (tests unsigned comparison!)
    for (i, l) in [(4u64, 4u64), (0, 0), (u64::MAX, 4)] {
        let ir_err = eval_function(&lir, &[EvalValue::Scalar(i), EvalValue::Scalar(l)], &empty);
        assert!(
            matches!(ir_err, Err(EvalError::Trap(TrapKind::BoundsCheck))),
            "IR eval must trap with BoundsCheck for idx={i:#x}, len={l}, got {ir_err:?}"
        );
        let mach_err = eval_machine(&lowered.mfunc, &[i, l]);
        assert!(
            mach_err.is_err(),
            "machine eval must trap for idx={i:#x}, len={l}, got {mach_err:?}"
        );
    }
}

#[test]
fn test_stage3_l15_niche_16b_reordered_compact_multifield_update_and_simd_field() {
    let empty = HashMap::default();

    // (a) L15: 16B Niche enum (`Option<&str>` shape: niche at offset 0, size 8, payload (ptr@0, len@8))
    {
        let (mut types, _unit, bool_ty, _u8, _u32, u64_ty, _u128, _f64, ptr_ty) = make_base_types();
        let opt_str_ty = types.intern(
            TypeShape::Adt {
                name: "OptionStr".into(),
            },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        types.enums.insert(
            opt_str_ty,
            EnumLayout {
                tag: Some(FieldLayout {
                    offset: 0,
                    ty: u64_ty,
                }),
                encoding: TagEncoding::Niche {
                    untagged_variant: 1,
                    niche_variants: 0..=0,
                    niche_start: 0,
                },
            },
        );
        types.aggregates.insert(
            opt_str_ty,
            AggregateLayout {
                fields: vec![],
                variants: vec![
                    vec![],
                    vec![
                        FieldLayout {
                            offset: 0,
                            ty: ptr_ty,
                        },
                        FieldLayout {
                            offset: 8,
                            ty: u64_ty,
                        },
                    ],
                ],
            },
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("niche_16b_roundtrip", abi, u64_ty, types);
        let is_some = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let ptr_arg = f.add_param(ptr_ty, ValueFact::Unknown, 0);
        let len_arg = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bb_some = f.new_block();
        let bb_none = f.new_block();
        let bb_join = f.new_block();
        let opt_param = f.add_block_param(bb_join, opt_str_ty);

        let c0 = f.add_const(ConstData::Scalar(0));
        let v0 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        let cond = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                is_some.0,
                v0.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_some,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_none,
                args: RangeU32::EMPTY,
            },
        };

        let (ms, ml) = f.push_extra(&[ptr_arg.0, len_arg.0]);
        let some_val = f.append_inst(
            bb_some,
            InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, ms, ml),
            opt_str_ty,
            ValueFact::Unknown,
        );
        let e_some = f.push_edge_args(&[some_val]);
        f.blocks[bb_some.index()].term = Terminator::Goto(JumpTarget {
            block: bb_join,
            args: e_some,
        });

        let none_val = f.append_inst(
            bb_none,
            InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 0, 0, 0),
            opt_str_ty,
            ValueFact::Unknown,
        );
        let e_none = f.push_edge_args(&[none_val]);
        f.blocks[bb_none.index()].term = Terminator::Goto(JumpTarget {
            block: bb_join,
            args: e_none,
        });

        let disc = f.append_inst(
            bb_join,
            InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt_param.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let p_out = f.append_inst(
            bb_join,
            InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, opt_param.0, 0),
            ptr_ty,
            ValueFact::Unknown,
        );
        let l_out = f.append_inst(
            bb_join,
            InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, opt_param.0, 1),
            u64_ty,
            ValueFact::Unknown,
        );
        let p_int = f.append_inst(
            bb_join,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                p_out.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let sum1 = f.append_inst(
            bb_join,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                p_int.0,
                l_out.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let c1000 = f.add_const(ConstData::Scalar(1000));
        let v1000 = f.append_inst(
            bb_join,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1000.0, 0, 0),
            u64_ty,
            ValueFact::Const(1000),
        );
        let disc_scaled = f.append_inst(
            bb_join,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Mul),
                disc.0,
                v1000.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let total = f.append_inst(
            bb_join,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                disc_scaled.0,
                sum1.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_join.index()].term = Terminator::Return(Some(total));

        let lir = lower_sir_to_lir(SirFunction::new(f)).expect("16B Niche enum must lower & seal");
        let lowered = lower_to_x86_64(&lir);
        // Some(ptr=0x40, len=7) -> disc=1*1000 + 0x40 + 7 = 1071
        let (r_some, _) = eval_machine(&lowered.mfunc, &[1, 0x40, 7]).unwrap();
        assert_eq!(r_some, 1071);
        let ir_some = eval_function(
            &lir,
            &[
                EvalValue::Scalar(1),
                EvalValue::Scalar(0x40),
                EvalValue::Scalar(7),
            ],
            &empty,
        )
        .unwrap()
        .value
        .as_u64()
        .unwrap();
        assert_eq!(ir_some, 1071);
        // None -> disc=0, ptr=0, len=0 -> 0
        let (r_none, _) = eval_machine(&lowered.mfunc, &[0, 0x40, 7]).unwrap();
        assert_eq!(r_none, 0);
    }

    // (b) L15: Reordered struct `{ a: u8 @ off=8, b: u64 @ off=0 }` + UpdateField
    {
        let (mut types, _unit, _bool, u8_ty, _u32, u64_ty, _u128, _f64, _ptr) = make_base_types();
        let reordered_ty = types.intern(
            TypeShape::Adt {
                name: "Reordered".into(),
            },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        types.aggregates.insert(
            reordered_ty,
            AggregateLayout {
                fields: vec![
                    FieldLayout {
                        offset: 8,
                        ty: u8_ty,
                    },
                    FieldLayout {
                        offset: 0,
                        ty: u64_ty,
                    },
                ],
                variants: vec![],
            },
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("reordered_struct", abi, u64_ty, types);
        let a = f.add_param(u8_ty, ValueFact::Unknown, 0);
        let b = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let new_a = f.add_param(u8_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let (ms, ml) = f.push_extra(&[a.0, b.0]);
        let agg = f.append_inst(
            bb0,
            InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, ms, ml),
            reordered_ty,
            ValueFact::Unknown,
        );
        let upd = f.append_inst(
            bb0,
            InstRec::new(Opcode::UpdateField, AliasDomain::NONE, 0, agg.0, new_a.0),
            reordered_ty,
            ValueFact::Unknown,
        );
        let f0 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 0, upd.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let f1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 1, upd.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let f0_ext = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                f0.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let res = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                f0_ext.0,
                f1.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));

        let lir = lower_sir_to_lir(SirFunction::new(f)).expect("reordered struct must lower & seal");
        let lowered = lower_to_x86_64(&lir);
        let (got, _) = eval_machine(&lowered.mfunc, &[11, 0x1234_5678_90ab_cdef, 29]).unwrap();
        assert_eq!(got, 0x1234_5678_90ab_cdefu64.wrapping_add(29));
    }

    // (c) Compact `#[repr(C)] { a: u32 @ 0, b: u32 @ 4 }` (8B total) + UpdateField
    {
        let (mut types, _unit, _bool, _u8, u32_ty, u64_ty, _u128, _f64, _ptr) = make_base_types();
        let pair32_ty = types.intern(
            TypeShape::Adt {
                name: "CompactU32Pair".into(),
            },
            Some(SizeAlign { size: 8, align: 4 }),
        );
        types.aggregates.insert(
            pair32_ty,
            AggregateLayout {
                fields: vec![
                    FieldLayout {
                        offset: 0,
                        ty: u32_ty,
                    },
                    FieldLayout {
                        offset: 4,
                        ty: u32_ty,
                    },
                ],
                variants: vec![],
            },
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("compact_pair32", abi, u64_ty, types);
        let a = f.add_param(u32_ty, ValueFact::Unknown, 0);
        let b = f.add_param(u32_ty, ValueFact::Unknown, 0);
        let new_b = f.add_param(u32_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let (ms, ml) = f.push_extra(&[a.0, b.0]);
        let agg = f.append_inst(
            bb0,
            InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, ms, ml),
            pair32_ty,
            ValueFact::Unknown,
        );
        let upd = f.append_inst(
            bb0,
            InstRec::new(Opcode::UpdateField, AliasDomain::NONE, 1, agg.0, new_b.0),
            pair32_ty,
            ValueFact::Unknown,
        );
        let f0 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 0, upd.0, 0),
            u32_ty,
            ValueFact::Unknown,
        );
        let f1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 1, upd.0, 0),
            u32_ty,
            ValueFact::Unknown,
        );
        let f0_64 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                f0.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let f1_64 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                f1.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let c32 = f.add_const(ConstData::Scalar(32));
        let v32 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c32.0, 0, 0),
            u64_ty,
            ValueFact::Const(32),
        );
        let hi = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Shl),
                f1_64.0,
                v32.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let res = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::BitOr),
                f0_64.0,
                hi.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));

        let lir = lower_sir_to_lir(SirFunction::new(f)).expect("compact pair32 must lower & seal");
        let lowered = lower_to_x86_64(&lir);
        let (got, _) =
            eval_machine(&lowered.mfunc, &[0x1122_3344, 0x9999_9999, 0x5566_7788]).unwrap();
        assert_eq!(got, (0x5566_7788u64 << 32) | 0x1122_3344u64);
    }

    // (d) 3-field MakeAggregate `{ u32 @ 0, u32 @ 4, u64 @ 8 }` (16B)
    {
        let (mut types, _unit, _bool, _u8, u32_ty, u64_ty, _u128, _f64, _ptr) = make_base_types();
        let triple_ty = types.intern(
            TypeShape::Adt {
                name: "Triple16".into(),
            },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        types.aggregates.insert(
            triple_ty,
            AggregateLayout {
                fields: vec![
                    FieldLayout {
                        offset: 0,
                        ty: u32_ty,
                    },
                    FieldLayout {
                        offset: 4,
                        ty: u32_ty,
                    },
                    FieldLayout {
                        offset: 8,
                        ty: u64_ty,
                    },
                ],
                variants: vec![],
            },
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("triple_agg", abi, u64_ty, types);
        let x = f.add_param(u32_ty, ValueFact::Unknown, 0);
        let y = f.add_param(u32_ty, ValueFact::Unknown, 0);
        let z = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let (ms, ml) = f.push_extra(&[x.0, y.0, z.0]);
        let agg = f.append_inst(
            bb0,
            InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, ms, ml),
            triple_ty,
            ValueFact::Unknown,
        );
        let fx = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 0, agg.0, 0),
            u32_ty,
            ValueFact::Unknown,
        );
        let fy = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 1, agg.0, 0),
            u32_ty,
            ValueFact::Unknown,
        );
        let fz = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 2, agg.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let fx64 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                fx.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let fy64 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                fy.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let s1 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                fx64.0,
                fy64.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let s2 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                s1.0,
                fz.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(s2));

        let lir = lower_sir_to_lir(SirFunction::new(f)).expect("3-field agg must lower & seal");
        let lowered = lower_to_x86_64(&lir);
        let (got, _) = eval_machine(&lowered.mfunc, &[10, 20, 3000]).unwrap();
        assert_eq!(got, 3030);
    }

    // (e) Field on TypeShape::Simd (`u64x2` lane 1 extraction)
    {
        let (mut types, _unit, _bool, _u8, _u32, u64_ty, _u128, _f64, _ptr) = make_base_types();
        let u64x2_ty = types.intern(
            TypeShape::Simd {
                lanes: 2,
                element: u64_ty,
                nominal: None,
            },
            Some(SizeAlign {
                size: 16,
                align: 16,
            }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Vector { bytes: 16 }],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("simd_field_lane1", abi, u64_ty, types);
        let v = f.add_param(u64x2_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let lane1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Field, AliasDomain::NONE, 1, v.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(lane1));

        let lir = lower_sir_to_lir(SirFunction::new(f)).expect("Field on Simd must lower & seal");
        let ir_res = eval_function(
            &lir,
            &[EvalValue::from_vec_bytes(
                &[0x11u64.to_le_bytes(), 0x2233_4455_6677_8899u64.to_le_bytes()].concat(),
            )
            .unwrap()],
            &empty,
        )
        .unwrap()
        .value
        .as_u64()
        .unwrap();
        assert_eq!(ir_res, 0x2233_4455_6677_8899);
        let _lowered = lower_to_x86_64(&lir);
    }
}

#[test]
fn test_stage3_l46_fallible_heap_alloc_3arg_free_and_heap_opt_soundness() {
    let (types, unit_ty, bool_ty, _u8, _u32, u64_ty, _u128, _f64, ptr_ty) = make_base_types();
    let abi_0 = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // (a) Fallible HeapAlloc: null check MUST survive optimize_function & lower_sir_to_lir,
    //     and 3-arg HeapFree([ptr, 32, 16]) must lower to 3-arg __rust_dealloc(ptr, 32, 16).
    {
        let mut f = Function::new("fallible_alloc_check", abi_0.clone(), u64_ty, types.clone());
        let bb0 = f.new_block();
        let bb_null = f.new_block();
        let bb_ok = f.new_block();

        let c32 = f.add_const(ConstData::Scalar(32));
        let c16 = f.add_const(ConstData::Scalar(16));
        let c0 = f.add_const(ConstData::Scalar(0));
        let c777 = f.add_const(ConstData::Scalar(777));
        let c1 = f.add_const(ConstData::Scalar(1));

        let v32 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c32.0, 0, 0), u64_ty, ValueFact::Const(32));
        let v16 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0), u64_ty, ValueFact::Const(16));
        let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
        let ptr = f.append_inst(
            bb0,
            InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(1), 0, v32.0, v16.0),
            ptr_ty,
            ValueFact::Unknown,
        );
        let ptr_int = f.append_inst(
            bb0,
            InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), ptr.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let is_null = f.append_inst(
            bb0,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), ptr_int.0, v0.0),
            bool_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: is_null,
            then_target: JumpTarget { block: bb_null, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_ok, args: RangeU32::EMPTY },
        };

        let v777 = f.append_inst(bb_null, InstRec::new(Opcode::Const, AliasDomain::NONE, c777.0, 0, 0), u64_ty, ValueFact::Const(777));
        f.blocks[bb_null.index()].term = Terminator::Return(Some(v777));

        let (fs, fl) = f.push_extra(&[ptr.0, v32.0, v16.0]);
        f.append_inst(bb_ok, InstRec::new(Opcode::HeapFree, AliasDomain::unique(1), 0, fs, fl), unit_ty, ValueFact::Unknown);
        let v1 = f.append_inst(bb_ok, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
        f.blocks[bb_ok.index()].term = Terminator::Return(Some(v1));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("fallible alloc must seal");

        // Null branch (returning 777) MUST NOT be folded away!
        let has_branch = lir
            .blocks
            .iter()
            .any(|b| matches!(b.term, Terminator::Branch { .. }));
        assert!(has_branch, "L46: null-check branch on HeapAlloc must NOT be folded away");

        // Must call __rust_alloc(32, 16) and 3-arg __rust_dealloc(ptr, 32, 16)
        let mut saw_alloc = false;
        let mut saw_dealloc_3 = false;
        for blk in &lir.blocks {
            for &v in &blk.insts {
                let r = lir.inst(v);
                if !r.is_dead() && r.op == Opcode::Call {
                    let sym = &lir.callees[r.aux as usize].symbol;
                    if sym == "__rust_alloc" && r.b == 2 {
                        saw_alloc = true;
                    }
                    if sym == "__rust_dealloc" && r.b == 3 {
                        saw_dealloc_3 = true;
                    }
                }
            }
        }
        assert!(saw_alloc, "expected Call(__rust_alloc) with 2 args");
        assert!(saw_dealloc_3, "expected Call(__rust_dealloc) with 3 args [ptr, size, align]");
    }

    // (b) Perceus: reject 8B vs 64B align mismatch AND reject dirty reuse for alloc_zeroed (aux=1)
    for (label, free_align, alloc_align, alloc_zeroed) in [
        ("align_mismatch_8_vs_64", 8u64, 64u64, 0u32),
        ("alloc_zeroed_cannot_reuse_dirty", 16u64, 16u64, 1u32),
    ] {
        let mut f = Function::new(label, abi_0.clone(), ptr_ty, types.clone());
        let bb0 = f.new_block();
        let c64 = f.add_const(ConstData::Scalar(64));
        let cfal = f.add_const(ConstData::Scalar(u128::from(free_align)));
        let caal = f.add_const(ConstData::Scalar(u128::from(alloc_align)));
        let v64 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0), u64_ty, ValueFact::Const(64));
        let vfal = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cfal.0, 0, 0), u64_ty, ValueFact::Const(free_align));
        let vaal = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, caal.0, 0, 0), u64_ty, ValueFact::Const(alloc_align));
        let p1 = f.append_inst(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(1), 0, v64.0, vfal.0), ptr_ty, ValueFact::Unknown);
        let (fs, fl) = f.push_extra(&[p1.0, v64.0, vfal.0]);
        f.append_inst(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::unique(1), 0, fs, fl), unit_ty, ValueFact::Unknown);
        let p2 = f.append_inst(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(2), alloc_zeroed, v64.0, vaal.0), ptr_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(p2));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("perceus rejection must seal");
        let expected_second = if alloc_zeroed == 1 {
            "__rust_alloc_zeroed"
        } else {
            "__rust_alloc"
        };
        let second_calls = lir
            .insts()
            .iter()
            .filter(|r| {
                !r.is_dead()
                    && r.op == Opcode::Call
                    && lir.callees[r.aux as usize].symbol == expected_second
            })
            .count();
        assert!(
            second_calls >= 1,
            "L46 ({label}): Perceus must NOT reuse p1; expected {expected_second} call to survive"
        );
    }

    // (c) heap2stack soundness: derived FieldAddr(p, 8) escaping into external call must NOT be elided
    {
        let mut f = Function::new("heap2stack_derived_escape", abi_0, u64_ty, types);
        let bb0 = f.new_block();
        let c32 = f.add_const(ConstData::Scalar(32));
        let c8 = f.add_const(ConstData::Scalar(8));
        let v32 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c32.0, 0, 0), u64_ty, ValueFact::Const(32));
        let v8 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0), u64_ty, ValueFact::Const(8));
        let p = f.append_inst(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(3), 0, v32.0, v8.0), ptr_ty, ValueFact::Unknown);
        let derived = f.append_inst(bb0, InstRec::new(Opcode::FieldAddr, AliasDomain::unique(3), 8, p.0, 0), ptr_ty, ValueFact::Unknown);
        let cid = f.add_callee(CalleeDecl {
            symbol: "external_escape_sink".to_owned(),
            abi: FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (cs, cl) = f.push_extra(&[derived.0]);
        let ret = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, cs, cl), u64_ty, ValueFact::Unknown);
        let (fs, fl) = f.push_extra(&[p.0, v32.0, v8.0]);
        f.append_inst(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::unique(3), 0, fs, fl), unit_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(ret));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("derived escape must seal");
        let has_alloc = lir.insts().iter().any(|r| {
            !r.is_dead() && r.op == Opcode::Call && lir.callees[r.aux as usize].symbol == "__rust_alloc"
        });
        assert!(
            has_alloc,
            "heap2stack must NOT promote HeapAlloc to stack when derived FieldAddr escapes"
        );
    }
}

#[test]
fn test_stage3_legalize_i128_and_post_lir_cleanup_dead_half_and_identities() {
    let (types, _unit, _bool, _u8, _u32, u64_ty, u128_ty, _f64, _ptr) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // (((a as u128) | ((b as u128) << 64)) >> 64) as u64 == b
    let mut f = Function::new("u128_pack_extract_hi", abi, u64_ty, types);
    let a = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let a128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), a.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let b128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), b.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let c64 = f.add_const(ConstData::Scalar(64));
    let v64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let b_hi = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shl), b128.0, v64.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let combined = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitOr), a128.0, b_hi.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let shifted = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), combined.0, v64.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let out = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), shifted.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(out));

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("u128 legalize + post_lir must seal");
    let live_ops: usize = lir
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|&&v| {
            let r = lir.inst(v);
            !r.is_dead() && !matches!(r.op, Opcode::Param | Opcode::Const | Opcode::Copy)
        })
        .count();
    assert_eq!(
        live_ops, 0,
        "post_lir::lir_cleanup must fold dead half-words and (0 | b) / (x | 0) identities completely, remaining live_ops={live_ops}"
    );

    let lowered = lower_to_x86_64(&lir);
    let empty = HashMap::default();
    for (av, bv) in [(0u64, 0u64), (0xdead_beef, 0xcafe_babe_1234_5678), (u64::MAX, 42)] {
        let ir_res = eval_function(&lir, &[EvalValue::Scalar(av), EvalValue::Scalar(bv)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (mach_res, _) = eval_machine(&lowered.mfunc, &[av, bv]).unwrap();
        assert_eq!(ir_res, bv);
        assert_eq!(mach_res, bv);
    }
}
