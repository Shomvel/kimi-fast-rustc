mod common;

use common::*;
use kfrc_body::CastKind;
use kfrc_cfg::SirFunction;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;

fn project(op: BinaryOp, signed: bool, part: usize) -> Function {
    let mut types = RecordedTypes::new();
    let int = types.intern_int(IntegerWidth::W128, signed);
    let flag = types.intern_bool();
    let word = types.intern_int(IntegerWidth::W64, false);
    let tuple = types.intern(
        TypeShape::Tuple(vec![int, flag]),
        Some(SizeAlign {
            size: 32,
            align: 16,
        }),
    );
    types.record_aggregate(
        tuple,
        AggregateLayout {
            fields: vec![
                FieldLayout { ty: int, offset: 0 },
                FieldLayout {
                    ty: flag,
                    offset: 16,
                },
            ],
            variants: vec![],
        },
    );
    let abi = FunctionAbi::fixed(vec![PassMode::Pair; 2], PassMode::Direct);
    let mut b = BodyBuilder::new("project_checked", abi, types);
    let [ret, a, c, tmp, high] = [word, int, int, tuple, int].map(|ty| {
        Place::local(b.add_local(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            name: None,
        }))
    });
    b.set_arg_count(2);
    b.push_statement(StatementKind::Assign(
        tmp,
        Rvalue::BinaryOp(op, Operand::Copy(a), Operand::Copy(c)),
    ));
    // eval_machine exposes RAX, so project each of the three words independently.
    let field = if part == 2 { (1, flag) } else { (0, int) };
    let mut src = Operand::Copy(Place {
        local: tmp.local,
        projection: b.add_projection(vec![ProjectionElem::Field(FieldIndex(field.0), field.1)]),
    });
    if part == 1 {
        let shift = b.add_constant(Constant {
            ty: word,
            kind: ConstantKind::Scalar(64),
        });
        b.push_statement(StatementKind::Assign(
            high,
            Rvalue::BinaryOp(BinaryOp::Shr, src, Operand::Constant(shift)),
        ));
        src = Operand::Copy(high);
    }
    b.push_statement(StatementKind::Assign(
        ret,
        Rvalue::Cast(CastKind::IntToInt, src, word),
    ));
    b.finish_block(BodyTerm::Return, false);
    build_function(&b.finish()).unwrap()
}

fn native(op: BinaryOp, signed: bool, a: u128, b: u128) -> [u64; 3] {
    let (v, ov) = match op {
        BinaryOp::AddWithOverflow if !signed => a.overflowing_add(b),
        BinaryOp::SubWithOverflow if !signed => a.overflowing_sub(b),
        BinaryOp::MulWithOverflow if !signed => a.overflowing_mul(b),
        _ => {
            let (a, b) = (a as i128, b as i128);
            let (v, ov) = match op {
                BinaryOp::AddWithOverflow => a.overflowing_add(b),
                BinaryOp::SubWithOverflow => a.overflowing_sub(b),
                BinaryOp::MulWithOverflow => a.overflowing_mul(b),
                _ => unreachable!(),
            };
            (v as u128, ov)
        }
    };
    [v as u64, (v >> 64) as u64, u64::from(ov)]
}

#[test]
fn raw_wide_checked_is_interpretable_but_not_a_machine_pair() {
    let mut types = RecordedTypes::new();
    let int = types.intern_int(IntegerWidth::W128, false);
    let pair = types.intern_adt("checked", 32, 16);
    let mut f = Function::new("checked", FunctionAbi::direct(0), pair, types);
    let bb = f.new_block();
    let a = f.emit_scalar(bb, 1 << 127, int);
    let b = f.emit_scalar(bb, 3, int);
    let op = encode_binop(BinaryOp::MulWithOverflow);
    let rec = InstRec::new(Opcode::CheckedBinOp, AliasDomain::NONE, op, a.0, b.0);
    let v = f.emit(bb, rec, pair);
    f.set_term(bb, Terminator::Return(Some(v)));
    let result = eval_function(&f, &[], &HashMap::default()).unwrap();
    assert_eq!(
        result.value,
        EvalValue::Aggregate(vec![EvalValue::Scalar128(1 << 127), EvalValue::Scalar(1)])
    );
    let err = kfrc_cfg::verify::verify_lir_data(&f).unwrap_err();
    assert!(err.message.contains("128-bit checked"), "{err}");
}

#[test]
fn checked_128_fields_match_rust_through_machine_lowering() {
    use BinaryOp::*;
    let edges = [
        0,
        1,
        2,
        (1 << 63) - 1,
        1 << 63,
        u64::MAX as u128,
        1 << 64,
        (1 << 64) + 1,
        i128::MAX as u128,
        1 << 127,
        (1 << 127) + 1,
        u128::MAX - 1,
        u128::MAX,
    ];
    let mut pairs: Vec<_> = edges
        .into_iter()
        .flat_map(|a| edges.map(|b| (a, b)))
        .collect();
    let mut x = 0x123456789abcdef_u128;
    let mut next = || {
        x = x
            .wrapping_mul(0x2360ed051fc65da44385df649fccf645)
            .wrapping_add(1);
        x
    };
    pairs.extend((0..128).map(|_| (next(), next())));
    for op in [AddWithOverflow, SubWithOverflow, MulWithOverflow] {
        for signed in [false, true] {
            for part in 0..3 {
                let f = project(op, signed, part);
                let lir = lower_sir_to_lir(SirFunction::new(f.clone())).unwrap();
                let m = lower_to_x86_64(&lir).mfunc;
                for &(a, b) in &pairs {
                    let expected = native(op, signed, a, b)[part];
                    let inputs = [EvalValue::Scalar128(a), EvalValue::Scalar128(b)];
                    let sir = eval_function(&f, &inputs, &HashMap::default()).unwrap();
                    let words = [a as u64, (a >> 64) as u64, b as u64, (b >> 64) as u64];
                    let (res, _) = eval_machine(&m, &words).unwrap();
                    assert_eq!(
                        (sir.value, res),
                        (EvalValue::Scalar(expected), expected),
                        "{op:?} signed={signed} {a:#x} {b:#x} part={part}"
                    );
                }
            }
        }
    }
}
