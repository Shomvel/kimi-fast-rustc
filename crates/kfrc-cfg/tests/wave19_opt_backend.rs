//! Wave 19 regression & soundness tests:
//! - `x64_u128_shrd` (`MInst::ShrdCl` dynamic u128/i128 right shift + dead-high-limb elision)
//! - `x64_u128_bt` & `x64_u64_bt` (`test $64; cmovne; bt; setb/jb` single-bit test)
//! - `ra_no_loop_movabs_remat` (keep hoisted 64-bit `movabs` constants in registers across loops)
//! - `ra_cold_inner_loop_freq` (demote bypassed div-preheader/pure-arithmetic rejection inner loops)
//! - `loop_exit_sink` (sink exit-only pure instruction chains out of hot loops)
//! - `sroa_subword_gate` & `sroa_copy_field_align` (no destructive shattering on unpromotable slots; field-aligned 5B/7B copies)
//! - `rodata_copy_xmm` (16B XMM `CopyBytes` from `.rodata` + per-block XMM CSE cleared across calls)

mod common;
#[allow(unused_imports)]
use common::*;

use kfrc_body::{AggregateLayout, CastKind, FieldLayout};
use kfrc_cfg_ir::ir::{encode_cast, JumpTarget, RangeU32, StackSlotDecl};
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_opt::forward::{promote_local_slots, ForwardStats, NoCallees};
use kfrc_cfg_opt::loops::optimize_loops_and_heap_with_callees;
use kfrc_cfg_x64::codegen::encode::encode_x86_64;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::{CondCode, MInst};
use kfrc_cfg_x64::regalloc::allocate_registers;

fn direct_abi(n_args: usize) -> FunctionAbi {
    FunctionAbi {
        args: vec![PassMode::Direct; n_args],
        ret: PassMode::Direct,
        c_variadic: false,
    }
}

