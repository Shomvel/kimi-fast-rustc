use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TyId, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{ConstData, InstRec, ValueFact};
use kfrc_cfg_ir::verify::verify_function;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Hidden,
    ReadOnEquality,
    SharedSuccessor,
    DifferentConstant,
    DifferentOperand,
    SaturatedUses,
}

fn edge(f: &mut Function, block: BlockId, args: &[ValueId]) -> JumpTarget {
    JumpTarget {
        block,
        args: f.push_edge_args(args),
    }
}

fn literal(f: &mut Function, block: BlockId, ty: TyId, n: u64) -> ValueId {
    let c = f.add_const(ConstData::Scalar(n.into()));
    f.append_inst(
        block,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        ty,
        ValueFact::Const(n),
    )
}

// Two independently guarded predecessors choose arguments for the same join.
// One uses EQ, the other NE, and the join reverses the comparison operands.
fn check(case: Case) {
    let mut types = RecordedTypes::new();
    let u = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "guarded_args",
        FunctionAbi {
            args: vec![PassMode::Direct; 5],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u,
        types,
    );
    let [route, x, other_x, a, b] =
        [bit, u, u, u, u].map(|ty| f.add_param(ty, ValueFact::Unknown, 0));
    let [entry, left, right, join, equal, unequal] = std::array::from_fn(|_| f.new_block());
    let k = literal(&mut f, entry, u, 7);
    let retest_k = if case == Case::DifferentConstant {
        literal(&mut f, entry, u, 9)
    } else {
        k
    };
    let tag = f.add_block_param(join, u);
    let payload = f.add_block_param(join, u);
    let carried = f.add_block_param(unequal, u);
    let [t, e] = [left, right].map(|bb| edge(&mut f, bb, &[]));
    f.set_term(
        entry,
        Terminator::Branch {
            cond: route,
            then_target: t,
            else_target: e,
        },
    );
    let forwarded_tag = if case == Case::DifferentOperand {
        other_x
    } else {
        x
    };
    for (bb, op, yes, no) in [(left, BinaryOp::Eq, a, b), (right, BinaryOp::Ne, b, a)] {
        let cond = f.append_inst(
            bb,
            InstRec::binop(op, false, x.0, k.0),
            bit,
            ValueFact::Unknown,
        );
        let eq = edge(&mut f, join, &[k, yes]);
        let ne = edge(&mut f, join, &[forwarded_tag, no]);
        let (t, e) = if op == BinaryOp::Eq {
            (eq, ne)
        } else {
            (ne, eq)
        };
        f.set_term(
            bb,
            Terminator::Branch {
                cond,
                then_target: t,
                else_target: e,
            },
        );
    }
    let retest = f.append_inst(
        join,
        InstRec::binop(BinaryOp::Ne, false, retest_k.0, tag.0),
        bit,
        ValueFact::Unknown,
    );
    let t = edge(&mut f, unequal, &[payload]);
    let e = edge(&mut f, equal, &[]);
    f.set_term(
        join,
        Terminator::Branch {
            cond: retest,
            then_target: t,
            else_target: e,
        },
    );
    if case == Case::SharedSuccessor {
        let shared = edge(&mut f, unequal, &[k]);
        f.set_term(equal, Terminator::Goto(shared));
    } else {
        f.set_term(
            equal,
            Terminator::Return(Some(if case == Case::ReadOnEquality {
                payload
            } else {
                k
            })),
        );
    }
    // Count both occurrences of an operand and the use as an incoming edge
    // argument. Saturated u8 counts must not be used as an exact proof.
    let mut acc = carried;
    let n = if case == Case::SaturatedUses { 127 } else { 1 };
    for _ in 0..n {
        let pair = f.append_inst(
            unequal,
            InstRec::binop(BinaryOp::Add, false, payload.0, payload.0),
            u,
            ValueFact::Unknown,
        );
        acc = f.append_inst(
            unequal,
            InstRec::binop(BinaryOp::Add, false, pair.0, acc.0),
            u,
            ValueFact::Unknown,
        );
    }
    f.set_term(unequal, Terminator::Return(Some(acc)));

    verify_function(&f).unwrap();
    let original = f.clone();
    fold(&mut f);
    verify_function(&f).unwrap();
    for bb in [left, right] {
        assert_eq!(
            matches!(f.blocks[bb.index()].term, Terminator::Goto(_)),
            case == Case::Hidden,
            "case {case:?}, block {bb:?}"
        );
    }
    for route in [0, 1] {
        for x in [0, 7, 9, u64::MAX] {
            for other in [7, 9] {
                let (a, b) = (u64::MAX, 19);
                let (on_eq, on_ne) = if route == 1 { (a, b) } else { (b, a) };
                let payload = if x == 7 { on_eq } else { on_ne };
                let tag = if x != 7 && case == Case::DifferentOperand {
                    other
                } else {
                    x
                };
                let equal = tag
                    == if case == Case::DifferentConstant {
                        9
                    } else {
                        7
                    };
                let expected = if equal && case != Case::SharedSuccessor {
                    if case == Case::ReadOnEquality {
                        payload
                    } else {
                        7
                    }
                } else {
                    let carried = if equal { 7 } else { payload };
                    carried.wrapping_add(payload.wrapping_mul(n * 2))
                };
                let args = [route, x, other, a, b].map(EvalValue::Scalar);
                for body in [&original, &f] {
                    assert_eq!(
                        eval_function(body, &args, &Default::default())
                            .unwrap()
                            .value,
                        EvalValue::Scalar(expected),
                        "{case:?}: {args:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn coalesces_both_choices_with_hidden_payloads() {
    check(Case::Hidden);
}

#[test]
fn observable_payloads_and_mismatched_guards_preserve_each_choice() {
    for case in [
        Case::ReadOnEquality,
        Case::SharedSuccessor,
        Case::DifferentConstant,
        Case::DifferentOperand,
        Case::SaturatedUses,
    ] {
        check(case);
    }
}
