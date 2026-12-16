//! Wave 0 backend foundations regression tests:
//! - Soundness: `&mut T` only receives `AliasDomain::Unique` when `T: Unpin`.
//! - STLF-safe `CopyBytes` avoids 16B `LoadXmm128`/`StoreXmm128` on narrow-written stack slots.
//! - Microarchitectural false-dep fixes: hot `MovImm(-1)` emits `mov` (not `or`), `BitOp`
//!   emits branchless `tzcnt`/`lzcnt` with BMI1/LZCNT and breaks output dep.
//! - Fast-LEA constant multiply (`x*3`, `x*5`, `x*9`, `x*10` for 64b & `x*10` for 32b).

use kfrc_body::{
    BinaryOp, BitCountKind, BodyBuilder, FunctionAbi, IntegerWidth, LocalDecl, Mutability,
    PassMode, RecordedTypes, SizeAlign, Terminator as BodyTerm, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::build::build_function;
use kfrc_cfg_ir::ir::{
    ConstData, Function, InstRec, Opcode, StackSlotDecl, Terminator, ValueFact, encode_binop,
};
use kfrc_cfg_ir::{LirFunction, TargetFeatureSet};
use kfrc_cfg_x64::encode::encode_x86_64;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;
use kfrc_cfg_x64::mir::{AluOp, MBlock, MFunc, MInst, PReg, Reg};

#[test]
fn mut_ref_param_requires_unpin_for_unique_alias_domain() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let i64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let pinned_adt = types.intern(
        TypeShape::Adt {
            name: "SelfRefPinned".into(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let unpin_adt = types.intern(
        TypeShape::Adt {
            name: "PlainUnpin".into(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_unpin(unpin_adt);

    let mut_pinned = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Mut,
            pointee: pinned_adt,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut_unpin = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Mut,
            pointee: unpin_adt,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut_i64 = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Mut,
            pointee: i64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut builder = BodyBuilder::new(
        "unpin_check",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        types,
    );
    builder.add_local(LocalDecl {
        ty: unit_ty,
        mutability: Mutability::Mut,
        name: None,
    });
    builder.add_local(LocalDecl {
        ty: mut_pinned,
        mutability: Mutability::Not,
        name: None,
    });
    builder.add_local(LocalDecl {
        ty: mut_unpin,
        mutability: Mutability::Not,
        name: None,
    });
    builder.add_local(LocalDecl {
        ty: mut_i64,
        mutability: Mutability::Not,
        name: None,
    });
    builder.set_arg_count(3);
    builder.finish_block(BodyTerm::Return, false);
    let body = builder.finish();

    let func = build_function(&body).unwrap();
    let p_pinned = func.inst(func.param_values[0]).alias;
    let p_unpin = func.inst(func.param_values[1]).alias;
    let p_i64 = func.inst(func.param_values[2]).alias;

    assert_eq!(
        p_pinned,
        AliasDomain::SHARED_UNKNOWN,
        "!Unpin &mut T must stay SHARED_UNKNOWN"
    );
    assert!(
        p_unpin.unique_index().is_some(),
        "producer-certified Unpin &mut T gets Unique"
    );
    assert!(
        p_i64.unique_index().is_some(),
        "primitive &mut i64 gets Unique"
    );
    assert_ne!(p_unpin, p_i64);
}

#[test]
fn narrow_written_slot_copy_avoids_xmm128_stlf_and_matches_eval() {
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
    let arr_ty = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 64,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "copy_narrow_slot_64",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let s0 = f.add_slot(StackSlotDecl {
        ty: arr_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1 = f.add_slot(StackSlotDecl {
        ty: arr_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb = f.new_block();
    let a0 = f.append_inst(
        bb,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let a1 = f.append_inst(
        bb,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s1.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    // Narrow 8B store into `s0` at offset 0 and offset 56.
    f.append_inst(
        bb,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a0.0, p0.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 56, a0.0, p0.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let no_copy = f.clone();
    let c64_id = f.add_const(ConstData::Scalar(64));
    let c64 = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let (es, el) = f.push_extra(&[a1.0, a0.0, c64.0]);
    f.append_inst(
        bb,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, es, el),
        unit_ty,
        ValueFact::Unknown,
    );

    // An external source can be read wide even though the destination
    // has narrow stores. The reverse copy from s1, however, immediately
    // follows the scalar expansion of the 64-byte copy above.
    let mut external = no_copy.clone();
    external.abi.args.push(PassMode::Direct);
    let param = external.add_param(ptr_ty, ValueFact::NonNull, 64);
    for (base, src, wide) in [(&external, param, true), (&f, a1, false)] {
        for n in [15u64, 16, 17, 24, 31, 32, 33, 47] {
            let mut g = base.clone();
            let count = g.add_const(ConstData::Scalar(n.into()));
            let len = g.append_inst(
                bb, InstRec::new(Opcode::Const, AliasDomain::NONE, count.0, 0, 0),
                u64_ty, ValueFact::Const(n),
            );
            let (start, size) = g.push_extra(&[a0.0, src.0, len.0]);
            g.append_inst(
                bb, InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, start, size),
                unit_ty, ValueFact::Unknown,
            );
            let result = g.append_inst(
                bb, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a0.0, 0),
                u64_ty, ValueFact::Unknown,
            );
            g.set_term(bb, Terminator::Return(Some(result)));
            g.analyze_cfg_and_uses();
            let lir = LirFunction::try_seal(g).unwrap();
            let m = kfrc_cfg_x64::isel::select_instructions(&lir);
            let stores = m.blocks.iter().flat_map(|b| &b.insts)
                .filter(|i| matches!(i, MInst::StoreXmm128 { .. })).count();
            assert_eq!(stores as u64, if wide { n / 16 } else { 0 }, "copy length {n}, wide={wide}");
        }
    }

    // A 16-byte vector copied eight bytes forward over its own source must
    // read the old upper half. A second consumer still needs the entire vector.
    // Also exercise the ordinary vector path (no CopyBytes or vector
    // arithmetic). Only the CopyBytes variant enables the narrow-slot scan.
    for (with_copy, shared) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut g = if with_copy {
            f.clone()
        } else {
            no_copy.clone()
        };

        let vec = g.intern_simd_ty(u8_ty, 16);
        let local = AliasDomain::local(0);
        let c = g.add_const(ConstData::Scalar(12345));
        let hi = g.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            u64_ty,
            ValueFact::Const(12345),
        );
        g.append_inst(
            bb,
            InstRec::new(Opcode::Store, local, 8, a0.0, hi.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let pair = g.append_inst(
            bb,
            InstRec::new(Opcode::Load, local, 0, a0.0, 0),
            vec,
            ValueFact::Unknown,
        );
        g.append_inst(
            bb,
            InstRec::new(Opcode::Store, local, 8, a0.0, pair.0),
            unit_ty,
            ValueFact::Unknown,
        );
        if shared {
            g.append_inst(
                bb,
                InstRec::new(Opcode::Store, local, 32, a0.0, pair.0),
                unit_ty,
                ValueFact::Unknown,
            );
        }
        let off = if shared { 32 } else { 8 };
        let [a, b] = [off, off + 8].map(|disp| {
            g.append_inst(
                bb,
                InstRec::new(Opcode::Load, local, disp, a0.0, 0),
                u64_ty,
                ValueFact::Unknown,
            )
        });
        let mix = g.append_inst(
            bb,
            InstRec::binop(BinaryOp::BitXor, false, a.0, b.0),
            u64_ty,
            ValueFact::Unknown,
        );
        g.set_term(bb, Terminator::Return(Some(mix)));
        g.analyze_cfg_and_uses();
        let lir = LirFunction::try_seal(g).unwrap();
        let m = kfrc_cfg_x64::isel::select_instructions(&lir);
        assert_eq!(
            m.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i, MInst::MovHiToXmm { .. })),
            with_copy && shared
        );
        assert_eq!(
            m.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i, MInst::StoreXmm128 { .. })),
            !with_copy || shared
        );
        let m = lower_to_x86_64(&lir).mfunc;
        for x in [0, 1, 1 << 63, u64::MAX] {
            assert_eq!(eval_machine(&m, &[x]).unwrap().0, x ^ 12345);
        }
    }

    let loaded = f.append_inst(
        bb,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 56, a1.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb.index()].term = Terminator::Return(Some(loaded));
    f.recompute_uses();

    let lir = LirFunction::try_seal(f).unwrap();
    let lowered = lower_to_x86_64(&lir);
    let has_xmm_copy = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i,
            MInst::LoadXmm128 { .. } | MInst::StoreXmm128 { .. }
        )
    });
    assert!(
        !has_xmm_copy,
        "CopyBytes from narrow-written slot must avoid 16B XMM STLF stalls"
    );
    assert_eq!(
        eval_machine(&lowered.mfunc, &[0x1234_5678_9ABC_DEF0]).unwrap().0,
        0x1234_5678_9ABC_DEF0
    );
}

#[test]
fn fast_lea_const_multiply_lowers_and_matches_wrapping_eval() {
    for (bits, factor) in [(64u8, 3u64), (64, 5), (64, 9), (64, 10), (32, 10)] {
        let mut types = RecordedTypes::new();
        let int_ty = types.intern(
            TypeShape::Int {
                width: if bits == 64 {
                    IntegerWidth::W64
                } else {
                    IntegerWidth::W32
                },
                signed: false,
            },
            Some(SizeAlign {
                size: u64::from(bits / 8),
                align: u64::from(bits / 8),
            }),
        );
        let mut f = Function::new(
            format!("mul_{bits}_{factor}"),
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            int_ty,
            types,
        );
        let p0 = f.add_param(int_ty, ValueFact::Unknown, 0);
        let bb = f.new_block();
        let cid = f.add_const(ConstData::Scalar(u128::from(factor)));
        let c = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            int_ty,
            ValueFact::Const(factor),
        );
        let prod = f.append_inst(
            bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Mul),
                p0.0,
                c.0,
            ),
            int_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(prod));
        f.recompute_uses();

        let lir = LirFunction::try_seal(f).unwrap();
        let lowered = lower_to_x86_64(&lir);
        let insts: Vec<_> = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            insts.iter().any(|i| matches!(i, MInst::Lea { .. })),
            "mul_{bits}_{factor} should lower via fast LEA: {insts:?}"
        );
        assert!(
            !insts
                .iter()
                .any(|i| matches!(i, MInst::AluRI { op: AluOp::Imul, .. })),
            "mul_{bits}_{factor} should not emit imul: {insts:?}"
        );
        for x in [0u64, 1, 7, 123456, 0x7FFF_FFFF, 0xFFFF_FFFF, u64::MAX] {
            let expected = if bits == 64 {
                x.wrapping_mul(factor)
            } else {
                u64::from((x as u32).wrapping_mul(factor as u32))
            };
            assert_eq!(
                eval_machine(&lowered.mfunc, &[x]).unwrap().0,
                expected,
                "mismatch for mul_{bits}_{factor}({x:#x})"
            );
        }
    }
}