fn build_u128_shift(op: BinaryOp, signed: bool, trunc_to_u64: bool) -> Function {
    let mut types = RecordedTypes::new();
    let ty128 = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W128,
            signed,
        },
        Some(SizeAlign { size: 16, align: 16 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Pair, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("u128_shr_test", abi, u64_ty, types);
    let x = f.add_param(ty128, ValueFact::Unknown, 16);
    let s = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f.new_block();
    let shr = f.append_inst(
        bb0,
        InstRec::binop(op, signed, x.0, s.0),
        ty128,
        ValueFact::Unknown,
    );
    let lo64 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            shr.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let rv = if trunc_to_u64 {
        lo64
    } else {
        // Fold both low and high 64-bit limbs into `rax` so `eval_machine` verifies all 128 bits.
        let c64 = f.add_const(ConstData::Scalar(64));
        let k64 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
            u64_ty,
            ValueFact::Const(64),
        );
        let shr_hi = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Shr, false, shr.0, k64.0),
            ty128,
            ValueFact::Unknown,
        );
        let hi64 = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                shr_hi.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let cmul = f.add_const(ConstData::Scalar(0x9e37_79b9_7f4a_7c15));
        let kmul = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cmul.0, 0, 0),
            u64_ty,
            ValueFact::Const(0x9e37_79b9_7f4a_7c15),
        );
        let hi_mix = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Mul, false, hi64.0, kmul.0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::BitXor, false, lo64.0, hi_mix.0),
            u64_ty,
            ValueFact::Unknown,
        )
    };
    f.set_term(bb0, Terminator::Return(Some(rv)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    kfrc_cfg_ir::verify::verify_function(&f).expect("valid IR");
    f
}

#[test]
fn dynamic_shift_across_both_words() {
    for (op, signed) in [(BinaryOp::Shl, false), (BinaryOp::Shr, false), (BinaryOp::Shr, true)] {
        let f = build_u128_shift(op, signed, false);
        let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
        allocate_registers(&mut mf);
        for x in [0, 1, 1 << 127, u128::MAX, 0xbd21_0436_5fed_7ac8_0246_8ace_1357_9bdf] {
            for n in 0..256 {
                let (got, _) = eval_machine(&mf, &[x as u64, (x >> 64) as u64, n]).unwrap();
                let expected = match op {
                    BinaryOp::Shl => x.wrapping_shl(n as u32),
                    _ if signed => (x as i128).wrapping_shr(n as u32) as u128,
                    _ => x.wrapping_shr(n as u32),
                };
                let mix = expected as u64 ^ ((expected >> 64) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                assert_eq!(got, mix, "{op:?} signed={signed}, x={x:x}, n={n}");
            }
        }
    }
}

#[test]
fn u128_dynamic_shr_uses_shrd_cl_and_elides_dead_hi() {
    for &signed in &[false, true] {
        // 1. Full 128-bit result
        let f_full = build_u128_shift(BinaryOp::Shr, signed, false);
        let mut mf = select_instructions(&LirFunction::try_seal(f_full).unwrap());
        let shrd_count = mf
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i, MInst::ShrdCl { .. }))
            .count();
        assert_eq!(shrd_count, 1, "expected 1 MInst::ShrdCl for signed={signed}");
        allocate_registers(&mut mf);
        let encoded = encode_x86_64(&mf);
        assert!(!encoded.bytes.is_empty());

        let samples: &[u128] = &[
            0x0123_4567_89ab_cdef_fedc_ba98_7654_3210,
            0xfedc_ba98_7654_3210_0123_4567_89ab_cdef,
            0xffff_ffff_ffff_ffff_0000_0000_0000_0001,
            0x8000_0000_0000_0000_0000_0000_0000_0000,
        ];
        for &val in samples {
            for &sh in &[0u64, 1, 7, 31, 63, 64, 65, 99, 127, 128, 192, 255] {
                let (got_mix, _) =
                    eval_machine(&mf, &[val as u64, (val >> 64) as u64, sh]).expect("eval");
                let expected = if signed {
                    ((val as i128).wrapping_shr(sh as u32)) as u128
                } else {
                    val.wrapping_shr(sh as u32)
                };
                let expect_mix = (expected as u64)
                    ^ ((expected >> 64) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                assert_eq!(
                    got_mix, expect_mix,
                    "u128_shr signed={signed} val={val:#034x} sh={sh}"
                );
            }
        }

        // 2. Truncated to u64 -> upper limb completely elided (1 TestRI, 1 CMov).
        let f_trunc = build_u128_shift(BinaryOp::Shr, signed, true);
        let mut mf_t = select_instructions(&LirFunction::try_seal(f_trunc).unwrap());
        let shrd_t = mf_t
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i, MInst::ShrdCl { .. }))
            .count();
        let test_t = mf_t
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i, MInst::TestRI { imm: 64, .. }))
            .count();
        let cmov_t = mf_t
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i, MInst::CMov { .. }))
            .count();
        assert_eq!(shrd_t, 1);
        assert_eq!(test_t, 1, "dead high limb must not emit second TestRI");
        assert_eq!(cmov_t, 1, "dead high limb must not emit second CMov");
        allocate_registers(&mut mf_t);
        let encoded_t = encode_x86_64(&mf_t);
        assert!(!encoded_t.bytes.is_empty());
        for &val in samples {
            for &sh in &[0u64, 1, 37, 63, 64, 65, 127, 128, 193] {
                let (got_lo, _) =
                    eval_machine(&mf_t, &[val as u64, (val >> 64) as u64, sh]).expect("eval");
                let expected = if signed {
                    ((val as i128).wrapping_shr(sh as u32)) as u64
                } else {
                    val.wrapping_shr(sh as u32) as u64
                };
                assert_eq!(
                    got_lo, expected,
                    "u128_shr_trunc signed={signed} val={val:#034x} sh={sh}"
                );
            }
        }
    }
}

