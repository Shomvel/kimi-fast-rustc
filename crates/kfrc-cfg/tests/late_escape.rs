mod common;
use common::*;
use kfrc_cfg::ir::{BlockId, ValueId};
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

// Model a transparent state word: one loop exit updates it through a
// raw address, then an ordinary call observes the final state by reference.
fn call_accumulator() -> (Function, Function) {
    use kfrc_body::CastKind;
    use kfrc_cfg::ir::{CalleeDecl, encode_cast};
    let mut f = accumulator();
    let word = f.return_ty;
    let ptr = f.blocks[0].insts[2];
    let wrapper = f.types.intern(
        TypeShape::Adt {
            name: "State".into(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    f.slots[0].ty = wrapper;
    let addr = f.types.intern(
        TypeShape::PlaceAddress { pointee: wrapper },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let raw = f.types.intern(
        TypeShape::RawPointer {
            pointee: word,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    f.set_ty(ptr, addr);
    let st = f.blocks[2].insts.pop().unwrap();
    let unit = f.ty(st);
    f.append_inst(
        BlockId(2),
        InstRec::new(Opcode::Escape, AliasDomain::local(0), 0, ptr.0, 0),
        unit,
        ValueFact::Unknown,
    );
    let cast = f.append_inst(
        BlockId(2),
        InstRec::new(
            Opcode::Cast,
            AliasDomain::SHARED_UNKNOWN,
            encode_cast(CastKind::PtrToPtr),
            ptr.0,
            0,
        ),
        raw,
        ValueFact::Unknown,
    );
    f.inst_mut(st).a = cast.0;
    f.inst_mut(st).alias = AliasDomain::SHARED_UNKNOWN;
    f.blocks[2].insts.push(st);

    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut read = Function::new("observe", abi.clone(), word, f.types.clone());
    let p = read.add_param(addr, ValueFact::NonNull, 8);
    let entry = read.new_block();
    let v = read.append_inst(
        entry,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0),
        word,
        ValueFact::Unknown,
    );
    read.set_term(entry, Terminator::Return(Some(v)));

    let callee = f.add_callee(CalleeDecl {
        symbol: "observe".into(),
        abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (a, b) = f.push_extra(&[ptr.0]);
    let publish = f.blocks[3].insts[0];
    *f.inst_mut(publish) = InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee.0, a, b);
    f.set_ty(publish, word);
    f.set_term(BlockId(3), Terminator::Return(Some(publish)));
    f.analyze_cfg_and_uses();
    (f, read)
}

#[test]
fn terminal_call_observes_last_word_including_zero_trips() {
    let (original, read) = call_accumulator();
    let mut f = original.clone();
    // Forward reduction rebuilds blocks before refreshing summary flags.
    f.has_loops = false;
    let store = *f.blocks[2].insts.last().unwrap();
    let cast = ValueId(f.inst(store).a);
    assert_eq!(f.inst(cast).op, Opcode::Cast);
    f.inst_mut(cast).uses = 0;
    promote_local_slots(&mut f, &mut ForwardStats::default());
    f.analyze_cfg_and_uses();
    verify_function_strict(&f).unwrap();
    assert_eq!(loop_accesses(&f), 0);
    let mut callees = HashMap::default();
    callees.insert("observe".to_string(), &read);
    for n in [0, 1, 2, 7, 100] {
        for fun in [&original, &f] {
            let got = eval_function(fun, &[EvalValue::Scalar(n), EvalValue::Scalar(0)], &callees)
                .unwrap();
            assert_eq!(got.value.as_u64().unwrap(), 1 + n * (n + 1) / 2);
            assert_eq!(got.stats.calls_executed, 1);
        }
    }
}

#[test]
fn stale_single_use_does_not_hide_a_second_raw_pointer_consumer() {
    let (mut f, _) = call_accumulator();
    let store = *f.blocks[2].insts.last().unwrap();
    let cast = ValueId(f.inst(store).a);
    assert_eq!(f.inst(cast).uses, 1);
    f.append_inst(
        BlockId(2),
        InstRec::new(Opcode::Copy, AliasDomain::SHARED_UNKNOWN, 0, cast.0, 0),
        f.ty(cast),
        ValueFact::Unknown,
    );
    f.inst_mut(cast).uses = 1;
    promote_local_slots(&mut f, &mut ForwardStats::default());
    assert_eq!(loop_accesses(&f), 2);
}

#[test]
fn reject_observers_and_partial_writes_at_terminal_call() {
    let (base, _) = call_accumulator();
    let ptr = base.blocks[0].insts[2];
    let store = *base.blocks[2].insts.last().unwrap();
    let mut partial = base.clone();
    partial.inst_mut(store).aux = 1;
    let mut late = base.clone();
    late.set_term(BlockId(3), Terminator::Goto(edge(BlockId(4))));
    let v = late.append_inst(
        BlockId(4),
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, ptr.0, 0),
        late.return_ty,
        ValueFact::Unknown,
    );
    late.set_term(BlockId(4), Terminator::Return(Some(v)));
    let mut extra = base.clone();
    extra.append_inst(
        BlockId(2),
        InstRec::new(Opcode::Escape, AliasDomain::local(0), 0, ptr.0, 0),
        base.ty(store),
        ValueFact::Unknown,
    );
    let mut repeated = base.clone();
    let call = base.blocks[3].insts[0];
    repeated.append_inst(
        BlockId(3),
        base.inst(call),
        base.ty(call),
        ValueFact::Unknown,
    );
    for mut f in [partial, late, extra, repeated] {
        f.analyze_cfg_and_uses();
        promote_local_slots(&mut f, &mut ForwardStats::default());
        assert_eq!(loop_accesses(&f), 2);
    }
}

#[test]
fn promotion_splits_shared_argument_ranges_before_appending_values() {
    let mut f = accumulator();
    let Terminator::Goto(header) = f.blocks[0].term else {
        panic!()
    };
    let Terminator::Branch { cond, .. } = f.blocks[1].term else {
        panic!()
    };
    let zero = f.edge_arg_slice(header.args)[0];
    let n = f.param_values[0];
    let init = *f.blocks[0].insts.last().unwrap();
    let mut store = f.inst(init);
    assert_eq!(store.op, Opcode::Store);
    store.b = zero.0;
    let clear = f.new_block();
    f.append_inst(clear, store, f.ty(init), ValueFact::Unknown);
    f.set_term(clear, Terminator::Goto(header));
    let route = f.append_inst(
        BlockId(0),
        InstRec::binop(BinaryOp::Eq, false, n.0, zero.0),
        f.ty(cond),
        ValueFact::Unknown,
    );
    f.set_term(
        BlockId(0),
        Terminator::Branch {
            cond: route,
            then_target: edge(clear),
            else_target: header,
        },
    );
    f.analyze_cfg_and_escapes();
    let original = f.clone();
    promote_local_slots(&mut f, &mut ForwardStats::default());
    f.analyze_cfg_and_escapes();
    verify_function_strict(&f).unwrap();
    assert_eq!(loop_accesses(&f), 0);
    for n in [0, 1, 7, 30] {
        assert_eq!(run(&f, n), run(&original, n));
        assert_eq!(run(&f, n), if n == 0 { 0 } else { 1 + n * (n + 1) / 2 });
    }
}