#[test]
fn hot_mov_neg1_and_bmi1_lzcnt_encodings_avoid_false_deps_and_branches() {
    let make_mfunc = |is_cold: bool, insts: Vec<MInst>, tf: TargetFeatureSet| MFunc {
        symbol: "enc_test".into(),
        blocks: vec![MBlock {
            label: 0,
            loop_depth: 0,
            is_cold,
            is_diverging: false,
            insts,
        }],
        vreg_count: 0,
        remat_consts: Default::default(),
        reg_hints: Default::default(),
        entry_bindings: Default::default(),
        entry_bindings_xmm: Default::default(),
        local_frame_bytes: 0,
        used_callee_saved: Vec::new(),
        total_frame_bytes: 0,
        has_calls: false,
        rbp_as_gpr: true,
        vreg_classes: Vec::new(),
        target_features: tf,
        func_allows_avx: false,
        ret_is_wide_vec: false,
        max_local_slot_align: 0,
        outgoing_stack_bytes: 0,
        calling_conv: kfrc_cfg_ir::ir::CallingConv::SysV,
        is_nounwind: true,
        section_tier: kfrc_body::CodeSectionTier::Normal,
    };

    let ret = MInst::Ret {
        ret_regs: vec![PReg::Rax],
        ret_xmms: vec![],
    };
    let mov_neg1 = MInst::MovImm {
        dst: Reg::Phys(PReg::Rax),
        imm: -1,
    };
    let hot = encode_x86_64(&make_mfunc(
        false,
        vec![mov_neg1.clone(), ret.clone()],
        TargetFeatureSet::baseline(),
    ))
    .bytes;
    // Hot: `48 C7 C0 FF FF FF FF` (`mov rax, -1`), NOT `48 83 C8 FF` (`or rax, -1`).
    assert_eq!(&hot[..7], &[0x48, 0xC7, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF]);

    let cold = encode_x86_64(&make_mfunc(
        true,
        vec![mov_neg1, ret.clone()],
        TargetFeatureSet::baseline(),
    ))
    .bytes;
    assert_eq!(&cold[..4], &[0x48, 0x83, 0xC8, 0xFF]);

    // With BMI1 + LZCNT, `tzcnt` and `lzcnt` emit `F3 48 0F BC/BD` with dep-breaking `xor eax, eax`
    // and ZERO branches (`jnz`/`jz` absent).
    let tf = TargetFeatureSet::baseline()
        .with_known_bits(TargetFeatureSet::BMI1 | TargetFeatureSet::LZCNT);

    let tz = encode_x86_64(&make_mfunc(
        false,
        vec![
            MInst::BitOp {
                kind: BitCountKind::TrailingZeros,
                bits: 64,
                dst: Reg::Phys(PReg::Rax),
                src: Reg::Phys(PReg::Rdi),
                nonzero: false,
            },
            ret.clone(),
        ],
        tf.clone(),
    ))
    .bytes;
    // `31 C0` (xor eax, eax) + `F3 48 0F BC C7` (tzcnt rax, rdi) + `C3` (ret)
    assert_eq!(tz, vec![0x31, 0xC0, 0xF3, 0x48, 0x0F, 0xBC, 0xC7, 0xC3]);

    let lz = encode_x86_64(&make_mfunc(
        false,
        vec![
            MInst::BitOp {
                kind: BitCountKind::LeadingZeros,
                bits: 64,
                dst: Reg::Phys(PReg::Rax),
                src: Reg::Phys(PReg::Rdi),
                nonzero: false,
            },
            ret,
        ],
        tf,
    ))
    .bytes;
    // `31 C0` (xor eax, eax) + `F3 48 0F BD C7` (lzcnt rax, rdi) + `C3` (ret)
    assert_eq!(lz, vec![0x31, 0xC0, 0xF3, 0x48, 0x0F, 0xBD, 0xC7, 0xC3]);
}
