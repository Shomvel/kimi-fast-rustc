mod common;
use common::*;
use kfrc_cfg::ir::BlockId;
use kfrc_cfg::opt::forward::{ForwardStats, promote_local_slots};
use kfrc_cfg::verify::verify_function_strict;

fn edge(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::EMPTY,
    }
}

// Publish a pointer through an external argument, then observe the word through
// that pointer. The only direct accesses to the accumulator precede publication.
fn accumulator() -> Function {
    let (mut types, word, boolean, unit) = make_u64_types();
    let addr = types.intern(
        TypeShape::PlaceAddress { pointee: word },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let out = types.intern(
        TypeShape::PlaceAddress { pointee: addr },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("publish_acc", abi, word, types);
    let n = f.add_param(word, ValueFact::Unknown, 0);
    let result = f.add_param(out, ValueFact::NonNull, 8);
    let local = AliasDomain::local(0);
    let none = AliasDomain::NONE;
    let shared = AliasDomain::SHARED_UNKNOWN;
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias: local,
        is_indirect_ret: false,
    });
    let entry = f.new_block();
    let header = f.new_block();
    let body = f.new_block();
    let publish = f.new_block();
    let read = f.new_block();
    let iv = f.add_block_param(header, word);
    let c0 = f.add_const(ConstData::Scalar(0));
    let c1 = f.add_const(ConstData::Scalar(1));
    let zero = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, none, c0.0, 0, 0),
        word,
        ValueFact::Const(0),
    );
    let one = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, none, c1.0, 0, 0),
        word,
        ValueFact::Const(1),
    );
    let ptr = f.append_inst(
        entry,
        InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
        addr,
        ValueFact::NonNull,
    );
    f.append_inst(
        entry,
        InstRec::new(Opcode::Store, local, 0, ptr.0, one.0),
        unit,
        ValueFact::Unknown,
    );
    f.blocks[entry.index()].term = Terminator::Goto(JumpTarget {
        block: header,
        args: f.push_edge_args(&[zero]),
    });
    let cond = f.append_inst(
        header,
        InstRec::new(Opcode::BinOp, none, encode_binop(BinaryOp::Lt), iv.0, n.0),
        boolean,
        ValueFact::Unknown,
    );
    f.blocks[header.index()].term = Terminator::Branch {
        cond,
        then_target: edge(body),
        else_target: edge(publish),
    };
    let acc = f.append_inst(
        body,
        InstRec::new(Opcode::Load, local, 0, ptr.0, 0),
        word,
        ValueFact::Unknown,
    );
    let next = f.append_inst(
        body,
        InstRec::new(
            Opcode::BinOp,
            none,
            encode_binop(BinaryOp::Add),
            iv.0,
            one.0,
        ),
        word,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        body,
        InstRec::new(
            Opcode::BinOp,
            none,
            encode_binop(BinaryOp::Add),
            acc.0,
            next.0,
        ),
        word,
        ValueFact::Unknown,
    );
    f.append_inst(
        body,
        InstRec::new(Opcode::Store, local, 0, ptr.0, sum.0),
        unit,
        ValueFact::Unknown,
    );
    f.blocks[body.index()].term = Terminator::Goto(JumpTarget {
        block: header,
        args: f.push_edge_args(&[next]),
    });
    f.append_inst(
        publish,
        InstRec::new(Opcode::Store, shared, 0, result.0, ptr.0),
        unit,
        ValueFact::Unknown,
    );
    f.blocks[publish.index()].term = Terminator::Goto(edge(read));
    let escaped = f.append_inst(
        read,
        InstRec::new(Opcode::Load, shared, 0, result.0, 0),
        addr,
        ValueFact::Unknown,
    );
    let value = f.append_inst(
        read,
        InstRec::new(Opcode::Load, shared, 0, escaped.0, 0),
        word,
        ValueFact::Unknown,
    );
    f.blocks[read.index()].term = Terminator::Return(Some(value));
    f.analyze_cfg_and_escapes();
    f
}

fn run(f: &Function, n: u64) -> u64 {
    let mut memory = Memory::new();
    let result = memory.alloc(8, 8);
    eval_function_with_memory(
        f,
        &[EvalValue::Scalar(n), EvalValue::Scalar(result)],
        &HashMap::default(),
        &mut memory,
    )
    .unwrap()
    .value
    .as_u64()
    .unwrap()
}

fn loop_accesses(f: &Function) -> usize {
    f.blocks[2]
        .insts
        .iter()
        .filter(|&&v| {
            let r = f.inst(v);
            !r.is_dead() && matches!(r.op, Opcode::Load | Opcode::Store)
        })
        .count()
}

#[test]
fn write_back_at_publication_even_on_zero_trips() {
    let original = accumulator();
    let mut f = original.clone();
    promote_local_slots(&mut f, &mut ForwardStats::default());
    f.analyze_cfg_and_escapes();
    verify_function_strict(&f).unwrap();
    assert_eq!(loop_accesses(&f), 0);
    for n in [0, 1, 2, 7, 100] {
        assert_eq!(run(&f, n), run(&original, n));
        assert_eq!(run(&f, n), 1 + n * (n + 1) / 2);
    }
}

#[test]
fn retain_memory_if_published_pointers_can_observe_new_accesses() {
    let mut f = accumulator();
    let ptr = f.blocks[0].insts[2];
    let ty = f.ty(f.blocks[0].insts[0]);
    let v = f.append_inst(
        BlockId(4),
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, ptr.0, 0),
        ty,
        ValueFact::Unknown,
    );
    f.blocks[4].term = Terminator::Return(Some(v));
    promote_local_slots(&mut f, &mut ForwardStats::default());
    assert_eq!(loop_accesses(&f), 2);
}

#[test]
fn reject_fresh_uninitialized_lifetime() {
    let mut f = accumulator();
    let init = *f.blocks[0].insts.last().unwrap();
    let ty = f.ty(init);
    f.append_inst(
        BlockId(0),
        InstRec::new(Opcode::StorageLive, AliasDomain::local(0), 0, 0, 0),
        ty,
        ValueFact::Unknown,
    );
    promote_local_slots(&mut f, &mut ForwardStats::default());
    assert_eq!(loop_accesses(&f), 2);
}
