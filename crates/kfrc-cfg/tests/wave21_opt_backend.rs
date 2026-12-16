//! Wave 21 regression, codegen, and differential soundness tests:
//! - `x64_avx512_lane_ops`: 512-bit `ZeroExt128To256`, `Broadcast128` (256 & 512), `Extract128`
//!   (IR verify + `eval_function` + x64 `select_instructions` + `eval_machine` + EVEX/VEX encode)
//! - `inline_fixed_copy_wide`: 128B stack copy via AVX2 YMM / AVX-512F ZMM moves (no `memcpy` call)
//! - `sret_multi_arm` & `variant_trim_sret`: multi-arm `sret` elision into `caller_sret` +
//!   trimming 96B `Result<(), LargeErr>` `Ok(())` copy right after `sret` call
//! - `ra_rsp_frame_relax`: zero-spill leaf RSP-relative fixed frame freeing `%rbp`
//! - `x64_float_u64_nonneg` & `x64_fdiv_pow2_fmul`: known `<= i64::MAX` `u64 -> f64` single
//!   signed convert + IEEE-754 exact normal power-of-2 `fdiv -> fmul` across edge cases
//! - `sem_mulhi_lt`: Lemire `mulhi_u(x, i + 1) < len` bounds check elimination (and signed guard)

mod common;
#[allow(unused_imports)]
use common::*;

use kfrc_body::fx_hash::HashMap as FxHashMap;
use kfrc_body::{
    AggregateLayout, CastKind, EnumLayout, FieldLayout, Mutability, Simd128Op, TagEncoding,
};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, JumpTarget, RangeU32, StackSlotDecl, ValueId, decode_binop,
    encode_cast, encode_simd_op as encode_simd,
};
use kfrc_cfg_ir::{LirFunction, TargetFeatureSet};
use kfrc_cfg_opt::forward::{NoCallees, fused_forward_reduce};
use kfrc_cfg_opt::loops::optimize_loops_and_heap_with_callees;
use kfrc_cfg_opt::memcpyopt::run_memcpyopt;
use kfrc_cfg_x64::codegen::encode::encode_x86_64;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::MInst;
use kfrc_cfg_x64::regalloc::allocate_registers;

fn direct_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
    FunctionAbi {
        args: vec![PassMode::Direct; n_args],
        ret: if has_ret {
            PassMode::Direct
        } else {
            PassMode::Ignore
        },
        c_variadic: false,
    }
}

