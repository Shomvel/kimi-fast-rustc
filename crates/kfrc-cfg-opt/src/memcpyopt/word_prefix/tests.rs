use super::*;
use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::StackSlotDecl;
use kfrc_cfg_ir::verify::verify_function;

#[derive(Clone, Copy, Debug)]
enum Gap {
    None,
    Overwrite,
    Lifetime,
}

fn sample(n: u64, gap: Gap) -> (Function, ValueId) {
    let mut types = RecordedTypes::new();
    let layout = Some(SizeAlign { size: 8, align: 8 });
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        layout,
    );
    let byte = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let ptr = types.intern(TypeShape::PlaceAddress { pointee: word }, layout);
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "prefix",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let b = f.new_block();
    let dst = f.add_param(ptr, ValueFact::NonNull, 0);
    let value = f.add_param(word, ValueFact::Unknown, 0);
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias,
        is_indirect_ret: false,
    });
    let src = f.append_inst(
        b,
        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
        ptr,
        ValueFact::Unknown,
    );
    let len = f.add_const(ConstData::Scalar(n.into()));
    let count = f.append_inst(
        b,
        InstRec::new(Opcode::Const, AliasDomain::NONE, len.0, 0, 0),
        word,
        ValueFact::Const(n),
    );
    f.append_inst(
        b,
        InstRec::new(Opcode::Store, alias, 0, src.0, value.0),
        unit,
        ValueFact::Unknown,
    );
    match gap {
        Gap::Overwrite => {
            let zero = f.add_const(ConstData::Scalar(0));
            let x = f.append_inst(
                b,
                InstRec::new(Opcode::Const, AliasDomain::NONE, zero.0, 0, 0),
                byte,
                ValueFact::Const(0),
            );
            f.append_inst(
                b,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, src.0, x.0),
                unit,
                ValueFact::Unknown,
            );
        }
        Gap::Lifetime => {
            f.append_inst(
                b,
                InstRec::new(Opcode::StorageDead, alias, slot.0, 0, 0),
                unit,
                ValueFact::Unknown,
            );
        }
        Gap::None => {}
    }
    let (a, c) = f.push_extra(&[dst.0, src.0, count.0]);
    let copy = f.append_inst(
        b,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, a, c),
        unit,
        ValueFact::Unknown,
    );
    f.set_term(b, Terminator::Return(Some(value)));
    (f, copy)
}

#[test]
fn copies_exact_prefix_without_touching_neighbors() {
    let seed = 0xfeba_dc98_7654_3210u64;
    for n in 1..8 {
        for gap in [Gap::None, Gap::Overwrite] {
            let (before, copy) = sample(n, gap);
            let mut after = before.clone();
            forward_word_prefixes(&mut after);
            assert_eq!(after.inst(copy).is_dead(), matches!(gap, Gap::None));
            let mut expected = [0xa5; 11];
            expected[2..2 + n as usize].copy_from_slice(&seed.to_le_bytes()[..n as usize]);
            if matches!(gap, Gap::Overwrite) {
                expected[2] = 0;
            }
            for f in [&before, &after] {
                verify_function(f).unwrap();
                let mut mem = Memory::new();
                let buf = mem.alloc(expected.len(), 8);
                mem.write_bytes(buf, &[0xa5; 11]).unwrap();
                eval_function_with_memory(
                    f,
                    &[EvalValue::Scalar(buf + 2), EvalValue::Scalar(seed)],
                    &HashMap::default(),
                    &mut mem,
                )
                .unwrap();
                assert_eq!(
                    mem.read_bytes(buf, expected.len()).unwrap(),
                    &expected,
                    "{gap:?}, n={n}"
                );
            }
        }
    }
}

#[test]
fn prefix_stores_keep_explicit_or_recovered_destination_provenance() {
    let unique = AliasDomain::unique(1);
    for (pointer, access) in [
        (unique, AliasDomain::SHARED_UNKNOWN),
        (AliasDomain::NONE, unique),
    ] {
        let (mut f, copy) = sample(7, Gap::None);
        let dst = f.param_values[0];
        f.inst_mut(dst).alias = pointer;
        f.inst_mut(copy).alias = access;
        forward_word_prefixes(&mut f);
        let stores: Vec<_> = f.blocks[0].insts.iter().map(|&v| f.inst(v))
            .filter(|r| r.op == Opcode::Store && r.a == dst.0)
            .map(|r| (r.aux, r.alias)).collect();
        assert_eq!(stores, [(0, unique), (4, unique), (6, unique)]);
    }
}

#[test]
fn previous_lifetime_cannot_supply_bytes() {
    let (mut f, copy) = sample(6, Gap::Lifetime);
    forward_word_prefixes(&mut f);
    assert!(!f.inst(copy).is_dead());
}
