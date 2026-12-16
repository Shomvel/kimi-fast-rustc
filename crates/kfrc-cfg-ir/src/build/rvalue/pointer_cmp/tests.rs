use super::*;
use crate::eval::{EvalValue, eval_function};
use crate::verify::verify_function;
use kfrc_body::{BodyBuilder, IntegerWidth, LocalDecl, RecordedTypes, SizeAlign};

fn compare(op: BinaryOp) -> Function {
    let mut types = RecordedTypes::new();
    let element = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: false,
    });
    let slice = types.intern_shape(TypeShape::Slice { element });
    let ptr = types.intern(
        TypeShape::RawPointer {
            pointee: slice,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let ret = if op == BinaryOp::Cmp {
        types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        })
    } else {
        types.intern_shape(TypeShape::Bool)
    };
    let mut b = BodyBuilder::new(
        "wide_cmp",
        FunctionAbi {
            args: vec![PassMode::Pair; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        types,
    );
    let [dest, a, bp] = [ret, ptr, ptr].map(|ty| {
        Place::local(b.add_local(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            name: None,
        }))
    });
    b.set_arg_count(2);
    b.push_statement(StatementKind::Assign(
        dest,
        Rvalue::BinaryOp(op, Operand::Copy(a), Operand::Copy(bp)),
    ));
    b.finish_block(BodyTerm::Return, false);
    build_function(&b.finish()).unwrap()
}

#[test]
fn wide_pointer_relations_prioritize_data_then_unsigned_metadata() {
    use BinaryOp::*;
    let words = [0u64, 1, (1 << 63) - 1, 1 << 63, u64::MAX];
    let pairs: Vec<_> = words
        .into_iter()
        .flat_map(|a| words.map(|m| (a, m)))
        .collect();
    for op in [Eq, Ne, Lt, Le, Gt, Ge, Cmp] {
        let f = compare(op);
        verify_function(&f).unwrap();
        for &a in &pairs {
            for &b in &pairs {
                let expected = match op {
                    Eq => u64::from(a == b),
                    Ne => u64::from(a != b),
                    Lt => u64::from(a < b),
                    Le => u64::from(a <= b),
                    Gt => u64::from(a > b),
                    Ge => u64::from(a >= b),
                    Cmp => a.cmp(&b) as i8 as u64,
                    _ => unreachable!(),
                };
                let args = [a, b].map(|(ptr, len)| EvalValue::Slice { ptr, len });
                let actual = eval_function(&f, &args, &Default::default()).unwrap().value;
                assert_eq!(actual, EvalValue::Scalar(expected), "{a:?} {op:?} {b:?}");
            }
        }
    }
}