#[test]
fn wave21_avx512_lane_ops_ir_x64_eval_and_encode() {
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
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

    // Self-contained function: builds a 128-bit vector from `(lo, hi)` via a stack slot,
    // exercises:
    //  1) 512-bit ZeroExt128To256 -> Extract128(0) (== input) & Extract128(2) (== 0)
    //  2) 512-bit Broadcast128 -> Extract128(1) & Extract128(3) (== input)
    //  3) 256-bit Broadcast128 -> Extract128(1) (== input)
    // Combines extracted lanes into a scalar checksum verified by both `eval_function` and `eval_machine`!
    let mut f = Function::new("avx512_lane_ops", direct_abi(2, true), u64_ty, types);
    f.target_features = TargetFeatureSet::baseline().with_known_bits(
        TargetFeatureSet::AVX | TargetFeatureSet::AVX2 | TargetFeatureSet::AVX512F,
    );
    let lo_arg = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let hi_arg = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f.new_block();

    let s_in = f.add_slot(StackSlotDecl {
        ty: v128_ty,
        size: 16,
        align: 16,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s_out = f.add_slot(StackSlotDecl {
        ty: v128_ty,
        size: 16,
        align: 16,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let p_in = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_in.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let p_out = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_out.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_in.0, lo_arg.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 8, p_in.0, hi_arg.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let x = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p_in.0, 0),
        v128_ty,
        ValueFact::Unknown,
    );
    let z512 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::ZeroExt128To256),
            x.0,
            0,
        ),
        v512_ty,
        ValueFact::Unknown,
    );
    let z_l0 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Extract128(0)),
            z512.0,
            0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let z_l2 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Extract128(2)),
            z512.0,
            0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let b512 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Broadcast128),
            x.0,
            0,
        ),
        v512_ty,
        ValueFact::Unknown,
    );
    let b512_l1 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Extract128(1)),
            b512.0,
            0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let b512_l3 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Extract128(3)),
            b512.0,
            0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let b256 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Broadcast128),
            x.0,
            0,
        ),
        v256_ty,
        ValueFact::Unknown,
    );
    let b256_l1 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Extract128(1)),
            b256.0,
            0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    // Combine all 5 lanes via Add64 (z_l2 must contribute 0; the other 4 each contribute (lo, hi))
    let s1 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Add64),
            z_l0.0,
            z_l2.0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let s2 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Add64),
            b512_l1.0,
            b512_l3.0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let s3 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Add64),
            s1.0,
            s2.0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    let total_v = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Add64),
            s3.0,
            b256_l1.0,
        ),
        v128_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(1), 0, p_out.0, total_v.0),
        v128_ty,
        ValueFact::Unknown,
    );
    let r_lo = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, p_out.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let r_hi = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 8, p_out.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let res = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::BitXor, false, r_lo.0, r_hi.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(res));
    f.analyze_cfg_and_escapes();

    let lir = LirFunction::try_seal(f).expect("512-bit lane ops must pass L-IR verifier");
    let mut mfunc = select_instructions(&lir);
    let has_512_bcast = mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i,
            MInst::SimdWideXmm {
                op: Simd128Op::Broadcast128,
                is_512: true,
                ..
            }
        )
    });
    let has_512_ext = mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i,
            MInst::SimdWideXmm {
                op: Simd128Op::Extract128(3),
                is_512: true,
                ..
            }
        )
    });
    assert!(has_512_bcast, "expected 512-bit Broadcast128 SimdWideXmm");
    assert!(has_512_ext, "expected 512-bit Extract128 SimdWideXmm");

    allocate_registers(&mut mfunc);
    let encoded = encode_x86_64(&mfunc);
    assert!(
        encoded.bytes.windows(5).any(|w| w[0] == 0x62 && w[4] == 0x43),
        "expected EVEX VSHUFI64X2 (0x62 ... 0x43) in encoded bytes"
    );
    assert!(
        encoded.bytes.windows(5).any(|w| w[0] == 0x62 && w[4] == 0x39),
        "expected EVEX VEXTRACTI32X4 (0x62 ... 0x39) in encoded bytes"
    );

    let lo = 0x0123_4567_89ab_cdefu64;
    let hi = 0xfedc_ba98_7654_3210u64;
    let expected = lo.wrapping_mul(4) ^ hi.wrapping_mul(4);
    let ir_out = eval_function(
        &lir,
        &[EvalValue::Scalar(lo), EvalValue::Scalar(hi)],
        &FxHashMap::default(),
    )
    .unwrap();
    assert_eq!(ir_out.value, EvalValue::Scalar(expected));
    let (x64_out, _) = eval_machine(&mfunc, &[lo, hi]).unwrap();
    assert_eq!(x64_out, expected);
}

