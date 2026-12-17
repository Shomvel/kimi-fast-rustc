mod common;
use common::*;
use kfrc_cfg::ir::{BlockId, ValueId};
use kfrc_cfg::opt::loops::{FullUnrollBudget, LoopOptStats, run_full_unroll};

fn edge(f: &mut Function, block: BlockId, args: &[ValueId]) -> JumpTarget {
    f.edge(block, args)
}

fn scan(bounded: bool, implicit_exit: bool) -> Function {
    let (types, word, boolean, _) = make_u64_types();
    let abi = FunctionAbi::direct(3);
    let mut f = Function::new("first_match", abi, word, types);
    let [base, count, key] = std::array::from_fn(|i| {
        let v = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, i as u32, 0, 0), word);
        f.param_values.push(v);
        f.param_tys.push(word);
        v
    });
    let [entry, head, body, latch, exit, early] = std::array::from_fn(|_| f.new_block());
    let konstant = |f: &mut Function, n| {
        let id = f.add_const(ConstData::Scalar(n));
        f.emit(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0), word)
    };
    let one = konstant(&mut f, 1);
    let eight = konstant(&mut f, 8);
    let len = if bounded {
        let mask = konstant(&mut f, 7);
        f.emit_binop(entry, BinaryOp::BitAnd, count, mask, word)
    } else {
        eight
    };
    let end = f.emit(entry, InstRec::index_addr(AliasDomain::NONE, base, len, 1), word);
    let enter = edge(&mut f, head, &[base]);
    f.blocks[entry.index()].term = Terminator::Goto(enter);
    let iv = f.add_block_param(head, word);
    let cmp = f.emit_binop(head, BinaryOp::Ne, end, iv, boolean);
    let yes = edge(&mut f, body, &[]);
    let no = edge(&mut f, exit, &[end]);
    f.blocks[head.index()].term = Terminator::branch(cmp, yes, no);
    let hit = f.emit_binop(body, BinaryOp::Eq, iv, key, boolean);
    let next = f.emit_binop(body, BinaryOp::Add, iv, one, word);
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
    f.blocks[body.index()].term = Terminator::branch(hit, yes, no);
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
fn bounded_division_keeps_early_exits_and_lifts_implicit_results() {
    use kfrc_cfg::ir::inst_flags;
    for (op, stride) in [(BinaryOp::Div, 10), (BinaryOp::Shr, 3)] {
        for flipped in [false, true] {
            let (types, word, boolean, unit) = make_u64_types();
            let mut f = Function::new("digits", FunctionAbi::direct(1), word, types);
            let input = f.add_param(word, ValueFact::UnsignedRange { min: 0, max: 4095 }, 0);
            let [entry, head, body, exit] = std::array::from_fn(|_| f.new_block());
            let [zero, one, cap, step] = [0, 1, 4, stride].map(|n| f.emit_scalar(entry, n, word));
            let [n, digits] = [(); 2].map(|_| f.add_block_param(head, word));
            f.blocks[entry.index()].term = Terminator::Goto(f.edge(head, &[input, zero]));
            let cmp = if flipped { BinaryOp::Eq } else { BinaryOp::Ne };
            let cond = f.emit_binop(head, cmp, n, zero, boolean);
            let leave = f.edge(exit, &[n]);
            f.set_term(head, Terminator::branch_on(cond, !flipped, JumpTarget::empty(body), leave));
            let mut check = InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, digits.0, cap.0);
            check.flags |= inst_flags::PINNED;
            f.emit(body, check, unit);
            let next = f.emit_binop(body, op, n, step, word);
            let count = f.emit_binop(body, BinaryOp::Add, digits, one, word);
            f.blocks[body.index()].term = Terminator::Goto(f.edge(head, &[next, count]));
            let rest = f.add_block_param(exit, word);
            let result = f.emit_binop(exit, BinaryOp::Add, digits, rest, word);
            f.set_term(exit, Terminator::Return(Some(result)));
            f.analyze_cfg_and_uses();

            let original = f.clone();
            let mut stats = LoopOptStats::default();
            run_full_unroll(&mut f, FullUnrollBudget::HOT_LOOP, true, &mut stats);
            assert_eq!(stats.loops_unrolled, 1);
            f.analyze_cfg_and_uses();
            assert!(!f.has_loops);
            verify_function(&f).unwrap();
            for input in [0, 1, 7, 8, 9, 10, 63, 64, 99, 100, 511, 512, 999, 1000, 4095] {
                let run = |g: &Function| {
                    eval_function(g, &[EvalValue::Scalar(input)], &HashMap::default()).unwrap().value
                };
                assert_eq!(run(&f), run(&original), "{op:?}, flipped={flipped}, n={input}");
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

// A latch predicate is not necessarily dead after the unroller replaces
// the branch. Exercise each kind of non-branch use independently.
#[test]
fn runtime_unroll_preserves_latch_values() {
    use kfrc_body::Simd128Op;
    use kfrc_cfg::ir::DomTree;
    use kfrc_cfg::opt::loops::run_runtime_unroll;
    #[derive(Clone, Copy, Debug)]
    enum Use {
        Body,
        Back,
        Exit,
        LiveOut,
        PreviousSum,
    }
    for usage in [
        Use::Body,
        Use::Back,
        Use::Exit,
        Use::LiveOut,
        Use::PreviousSum,
    ] {
        for vector in [false, true] {
            let (types, word, boolean, unit) = make_u64_types();
            let abi = FunctionAbi::direct(2);
            let ret = if matches!(usage, Use::PreviousSum) {
                word
            } else {
                boolean
            };
            let mut f = Function::new("observe_latch", abi, ret, types);
            let n = f.add_param(word, ValueFact::Unknown, 0);
            let base = f.add_param(word, ValueFact::Unknown, 0);
            let [pre, head, exit] = std::array::from_fn(|_| f.new_block());
            let mut literal = |ty, k: u64| {
                let id = f.add_const(ConstData::Scalar(k.into()));
                f.append_inst(
                    pre,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
                    ty,
                    ValueFact::Const(k),
                )
            };
            let zero = literal(word, 0);
            let one = literal(word, 1);
            let no = literal(boolean, 0);
            let iv = f.add_block_param(head, word);
            let prev = f.add_block_param(head, boolean);
            let acc = f.add_block_param(head, word);
            let enter = edge(&mut f, head, &[zero, no, zero]);
            f.set_term(pre, Terminator::Goto(enter));
            let next = f.emit_binop(head, BinaryOp::Add, iv, one, word);
            let cond = f.emit_binop(head, BinaryOp::Lt, next, n, boolean);
            let index = if vector {
                let ty = f.intern_simd_ty(word, 2);
                let vec = f.emit(head, InstRec::vec_unary(Simd128Op::Splat64, iv), ty);
                f.emit(head, InstRec::vec_unary(Simd128Op::ExtractLane0, vec), word)
            } else {
                iv
            };
            let dst = f.emit(head, InstRec::index_addr(AliasDomain::NONE, base, index, 1), word);
            let flag = if matches!(usage, Use::Body) {
                cond
            } else {
                prev
            };
            f.emit_store(head, AliasDomain::SHARED_UNKNOWN, dst, 0, flag, unit);
            let arg = if matches!(usage, Use::Back) { cond } else { no };
            let sum = f.emit_binop(head, BinaryOp::Add, acc, next, word);
            let back = edge(&mut f, head, &[next, arg, sum]);
            let (leave, result) = match usage {
                Use::Exit => (
                    edge(&mut f, exit, &[cond]),
                    f.add_block_param(exit, boolean),
                ),
                Use::PreviousSum => (edge(&mut f, exit, &[acc]), f.add_block_param(exit, word)),
                Use::LiveOut => (edge(&mut f, exit, &[]), cond),
                _ => (edge(&mut f, exit, &[]), no),
            };
            f.set_term(head, Terminator::branch(cond, back, leave));
            f.set_term(exit, Terminator::Return(Some(result)));
            f.analyze_cfg_and_escapes();
            verify_function(&f).unwrap();
            let dom = DomTree::build(&f);
            let mut stats = LoopOptStats::default();
            run_runtime_unroll(
                &mut f,
                &dom,
                true,
                false,
                &mut HashSet::default(),
                &mut stats,
            );
            assert_eq!(stats.loops_runrolled, 1);
            verify_function(&f).unwrap();
            for n in 1..=17 {
                let mut mem = Memory::new();
                let ptr = mem.alloc(n, 1);
                let args = [n as u64, ptr].map(EvalValue::Scalar);
                let out =
                    eval_function_with_memory(&f, &args, &HashMap::default(), &mut mem).unwrap();
                let expected = if matches!(usage, Use::PreviousSum) {
                    n * (n - 1) / 2
                } else {
                    0
                };
                assert_eq!(out.value, EvalValue::Scalar(expected as u64));
                let expected: Vec<_> = (0..n)
                    .map(|i| {
                        u8::from(match usage {
                            Use::Body => i + 1 < n,
                            Use::Back => i > 0,
                            _ => false,
                        })
                    })
                    .collect();
                assert_eq!(
                    mem.read_bytes(ptr, n).unwrap(),
                    expected,
                    "{usage:?}, vector={vector}, n={n}"
                );
            }
        }
    }
}
