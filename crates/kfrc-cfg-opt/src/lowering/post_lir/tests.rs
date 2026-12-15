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