#[test]
fn wave21_inline_fixed_copy_wide_128b_avx2_and_avx512() {
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let arr128_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 16,
        },
        Some(SizeAlign {
            size: 128,
            align: 16,
        }),
    );

    // A partial recent store should split only the overlapping part of a
    // long copy, even when it is not in the first source cache line.
    for offset in [0u32, 56, 64, 120, 192, 248] {
        let mut f = Function::new("copy_after_store", direct_abi(3, false), u64_ty, types.clone());
        f.target_features = TargetFeatureSet::baseline().with_known_bits(
            TargetFeatureSet::AVX | TargetFeatureSet::AVX2 | TargetFeatureSet::AVX512F,
        );
        let [src, dst] = [(); 2].map(|_| f.add_param(ptr_u8, ValueFact::NonNull, 256));
        let value = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let b = f.new_block();
        let c = f.add_const(ConstData::Scalar(256));
        let n = f.append_inst(
            b, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            u64_ty, ValueFact::Const(256),
        );
        f.append_inst(
            b, InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, offset, src.0, value.0),
            u64_ty, ValueFact::Unknown,
        );
        let (a, len) = f.push_extra(&[dst.0, src.0, n.0]);
        f.append_inst(
            b, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, a, len),
            u64_ty, ValueFact::Unknown,
        );
        f.set_term(b, Terminator::Return(None));
        f.analyze_cfg_and_uses();
        let m = select_instructions(&LirFunction::try_seal(f).unwrap());
        let mut wide = 0;
        let mut covered = 0;
        for inst in &m.blocks[0].insts {
            let (mem, bytes) = match inst {
                MInst::LoadVecWide { mem, is_512, .. } => {
                    wide += usize::from(*is_512);
                    (mem, if *is_512 { 64 } else { 32 })
                }
                MInst::LoadXmm128 { mem, .. } => (mem, 16),
                MInst::Load { mem, bytes, .. } => (mem, u32::from(*bytes)),
                _ => continue,
            };
            assert_eq!(mem.disp as u32, covered);
            assert!(bytes <= 8 || covered >= offset + 8 || covered + bytes <= offset);
            covered += bytes;
        }
        assert_eq!((covered, wide), (256, 3), "offset {offset}");
    }

    for (name, feat_bits, expect_512) in [
        (
            "copy_128_avx2",
            TargetFeatureSet::AVX | TargetFeatureSet::AVX2,
            false,
        ),
        (
            "copy_128_avx512",
            TargetFeatureSet::AVX | TargetFeatureSet::AVX2 | TargetFeatureSet::AVX512F,
            true,
        ),
    ] {
        let mut f = Function::new(name, direct_abi(1, true), u64_ty, types.clone());
        f.target_features = TargetFeatureSet::baseline().with_known_bits(feat_bits);
        let seed = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let s_src = f.add_slot(StackSlotDecl {
            ty: arr128_ty,
            size: 128,
            align: 16,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_mid = f.add_slot(StackSlotDecl {
            ty: arr128_ty,
            size: 128,
            align: 16,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let s_dst = f.add_slot(StackSlotDecl {
            ty: arr128_ty,
            size: 128,
            align: 16,
            alias: AliasDomain::local(2),
            is_indirect_ret: false,
        });
        let src = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_src.0, 0, 0),
            ptr_u8,
            ValueFact::NonNull,
        );
        let mid = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_mid.0, 0, 0),
            ptr_u8,
            ValueFact::NonNull,
        );
        let dst = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(2), s_dst.0, 0, 0),
            ptr_u8,
            ValueFact::NonNull,
        );
        for off in [0u32, 32, 64, 96, 120] {
            let ck = f.add_const(ConstData::Scalar(u128::from(off) + 1));
            let kv = f.append_inst(
                bb0,
                InstRec::new(Opcode::Const, AliasDomain::NONE, ck.0, 0, 0),
                u64_ty,
                ValueFact::Const(u64::from(off) + 1),
            );
            let w = f.append_inst(
                bb0,
                InstRec::binop(BinaryOp::Add, false, seed.0, kv.0),
                u64_ty,
                ValueFact::Unknown,
            );
            f.append_inst(
                bb0,
                InstRec::new(Opcode::Store, AliasDomain::local(0), off, src.0, w.0),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        let c128 = f.add_const(ConstData::Scalar(128));
        let len_v = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c128.0, 0, 0),
            u64_ty,
            ValueFact::Const(128),
        );
        // Copy 1: narrow-written `s_src` -> `s_mid` (scalar STLF-safe), then
        // Copy 2: the first cache line of `s_mid` is outside the recent
        // store window. Keep the wide YMM/ZMM path for this long transfer.
        let (es1, el1) = f.push_extra(&[mid.0, src.0, len_v.0]);
        f.append_inst(
            bb0,
            InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es1, el1),
            u64_ty,
            ValueFact::Unknown,
        );
        let (es2, el2) = f.push_extra(&[dst.0, mid.0, len_v.0]);
        f.append_inst(
            bb0,
            InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es2, el2),
            u64_ty,
            ValueFact::Unknown,
        );
        let mut acc = f.append_inst(
            bb0,
            InstRec::new(Opcode::Load, AliasDomain::local(2), 0, dst.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        for off in [32u32, 64, 96, 120] {
            let lv = f.append_inst(
                bb0,
                InstRec::new(Opcode::Load, AliasDomain::local(2), off, dst.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            acc = f.append_inst(
                bb0,
                InstRec::binop(BinaryOp::Add, false, acc.0, lv.0),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        f.blocks[bb0.index()].term = Terminator::Return(Some(acc));
        f.analyze_cfg_and_escapes();

        if !expect_512 {
            // Same two private 128-byte copies on SSE2: only the hot loop
            // should pay for expansion. Check the narrow-store path too.
            for (depth, cold_hint, extra_copies, expected_calls) in [
                (0, false, 0, 2),
                (1, true, 0, 2),
                (1, false, 0, 0),
                (1, false, 2, 1), // The fourth copy exceeds the per-function budget.
            ] {
                let mut baseline = f.clone();
                baseline.target_features = TargetFeatureSet::baseline();
                for _ in 0..extra_copies {
                    baseline.append_inst(
                        bb0,
                        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es2, el2),
                        u64_ty,
                        ValueFact::Unknown,
                    );
                }
                baseline.analyze_cfg_and_uses();
                baseline.blocks[bb0.index()].loop_depth = depth;
                baseline.blocks[bb0.index()].cold_path_hint = cold_hint;
                let lir = LirFunction::try_seal(baseline).unwrap();
                let mut m = select_instructions(&lir);
                let calls = m.blocks.iter().flat_map(|b| &b.insts)
                    .filter(|i| matches!(i, MInst::CallDirect { symbol, .. } if symbol == "memcpy"))
                    .count();
                assert_eq!(calls, expected_calls, "depth={depth} cold={cold_hint}");
                if calls == 0 {
                    allocate_registers(&mut m);
                    assert_eq!(eval_machine(&m, &[1000]).unwrap().0, 5 * 1001 + 32 + 64 + 96 + 120);
                }
            }
        }

        let lir = LirFunction::try_seal(f).unwrap();
        let mut mfunc = select_instructions(&lir);
        let has_memcpy_call = mfunc
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, MInst::CallDirect { symbol, .. } if symbol == "memcpy"));
        let has_wide = mfunc
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, MInst::LoadVecWide { is_512, .. } if *is_512 == expect_512));
        assert!(!has_memcpy_call, "{name}: 128B copy should be inlined");
        assert!(has_wide, "{name}: expected LoadVecWide(is_512={expect_512})");

        allocate_registers(&mut mfunc);
        let ir_ret = eval_function(
            &lir,
            &[EvalValue::Scalar(1000)],
            &FxHashMap::default(),
        )
        .unwrap();
        let (x_ret, _) = eval_machine(&mfunc, &[1000]).unwrap();
        assert_eq!(EvalValue::Scalar(x_ret), ir_ret.value);
    }
}

