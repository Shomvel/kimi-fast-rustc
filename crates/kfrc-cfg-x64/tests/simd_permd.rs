use kfrc_body::{
    FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, Simd128Op, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    LirFunction, TargetFeatureSet,
    alias::AliasDomain,
    eval::eval_function,
    ir::{
        ConstData, Function, InstRec, Opcode, StackSlotDecl, Terminator, ValueFact, encode_simd_op,
    },
    target_features::{SimdLegality, simd_legality},
};
use kfrc_cfg_x64::{eval::eval_machine, lower_to_x86_64};

#[test]
fn permd_requires_avx2_and_cannot_split_into_xmm_halves() {
    let mut tf = TargetFeatureSet::baseline();
    tf.enable("avx");
    assert_eq!(
        simd_legality(Simd128Op::PermD, 256, &tf),
        SimdLegality::Reject
    );
    tf.enable("avx2");
    assert_eq!(
        simd_legality(Simd128Op::PermD, 128, &tf),
        SimdLegality::Reject
    );
    assert_eq!(
        simd_legality(Simd128Op::PermD, 256, &tf),
        SimdLegality::Native
    );
}

#[test]
fn permd_crosses_halves_and_masks_indices_with_register_and_memory_data() {
    let mut types = RecordedTypes::new();
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let vector = types.intern(
        TypeShape::Simd {
            nominal: None,
            element: word,
            lanes: 8,
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let ptr = types.intern(
        TypeShape::RawPointer {
            pointee: word,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("permd", abi, word, types);
    f.target_features.enable("avx2");
    let b = f.new_block();
    let mut load = |alias, lanes: [u32; 8]| {
        let slot = f.add_slot(StackSlotDecl {
            ty: vector,
            size: 32,
            align: 32,
            alias,
            is_indirect_ret: false,
        });
        let addr = f.append_inst(
            b,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        );
        for (i, value) in lanes.into_iter().enumerate() {
            let c = f.add_const(ConstData::Scalar(value.into()));
            let v = f.append_inst(
                b,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                word,
                ValueFact::Const(value.into()),
            );
            f.append_inst(
                b,
                InstRec::new(Opcode::Store, alias, i as u32 * 4, addr.0, v.0),
                unit,
                ValueFact::Unknown,
            );
        }
        f.append_inst(
            b,
            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
            vector,
            ValueFact::Unknown,
        )
    };
    let idx = load(
        AliasDomain::local(0),
        [u32::MAX, 9, 4, 4, 0x8000_0000, 3, 6, 2],
    );
    // Each dword's four byte sign bits encode its own lane number.
    let mut data = load(
        AliasDomain::local(1),
        [
            0, 0x80, 0x8000, 0x8080, 0x800000, 0x800080, 0x808000, 0x808080,
        ],
    );
    for _ in 0..2 {
        data = f.append_inst(
            b,
            InstRec::new(
                Opcode::VecBinOp,
                AliasDomain::NONE,
                encode_simd_op(Simd128Op::PermD),
                idx.0,
                data.0,
            ),
            vector,
            ValueFact::Unknown,
        );
    }
    let mask = f.append_inst(
        b,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd_op(Simd128Op::Bitmask8),
            data.0,
            0,
        ),
        word,
        ValueFact::Unknown,
    );
    f.set_term(b, Terminator::Return(Some(mask)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    // [7, 1, 4, 4, 0, 3, 6, 2] applied twice selects [2, 1, 0, 0, 7, 4, 6, 4].
    let expected = 0x4647_0012;
    let ir = eval_function(&f, &[], &Default::default()).unwrap();
    assert_eq!(ir.value.as_u64().unwrap(), expected);
    let lowered = lower_to_x86_64(&LirFunction::try_seal(f).unwrap());
    assert_eq!(eval_machine(&lowered.mfunc, &[]).unwrap().0, expected);
    // VEX.256.66.0F38.W0 36 /r: first the memory form, then the register form.
    let forms: Vec<_> = lowered
        .encoded
        .bytes
        .windows(5)
        .filter(|w| w[0] == 0xc4 && w[1] & 31 == 2 && w[2] & 0x87 == 5 && w[3] == 0x36)
        .map(|w| w[4] & 0xc0 == 0xc0)
        .collect();
    assert_eq!(forms, [false, true]);
}
