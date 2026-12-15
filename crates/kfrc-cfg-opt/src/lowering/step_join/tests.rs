use super::*;
use crate::reducers::plain_target;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{JumpTarget, encode_cast, inst_flags},
    verify::verify_function,
};

fn sample(unchecked: bool) -> Function {
    let mut types = RecordedTypes::new();
    let w = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "cursor",
        FunctionAbi {
            args: vec![PassMode::Direct; 4],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        w,
        types,
    );
    let [base, len, start, choice] = [(); 4].map(|_| f.add_param(w, ValueFact::Unknown, 0));
    let [entry, head, choose, left, right, join, exit] = [(); 7].map(|_| f.new_block());
    let index = f.add_block_param(head, w);
    let next = f.add_block_param(join, w);
    let args = f.push_edge_args(&[start]);
    f.set_term(entry, Terminator::Goto(JumpTarget { block: head, args }));
    let put = |f: &mut Function, b, op, aux, a: ValueId, d: ValueId| {
        f.append_inst(
            b,
            InstRec::new(op, AliasDomain::NONE, aux, a.0, d.0),
            w,
            ValueFact::Unknown,
        )
    };
    let end = put(&mut f, head, Opcode::IndexAddr, 1, base, len);
    let cond = f.append_inst(
        head,
        InstRec::binop(BinaryOp::Eq, false, index.0, start.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(
        head,
        Terminator::Branch {
            cond,
            then_target: plain_target(choose),
            else_target: plain_target(exit),
        },
    );

    f.set_term(
        choose,
        Terminator::Branch {
            cond: choice,
            then_target: plain_target(left),
            else_target: plain_target(right),
        },
    );
    for (p, step) in [(left, 1), (right, 4)] {
        let v = put(&mut f, p, Opcode::FieldAddr, step, base, ValueId(0));
        let args = f.push_edge_args(&[v]);
        f.set_term(p, Terminator::Goto(JumpTarget { block: join, args }));
    }
    let val = put(
        &mut f,
        join,
        Opcode::Cast,
        encode_cast(CastKind::IntToInt),
        next,
        ValueId(0),
    );
    let op = |f: &mut Function, op, x: ValueId, y: ValueId| {
        f.append_inst(
            join,
            InstRec::binop(op, false, x.0, y.0),
            w,
            ValueFact::Unknown,
        )
    };
    let rest = op(
        &mut f,
        if unchecked {
            BinaryOp::SubUnchecked
        } else {
            BinaryOp::Sub
        },
        end,
        val,
    );
    let delta = op(&mut f, BinaryOp::Sub, len, rest);
    let result = op(&mut f, BinaryOp::Add, index, delta);
    let args = f.push_edge_args(&[result]);
    f.set_term(join, Terminator::Goto(JumpTarget { block: head, args }));
    f.set_term(exit, Terminator::Return(Some(index)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn same_distance_across_word_boundaries() {
    for unchecked in [true, false] {
        let before = sample(unchecked);
        let mut after = before.clone();
        assert!(fold(&mut after));
        super::super::post_lir::lir_cleanup(&mut after);
        after.analyze_cfg_and_uses();
        assert!(
            after.blocks[5]
                .insts
                .iter()
                .all(|&v| after.inst(v).is_dead())
        );
        for g in [&before, &after] {
            verify_function(g).unwrap();
            for base in [0u64, 1, 1 << 63, u64::MAX - 2, u64::MAX] {
                for len in [0, 1, 3, 4, 99, u64::MAX] {
                    for start in [0u64, 1, u64::MAX - 2, u64::MAX] {
                        for (choice, n) in [(0, 4), (1, 1)] {
                            if unchecked && base.wrapping_add(len) < base.wrapping_add(n) {
                                continue;
                            }
                            let args = [base, len, start, choice].map(EvalValue::Scalar);
                            assert_eq!(
                                eval_function(g, &args, &Default::default()).unwrap().value,
                                EvalValue::Scalar(start.wrapping_add(n))
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn keep_other_bases_live_cursors_and_feature_edges() {
    for mode in 0..9 {
        let mut f = sample(false);
        let end = f.blocks[1].insts[0];
        let field = f.blocks[3].insts[0];
        let param = f.blocks[5].params[0];
        let [cast, rest, delta, sum] = f.blocks[5].insts[..].try_into().unwrap();
        let other = f.param_values[2];
        match mode {
            0 => f.inst_mut(field).a = other.0,
            1 => f.inst_mut(end).aux = 2,
            2 => f.inst_mut(delta).a = other.0,
            3 => f.inst_mut(rest).flags |= inst_flags::PINNED,
            4 => f.inst_mut(cast).flags |= inst_flags::PINNED,
            5 => f.blocks[4].required_features = 1,
            6 => f.inst_mut(sum).flags |= inst_flags::SIGNED,
            7 => f.inst_mut(field).aux = u32::MAX,
            _ => {
                f.append_inst(
                    BlockId(5),
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, param.0, 0),
                    f.ty(param),
                    ValueFact::Unknown,
                );
            }
        }
        f.analyze_cfg_and_uses();
        assert!(!fold(&mut f), "case {mode}");
    }
}