#[test]
fn wave21_sret_multi_arm_and_variant_trim_sret() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let err_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 11,
        },
        Some(SizeAlign { size: 88, align: 8 }),
    );
    let res_ty = types.intern(
        TypeShape::Adt {
            name: "Result<(), [u64; 11]>".into(),
        },
        Some(SizeAlign { size: 96, align: 8 }),
    );
    types.enums.insert(
        res_ty,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: u64_ty,
                offset: 0,
            }),
            encoding: TagEncoding::Direct {
                discriminants: vec![0, 1],
            },
        },
    );
    types.aggregates.insert(
        res_ty,
        AggregateLayout {
            fields: Vec::new(),
            variants: vec![
                vec![FieldLayout {
                    ty: unit_ty,
                    offset: 8,
                }],
                vec![FieldLayout {
                    ty: err_ty,
                    offset: 8,
                }],
            ],
        },
    );
    let sret_ty = types.intern(
        TypeShape::PlaceAddress { pointee: res_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // Part A: 3-arm switch where each arm calls an `sret` callee into its own local 96B tmp slot
    // and copies `tmp_k -> caller_sret`. `sret_multi_arm` must eliminate ALL 3 CopyBytes!
    let mut f = Function::new(
        "sret_multi_arm_fn",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        sret_ty,
        types.clone(),
    );
    let caller_sret = f.add_param(sret_ty, ValueFact::NonNull, 96);
    let disc = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f.new_block();
    let arm0 = f.new_block();
    let arm1 = f.new_block();
    let arm2 = f.new_block();
    let c96 = f.add_const(ConstData::Scalar(96));
    let len96 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c96.0, 0, 0),
        u64_ty,
        ValueFact::Const(96),
    );
    f.blocks[bb0.index()].term = Terminator::Switch {
        discriminant: disc,
        cases: vec![
            (
                0,
                JumpTarget {
                    block: arm0,
                    args: RangeU32::EMPTY,
                },
            ),
            (
                1,
                JumpTarget {
                    block: arm1,
                    args: RangeU32::EMPTY,
                },
            ),
        ],
        otherwise: JumpTarget {
            block: arm2,
            args: RangeU32::EMPTY,
        },
    };
    let callee_abi = FunctionAbi {
        args: vec![PassMode::Indirect],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    for (idx, arm) in [arm0, arm1, arm2].into_iter().enumerate() {
        let sid = f.add_slot(StackSlotDecl {
            ty: res_ty,
            size: 96,
            align: 8,
            alias: AliasDomain::local(idx as u32),
            is_indirect_ret: false,
        });
        let sa = f.append_inst(
            arm,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(idx as u32), sid.0, 0, 0),
            sret_ty,
            ValueFact::NonNull,
        );
        let cid = f.add_callee(CalleeDecl {
            symbol: format!("make_res_{idx}"),
            calling_conv: CallingConv::SysV,
            abi: callee_abi.clone(),
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[sa.0]);
        f.append_inst(
            arm,
            InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
            sret_ty,
            ValueFact::NonNull,
        );
        let (ces, cel) = f.push_extra(&[caller_sret.0, sa.0, len96.0]);
        f.append_inst(
            arm,
            InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, ces, cel),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[arm.index()].term = Terminator::Return(Some(caller_sret));
    }
    f.analyze_cfg_and_escapes();
    run_memcpyopt(&mut f);
    let live_copies = f
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter().copied())
        .filter(|&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::CopyBytes)
        .count();
    assert_eq!(
        live_copies, 0,
        "sret_multi_arm must elide CopyBytes on all 3 arms, found {live_copies} left"
    );

    // Part B: `variant_trim_sret`: 96B `Result<(), [u64; 11]>` written by `sret` Call into `tmp`,
    // tag checked `== 0`, then `CopyBytes(caller_sret, tmp, 96)` in the `Ok` arm -> trimmed to 8B!
    let mut g = Function::new(
        "variant_trim_sret_fn",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        sret_ty,
        types,
    );
    let g_sret = g.add_param(sret_ty, ValueFact::NonNull, 96);
    let g0 = g.new_block();
    let g_ok = g.new_block();
    let g_err = g.new_block();
    let g_tmp = g.add_slot(StackSlotDecl {
        ty: res_ty,
        size: 96,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let g_tmp_addr = g.append_inst(
        g0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), g_tmp.0, 0, 0),
        sret_ty,
        ValueFact::NonNull,
    );
    let g_cid = g.add_callee(CalleeDecl {
        symbol: "parse_item".into(),
        calling_conv: CallingConv::SysV,
        abi: callee_abi,
        atomic_kind: None,
    });
    let (ges, gel) = g.push_extra(&[g_tmp_addr.0]);
    g.append_inst(
        g0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, g_cid.0, ges, gel),
        sret_ty,
        ValueFact::NonNull,
    );
    let tag_v = g.append_inst(
        g0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, g_tmp_addr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0 = g.add_const(ConstData::Scalar(0));
    let zero_v = g.append_inst(
        g0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let is_ok = g.append_inst(
        g0,
        InstRec::binop(BinaryOp::Eq, false, tag_v.0, zero_v.0),
        bool_ty,
        ValueFact::Unknown,
    );
    g.blocks[g0.index()].term = Terminator::Branch {
        cond: is_ok,
        then_target: JumpTarget {
            block: g_ok,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: g_err,
            args: RangeU32::EMPTY,
        },
    };
    let gc96 = g.add_const(ConstData::Scalar(96));
    let glen96 = g.append_inst(
        g_ok,
        InstRec::new(Opcode::Const, AliasDomain::NONE, gc96.0, 0, 0),
        u64_ty,
        ValueFact::Const(96),
    );
    let (okes, okel) = g.push_extra(&[g_sret.0, g_tmp_addr.0, glen96.0]);
    g.append_inst(
        g_ok,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, okes, okel),
        u64_ty,
        ValueFact::Unknown,
    );
    g.blocks[g_ok.index()].term = Terminator::Return(Some(g_sret));
    let gc96_e = g.add_const(ConstData::Scalar(96));
    let glen96_e = g.append_inst(
        g_err,
        InstRec::new(Opcode::Const, AliasDomain::NONE, gc96_e.0, 0, 0),
        u64_ty,
        ValueFact::Const(96),
    );
    let (eres, erel) = g.push_extra(&[g_sret.0, g_tmp_addr.0, glen96_e.0]);
    g.append_inst(
        g_err,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, eres, erel),
        u64_ty,
        ValueFact::Unknown,
    );
    g.blocks[g_err.index()].term = Terminator::Return(Some(g_sret));
    g.analyze_cfg_and_escapes();
    run_memcpyopt(&mut g);
    let ok_copy_len = g.blocks[g_ok.index()].insts.iter().copied().find_map(|v| {
        let r = g.inst(v);
        if r.is_dead() || r.op != Opcode::CopyBytes {
            return None;
        }
        let args = g.extra_slice(r.a, r.b);
        let lr = g.inst(ValueId(args[2]));
        if lr.op == Opcode::Const
            && let ConstData::Scalar(c) = g.consts[lr.aux as usize]
        {
            return Some(c as u64 * u64::from(r.aux.max(1)));
        }
        None
    });
    assert!(
        ok_copy_len.is_none_or(|n| n <= 8),
        "variant_trim_sret must trim 96B Ok(()) copy after sret call to <= 8B, got {ok_copy_len:?}"
    );
}

