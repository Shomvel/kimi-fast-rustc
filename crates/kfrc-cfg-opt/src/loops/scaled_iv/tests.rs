use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{ConstData, JumpTarget, Terminator, ValueFact};
use kfrc_cfg_ir::verify::verify_function;

fn loop_sum(initial: u64, different_latch: bool, offset: bool) -> Function {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "loop_sum",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let n = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, header, body, odd, even, exit] = std::array::from_fn(|_| f.new_block());
    let i = f.add_block_param(header, word);
    let acc = f.add_block_param(header, word);
    let literal = |f: &mut Function, x: u64| {
        let c = f.add_const(ConstData::Scalar(x.into()));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word,
            ValueFact::Const(x),
        )
    };
    let [zero, init, one, two, k] = [0, initial, 1, 2, 24].map(|x| literal(&mut f, x));
    let back = |f: &mut Function, from, val, sum| {
        let args = f.push_edge_args(&[val, sum]);
        f.set_term(
            from,
            Terminator::Goto(JumpTarget {
                block: header,
                args,
            }),
        );
    };
    let edge = |block| JumpTarget {
        block,
        args: Default::default(),
    };
    let op = |f: &mut Function, bb, code, a: ValueId, b: ValueId, ty| {
        f.append_inst(
            bb,
            InstRec::binop(code, false, a.0, b.0),
            ty,
            ValueFact::Unknown,
        )
    };
    back(&mut f, entry, init, zero);
    let cond = op(&mut f, header, BinaryOp::Lt, i, n, bit);
    f.set_term(
        header,
        Terminator::Branch {
            cond,
            then_target: edge(body),
            else_target: edge(exit),
        },
    );
    let next = op(&mut f, body, BinaryOp::Add, i, one, word);
    let first = op(&mut f, body, BinaryOp::Mul, i, k, word);
    let (first, second) = if offset {
        let start = op(&mut f, body, BinaryOp::Add, n, first, word);
        let end = op(&mut f, body, BinaryOp::Add, start, k, word);
        (start, end)
    } else {
        (first, op(&mut f, body, BinaryOp::Mul, next, k, word))
    };
    let total = op(&mut f, body, BinaryOp::Add, acc, first, word);
    let total = op(&mut f, body, BinaryOp::Add, total, second, word);
    let parity = op(&mut f, body, BinaryOp::BitAnd, i, one, word);
    f.set_term(
        body,
        Terminator::Branch {
            cond: parity,
            then_target: edge(odd),
            else_target: edge(even),
        },
    );
    back(&mut f, odd, next, total);
    let alt = if different_latch {
        op(&mut f, even, BinaryOp::Add, i, two, word)
    } else {
        next
    };
    back(&mut f, even, alt, total);
    f.set_term(exit, Terminator::Return(Some(acc)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    f
}

#[test]
fn carry_product_only_if_every_latch_advances_together() {
    for (start, skip) in [(0, false), (1, false), (0, true)] {
        for offset in [false, true] {
            let before = loop_sum(start, skip, offset);
            let mut after = before.clone();
            assert_eq!(reduce(&mut after), start == 0 && !skip);
            after.recompute_uses();
            for f in [&before, &after] {
                verify_function(f).unwrap();
                for n in [0, 1, 2, 3, 9, 31] {
                    let mut i = start;
                    let mut expected = 0;
                    while i < n {
                        expected += (2 * i + 1) * 24 + if offset { 2 * n } else { 0 };
                        i += if skip && i % 2 == 0 { 2 } else { 1 };
                    }
                    let run =
                        eval_function(f, &[EvalValue::Scalar(n)], &Default::default()).unwrap();
                    assert_eq!(run.value, EvalValue::Scalar(expected));
                }
            }
        }
    }
}
