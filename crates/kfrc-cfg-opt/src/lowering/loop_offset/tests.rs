use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, eval_function},
    ir::{ConstData, JumpTarget, inst_flags},
    verify::verify_function,
};

fn sample(unchecked: bool) -> Function {
    let mut types = RecordedTypes::new();
    let ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "offset",
        FunctionAbi {
            args: vec![PassMode::Direct; 4],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ty,
        types,
    );
    let [len, end, start, count] = [(); 4].map(|_| f.add_param(ty, ValueFact::Unknown, 0));
    let [entry, head, latch, exit] = [(); 4].map(|_| f.new_block());
    let [zero, one] = [0, 1].map(|k| {
        let c = f.add_const(ConstData::Scalar(k));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            ty,
            ValueFact::Const(k as u64),
        )
    });
    let [cur, left, acc, pos] = [(); 4].map(|_| f.add_block_param(head, ty));
    let op = |f: &mut Function, bb, code, a: ValueId, b: ValueId| {
        f.append_inst(
            bb,
            InstRec::binop(code, false, a.0, b.0),
            ty,
            ValueFact::Unknown,
        )
    };
    let sum = op(&mut f, head, BinaryOp::Add, acc, pos);
    let more = f.append_inst(
        head,
        InstRec::binop(BinaryOp::Ne, false, left.0, zero.0),
        bit,
        ValueFact::Unknown,
    );
    let edge = |block| JumpTarget {
        block,
        args: Default::default(),
    };
    f.set_term(
        head,
        Terminator::Branch {
            cond: more,
            then_target: edge(latch),
            else_target: edge(exit),
        },
    );
    let next = op(&mut f, latch, BinaryOp::Add, cur, one);
    let dec = op(&mut f, latch, BinaryOp::Sub, left, one);
    for (block, cursor, n, total) in [(entry, start, count, zero), (latch, next, dec, sum)] {
        let sub = if unchecked {
            BinaryOp::SubUnchecked
        } else {
            BinaryOp::Sub
        };
        let remaining = op(&mut f, block, sub, end, cursor);
        let value = op(&mut f, block, sub, len, remaining);
        let args = f.push_edge_args(&[cursor, n, total, value]);
        f.set_term(block, Terminator::Goto(JumpTarget { block: head, args }));
    }
    f.set_term(exit, Terminator::Return(Some(sum)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn wrapping_base_preserves_every_position() {
    for unchecked in [false, true] {
        let before = sample(unchecked);
        let mut after = before.clone();
        assert!(fold(&mut after));
        for g in [&before, &after] {
            verify_function(g).unwrap();
            for len in [0u64, 1, 17, 64, u64::MAX] {
                for end in [0u64, 64, 1 << 63, u64::MAX] {
                    for d in [0, 1, 7, 16, 63] {
                        for n in [0, 1, 4, 15] {
                            if unchecked && (end < d || len < d || d < n) {
                                continue;
                            }
                            let start = end.wrapping_sub(d);
                            let args = [len, end, start, n].map(EvalValue::Scalar);
                            let expected = (0..=n).fold(0u64, |s, i| {
                                s.wrapping_add(len.wrapping_sub(d).wrapping_add(i))
                            });
                            assert_eq!(
                                eval_function(g, &args, &Default::default()).unwrap().value,
                                EvalValue::Scalar(expected),
                                "{args:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn skip_shared_pinned_or_different_bases() {
    for case in 0..5 {
        let mut f = sample(false);
        let x = offset(&f, BlockId(0)).unwrap();
        let y = offset(&f, BlockId(2)).unwrap();
        match case {
            0 => f.inst_mut(y.value).a = x.cursor.0,
            1 => f.inst_mut(y.remaining).a = x.cursor.0,
            2 => f.inst_mut(y.remaining).flags |= inst_flags::PINNED,
            3 => f.inst_mut(x.value).flags |= inst_flags::PINNED,
            _ => f.set_term(BlockId(3), Terminator::Return(Some(x.remaining))),
        }
        assert!(!fold(&mut f), "{case}");
    }
}
