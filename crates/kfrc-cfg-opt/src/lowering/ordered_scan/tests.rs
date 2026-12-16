use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{ConstData, RangeU32, encode_cast},
    verify::verify_function,
};

fn fixture(reverse: bool, truncate: bool) -> (Function, ValueId) {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let byte = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 4],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("ordered", abi, word, types);
    let [a, b, n] = [(); 3].map(|_| f.add_param(word, ValueFact::Unknown, 0));
    let tie_ok = f.add_param(bit, ValueFact::Unknown, 0);
    let [entry, h, cmp, tie, order, next, fail, done] = [(); 8].map(|_| f.new_block());
    let [zero, one] = [0, 1].map(|k| {
        let id = f.add_const(ConstData::Scalar(k));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            word,
            ValueFact::Const(k as u64),
        )
    });
    let left = f.add_block_param(h, word);
    let sum = f.add_block_param(h, word);
    let into = f.push_edge_args(&[n, zero]);
    f.set_term(
        entry,
        Terminator::Goto(JumpTarget {
            block: h,
            args: into,
        }),
    );
    let branch = |cond, yes, no| Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: yes,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: no,
            args: RangeU32::EMPTY,
        },
    };
    let more = f.append_inst(
        h,
        InstRec::binop(BinaryOp::Ne, false, left.0, zero.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(h, branch(more, cmp, done));
    let test = f.append_inst(
        cmp,
        InstRec::binop(BinaryOp::Ne, false, a.0, b.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(cmp, branch(test, order, tie));
    f.set_term(tie, branch(tie_ok, next, fail));
    let against = f.append_inst(
        order,
        InstRec::binop(BinaryOp::Ge, false, a.0, b.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(
        order,
        if reverse {
            branch(against, next, fail)
        } else {
            branch(against, fail, next)
        },
    );
    let narrow = |f: &mut Function, v: ValueId, ty| {
        f.append_inst(
            next,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                v.0,
                0,
            ),
            ty,
            ValueFact::Unknown,
        )
    };
    let [x, y] = if truncate {
        [a, b].map(|v| narrow(&mut f, v, byte))
    } else {
        [a, b]
    };
    let cond = f.append_inst(
        next,
        InstRec::binop(BinaryOp::Lt, false, y.0, x.0),
        bit,
        ValueFact::Unknown,
    );
    let max = f.append_inst(
        next,
        InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, x.0, y.0),
        if truncate { byte } else { word },
        ValueFact::Unknown,
    );
    let value = if truncate {
        narrow(&mut f, max, word)
    } else {
        max
    };
    let increment = f.append_inst(
        next,
        InstRec::binop(BinaryOp::Add, false, value.0, sum.0),
        word,
        ValueFact::Unknown,
    );
    let dec = f.append_inst(
        next,
        InstRec::binop(BinaryOp::Sub, false, left.0, one.0),
        word,
        ValueFact::Unknown,
    );
    let back = f.push_edge_args(&[dec, increment]);
    f.set_term(
        next,
        Terminator::Goto(JumpTarget {
            block: h,
            args: back,
        }),
    );
    f.set_term(fail, Terminator::Return(Some(left)));
    f.set_term(done, Terminator::Return(Some(sum)));
    f.analyze_cfg_and_uses();
    (f, max)
}

#[test]
fn fast_edge_preserves_ties_direction_and_narrowing() {
    for reverse in [false, true] {
        for narrow in [false, true] {
            let (mut f, val) = fixture(reverse, narrow);
            let before = f.clone();
            assert!(fold(&mut f));
            assert_eq!(
                f.inst(val).op,
                if narrow { Opcode::Select } else { Opcode::Copy }
            );
            crate::lowering::post_lir::lir_cleanup(&mut f);
            f.analyze_cfg_and_uses();
            verify_function(&f).unwrap();
            let inputs = [0, 1, 254, 255, 256, 257, 1 << 63, u64::MAX];
            for a in inputs {
                for b in inputs {
                    for n in [0, 1, 3] {
                        for tie in [0, 1] {
                            let args = [a, b, n, tie].map(EvalValue::Scalar);
                            let eval =
                                |g| eval_function(g, &args, &Default::default()).unwrap().value;
                            assert_eq!(
                                eval(&before),
                                eval(&f),
                                "{args:?} reverse={reverse} narrow={narrow}"
                            );
                        }
                    }
                }
            }
        }
    }
}
