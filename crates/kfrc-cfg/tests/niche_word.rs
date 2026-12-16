mod common;
use common::*;
use kfrc_cfg::opt::forward::{ForwardStats, promote_local_slots};
use kfrc_cfg::verify::verify_function_strict;

fn build(niche_start: u128, initialize: bool) -> Function {
    let (mut types, word, boolean, unit) = make_u64_types();
    let layout = Some(SizeAlign { size: 8, align: 8 });
    let ptr = types.intern(
        TypeShape::RawPointer {
            pointee: word,
            mutability: Mutability::Mut,
        },
        layout,
    );
    let option = types.intern(
        TypeShape::Adt {
            name: "Choice".into(),
        },
        layout,
    );
    types.enums.insert(
        option,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: word,
                offset: 0,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start,
            },
        },
    );
    types.record_semantic_enum(option, vec![0, 1]);
    let addr = types.intern(TypeShape::PlaceAddress { pointee: option }, layout);
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("optional_word", abi, option, types);
    let yes = f.add_param(boolean, ValueFact::Unknown, 0);
    let data = f.add_param(ptr, ValueFact::Unknown, 0);
    let entry = f.new_block();
    let some = f.new_block();
    let absent = f.new_block();
    let done = f.new_block();
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    let d = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: option,
        size: 8,
        align: 8,
        alias: d,
        is_indirect_ret: false,
    });
    let place = f.append_inst(
        entry,
        InstRec::new(Opcode::SlotAddr, d, slot.0, 0, 0),
        addr,
        ValueFact::NonNull,
    );
    let id = f.add_const(ConstData::Scalar(0));
    let zero = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
        word,
        ValueFact::Const(0),
    );
    f.blocks[entry.index()].term = Terminator::Branch {
        cond: yes,
        then_target: edge(some),
        else_target: edge(absent),
    };
    for (b, value) in [(some, data), (absent, zero)] {
        f.append_inst(
            b,
            InstRec::new(Opcode::Store, d, 0, place.0, value.0),
            unit,
            ValueFact::Unknown,
        );
        f.blocks[b.index()].term = Terminator::Goto(edge(done));
    }
    if !initialize {
        let skip = f.new_block();
        f.blocks[skip.index()].term = Terminator::Branch {
            cond: yes,
            then_target: edge(absent),
            else_target: edge(done),
        };
        f.blocks[entry.index()].term = Terminator::Branch {
            cond: yes,
            then_target: edge(some),
            else_target: edge(skip),
        };
    }
    let ret = f.append_inst(
        done,
        InstRec::new(Opcode::Load, d, 0, place.0, 0),
        option,
        ValueFact::Unknown,
    );
    f.blocks[done.index()].term = Terminator::Return(Some(ret));
    f.analyze_cfg_and_escapes();
    f
}

#[test]
fn nullable_word_merge_keeps_pointer_bits_and_the_null_variant() {
    let before = build(0, true);
    let mut after = before.clone();
    promote_local_slots(&mut after, &mut ForwardStats::default());
    after.analyze_cfg_and_escapes();
    verify_function_strict(&after).unwrap();
    assert!(
        !after
            .insts()
            .iter()
            .any(|r| !r.is_dead() && matches!(r.op, Opcode::Load | Opcode::Store))
    );
    for ptr in [1, 4096, 1u64 << 63, u64::MAX] {
        for cond in [0, 1] {
            let args = [EvalValue::Scalar(cond), EvalValue::Scalar(ptr)];
            for f in [&before, &after] {
                let v = eval_function(f, &args, &HashMap::default()).unwrap().value;
                assert_eq!(v.as_u64().unwrap(), if cond == 1 { ptr } else { 0 });
            }
        }
    }
}

#[test]
fn reject_different_niches_and_missing_store_edges() {
    for mut f in [build(1, true), build(0, false)] {
        promote_local_slots(&mut f, &mut ForwardStats::default());
        assert!(
            f.insts()
                .iter()
                .any(|r| !r.is_dead() && r.op == Opcode::Load)
        );
    }
}
