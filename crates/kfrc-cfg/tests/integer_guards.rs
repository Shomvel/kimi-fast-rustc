mod common;
use common::*;
use kfrc_cfg::ir::decode_binop;
use kfrc_cfg::opt::forward::fused_forward_reduce;

fn guarded_difference(
    guard: BinaryOp,
    check: BinaryOp,
    k: u64,
    signed: bool,
    join: bool,
) -> Function {
    let (types, word, boolean, _) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("guarded_diff", abi, boolean, types);
    let [lo, hi] = std::array::from_fn(|i| {
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, i as u32, 0, 0),
            word,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(word);
        v
    });
    let [entry, yes, no] = std::array::from_fn(|_| f.new_block());
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::default(),
    };
    let cmp = f.append_inst(
        entry,
        InstRec::binop(guard, false, lo.0, hi.0),
        boolean,
        ValueFact::Unknown,
    );
    let rhs = f.add_const(ConstData::Scalar(k.into()));
    let rhs = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, rhs.0, 0, 0),
        word,
        ValueFact::Unknown,
    );
    f.blocks[entry.index()].term = Terminator::Branch {
        cond: cmp,
        then_target: edge(yes),
        else_target: edge(no),
    };
    f.blocks[no.index()].term = if join {
        Terminator::Goto(edge(yes))
    } else {
        Terminator::Return(Some(cmp))
    };
    let diff = f.append_inst(
        yes,
        InstRec::binop(BinaryOp::Sub, false, hi.0, lo.0),
        word,
        ValueFact::Unknown,
    );
    let result = f.append_inst(
        yes,
        InstRec::binop(check, signed, diff.0, rhs.0),
        boolean,
        ValueFact::Unknown,
    );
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