#[test]
fn wave21_ra_rsp_frame_relax_leaf_zero_spill() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    // `ra_rsp_frame_relax`: leaf function with 6 stack-slot memory accesses, 0 spills,
    // and 64B local frame uses RSP frame (`rbp_as_gpr == true`)!
    let arr8_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 8,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut g = Function::new("rsp_frame_6refs", direct_abi(1, true), u64_ty, types);
    let x = g.add_param(u64_ty, ValueFact::Unknown, 8);
    let g0 = g.new_block();
    let s0 = g.add_slot(StackSlotDecl {
        ty: arr8_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let sp = g.append_inst(
        g0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_u64,
        ValueFact::NonNull,
    );
    for off in [0u32, 8, 16] {
        g.append_inst(
            g0,
            InstRec::new(Opcode::Store, AliasDomain::local(0), off, sp.0, x.0),
            u64_ty,
            ValueFact::Unknown,
        );
    }
    let mut acc = x;
    for off in [0u32, 8, 16] {
        let lv = g.append_inst(
            g0,
            InstRec::new(Opcode::Load, AliasDomain::local(0), off, sp.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        acc = g.append_inst(
            g0,
            InstRec::binop(BinaryOp::Add, false, acc.0, lv.0),
            u64_ty,
            ValueFact::Unknown,
        );
    }
    g.blocks[g0.index()].term = Terminator::Return(Some(acc));
    g.analyze_cfg_and_escapes();
    let g_lir = LirFunction::try_seal(g).unwrap();
    let mut g_mfunc = select_instructions(&g_lir);
    allocate_registers(&mut g_mfunc);
    assert!(
        g_mfunc.rbp_as_gpr,
        "ra_rsp_frame_relax: 6 stack refs in <=96B leaf frame should use RSP frame (rbp_as_gpr)"
    );
    assert_eq!(eval_machine(&g_mfunc, &[10]).unwrap().0, 40);
}

#[test]
fn wave21_float_u64_nonneg_and_fdiv_pow2_fmul() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let f64_ty = types.intern(
        TypeShape::Float { bits: 64 },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let f32_ty = types.intern(
        TypeShape::Float { bits: 32 },
        Some(SizeAlign { size: 4, align: 4 }),
    );

    // Part A: `x64_float_u64_nonneg`
    for (max_bound, expect_signed) in [(i64::MAX as u64, true), (u64::MAX, false)] {
        let mut f = Function::new("u64_to_f64", direct_abi(1, true), f64_ty, types.clone());
        let x = f.add_param(
            u64_ty,
            ValueFact::UnsignedRange {
                min: 0,
                max: max_bound,
            },
            8,
        );
        let bb0 = f.new_block();
        let cvt = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToFloat),
                x.0,
                0,
            ),
            f64_ty,
            ValueFact::Unknown,
        );
        let bits_u64 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::Transmute),
                cvt.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.return_ty = u64_ty;
        f.blocks[bb0.index()].term = Terminator::Return(Some(bits_u64));
        f.analyze_cfg_and_escapes();
        let lir = LirFunction::try_seal(f).unwrap();
        let mut mfunc = select_instructions(&lir);
        let found = mfunc.blocks[0].insts.iter().find_map(|i| match i {
            MInst::IntToFloatXmm {
                src_signed,
                tmp_gpr,
                ..
            } => Some((*src_signed, tmp_gpr.is_some())),
            _ => None,
        });
        assert_eq!(found, Some((expect_signed, !expect_signed)));
        allocate_registers(&mut mfunc);
        for &inp in &[0u64, 1, 42, i64::MAX as u64] {
            let ir = eval_function(
                &lir,
                &[EvalValue::Scalar(inp)],
                &FxHashMap::default(),
            )
            .unwrap();
            let (x64, _) = eval_machine(&mfunc, &[inp]).unwrap();
            assert_eq!(EvalValue::Scalar(x64), ir.value);
        }
        if !expect_signed {
            let ir = eval_function(
                &lir,
                &[EvalValue::Scalar(u64::MAX)],
                &FxHashMap::default(),
            )
            .unwrap();
            let (x64, _) = eval_machine(&mfunc, &[u64::MAX]).unwrap();
            assert_eq!(EvalValue::Scalar(x64), ir.value);
        }
    }

    // Part B: `x64_fdiv_pow2_fmul` (f64 + f32, including edge cases)
    let f64_cases: &[(f64, bool)] = &[
        (2.0, true),
        (-8.0, true),
        (0.25, true),
        (f64::from_bits(1u64 << 52), true),      // 2^-1022 (smallest normal)
        (f64::from_bits(2045u64 << 52), true),   // 2^+1022
        (3.0, false),                            // non-pow2
        (0.0, false),                            // zero
        (f64::INFINITY, false),                  // inf
        (f64::from_bits(2046u64 << 52), false),  // 2^+1023 -> subnormal recip
    ];
    let f64_inputs: &[f64] = &[
        0.0,
        -0.0,
        1.0,
        -3.5,
        f64::MIN_POSITIVE,
        f64::from_bits(1), // smallest subnormal
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    for &(divisor, expect_mul) in f64_cases {
        let mut f = Function::new("fdiv64", direct_abi(1, true), u64_ty, types.clone());
        let x_bits = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let x = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::Transmute),
                x_bits.0,
                0,
            ),
            f64_ty,
            ValueFact::Unknown,
        );
        let cid = f.add_const(ConstData::Scalar(u128::from(divisor.to_bits())));
        let d = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            f64_ty,
            ValueFact::Const(divisor.to_bits()),
        );
        let q = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Div, false, x.0, d.0),
            f64_ty,
            ValueFact::Unknown,
        );
        let q_bits = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::Transmute),
                q.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(q_bits));
        f.analyze_cfg_and_escapes();

        let (opt_f, _) = fused_forward_reduce(f.clone(), None, &NoCallees, false);
        let has_mul = opt_f.blocks[0].insts.iter().any(|&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Mul
        });
        assert_eq!(
            has_mul, expect_mul,
            "f64 divisor={divisor:?} (bits={:#x}): expected mul={expect_mul}",
            divisor.to_bits()
        );
        let orig_lir = LirFunction::try_seal(f).unwrap();
        let mut orig_mf = select_instructions(&orig_lir);
        allocate_registers(&mut orig_mf);
        let opt_lir = LirFunction::try_seal(opt_f).unwrap();
        let mut opt_mf = select_instructions(&opt_lir);
        allocate_registers(&mut opt_mf);
        for &inp in f64_inputs {
            let (orig, _) = eval_machine(&orig_mf, &[inp.to_bits()]).unwrap();
            let (after, _) = eval_machine(&opt_mf, &[inp.to_bits()]).unwrap();
            if inp.is_nan() || (inp == 0.0 && divisor == 0.0) || (inp.is_infinite() && divisor.is_infinite()) {
                assert!(f64::from_bits(after).is_nan());
            } else {
                assert_eq!(
                    after, orig,
                    "bit mismatch for {inp:?} / {divisor:?}: orig={orig:#x} after={after:#x}"
                );
            }
        }
    }

    // f32 spot check
    for &(divisor, expect_mul) in &[
        (2.0f32, true),
        (-0.5f32, true),
        (f32::from_bits(1u32 << 23), true),
        (f32::from_bits(254u32 << 23), false),
        (5.0f32, false),
    ] {
        let mut f = Function::new("fdiv32", direct_abi(1, true), f32_ty, types.clone());
        let x = f.add_param(f32_ty, ValueFact::Unknown, 4);
        let bb0 = f.new_block();
        let cid = f.add_const(ConstData::Scalar(u128::from(divisor.to_bits())));
        let d = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            f32_ty,
            ValueFact::Const(u64::from(divisor.to_bits())),
        );
        let q = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Div, false, x.0, d.0),
            f32_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(q));
        f.analyze_cfg_and_escapes();
        let (opt_f, _) = fused_forward_reduce(f, None, &NoCallees, false);
        let has_mul = opt_f.blocks[0].insts.iter().any(|&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Mul
        });
        assert_eq!(has_mul, expect_mul, "f32 divisor={divisor:?}");
    }
}

