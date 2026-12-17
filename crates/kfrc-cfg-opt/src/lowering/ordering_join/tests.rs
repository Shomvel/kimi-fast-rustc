use super::*;
use crate::reducers::{emit_scalar_const, plain_target};
use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{Terminator, inst_flags},
    verify::verify_function,
};

fn sample(signed: bool, op: BinaryOp) -> Function {
    let mut types = RecordedTypes::new();
    let key = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed,
    });
    let byte = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: true,
    });
    let wrapped = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: false,
    });
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let bit = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new(
        "lex",
        FunctionAbi::direct(4),
        bit,
        types,
    );
    let [a, b, c, d] = [(); 4].map(|_| f.add_param(key, ValueFact::Unknown, 0));
    let [head, tail, join] = [(); 3].map(|_| f.new_block());
    let merged = f.add_block_param(join, wrapped);
    let cast = |f: &mut Function, bb, v: ValueId, ty, kind| {
        f.emit_cast(bb, kind, v, ty)
    };
    for (bb, x, y) in [(head, a, b), (tail, c, d)] {
        let ord = f.emit(bb, InstRec::binop(BinaryOp::Cmp, signed, x.0, y.0), byte);
        let arg = cast(&mut f, bb, ord, wrapped, CastKind::Transmute);
        let to = f.edge(join, &[arg]);
        let term = if bb == head {
            let cond = f.emit_binop(head, BinaryOp::Ne, x, y, bit);
            Terminator::branch(cond, to, plain_target(tail))
        } else {
            Terminator::Goto(to)
        };
        f.set_term(bb, term);
    }
    let tag = cast(&mut f, join, merged, byte, CastKind::Transmute);
    let lo = f.emit(join, InstRec::extract_word(tag, 0), word);
    let order = cast(&mut f, join, lo, byte, CastKind::IntToInt);
    let zero = emit_scalar_const(&mut f, join, 0, byte);
    let result = f.emit(join, InstRec::binop(op, true, order.0, zero.0), bit);
    f.set_term(join, Terminator::Return(Some(result)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn lexicographic_order_survives_signed_boundaries_and_ties() {
    let keys = [0, 1, i64::MAX as u64, 1 << 63, u64::MAX];
    for signed in [true, false] {
        for op in [
            BinaryOp::Lt,
            BinaryOp::Le,
            BinaryOp::Gt,
            BinaryOp::Ge,
            BinaryOp::Ne,
            BinaryOp::Eq,
        ] {
            let before = sample(signed, op);
            let mut after = before.clone();
            assert!(fold(&mut after));
            let join = after.blocks.last().unwrap();
            assert!(join.insts.iter().all(|&v| {
                let r = after.inst(v);
                r.is_dead() || !matches!(r.op, Opcode::ExtractWord | Opcode::Cast)
            }));
            verify_function(&after).unwrap();
            super::super::post_lir::lir_cleanup(&mut after);
            after.analyze_cfg_and_uses();
            verify_function(&before).unwrap();
            verify_function(&after).unwrap();
            assert!(!after.insts().iter().any(|r| !r.is_dead()
                && r.op == Opcode::BinOp
                && decode_binop(r.aux) == BinaryOp::Cmp));
            for a in keys {
                for b in keys {
                    for c in keys {
                        for d in keys {
                            let args = [a, b, c, d].map(EvalValue::Scalar);
                            let run = |f: &Function| {
                                eval_function(f, &args, &Default::default()).unwrap().value
                            };
                            assert_eq!(run(&before), run(&after), "{signed} {op:?} {args:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn keep_observed_or_nonidentity_arms() {
    for mode in 0..9 {
        let mut f = sample(false, BinaryOp::Lt);
        let tail = f.blocks[1].insts[0];
        let edge = f.blocks[1].insts[1];
        let merged = f.blocks[2].params[0];
        let [tag, extract, cast, _, cmp] = f.blocks[2].insts[..].try_into().unwrap();
        match mode {
            0 => f.inst_mut(extract).aux = 1,
            1 => f.inst_mut(tag).flags |= inst_flags::PINNED,
            2 => f.inst_mut(edge).flags |= inst_flags::PINNED,
            3 => f.inst_mut(cmp).flags &= !inst_flags::SIGNED,
            4 => f.inst_mut(tail).aux = encode_binop(BinaryOp::Sub),
            5 => f.blocks[1].required_features = 1,
            _ => {
                let (bb, v) = match mode {
                    6 => (1, edge),
                    7 => (2, merged),
                    _ => (2, cast),
                };
                f.emit(BlockId(bb), InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, v.0, 0), f.ty(v));
            }
        }
        f.analyze_cfg_and_uses();
        assert!(!fold(&mut f), "case {mode}");
    }
}
