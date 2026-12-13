use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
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
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, read, join, test, exit, skip, yes, no] = [(); 8].map(|_| f.new_block());
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    let [none, some, sentinel] = [0, 1, 42].map(|k| {
        let c = f.add_const(ConstData::Scalar(k));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word,
            ValueFact::Unknown,
        )
    });
    let tag = f.add_block_param(join, word);
    let byte = f.add_block_param(join, word);
    let [empty, full] = [[none, sentinel], [some, x]].map(|pair| JumpTarget {
        block: join,
        args: f.push_edge_args(&pair),
    });
    f.set_term(
        entry,
        Terminator::Branch {
            cond: x,
            then_target: edge(read),
            else_target: empty,
        },
    );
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
    f.set_term(
        exit,
        Terminator::Branch {
            cond: tag,
            then_target: edge(yes),
            else_target: edge(no),
        },
    );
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
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let addr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
    let boolean = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new(
        "repack",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let input = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, ok, err, head, join, done, fail] = [(); 7].map(|_| f.new_block());
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias,
        is_indirect_ret: false,
    });
    let ptr = f.append_inst(
        entry,
        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
        addr,
        ValueFact::NonNull,
    );
    let [a, b] = [4, 7].map(|n| {
        let c = f.add_const(ConstData::Scalar(n));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word,
            ValueFact::Unknown,
        )
    });
    f.set_term(
        entry,
        Terminator::Branch {
            cond: input,
            then_target: edge(ok),
            else_target: edge(err),
        },
    );
    let tag = f.add_block_param(head, word);
    for (bb, val) in [(ok, a), (err, b)] {
        let args = f.push_edge_args(&[val]);
        f.set_term(bb, Terminator::Goto(JumpTarget { block: head, args }));
    }
    f.append_inst(
        head,
        InstRec::new(Opcode::Store, alias, 0, ptr.0, tag.0),
        word,
        ValueFact::Unknown,
    );
    let load = InstRec::new(Opcode::Load, alias, 0, ptr.0, 0);
    let payload = f.append_inst(head, load, word, ValueFact::Unknown);
    let compare = |f: &mut Function, bb, v: ValueId| {
        f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Ne, false, v.0, a.0),
            boolean,
            ValueFact::Unknown,
        )
    };
    let cond = compare(&mut f, head, tag);
    let [then_target, else_target] = [[tag, payload], [a, input]].map(|args| JumpTarget {
        block: join,
        args: f.push_edge_args(&args),
    });
    f.set_term(
        head,
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        },
    );
    let [status, residual] = [(); 2].map(|_| f.add_block_param(join, word));
    let cond = compare(&mut f, join, status);
    f.set_term(
        join,
        Terminator::Branch {
            cond,
            then_target: edge(fail),
            else_target: edge(done),
        },
    );
    f.set_term(fail, Terminator::Return(Some(residual)));
    for observer in 0..3 {
        let mut before = f.clone();
        let result = match observer {
            0 => input,
            1 => before.append_inst(done, load, word, ValueFact::Unknown),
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