#[test]
fn wave21_sem_mulhi_lt_eliminates_shuffle_bounds_check() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let i64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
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
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));

    for (x_ty, expect_eliminated) in [(u64_ty, true), (i64_ty, false)] {
        let mut f = Function::new("mulhi_bce", direct_abi(3, true), u64_ty, types.clone());
        let x = f.add_param(x_ty, ValueFact::Unknown, 8);
        let i = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let len = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let bb_in = f.new_block();
        let bb_out = f.new_block();
        let cond = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Lt, false, i.0, len.0),
            bool_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_in,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_out,
                args: RangeU32::EMPTY,
            },
        };
        let c1 = f.add_const(ConstData::Scalar(1));
        let one = f.append_inst(
            bb_in,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
            u64_ty,
            ValueFact::Const(1),
        );
        let bound = f.append_inst(
            bb_in,
            InstRec::binop(BinaryOp::Add, false, i.0, one.0),
            u64_ty,
            ValueFact::Unknown,
        );
        let zx = f.append_inst(
            bb_in,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                x.0,
                0,
            ),
            u128_ty,
            ValueFact::Unknown,
        );
        let zb = f.append_inst(
            bb_in,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                bound.0,
                0,
            ),
            u128_ty,
            ValueFact::Unknown,
        );
        let prod = f.append_inst(
            bb_in,
            InstRec::binop(BinaryOp::Mul, false, zx.0, zb.0),
            u128_ty,
            ValueFact::Unknown,
        );
        let c64 = f.add_const(ConstData::Scalar(64));
        let sh64 = f.append_inst(
            bb_in,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
            u64_ty,
            ValueFact::Const(64),
        );
        let hi128 = f.append_inst(
            bb_in,
            InstRec::binop(BinaryOp::Shr, false, prod.0, sh64.0),
            u128_ty,
            ValueFact::Unknown,
        );
        let j = f.append_inst(
            bb_in,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                hi128.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb_in,
            InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, j.0, len.0),
            unit_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_in.index()].term = Terminator::Return(Some(j));
        let c0 = f.add_const(ConstData::Scalar(0));
        let zero = f.append_inst(
            bb_out,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        f.blocks[bb_out.index()].term = Terminator::Return(Some(zero));
        f.analyze_cfg_and_escapes();

        optimize_loops_and_heap_with_callees(&mut f, &NoCallees);
        let has_bc = f.blocks[bb_in.index()]
            .insts
            .iter()
            .any(|&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::BoundsCheck);
        assert_eq!(
            !has_bc, expect_eliminated,
            "x_ty={x_ty:?}: expected BoundsCheck eliminated={expect_eliminated}"
        );
    }
}
