use super::*;
use kfrc_body::{BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{ConstData, InstRec, JumpTarget, ValueFact};
use kfrc_cfg_ir::verify::verify_function;

#[test]
fn guard_polarity_and_payload_lifetime() {
    for direct in [false, true] {
        for wide_bool in [false, true] {
            let mut types = RecordedTypes::new();
            let ty = types.intern_shape(TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            });
            let bit = types.intern_shape(TypeShape::Bool);
            let mut f = Function::new(
                "guarded_payload",
                FunctionAbi::direct(1),
                ty,
                types,
            );
            let x = f.add_param(ty, ValueFact::Unknown, 0);
            let [entry, yes, no, join] = std::array::from_fn(|_| f.new_block());
            let phi = f.add_block_param(join, ty);
            let [zero, one, limit, error] = [0u64, 1, 10, 81].map(|k| {
                let c = f.add_const(ConstData::Scalar(k.into()));
                f.append_inst(
                    entry,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                    ty,
                    ValueFact::Const(k),
                )
            });
            let cmp = f.emit_binop(entry, BinaryOp::Lt, x, limit, bit);
            let cond = if wide_bool {
                f.emit_cast(entry, CastKind::IntToInt, cmp, ty)
            } else {
                cmp
            };
            let (a, b) = if direct { (one, zero) } else { (zero, one) };
            let tag =
                f.emit(entry, InstRec::select(cond, a, b), ty);
            let payload = f.emit(entry, InstRec::select(cmp, x, error), ty);
            let edge = |block| JumpTarget::new(block, Default::default());
            let (t, e) = if direct { (yes, no) } else { (no, yes) };
            f.set_term(entry, Terminator::branch(tag, edge(t), edge(e)));
            for (bb, k) in [(yes, limit), (no, one)] {
                let val = f.emit_binop(bb, BinaryOp::Add, payload, k, ty);
                let args = f.push_edge_args(&[val]);
                f.set_term(bb, Terminator::Goto(JumpTarget::new(join, args)));
            }
            // At the confluence the payload may come from either side.
            let result = f.emit_binop(join, BinaryOp::Add, phi, payload, ty);
            f.set_term(join, Terminator::Return(Some(result)));
            let before = f.clone();
            fold(&mut f);
            assert!(
                matches!(f.blocks[entry.index()].term,Terminator::Branch{cond,..} if cond==cmp)
            );
            assert_eq!(f.inst(result).b, payload.0);
            for (bb, chosen) in [(yes, x), (no, error)] {
                assert_eq!(f.inst(f.blocks[bb.index()].insts[0]).a, chosen.0);
            }
            verify_function(&before).unwrap();
            verify_function(&f).unwrap();
            for n in 0..=255 {
                let run = |f| {
                    eval_function(f, &[EvalValue::Scalar(n)], &Default::default())
                        .unwrap()
                        .value
                };
                assert_eq!(run(&before), run(&f));
            }
        }
    }
}

#[test]
fn selected_integer_is_nonzero_only_under_the_proven_comparison() {
    for (op, swapped, can_fold) in [
        (BinaryOp::Gt, false, true),
        (BinaryOp::Le, true, true),
        (BinaryOp::Lt, false, false), // x == 0 takes the unproven arm
        (BinaryOp::Ge, true, false),
    ] {
        let mut types = RecordedTypes::new();
        let ty = types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        });
        let bit = types.intern_shape(TypeShape::Bool);
        let mut f = Function::new(
            "branch_on_select",
            FunctionAbi::direct(1),
            ty,
            types,
        );
        let x = f.add_param(ty, ValueFact::Unknown, 0);
        let [entry, yes, no] = std::array::from_fn(|_| f.new_block());
        let [zero, k] = [0u64, 128].map(|n| {
            let c = f.add_const(ConstData::Scalar(n.into()));
            f.append_inst(
                entry,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                ty,
                ValueFact::Const(n),
            )
        });
        let guard = f.emit_binop(entry, op, x, k, bit);
        let (t, e) = if swapped { (zero, x) } else { (x, zero) };
        let v = f.emit(entry, InstRec::select(guard, t, e), ty);
        let edge = |block| JumpTarget::new(block, Default::default());
        f.set_term(entry, Terminator::branch(v, edge(yes), edge(no)));
        f.set_term(yes, Terminator::Return(Some(v)));
        f.set_term(no, Terminator::Return(Some(k)));
        let original = f.clone();
        crate::lowering::post_lir::lir_cleanup(&mut f);
        verify_function(&f).unwrap();
        let Terminator::Branch { cond, .. } = f.blocks[0].term else {
            panic!()
        };
        assert_eq!(cond, if can_fold { guard } else { v });
        for n in 0..=255 {
            let run = |f| {
                eval_function(f, &[EvalValue::Scalar(n)], &Default::default())
                    .unwrap()
                    .value
            };
            assert_eq!(run(&original), run(&f));
        }
    }
}

