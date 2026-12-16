use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::StackSlotDecl;
use kfrc_cfg_ir::verify::verify_function;

#[test]
fn separate_a_repeated_tag_test_only_if_default_proves_zero() {
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let mut f = Function::new(
        "scan",
        FunctionAbi::direct(1),
        word,
        types,
    );
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, read, join, test, exit, skip, yes, no] = [(); 8].map(|_| f.new_block());
    let edge = |block| JumpTarget::empty(block);
    let [none, some, sentinel] = [0, 1, 42].map(|k| {
        let c = f.add_const(ConstData::Scalar(k));
        f.emit(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0), word)
    });
    let tag = f.add_block_param(join, word);
    let byte = f.add_block_param(join, word);
    let [empty, full] = [[none, sentinel], [some, x]].map(|pair| f.edge(join, &pair));
    f.set_term(entry, Terminator::branch(x, edge(read), empty));
    f.set_term(read, Terminator::Goto(full));
    f.set_term(
        join,
        Terminator::Switch {
            discriminant: tag,
            cases: vec![(1, edge(test))],
            otherwise: edge(exit),
        },
    );
    f.set_term(
        test,
        Terminator::Switch {
            discriminant: byte,
            cases: vec![(32, edge(skip))],
            otherwise: edge(exit),
        },
    );
    f.set_term(skip, Terminator::Return(Some(none)));
    f.set_term(yes, Terminator::Return(Some(byte)));
    f.set_term(no, Terminator::Return(Some(some)));
    f.set_term(exit, Terminator::branch(tag, edge(yes), edge(no)));
    for other in [none, sentinel] {
        f.set_edge_arg(empty.args.start as usize, other);
        let mut after = f.clone();
        thread_variant_branch_blocks(&mut after, &mut ForwardStats::default());
        after.recompute_uses();
        verify_function(&after).unwrap();
        assert_eq!(
            after.blocks[exit.index()].term == Terminator::Goto(edge(no)),
            other == none
        );
        for n in [0, 32, 65] {
            let run = |func| {
                eval_function(func, &[EvalValue::Scalar(n)], &HashMap::default())
                    .unwrap()
                    .value
            };
            assert_eq!(run(&f), run(&after));
        }
    }
}

#[test]
fn only_bypass_repacking_when_the_success_arm_cannot_observe_it() {
    let mut types = RecordedTypes::new();
    let word = types.intern_int(IntegerWidth::W64, false);
    let addr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
    let boolean = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new(
        "repack",
        FunctionAbi::direct(1),
        word,
        types,
    );
    let input = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, ok, err, head, join, done, fail] = [(); 7].map(|_| f.new_block());
    let edge = |block| JumpTarget::empty(block);
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias,
        is_indirect_ret: false,
    });
    let ptr = f.emit_slot_addr(entry, slot, alias, addr);
    let [a, b] = [4, 7].map(|n| {
        let c = f.add_const(ConstData::Scalar(n));
        f.emit(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0), word)
    });
    f.set_term(entry, Terminator::branch(input, edge(ok), edge(err)));
    let tag = f.add_block_param(head, word);
    for (bb, val) in [(ok, a), (err, b)] {
        let args = f.push_edge_args(&[val]);
        f.set_term(bb, Terminator::Goto(JumpTarget::new(head, args)));
    }
    f.emit_store(head, alias, ptr, 0, tag, word);
    let load = InstRec::load(alias, ptr, 0);
    let payload = f.emit(head, load, word);
    let compare = |f: &mut Function, bb, v: ValueId| {
        f.emit_binop(bb, BinaryOp::Ne, v, a, boolean)
    };
    let cond = compare(&mut f, head, tag);
    let [then_target, else_target] = [[tag, payload], [a, input]].map(|args| f.edge(join, &args));
    f.set_term(head, Terminator::branch(cond, then_target, else_target));
    let [status, residual] = [(); 2].map(|_| f.add_block_param(join, word));
    let cond = compare(&mut f, join, status);
    f.set_term(join, Terminator::branch(cond, edge(fail), edge(done)));
    f.set_term(fail, Terminator::Return(Some(residual)));
    for observer in 0..3 {
        let mut before = f.clone();
        let result = match observer {
            0 => input,
            1 => before.emit(done, load, word),
            _ => residual,
        };
        before.set_term(done, Terminator::Return(Some(result)));
        let mut after = before.clone();
        thread_variant_branch_blocks(&mut after, &mut ForwardStats::default());
        after.recompute_uses();
        verify_function(&after).unwrap();
        assert_eq!(
            matches!(after.blocks[ok.index()].term,Terminator::Goto(t) if t.block==done),
            observer == 0
        );
        for x in [0, 1, 9] {
            let eval = |f| {
                eval_function(f, &[EvalValue::Scalar(x)], &HashMap::default())
                    .unwrap()
                    .value
            };
            assert_eq!(eval(&before), eval(&after));
        }
    }
}
