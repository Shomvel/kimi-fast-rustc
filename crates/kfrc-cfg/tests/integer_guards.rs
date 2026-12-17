mod common;
use common::*;
use kfrc_cfg::ir::{ValueId, decode_binop};
use kfrc_cfg::opt::forward::fused_forward_reduce;

#[test]
fn adjacent_scaled_indices_preserve_wrapping_distance() {
    use BinaryOp::*;
    for (scale, stride, delta) in [(24, 24, 1), (3, 3, u64::MAX), (24, 12, 1)] {
        let (types, word, _, _) = make_u64_types();
        let abi = FunctionAbi::direct(1);
        let mut f = Function::new("distance", abi, word, types);
        let x = f.add_param(word, ValueFact::Unknown, 0);
        let bb = f.new_block();
        let [k, step, d] = [scale, stride, delta].map(|n| {
            let id = f.add_const(ConstData::Scalar(n.into()));
            f.emit(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0), word)
        });
        let mut bin = |op, a: ValueId, b: ValueId| {
            f.emit_binop(bb, op, a, b, word)
        };
        let start = bin(Mul, x, k);
        let next = bin(Add, x, d);
        let end = bin(Mul, next, step);
        let len = bin(Sub, end, start);
        f.set_term(bb, Terminator::Return(Some(len)));
        f.analyze_cfg_and_escapes();
        let (opt, _) = fused_forward_reduce(f.clone(), None, &NoCallees, false);
        verify_function(&opt).unwrap();
        assert_eq!(
            opt.insts()
                .iter()
                .any(|r| !r.is_dead() && r.op == Opcode::BinOp),
            scale != stride
        );
        for i in [0, 1, u64::MAX / scale, u64::MAX - 1, u64::MAX] {
            let args = [EvalValue::Scalar(i)];
            let callees = HashMap::default();
            assert_eq!(
                eval_function(&opt, &args, &callees).unwrap().value,
                eval_function(&f, &args, &callees).unwrap().value
            );
        }
    }
}

fn guarded_difference(
    guard: BinaryOp,
    check: BinaryOp,
    k: u64,
    signed: bool,
    join: bool,
) -> Function {
    let (types, word, boolean, _) = make_u64_types();
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("guarded_diff", abi, boolean, types);
    let [lo, hi] = std::array::from_fn(|i| {
        let v = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, i as u32, 0, 0), word);
        f.param_values.push(v);
        f.param_tys.push(word);
        v
    });
    let [entry, yes, no] = std::array::from_fn(|_| f.new_block());
    let edge = |block| JumpTarget::new(block, RangeU32::default());
    let cmp = f.emit_binop(entry, guard, lo, hi, boolean);
    let rhs = f.add_const(ConstData::Scalar(k.into()));
    let rhs = f.emit(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, rhs.0, 0, 0), word);
    f.blocks[entry.index()].term = Terminator::branch(cmp, edge(yes), edge(no));
    f.blocks[no.index()].term = if join {
        Terminator::Goto(edge(yes))
    } else {
        Terminator::Return(Some(cmp))
    };
    let diff = f.emit_binop(yes, BinaryOp::Sub, hi, lo, word);
    let result = f.emit(yes, InstRec::binop(check, signed, diff.0, rhs.0), boolean);
    f.blocks[yes.index()].term = Terminator::Return(Some(result));
    f.analyze_cfg_and_escapes();
    f
}

#[test]
fn dominated_difference_tests_match_wrapping_arithmetic() {
    use BinaryOp::*;
    for (guard, check, k, signed, join, folded) in [
        (Lt, Ge, 1, false, false, true),
        (Gt, Le, 0, false, false, true), // The subtraction wraps.
        (Eq, Ne, 0, true, false, true),
        (Le, Ge, 1, false, false, false), // Equality is still possible.
        (Gt, Gt, 0, true, false, false),  // A nonzero difference can be negative.
        (Lt, Ge, 2, false, false, false),
        (Lt, Ge, 1, false, true, false), // Another edge bypasses the guard.
    ] {
        let input = guarded_difference(guard, check, k, signed, join);
        verify_function(&input).unwrap();
        let (opt, _) = fused_forward_reduce(input.clone(), None, &NoCallees, false);
        verify_function(&opt).unwrap();
        let has_diff = opt
            .insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == Sub);
        assert_eq!(
            !has_diff, folded,
            "{guard:?} {check:?} {k} signed={signed} join={join}"
        );
        let boundary = [0, 1, 2, i64::MAX as u64, 1 << 63, u64::MAX];
        let callees = HashMap::default();
        for lo in boundary {
            for hi in boundary {
                let args = [lo, hi].map(EvalValue::Scalar);
                assert_eq!(
                    eval_function(&opt, &args, &callees).unwrap().value,
                    eval_function(&input, &args, &callees).unwrap().value
                );
            }
        }
    }
}
