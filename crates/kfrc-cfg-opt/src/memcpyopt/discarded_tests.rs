use crate::memcpyopt::sink_discarded_copies;
use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{
    ConstData, Function, InstRec, JumpTarget, Opcode, StackSlotDecl, Terminator,
    ValueFact,
};
use kfrc_cfg_ir::verify::verify_function;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Eligible,
    Short,
    InterveningStore,
    SharedConsumer,
    ReadBeforeDead,
    Forward,
    Clobbered,
    Fork,
    ForkClobbered,
}

fn check(case: Case, eq: bool) {
    let mut tys = RecordedTypes::new();
    let word = tys.intern_int(IntegerWidth::W64, false);
    let record = tys.intern_adt("Packet", 16, 8);
    let ptr = tys.intern(
        TypeShape::PlaceAddress { pointee: record },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = tys.intern_bool();
    let unit = tys.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "consume_snapshot",
        FunctionAbi::direct(3),
        word,
        tys,
    );
    let none = AliasDomain::NONE;
    let entry = f.new_block();
    let dispatch = f.new_block();
    let discarded = f.new_block();
    let consumer = f.new_block();
    let mut slot = |i| {
        let local = AliasDomain::local(i);
        let id = f.add_slot(StackSlotDecl {
            ty: record,
            size: 16,
            align: 8,
            alias: local,
            is_indirect_ret: false,
        });
        let addr = f.emit_slot_addr(entry, id, local, ptr);
        (local, id, addr)
    };
    let (a, _, src) = slot(0);
    let (b, id, dst) = slot(1);
    let fork = matches!(case, Case::Fork | Case::ForkClobbered);
    let forward = fork || matches!(case, Case::Forward | Case::Clobbered);
    let (c, _, output) = slot(2);
    let tag = f.add_param(word, ValueFact::Unknown, 0);
    let payload = f.add_param(word, ValueFact::Unknown, 0);
    let use_alt = f.add_param(bit, ValueFact::Unknown, 0);
    let mut lit = |x: u64| {
        let c = f.add_const(ConstData::Scalar(x.into()));
        f.append_inst(entry, InstRec::new(Opcode::Const, none, c.0, 0, 0), word, ValueFact::Const(x))
    };
    let zero = lit(0);
    let sentinel = lit(67);
    let count = lit(if case == Case::Short { 8 } else { 16 });
    let prefix = lit(8);
    for (alias, addr, off, val) in [
        (a, src, 0, payload),
        (a, src, 8, tag),
        (b, dst, 0, sentinel),
        (b, dst, 8, sentinel),
    ] {
        if forward && addr == dst {
            continue;
        }
        f.emit_store(entry, alias, addr, off, val, unit);
    }
    let edge = |block| JumpTarget::empty(block);
    f.set_term(
        entry,
        if case == Case::SharedConsumer {
            Terminator::branch(use_alt, edge(consumer), edge(dispatch))
        } else {
            Terminator::Goto(edge(dispatch))
        },
    );
    let (args, n) = f.push_extra(&[dst.0, src.0, count.0]);
    f.emit(dispatch, InstRec::new(Opcode::CopyBytes, b, 1, args, n), unit);
    if case == Case::InterveningStore {
        f.emit_store(dispatch, b, dst, 8, zero, unit);
    }
    let (base, domain) = if forward { (src, a) } else { (dst, b) };
    let tag_read = f.emit_load(if fork { entry } else { dispatch }, domain, base, 8, word);
    let op = if eq { BinaryOp::Eq } else { BinaryOp::Ne };
    let cond = f.emit_binop(dispatch, op, tag_read, zero, bit);
    let (t, e) = if eq {
        (discarded, consumer)
    } else {
        (consumer, discarded)
    };
    f.set_term(dispatch, Terminator::branch(cond, edge(t), edge(e)));
    let result = if forward {
        let (args, n) = f.push_extra(&[output.0, dst.0, count.0]);
        f.emit(discarded, InstRec::new(Opcode::CopyBytes, c, 1, args, n), unit);
        f.emit_load(discarded, c, output, 0, word)
    } else if case == Case::ReadBeforeDead {
        f.emit_load(discarded, b, dst, 0, word)
    } else {
        zero
    };
    f.emit(discarded, InstRec::new(Opcode::StorageDead, none, id.0, 0, 0), unit);
    f.set_term(discarded, Terminator::Return(Some(result)));
    if matches!(case, Case::Clobbered | Case::ForkClobbered) {
        f.emit_store(consumer, a, src, 0, sentinel, unit);
    }
    let (alias, from) = if fork {
        let (args, n) = f.push_extra(&[output.0, dst.0, prefix.0]);
        f.emit(consumer, InstRec::new(Opcode::CopyBytes, c, 1, args, n), unit);
        (c, output)
    } else {
        (b, dst)
    };
    let out = f.emit_load(consumer, alias, from, 0, word);
    f.set_term(consumer, Terminator::Return(Some(out)));

    let orig = f.clone();
    sink_discarded_copies(&mut f);
    verify_function(&orig).unwrap();
    verify_function(&f).unwrap();
    for tag in [0, 1, u64::MAX] {
        for payload in [23, u64::MAX] {
            for alternate in [false, true] {
                let bypass = case == Case::SharedConsumer && alternate;
                let dead = !bypass
                    && match case {
                        Case::Short => false, // The short copy doesn't touch the tag.
                        Case::InterveningStore => true,
                        _ => tag == 0,
                    };
                let expected = if bypass {
                    67
                } else if dead && case != Case::ReadBeforeDead && !forward {
                    0
                } else {
                    payload
                };
                let args = [tag, payload, u64::from(alternate)].map(EvalValue::Scalar);
                let before = eval_function(&orig, &args, &HashMap::default()).unwrap();
                let after = eval_function(&f, &args, &HashMap::default()).unwrap();
                assert_eq!(before.value, EvalValue::Scalar(expected));
                assert_eq!(
                    after.value, before.value,
                    "{case:?} tag={tag} alternate={alternate}"
                );
                let saved = u64::from(
                    matches!(case, Case::Forward | Case::Fork) || dead && case == Case::Eligible,
                );
                assert_eq!(
                    after.stats.instructions_executed + saved,
                    before.stats.instructions_executed
                );
            }
        }
    }
}

#[test]
fn copy_runs_only_when_the_snapshot_survives() {
    for eq in [true, false] {
        check(Case::Eligible, eq);
        check(Case::Forward, eq);
        check(Case::Clobbered, eq);
        check(Case::Fork, eq);
        check(Case::ForkClobbered, eq);
    }
}

#[test]
fn moving_a_snapshot_requires_coverage_and_no_other_observers() {
    for case in [
        Case::Short,
        Case::InterveningStore,
        Case::SharedConsumer,
        Case::ReadBeforeDead,
    ] {
        check(case, true);
    }
}