#[test]
fn sentinel_payload_only_on_the_proven_edge() {
    for flipped in [false, true] {
        for equal in [false, true] {
            for proven in [false, true] {
                let mut types = RecordedTypes::new();
                let ty = types.intern_shape(TypeShape::Int {
                    width: IntegerWidth::W8,
                    signed: false,
                });
                let bit = types.intern_shape(TypeShape::Bool);
                let mut f = Function::new(
                    "maybe_byte",
                    FunctionAbi::direct(2),
                    ty,
                    types,
                );
                let guard = f.add_param(bit, ValueFact::Unknown, 0);
                let x = f.add_param(
                    ty,
                    if proven {
                        ValueFact::UnsignedRange { min: 0, max: 254 }
                    } else {
                        ValueFact::Unknown
                    },
                    0,
                );
                let [entry, yes, no, good, bad] = [(); 5].map(|_| f.new_block());
                let [k, len, zero] = [255u64, 8, 0].map(|value| {
                    let c = f.add_const(ConstData::Scalar(value.into()));
                    f.append_inst(
                        entry,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                        ty,
                        ValueFact::Const(value),
                    )
                });
                let select = |f: &mut Function, cond: ValueId, a: ValueId, b: ValueId| {
                    f.emit(entry, InstRec::select(cond, a, b), ty)
                };
                let (tag, n) = if flipped {
                    (
                        select(&mut f, guard, k, x),
                        select(&mut f, guard, zero, len),
                    )
                } else {
                    (
                        select(&mut f, guard, x, k),
                        select(&mut f, guard, len, zero),
                    )
                };
                let nonempty = f.emit_binop(entry, BinaryOp::Ne, tag, k, bit);
                let actual = select(&mut f, nonempty, n, zero);
                let op = if equal { BinaryOp::Eq } else { BinaryOp::Ne };
                let cmp = f.emit_binop(entry, op, k, tag, bit);
                let edge = |block| JumpTarget::new(block, Default::default());
                let (t, e) = if equal { (no, yes) } else { (yes, no) };
                f.set_term(entry, Terminator::branch(cmp, edge(t), edge(e)));
                let check = f.emit_binop(yes, BinaryOp::Eq, actual, len, bit);
                f.set_term(yes, Terminator::branch(check, edge(good), edge(bad)));
                f.set_term(no, Terminator::Return(Some(actual)));
                f.set_term(good, Terminator::Return(Some(len)));
                f.set_term(bad, Terminator::Return(Some(k)));
                let original = f.clone();
                assert!(niche::fold(&mut f));
                let Terminator::Branch { cond, .. } = f.blocks[entry.index()].term else {
                    panic!()
                };
                assert_eq!(cond, if proven { guard } else { cmp });
                assert_eq!(f.inst(check).a, len.0);
                crate::lowering::post_lir::lir_cleanup(&mut f);
                verify_function(&f).unwrap();
                for b in 0..=1 {
                    for byte in 0..=if proven { 254 } else { 255 } {
                        let args = [EvalValue::Scalar(b), EvalValue::Scalar(byte)];
                        let run = |fun| {
                            eval_function(fun, &args, &Default::default())
                                .unwrap()
                                .value
                                .as_u64()
                                .unwrap()
                        };
                        assert_eq!(run(&f), run(&original));
                        assert_eq!(
                            run(&f),
                            if (b != 0) != flipped && byte != 255 {
                                8
                            } else {
                                0
                            }
                        );
                    }
                }
            }
        }
    }
}
