use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::ConstData,
    verify::verify_function,
};

fn fixture(reverse: bool, truncate: bool) -> (Function, ValueId) {
    let mut types = RecordedTypes::new();
    let word = types.intern_int(IntegerWidth::W64, false);
    let byte = types.intern_int(IntegerWidth::W8, false);
    let bit = types.intern_bool();
    let abi = FunctionAbi::direct(4);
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
    f.set_term(entry, Terminator::Goto(JumpTarget::new(h, into)));
    let branch = |cond, yes, no| Terminator::branch(
        cond,
        JumpTarget::empty(yes),
        JumpTarget::empty(no),
    );
    let more = f.emit_binop(h, BinaryOp::Ne, left, zero, bit);
    f.set_term(h, branch(more, cmp, done));
    let test = f.emit_binop(cmp, BinaryOp::Ne, a, b, bit);
    f.set_term(cmp, branch(test, order, tie));
    f.set_term(tie, branch(tie_ok, next, fail));
    let against = f.emit_binop(order, BinaryOp::Ge, a, b, bit);
    f.set_term(
        order,
        if reverse {
            branch(against, next, fail)
        } else {
            branch(against, fail, next)
        },
    );
    let narrow = |f: &mut Function, v: ValueId, ty| {
        f.emit_cast(next, CastKind::IntToInt, v, ty)
    };
    let [x, y] = if truncate {
        [a, b].map(|v| narrow(&mut f, v, byte))
    } else {
        [a, b]
    };
    let cond = f.emit_binop(next, BinaryOp::Lt, y, x, bit);
    let max = f.emit(
        next,
        InstRec::select(cond, x, y),
        if truncate { byte } else { word },
    );
    let value = if truncate {
        narrow(&mut f, max, word)
    } else {
        max
    };
    let increment = f.emit_binop(next, BinaryOp::Add, value, sum, word);
    let dec = f.emit_binop(next, BinaryOp::Sub, left, one, word);
    let back = f.push_edge_args(&[dec, increment]);
    f.set_term(next, Terminator::Goto(JumpTarget::new(h, back)));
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