#[test]
fn u128_and_u64_single_bit_tests_emit_bt_and_eval_exact() {
    let mask128: u128 = 0xdead_beef_0123_4567_89ab_cdef_f00d_cafe;
    // 1. Branch-fused `((MASK128 >> b) & 1) != 0`
    {
        let mut types = RecordedTypes::new();
        let u128_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W128,
                signed: false,
            },
            Some(SizeAlign { size: 16, align: 16 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new("u128_bt_branch", direct_abi(1), u64_ty, types);
        let b = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let bb_t = f.new_block();
        let bb_e = f.new_block();

        let cm = f.add_const(ConstData::Scalar(mask128));
        let km = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cm.0, 0, 0),
            u128_ty,
            ValueFact::Unknown,
        );
        let c1 = f.add_const(ConstData::Scalar(1));
        let k1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
            u128_ty,
            ValueFact::Unknown,
        );
        let c0 = f.add_const(ConstData::Scalar(0));
        let k0 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
            u128_ty,
            ValueFact::Unknown,
        );
        let shr = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Shr, false, km.0, b.0),
            u128_ty,
            ValueFact::Unknown,
        );
        let and1 = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::BitAnd, false, shr.0, k1.0),
            u128_ty,
            ValueFact::Unknown,
        );
        let cond = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Ne, false, and1.0, k0.0),
            bool_ty,
            ValueFact::Unknown,
        );
        f.set_term(
            bb0,
            Terminator::Branch {
                cond,
                then_target: JumpTarget {
                    block: bb_t,
                    args: RangeU32::EMPTY,
                },
                else_target: JumpTarget {
                    block: bb_e,
                    args: RangeU32::EMPTY,
                },
            },
        );
        let c11 = f.add_const(ConstData::Scalar(11));
        let r11 = f.append_inst(
            bb_t,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c11.0, 0, 0),
            u64_ty,
            ValueFact::Const(11),
        );
        f.set_term(bb_t, Terminator::Return(Some(r11)));
        let c22 = f.add_const(ConstData::Scalar(22));
        let r22 = f.append_inst(
            bb_e,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c22.0, 0, 0),
            u64_ty,
            ValueFact::Const(22),
        );
        f.set_term(bb_e, Terminator::Return(Some(r22)));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();

        let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
        assert!(
            mf.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i, MInst::Bt { .. })),
            "expected MInst::Bt for u128 branch bit test"
        );
        assert!(
            !mf.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i, MInst::ShrdCl { .. })),
            "u128 branch bit test must not emit ShrdCl"
        );
        allocate_registers(&mut mf);
        assert!(!encode_x86_64(&mf).bytes.is_empty());
        for bit in 0u64..136 {
            let (got, _) = eval_machine(&mf, &[bit]).expect("eval");
            let expect = if ((mask128 >> (bit & 127)) & 1) != 0 {
                11
            } else {
                22
            };
            assert_eq!(got, expect, "u128_bt_branch bit={bit}");
        }
    }

    // 2. Value-producing u64 `((mask >> idx) & 1)` -> `Bt + SetCc(B)`
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new("u64_bt_val", direct_abi(2), u64_ty, types);
        let mask = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let idx = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let c1 = f.add_const(ConstData::Scalar(1));
        let k1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
            u64_ty,
            ValueFact::Const(1),
        );
        let shr = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Shr, false, mask.0, idx.0),
            u64_ty,
            ValueFact::Unknown,
        );
        let and1 = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::BitAnd, false, shr.0, k1.0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.set_term(bb0, Terminator::Return(Some(and1)));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();

        let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
        assert!(
            mf.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i, MInst::Bt { .. })),
            "expected MInst::Bt for value-producing u64 bit test"
        );
        assert!(
            mf.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i, MInst::SetCc { cc: CondCode::B, .. })),
            "expected SetCc(B) for value-producing u64 bit test"
        );
        allocate_registers(&mut mf);
        assert!(!encode_x86_64(&mf).bytes.is_empty());
        let m64 = 0xf00d_cafe_0123_4567u64;
        for bit in 0u64..70 {
            let (got, _) = eval_machine(&mf, &[m64, bit]).expect("eval");
            assert_eq!(got, (m64 >> (bit & 63)) & 1, "u64_bt_val bit={bit}");
        }
    }

    // 3. Legalized `Select(Ne(BitAnd(1_u64, ExtractWord(0, Shr(u128, b))), 0), t, e)`
    //    (exact `legalize_i128` shape for `shlex::unquoted_ok_fast`) -> `TestRI 64; CMov; Bt; CMov`!
    {
        let mut types = RecordedTypes::new();
        let u128_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W128,
                signed: false,
            },
            Some(SizeAlign { size: 16, align: 16 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new("u128_bt_select_extractword", direct_abi(3), u64_ty, types);
        let b = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let t_val = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let e_val = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let cm = f.add_const(ConstData::Scalar(mask128));
        let km = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cm.0, 0, 0),
            u128_ty,
            ValueFact::Unknown,
        );
        let c1 = f.add_const(ConstData::Scalar(1));
        let k1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
            u64_ty,
            ValueFact::Const(1),
        );
        let c0 = f.add_const(ConstData::Scalar(0));
        let k0 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        let shr = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Shr, false, km.0, b.0),
            u128_ty,
            ValueFact::Unknown,
        );
        let lo = f.append_inst(
            bb0,
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, shr.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let and1 = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::BitAnd, false, k1.0, lo.0),
            u64_ty,
            ValueFact::Unknown,
        );
        let cmp = f.append_inst(
            bb0,
            InstRec::binop(BinaryOp::Ne, false, and1.0, k0.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let sel = f.append_inst(
            bb0,
            InstRec::new(Opcode::Select, AliasDomain::NONE, cmp.0, t_val.0, e_val.0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.set_term(bb0, Terminator::Return(Some(sel)));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();

        let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
        assert!(
            mf.blocks[0]
                .insts
                .iter()
                .any(|i| matches!(i, MInst::Bt { .. })),
            "expected MInst::Bt for Select(Ne(BitAnd(1, ExtractWord(0, Shr(u128))), 0))"
        );
        assert!(
            !mf.blocks[0]
                .insts
                .iter()
                .any(|i| matches!(i, MInst::ShrdCl { .. } | MInst::SetCc { .. })),
            "fused Select+Bt must not emit ShrdCl or SetCc"
        );
        allocate_registers(&mut mf);
        assert!(!encode_x86_64(&mf).bytes.is_empty());
        for bit in 0u64..136 {
            let (got, _) = eval_machine(&mf, &[bit, 101, 202]).expect("eval");
            let expect = if ((mask128 >> (bit & 127)) & 1) != 0 {
                101
            } else {
                202
            };
            assert_eq!(got, expect, "u128_bt_select_extractword bit={bit}");
        }
    }
}

#[test]
fn ra_no_loop_movabs_remat_keeps_64bit_const_hoisted() {
    // Define a 64-bit `movabs` constant at depth 0, use it in a depth-1 loop,
    // and verify the constant is NOT rematerialized inside the loop block.
    let big_u64: u64 = 0x1234_5678_9abc_def0;
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new("movabs_loop_test", direct_abi(2), u64_ty, types);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let acc0 = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f.new_block();
    let bb1 = f.new_block();
    let bb2 = f.new_block();

    let c_big = f.add_const(ConstData::Scalar(u128::from(big_u64)));
    let k_big = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_big.0, 0, 0),
        u64_ty,
        ValueFact::Const(big_u64),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let k1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let k0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let entry_args = f.push_edge_args(&[n, acc0]);
    f.set_term(
        bb0,
        Terminator::Goto(JumpTarget {
            block: bb1,
            args: entry_args,
        }),
    );

    let cnt = f.add_block_param(bb1, u64_ty);
    let acc = f.add_block_param(bb1, u64_ty);
    let x1 = f.append_inst(
        bb1,
        InstRec::binop(BinaryOp::BitXor, false, acc.0, k_big.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let acc_next = f.append_inst(
        bb1,
        InstRec::binop(BinaryOp::Add, false, x1.0, cnt.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cnt_next = f.append_inst(
        bb1,
        InstRec::binop(BinaryOp::Sub, false, cnt.0, k1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cond = f.append_inst(
        bb1,
        InstRec::binop(BinaryOp::Ne, false, cnt_next.0, k0.0),
        bool_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[cnt_next, acc_next]);
    f.set_term(
        bb1,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb1,
                args: back_args,
            },
            else_target: JumpTarget {
                block: bb2,
                args: RangeU32::EMPTY,
            },
        },
    );
    f.set_term(bb2, Terminator::Return(Some(acc_next)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();

    let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
    allocate_registers(&mut mf);
    assert!(!encode_x86_64(&mf).bytes.is_empty());
    let loop_movabs = mf
        .blocks
        .iter()
        .filter(|b| b.loop_depth > 0)
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i, MInst::MovImm { imm, .. } if *imm as u64 == big_u64))
        .count();
    assert_eq!(
        loop_movabs, 0,
        "hoisted 64-bit movabs must stay in a register across the loop"
    );
    let (got, _) = eval_machine(&mf, &[5, 7]).expect("eval");
    let mut expect = 7u64;
    for c in (1u64..=5).rev() {
        expect = (expect ^ big_u64).wrapping_add(c);
    }
    assert_eq!(got, expect);
}

#[test]
fn loop_exit_sink_moves_exit_only_chain_out_of_loop() {
    // Loop block computes an exit-only pure chain (`a = i + 10; b = a * 3`) used ONLY in exit block.
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new("loop_exit_sink_test", direct_abi(1), u64_ty, types);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb_entry = f.new_block();
    let bb_loop = f.new_block();
    let bb_exit = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let k0 = f.append_inst(
        bb_entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let k1 = f.append_inst(
        bb_entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let c10 = f.add_const(ConstData::Scalar(10));
    let k10 = f.append_inst(
        bb_entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0),
        u64_ty,
        ValueFact::Const(10),
    );
    let c3 = f.add_const(ConstData::Scalar(3));
    let k3 = f.append_inst(
        bb_entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c3.0, 0, 0),
        u64_ty,
        ValueFact::Const(3),
    );
    let entry_args = f.push_edge_args(&[k0]);
    f.set_term(
        bb_entry,
        Terminator::Goto(JumpTarget {
            block: bb_loop,
            args: entry_args,
        }),
    );

    let iv = f.add_block_param(bb_loop, u64_ty);
    let iv_next = f.append_inst(
        bb_loop,
        InstRec::binop(BinaryOp::Add, false, iv.0, k1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    // Exit-only chain inside the loop!
    let exit_a = f.append_inst(
        bb_loop,
        InstRec::binop(BinaryOp::Add, false, iv_next.0, k10.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let exit_b = f.append_inst(
        bb_loop,
        InstRec::binop(BinaryOp::Mul, false, exit_a.0, k3.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cond = f.append_inst(
        bb_loop,
        InstRec::binop(BinaryOp::Lt, false, iv_next.0, n.0),
        bool_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[iv_next]);
    f.set_term(
        bb_loop,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_loop,
                args: back_args,
            },
            else_target: JumpTarget {
                block: bb_exit,
                args: RangeU32::EMPTY,
            },
        },
    );

    let res = f.append_inst(
        bb_exit,
        InstRec::binop(BinaryOp::Add, false, exit_b.0, k1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb_exit, Terminator::Return(Some(res)));

    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();

    optimize_loops_and_heap_with_callees(&mut f, &NoCallees);
    kfrc_cfg_ir::verify::verify_function(&f).expect("valid after loop_exit_sink");

    assert!(
        !f.blocks[bb_loop.index()].insts.contains(&exit_a)
            && !f.blocks[bb_loop.index()].insts.contains(&exit_b),
        "exit-only chain (exit_a, exit_b) should be sunk out of bb_loop"
    );
    assert!(
        f.blocks[bb_exit.index()].insts.contains(&exit_a)
            && f.blocks[bb_exit.index()].insts.contains(&exit_b),
        "exit-only chain should appear in bb_exit"
    );
}

#[test]
fn sroa_subword_gate_and_5b_struct_copy_field_align() {
    // 1. 5-byte struct `{ tag@0: u8, payload@1..5: u32 }` copied between two local slots
    //    must split as `[(0, 1B), (1, 4B)]` and promote cleanly (no 4B+1B overlap!).
    let mut types = RecordedTypes::new();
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
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let pair5_ty = types.intern(
        TypeShape::Adt {
            name: "CompactTagU32".to_owned(),
        },
        Some(SizeAlign { size: 5, align: 1 }),
    );
    types.record_aggregate(
        pair5_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    offset: 0,
                    ty: u8_ty,
                },
                FieldLayout {
                    offset: 1,
                    ty: u32_ty,
                },
            ],
            variants: Vec::new(),
        },
    );
    let ptr_p5 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: pair5_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new("struct5_copy_align", direct_abi(1), u32_ty, types);
    let val = f.add_param(u32_ty, ValueFact::Unknown, 4);
    let s_src = f.add_slot(StackSlotDecl {
        ty: pair5_ty,
        size: 5,
        align: 1,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s_dst = f.add_slot(StackSlotDecl {
        ty: pair5_ty,
        size: 5,
        align: 1,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let p_src = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_src.0, 0, 0),
        ptr_p5,
        ValueFact::NonNull,
    );
    let p_dst = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_dst.0, 0, 0),
        ptr_p5,
        ValueFact::NonNull,
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let k1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u8_ty,
        ValueFact::Const(1),
    );
    let c5 = f.add_const(ConstData::Scalar(5));
    let k5 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c5.0, 0, 0),
        u64_ty,
        ValueFact::Const(5),
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_src.0, k1.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 1, p_src.0, val.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (es, el) = f.push_extra(&[p_dst.0, p_src.0, k5.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, es, el),
        unit_ty,
        ValueFact::Unknown,
    );
    let out_payload = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 1, p_dst.0, 0),
        u32_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(out_payload)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let mut stats = ForwardStats::default();
    promote_local_slots(&mut f, &mut stats);
    kfrc_cfg_ir::verify::verify_function(&f).expect("valid after 5B struct SROA");
    assert!(
        f.is_slot_retired(s_src) && f.is_slot_retired(s_dst),
        "field-aligned 5B copy should fully promote & retire both slots"
    );
}

#[test]
fn rodata_copy_xmm_caches_loads_across_repeated_copies() {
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
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let arr128_ty = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 128,
        },
        Some(SizeAlign {
            size: 128,
            align: 16,
        }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new("rodata_copy_cse", direct_abi(0), u64_ty, types);
    let slot = f.add_slot(StackSlotDecl {
        ty: arr128_ty,
        size: 128,
        align: 16,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let dst_base = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let sym = f.intern_symbol("__EMPTY_HEADER_RODATA");
    let c_sym = f.add_const(ConstData::SymbolAddress {
        symbol: sym,
        addend: 0,
    });
    let src_ptr = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, c_sym.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let c32 = f.add_const(ConstData::Scalar(32));
    let k32 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c32.0, 0, 0),
        u64_ty,
        ValueFact::Const(32),
    );
    // 4 back-to-back 32B copies from the same `.rodata` symbol into slot[0..128].
    for i in 0u32..4 {
        let dst_i = f.append_inst(
            bb0,
            InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), i * 32, dst_base.0, 0),
            ptr_u8,
            ValueFact::NonNull,
        );
        let (es, el) = f.push_extra(&[dst_i.0, src_ptr.0, k32.0]);
        f.append_inst(
            bb0,
            InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, es, el),
            unit_ty,
            ValueFact::Unknown,
        );
    }
    let out = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, dst_base.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(out)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();

    let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
    let xmm_loads = mf.blocks[0]
        .insts
        .iter()
        .filter(|i| matches!(i, MInst::LoadXmm128 { .. }))
        .count();
    let xmm_stores = mf.blocks[0]
        .insts
        .iter()
        .filter(|i| matches!(i, MInst::StoreXmm128 { .. }))
        .count();
    assert_eq!(xmm_loads, 2, "4x 32B .rodata copies must CSE to 2 LoadXmm128");
    assert_eq!(xmm_stores, 8, "4x 32B .rodata copies must emit 8 StoreXmm128");
    allocate_registers(&mut mf);
    assert!(!encode_x86_64(&mf).bytes.is_empty());
}
