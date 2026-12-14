use kfrc_body::{
    FunctionAbi, IntegerWidth, PassMode, RecordedTypes, Simd128Op, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    LirFunction,
    alias::AliasDomain,
    eval::eval_function,
    ir::{
        ConstData, Function, InstRec, Opcode, SlotId, StackSlotDecl, Terminator, ValueFact,
        encode_simd_op, inst_flags,
    },
    verify::verify_function_strict,
};
use kfrc_cfg_opt::memcpyopt::run_store_merge;
use kfrc_cfg_x64::{eval::eval_machine, lower_to_x86_64};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Halves,
    Words,
    Unequal,
    Escaped,
    SecondAddress,
    Lifetime,
    Underaligned,
    IndirectReturn,
    PinnedRead,
    NoAvx2,
}

const HALF: u128 = 0x8f00_0203_0405_aa88_0809_ff0b_000d_0e80;

fn fixture(case: Case) -> Function {
    let mut types = RecordedTypes::new();
    let layout = |size| Some(SizeAlign { size, align: size });
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        layout(8),
    );
    let half = types.intern(
        TypeShape::Simd {
            element: word,
            lanes: 2,
            nominal: None,
        },
        layout(16),
    );
    let wide = types.intern(
        TypeShape::Simd {
            element: word,
            lanes: 4,
            nominal: None,
        },
        layout(32),
    );
    let ptr = types.intern(TypeShape::PlaceAddress { pointee: wide }, layout(8));
    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("constant_halves", abi, word, types);
    if case != Case::NoAvx2 {
        f.target_features.enable("avx2");
    }
    let bb = f.new_block();
    let local = AliasDomain::local(0);
    let s = f.add_slot(StackSlotDecl {
        ty: wide,
        size: 32,
        align: if case == Case::Underaligned { 16 } else { 32 },
        alias: local,
        is_indirect_ret: case == Case::IndirectReturn,
    });
    let emit = |f: &mut Function, op, aux, a, b, ty| {
        f.append_inst(
            bb,
            InstRec::new(op, local, aux, a, b),
            ty,
            ValueFact::Unknown,
        )
    };
    let addr = emit(&mut f, Opcode::SlotAddr, s.0, 0, 0, ptr);
    if case == Case::Lifetime {
        emit(&mut f, Opcode::StorageLive, s.0, 0, 0, unit);
    }
    let width = if case == Case::Words { 8 } else { 16 };
    for off in (0u32..32).step_by(width) {
        let (ty, bits) = match case {
            Case::Words => (word, (HALF >> (8 * (off % 16))) & u128::from(u64::MAX)),
            Case::Unequal if off == 16 => (half, HALF ^ (1 << 127)),
            _ => (half, HALF),
        };
        let c = f.add_const(ConstData::Scalar(bits));
        let val = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        emit(&mut f, Opcode::Store, off, addr.0, val.0, unit);
    }
    let load = emit(&mut f, Opcode::Load, 0, addr.0, 0, wide);
    match case {
        Case::Escaped => {
            emit(&mut f, Opcode::Escape, 0, addr.0, 0, unit);
        }
        Case::SecondAddress => {
            let other = emit(&mut f, Opcode::SlotAddr, s.0, 0, 0, ptr);
            emit(&mut f, Opcode::Escape, 0, other.0, 0, unit);
        }
        Case::Lifetime => {
            emit(&mut f, Opcode::StorageDead, s.0, 0, 0, unit);
        }
        Case::PinnedRead => f.inst_mut(load).flags |= inst_flags::PINNED,
        _ => {}
    }
    let mask = f.append_inst(
        bb,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd_op(Simd128Op::Bitmask8),
            load.0,
            0,
        ),
        word,
        ValueFact::Unknown,
    );
    f.set_term(bb, Terminator::Return(Some(mask)));
    f
}

#[test]
fn loads_repeated_const_directly_after_scalar_or_vector_store_merging() {
    for case in [Case::Halves, Case::Words] {
        let mut f = fixture(case);
        let eval = |f: &Function| eval_function(f, &[], &Default::default()).unwrap();
        let original = eval(&f);
        assert!(run_store_merge(&mut f) > 0);
        verify_function_strict(&f).unwrap();
        let after = eval(&f);
        assert_eq!(after.value, original.value);
        assert_eq!(
            (after.stats.stores_executed, after.stats.loads_executed),
            (0, 0)
        );
        assert!(f.is_slot_retired(SlotId(0)));
        let machine = lower_to_x86_64(&LirFunction::try_seal(f).unwrap());
        assert_eq!(
            eval_machine(&machine.mfunc, &[]).unwrap().0,
            original.value.as_u64().unwrap()
        );
        assert!(
            machine.encoded.bytes.windows(6).any(|w| {
                w[0] == 0xc4 && w[1] & 31 == 3 && w[2] & 0x87 == 5 && w[3] == 0x46 && w[5] == 0
            }),
            "{case:?}: expected vperm2i128 with selector 0"
        );
    }
}

#[test]
fn preserves_nonmatching_or_observable_memory() {
    for case in [
        Case::Unequal,
        Case::Escaped,
        Case::SecondAddress,
        Case::Lifetime,
        Case::Underaligned,
        Case::IndirectReturn,
        Case::PinnedRead,
        Case::NoAvx2,
    ] {
        let mut f = fixture(case);
        assert_eq!(run_store_merge(&mut f), 0, "{case:?}");
        assert!(!f.is_slot_retired(SlotId(0)));
    }
}
