use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::encode_cast,
    verify::verify_function,
};

fn sample(op: BinaryOp, reverse: bool, stride: u32, different: bool, narrow: bool) -> Function {
    let mut types = RecordedTypes::new();
    let [word, u32ty, byte] =
        [IntegerWidth::W64, IntegerWidth::W32, IntegerWidth::W8].map(|width| {
            types.intern_shape(TypeShape::Int {
                width,
                signed: false,
            })
        });
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: byte });
    let flag = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new(
        "test",
        FunctionAbi {
            args: vec![PassMode::Direct; 4],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        flag,
        types,
    );
    let [p, q, a, b] = [ptr, ptr, word, word].map(|ty| f.add_param(ty, ValueFact::Unknown, 0));
    let entry = f.new_block();
    let mut op2 = |rec, ty| f.append_inst(entry, rec, ty, ValueFact::Unknown);
    let delta = op2(InstRec::binop(BinaryOp::Sub, false, a.0, b.0), word);
    let delta = if narrow {
        op2(
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                delta.0,
                0,
            ),
            u32ty,
        )
    } else {
        delta
    };
    let end = op2(
        InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, stride, p.0, delta.0),
        ptr,
    );
    let end = op2(
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::PtrToPtr),
            end.0,
            0,
        ),
        ptr,
    );
    let base = if different { q } else { p };
    let (l, r) = if reverse { (end, base) } else { (base, end) };
    let cond = op2(InstRec::binop(op, false, l.0, r.0), flag);
    f.set_term(entry, Terminator::Return(Some(cond)));
    f.analyze_cfg_and_uses();
    f
}
#[test]
fn only_cancel_the_identical_byte_base_at_full_width() {
    for op in [BinaryOp::Eq, BinaryOp::Ne] {
        for reverse in [false, true] {
            for (stride, different, narrow) in [
                (1, false, false),
                (2, false, false),
                (1, true, false),
                (1, false, true),
            ] {
                let before = sample(op, reverse, stride, different, narrow);
                let (after, _) = fused_forward_reduce(before.clone(), None, &NoCallees, false);
                let Terminator::Return(Some(value)) = after.blocks[0].term else {
                    panic!()
                };
                let cmp = after.inst(value);
                assert_eq!(cmp.op, Opcode::BinOp);
                assert_eq!(
                    matches!(
                        after.types.shape(after.ty(ValueId(cmp.a))),
                        TypeShape::Int { .. }
                    ),
                    stride == 1 && !different && !narrow
                );
                for f in [&before, &after] {
                    verify_function(f).unwrap();
                    for p in [32u64, u64::MAX - 1] {
                        for a in [0u64, 1, 1 << 32, 1 << 63, u64::MAX] {
                            for b in [0, 1, 1 << 32, u64::MAX] {
                                let q = p.wrapping_add(1);
                                let args = [p, q, a, b].map(EvalValue::Scalar);
                                let d = a.wrapping_sub(b);
                                let idx = if narrow { u64::from(d as u32) } else { d };
                                let eq = p.wrapping_add(idx.wrapping_mul(stride.into()))
                                    == if different { q } else { p };
                                let expected = u64::from(eq == (op == BinaryOp::Eq));
                                assert_eq!(
                                    eval_function(f, &args, &Default::default()).unwrap().value,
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
}
