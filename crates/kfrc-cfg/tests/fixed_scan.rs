mod common;
use common::*;
use kfrc_cfg::ir::{BlockId, ValueId};
use kfrc_cfg::opt::loops::{FullUnrollBudget, LoopOptStats, run_full_unroll};

fn edge(f: &mut Function, block: BlockId, args: &[ValueId]) -> JumpTarget {
    JumpTarget {
        block,
        args: f.push_edge_args(args),
    }
}

fn scan(bounded: bool, implicit_exit: bool) -> Function {
    let (types, word, boolean, _) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 3],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("first_match", abi, word, types);
    let [base, count, key] = std::array::from_fn(|i| {
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, i as u32, 0, 0),
            word,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(word);
        v
    });
    let [entry, head, body, latch, exit, early] = std::array::from_fn(|_| f.new_block());
    let konstant = |f: &mut Function, n| {
        let id = f.add_const(ConstData::Scalar(n));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            word,
            ValueFact::Unknown,
        )
    };
    let one = konstant(&mut f, 1);
    let eight = konstant(&mut f, 8);
    let len = if bounded {
        let mask = konstant(&mut f, 7);
        f.append_inst(
            entry,
            InstRec::binop(BinaryOp::BitAnd, false, count.0, mask.0),
            word,
            ValueFact::Unknown,
        )
    } else {
        eight
    };
    let end = f.append_inst(
        entry,
        InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, base.0, len.0),
        word,
        ValueFact::Unknown,
    );
    let enter = edge(&mut f, head, &[base]);
    f.blocks[entry.index()].term = Terminator::Goto(enter);
    let iv = f.add_block_param(head, word);
    let cmp = f.append_inst(
        head,
        InstRec::binop(BinaryOp::Ne, false, end.0, iv.0),
        boolean,
        ValueFact::Unknown,
    );
    let yes = edge(&mut f, body, &[]);
    let no = edge(&mut f, exit, &[end]);
    f.blocks[head.index()].term = Terminator::Branch {
        cond: cmp,
        then_target: yes,
        else_target: no,
    };
    let hit = f.append_inst(
        body,
        InstRec::binop(BinaryOp::Eq, false, iv.0, key.0),
        boolean,
        ValueFact::Unknown,
    );
    let next = f.append_inst(
        body,
        InstRec::binop(BinaryOp::Add, false, iv.0, one.0),
        word,
        ValueFact::Unknown,
    );
    let yes = if implicit_exit {
        edge(&mut f, early, &[])
    } else {
        edge(&mut f, early, &[iv])
    };
    // Exercise both an intermediate early exit and an early exit on the latch.
    let no = if bounded {
        edge(&mut f, latch, &[])
    } else {
        edge(&mut f, head, &[next])
    };
    f.blocks[body.index()].term = Terminator::Branch {
        cond: hit,
        then_target: yes,
        else_target: no,
    };
    if bounded {
        let back = edge(&mut f, head, &[next]);
        f.blocks[latch.index()].term = Terminator::Goto(back);
    }
    let out = f.add_block_param(exit, word);
    f.blocks[exit.index()].term = Terminator::Return(Some(out));
    let val = if implicit_exit {
        iv
    } else {
        f.add_block_param(early, word)
    };
    f.blocks[early.index()].term = Terminator::Return(Some(val));
    // Include a large CFG: the unroll budget belongs to this loop.
    for _ in 0..150 {
        f.new_block();
    }
    f.analyze_cfg_and_escapes();
    f
}

#[test]
fn each_unrolled_exit_gets_its_iteration_arguments() {
    for bounded in [false, true] {
        let original = scan(bounded, false);
        let mut f = original.clone();
        let mut stats = LoopOptStats::default();
        run_full_unroll(&mut f, FullUnrollBudget::HOT_LOOP, false, &mut stats);
        assert_eq!(stats.loops_unrolled, 1);
        f.analyze_cfg_and_escapes();
        assert!(!f.has_loops);
        verify_function(&f).unwrap();
        for len in 0..=8 {
            for key in 99..110 {
                let args = [100, len, key].map(EvalValue::Scalar);
                let reference = eval_function(&original, &args, &HashMap::default()).unwrap();
                assert_eq!(
                    eval_function(&f, &args, &HashMap::default()).unwrap().value,
                    reference.value
                );
            }
        }
    }
}

#[test]
fn implicit_early_exit_live_out_prevents_unroll() {
    let mut f = scan(false, true);
    let mut stats = LoopOptStats::default();
    run_full_unroll(&mut f, FullUnrollBudget::HOT_LOOP, false, &mut stats);
    assert_eq!(stats.loops_unrolled, 0);
}
