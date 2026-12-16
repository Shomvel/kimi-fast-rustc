use super::*;
use crate::loops::vplan::{CPU_CAP_AVX2_BIT, CPU_CAPS_SYMBOL};
use crate::reducers::{emit_scalar_const, intern_bool, intern_u32, intern_u64};
use kfrc_body::{FunctionAbi, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    eval::{EvalValue, Memory, eval_function_with_memory},
    ir::{encode_cast, inst_flags},
    verify::verify_lir_data,
};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Valid,
    Short,
    SameInput,
    Gap,
    WrongShift,
    WrongMask,
    LiveOut,
    Pinned,
    DeadStore,
    DeadWithLiveOut,
}

// Four keys per u32 read, rather than requiring eight keys per u64.
// The extra low byte of each word is unused; neighboring reads overlap.
fn fixture(case: Case) -> Function {
    let mut types = RecordedTypes::new();
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut f = Function::new(
        "fields",
        FunctionAbi {
            args: vec![
                PassMode::Pair,
                PassMode::Pair,
                PassMode::Direct,
                PassMode::Direct,
            ],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        unit,
        types,
    );
    let byte = intern_u8(&mut f);
    let ptr = intern_ptr_u8(&mut f);
    let key = intern_u32(&mut f);
    let word = intern_u64(&mut f);
    let flag = intern_bool(&mut f);
    let length = if case == Case::Short { 63 } else { 64 };
    let slice = f.types.intern(TypeShape::Slice { element: byte }, None);
    let array = f.types.intern(
        TypeShape::Array {
            element: byte,
            length,
        },
        Some(SizeAlign {
            size: length,
            align: 1,
        }),
    );
    let mut param = |pointee, mutability, size| {
        let ty = f.types.intern(
            TypeShape::Reference {
                pointee,
                mutability,
            },
            Some(SizeAlign { size, align: 8 }),
        );
        f.add_param(ty, ValueFact::Unknown, 0)
    };
    let src = param(slice, Mutability::Not, 16);
    let dst = param(slice, Mutability::Mut, 16);
    let table = param(array, Mutability::Not, 8);
    let repeat = f.add_param(flag, ValueFact::Unknown, 0);
    let entry = f.new_block();
    let body = f.new_block();
    let latch = f.new_block();
    let exit = f.new_block();
    let none = AliasDomain::NONE;
    let shared = AliasDomain::SHARED_UNKNOWN;
    let zero = emit_scalar_const(&mut f, entry, 0, word);
    let mut base = |p: ValueId| {
        let v = f.append_inst(
            entry,
            InstRec::new(Opcode::ExtractWord, none, 0, p.0, 0),
            ptr,
            ValueFact::Unknown,
        );
        f.append_inst(
            entry,
            InstRec::new(Opcode::IndexAddr, none, 1, v.0, zero.0),
            ptr,
            ValueFact::Unknown,
        )
    };
    let input = base(src);
    let output = base(if case == Case::SameInput { src } else { dst });
    let swap = f.add_intrinsic(IntegerIntrinsic::ByteSwap);
    let mask = emit_scalar_const(
        &mut f,
        entry,
        if case == Case::WrongMask { 31 } else { 63 },
        key,
    );
    let inst = |f: &mut Function, r, t| f.append_inst(body, r, t, ValueFact::Unknown);
    for group in 0..8 {
        let load = inst(
            &mut f,
            InstRec::new(Opcode::Load, shared, group * 3, input.0, 0),
            key,
        );
        if case == Case::Pinned && group == 1 {
            f.inst_mut(load).flags |= inst_flags::PINNED;
        }
        let (a, n) = f.push_extra(&[load.0]);
        let word_be = inst(
            &mut f,
            InstRec::new(Opcode::IntIntrinsic, none, swap, a, n),
            key,
        );
        for j in 0..4 {
            let i = group * 4 + j;
            let shift = 26 - 6 * j + u32::from(i == 11 && case == Case::WrongShift);
            let shift = emit_scalar_const(&mut f, entry, shift.into(), key);
            let mut idx = inst(
                &mut f,
                InstRec::binop(BinaryOp::Shr, false, word_be.0, shift.0),
                key,
            );
            if j != 0 {
                idx = inst(
                    &mut f,
                    InstRec::binop(BinaryOp::BitAnd, false, idx.0, mask.0),
                    key,
                );
            }
            let idx = inst(
                &mut f,
                InstRec::new(
                    Opcode::Cast,
                    none,
                    encode_cast(CastKind::IntToInt),
                    idx.0,
                    0,
                ),
                word,
            );
            let at = inst(
                &mut f,
                InstRec::new(Opcode::IndexAddr, none, 1, table.0, idx.0),
                ptr,
            );
            let value = inst(&mut f, InstRec::new(Opcode::Load, shared, 0, at.0, 0), byte);
            let off = i + u32::from(i == 21 && case == Case::Gap);
            let store = inst(
                &mut f,
                InstRec::new(Opcode::Store, shared, off, output.0, value.0),
                unit,
            );
            if i == 0 && matches!(case, Case::DeadStore | Case::DeadWithLiveOut) {
                f.inst_mut(store).mark_dead();
            }
            if i == 0 && matches!(case, Case::LiveOut | Case::DeadWithLiveOut) {
                f.append_inst(
                    exit,
                    InstRec::new(Opcode::Store, shared, 1, output.0, value.0),
                    unit,
                    ValueFact::Unknown,
                );
            }
        }
    }
    f.set_term(entry, Terminator::Goto(plain_target(body)));
    f.set_term(body, Terminator::Goto(plain_target(latch)));
    f.set_term(
        latch,
        Terminator::Branch {
            cond: repeat,
            then_target: plain_target(body),
            else_target: plain_target(exit),
        },
    );
    f.set_term(exit, Terminator::Return(None));
    f.analyze_cfg_and_uses();
    f.compile_tier = CompileTier::Tier2Hot;
    f
}

fn execute(f: &Function, data: &[u8], table: &[u8]) -> (Vec<u8>, u64) {
    let mut mem = Memory::new();
    let src = mem.alloc(data.len(), 1);
    let dst = mem.alloc(34, 1);
    let lut = mem.alloc(table.len(), 1);
    mem.write_bytes(src, data).unwrap();
    mem.write_bytes(dst, &[0xaa; 34]).unwrap();
    mem.write_bytes(lut, table).unwrap();
    let slice = |p, len| EvalValue::Aggregate(vec![EvalValue::Scalar(p), EvalValue::Scalar(len)]);
    let args = [
        slice(src, data.len() as u64),
        slice(dst + 1, 32),
        EvalValue::Scalar(lut),
        EvalValue::Scalar(0),
    ];
    let stats = eval_function_with_memory(f, &args, &Default::default(), &mut mem)
        .unwrap()
        .stats;
    (
        mem.read_bytes(dst, 34).unwrap().to_vec(),
        stats.stores_executed,
    )
}

#[test]
fn arbitrary_table_bytes_and_overlapping_u32_windows() {
    let scalar = fixture(Case::Valid);
    let bit = CPU_CAP_AVX2_BIT as u8;
    for caps in [None, Some(0), Some(1), Some(1 | bit)] {
        let mut packed = scalar.clone();
        if let Some(c) = caps {
            packed.data_objects.push(DataObject {
                symbol: CPU_CAPS_SYMBOL.into(),
                binding: DataBinding::Weak { hidden: true },
                bytes: vec![c].into(),
                align: 1,
                writable: true,
                thread_local: false,
                unnamed_address: false,
                relocations: vec![],
            });
        } else {
            packed.target_features.enable("avx2");
        }
        assert!(run(&mut packed));
        crate::lowering::post_lir::lir_cleanup(&mut packed);
        verify_lir_data(&packed).unwrap();
        for seed in 0..64 {
            let input: Vec<_> = (0..25)
                .map(|i| (i * 131 + seed * 53 + i * i * seed) as u8)
                .collect();
            let table: Vec<_> = (0..64).map(|i| (i * 231 + seed) as u8).collect();
            let (expected, _) = execute(&scalar, &input, &table);
            let (actual, stores) = execute(&packed, &input, &table);
            assert_eq!(actual, expected, "seed={seed} caps={caps:?}");
            assert_eq!(
                stores,
                if caps.is_none_or(|c| c & bit != 0) {
                    1
                } else {
                    32
                }
            );
        }
    }
}

#[test]
fn requires_in_bounds_immutable_table_disjoint_io_and_closed_region() {
    use Case::*;
    for case in [
        Short,
        SameInput,
        Gap,
        WrongShift,
        WrongMask,
        LiveOut,
        Pinned,
        DeadStore,
        DeadWithLiveOut,
    ] {
        let mut f = fixture(case);
        assert!(!run(&mut f), "{case:?}");
    }
}
