use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::verify::verify_function;

#[test]
fn select_on_a_copied_boolean_keeps_both_polarities() {
    for [yes, no] in [[0, 1], [1, 0], [1, 1], [0, 0]] {
        let mut types = RecordedTypes::new();
        let word = types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        });
        let bit = types.intern_shape(TypeShape::Bool);
        let mut f = Function::new(
            "copied_bool",
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let [x, y] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
        let bb = f.new_block();
        f.blocks[0].loop_depth = 1;
        let [a, b] = [yes, no].map(|n: u64| {
            let c = f.add_const(ConstData::Scalar(n.into()));
            f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                bit,
                ValueFact::Const(n),
            )
        });
        let mut add = |r, ty| f.append_inst(bb, r, ty, ValueFact::Unknown);
        let cond = add(InstRec::binop(BinaryOp::Le, false, x.0, y.0), bit);
        let nested = add(
            InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, a.0, b.0),
            bit,
        );
        let copy = add(
            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, nested.0, 0),
            bit,
        );
        let value = add(
            InstRec::new(Opcode::Select, AliasDomain::NONE, copy.0, x.0, y.0),
            word,
        );
        f.set_term(bb, Terminator::Return(Some(value)));
        f.recompute_uses();
        let original = f.clone();
        assert!(distribute_loop_selects(&mut f));
        lir_cleanup(&mut f);
        verify_function(&f).unwrap();
        assert!(f.inst(nested).is_dead() && f.inst(copy).is_dead());
        if yes != no {
            assert_eq!(f.inst(value).aux, cond.0);
        }
        for [x, y] in [[0, 1], [0, 0], [1, 0], [u64::MAX, 1], [2, u64::MAX]] {
            let run = |func| {
                eval_function(
                    func,
                    &[EvalValue::Scalar(x.into()), EvalValue::Scalar(y.into())],
                    &Default::default(),
                )
                .unwrap()
                .value
            };
            assert_eq!(run(&f), run(&original));
        }
    }
}

#[test]
fn bounded_tag_tests_preserve_wrapping_bias_and_the_default_arm() {
    use crate::reducers::{emit_scalar_const, intern_u64};
    use kfrc_cfg_ir::ir::encode_cast;
    for (base, limit, key, fallback) in [
        (2u64, 4, 2, 5),
        (254, 4, 3, 5),
        (3, 4, 4, 5),
        (2, 4, 7, 5),
        (2, 4, 2, 2),
    ] {
        for flipped in [false, true] {
            let mut types = RecordedTypes::new();
            let byte = types.intern_shape(TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            });
            let bit = types.intern_shape(TypeShape::Bool);
            let mut f = Function::new(
                "decode",
                FunctionAbi {
                    args: vec![PassMode::Direct],
                    ret: PassMode::Direct,
                    c_variadic: false,
                },
                byte,
                types,
            );
            let wide = intern_u64(&mut f);
            let x = f.add_param(byte, ValueFact::Unknown, 0);
            let [entry, a, b] = [(); 3].map(|_| f.new_block());
            let bias = emit_scalar_const(&mut f, entry, base, byte);
            let hi = emit_scalar_const(&mut f, entry, limit, byte);
            let other = emit_scalar_const(&mut f, entry, fallback, wide);
            let expected = emit_scalar_const(&mut f, entry, key, wide);
            let mut add = |r, ty| f.append_inst(entry, r, ty, ValueFact::Unknown);
            let low = add(InstRec::binop(BinaryOp::Sub, false, x.0, bias.0), byte);
            let op = if flipped { BinaryOp::Gt } else { BinaryOp::Le };
            let in_range = add(InstRec::binop(op, false, low.0, hi.0), bit);
            let val = add(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    low.0,
                    0,
                ),
                wide,
            );
            let (left, right) = if flipped { (other, val) } else { (val, other) };
            let tag = add(
                InstRec::new(
                    Opcode::Select,
                    AliasDomain::NONE,
                    in_range.0,
                    left.0,
                    right.0,
                ),
                wide,
            );
            let ne = add(InstRec::binop(BinaryOp::Ne, false, tag.0, expected.0), wide);
            let truth = add(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    ne.0,
                    0,
                ),
                bit,
            );
            let cond = add(
                InstRec::new(
                    Opcode::UnaryOp,
                    AliasDomain::NONE,
                    encode_unop(UnaryOp::Not),
                    truth.0,
                    0,
                ),
                bit,
            );
            let edge = |block| JumpTarget {
                block,
                args: Default::default(),
            };
            f.set_term(
                entry,
                Terminator::Branch {
                    cond,
                    then_target: edge(a),
                    else_target: edge(b),
                },
            );
            f.set_term(a, Terminator::Return(Some(bias)));
            f.set_term(b, Terminator::Return(Some(hi)));
            let original = f.clone();
            lir_cleanup(&mut f);
            assert_eq!(f.inst(cond).op, Opcode::BinOp);
            assert_eq!(decode_binop(f.inst(cond).aux), BinaryOp::Eq);
            let folded = crate::lowering::select_guard::niche::fold(&mut f);
            assert_eq!(folded, key <= limit && key != fallback);
            if folded {
                assert_eq!(f.inst(cond).a, x.0);
            }
            lir_cleanup(&mut f);
            verify_function(&f).unwrap();
            for byte in 0u64..=255 {
                let d = byte.wrapping_sub(base) & 255;
                let wanted = if (if d <= limit { d } else { fallback }) == key {
                    base
                } else {
                    limit
                };
                for fun in [&f, &original] {
                    let got = eval_function(fun, &[EvalValue::Scalar(byte)], &Default::default())
                        .unwrap()
                        .value
                        .as_u64()
                        .unwrap();
                    assert_eq!(got, wanted, "base={base} key={key} byte={byte}");
                }
            }
        }
    }
}
