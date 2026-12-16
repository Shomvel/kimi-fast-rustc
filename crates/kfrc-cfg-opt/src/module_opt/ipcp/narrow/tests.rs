use super::*;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{CalleeDecl, CallingConv, JumpTarget};
use kfrc_cfg_ir::verify::verify_function;

fn helper(abi: ScalarAbi, signed: bool) -> Function {
    let mut t = RecordedTypes::new();
    let bytes = u64::from(abi.storage_bits() / 8);
    let shape = match abi.bits {
        1 => TypeShape::Bool,
        _ => TypeShape::Int {
            width: match abi.bits {
                8 => IntegerWidth::W8,
                16 => IntegerWidth::W16,
                32 => IntegerWidth::W32,
                _ => unreachable!(),
            },
            signed,
        },
    };
    let ty = t.intern(
        shape,
        Some(SizeAlign {
            size: bytes,
            align: bytes,
        }),
    );
    let mode = PassMode::DirectScalar(abi);
    let mut f = Function::new(
        "helper",
        FunctionAbi {
            args: vec![mode],
            ret: mode,
            c_variadic: false,
        },
        ty,
        t,
    );
    let p = f.add_param(ty, ValueFact::Unknown, 0);
    let b = f.new_block();
    if abi.bits == 1 {
        let [yes, no] = [(); 2].map(|_| f.new_block());
        let target = |block| JumpTarget {
            block,
            args: Default::default(),
        };
        f.set_term(
            b,
            Terminator::Branch {
                cond: p,
                then_target: target(yes),
                else_target: target(no),
            },
        );
        for (bb, n) in [(yes, 1), (no, 0)] {
            let val = crate::reducers::emit_scalar_const(&mut f, bb, n, ty);
            f.set_term(bb, Terminator::Return(Some(val)));
        }
    } else {
        f.set_term(b, Terminator::Return(Some(p)));
    }
    f.analyze_cfg_and_uses();
    f
}

fn caller(symbol: &str, f: &Function, value: Option<u64>) -> Function {
    let mut caller = Function::new(symbol, f.abi.clone(), f.return_ty, f.types.clone());
    let k = caller.add_param(f.return_ty, ValueFact::Unknown, 0);
    let b = caller.new_block();
    let v = value.map_or(k, |c| {
        crate::reducers::emit_scalar_const(&mut caller, b, c, f.return_ty)
    });
    let d = caller.add_callee(CalleeDecl {
        symbol: f.symbol.clone(),
        abi: f.abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (start, len) = caller.push_extra(&[v.0]);
    let result = caller.append_inst(
        b,
        InstRec::new(Opcode::Call, AliasDomain::NONE, d.0, start, len),
        f.return_ty,
        ValueFact::Unknown,
    );
    caller.set_term(b, Terminator::Return(Some(result)));
    caller.analyze_cfg_and_uses();
    caller
}

fn propagate(f: Function, a: Function, b: Function) -> (u32, Function) {
    let mut funcs = HashMap::default();
    for g in [f, a, b] {
        funcs.insert(g.symbol.clone(), g);
    }
    let mut local = HashSet::default();
    local.insert("helper".to_owned());
    let stats = run_module_ipcp(&mut funcs, &local, &HashSet::default());
    (stats.const_args_propagated, funcs.remove("helper").unwrap())
}

#[test]
fn literal_arguments_keep_their_logical_values() {
    use CastExtension::{Sign, Zero};
    for (bits, extension, signed, expected) in [
        (1, Zero, false, 0),
        (1, Zero, false, 1),
        (8, Sign, true, u64::MAX),
        (8, Zero, false, 255),
        (16, Sign, true, (-32768i64) as u64),
        (32, CastExtension::None, true, (-2147483648i64) as u64),
        (32, CastExtension::None, false, u32::MAX as u64),
    ] {
        let f = helper(
            ScalarAbi {
                bits,
                is_float: false,
                extension,
            },
            signed,
        );
        let a = caller("a", &f, Some(expected));
        let b = caller("b", &f, Some(expected));
        let (n, g) = propagate(f.clone(), a, b);
        assert_eq!(n, 1, "{bits}/{signed}");
        verify_function(&g).unwrap();
        let eval = |f: &Function| {
            eval_function(f, &[EvalValue::Scalar(expected)], &Default::default())
                .unwrap()
                .value
        };
        assert_eq!(eval(&f), eval(&g));
        assert_eq!(eval(&g), EvalValue::Scalar(expected));
        if bits == 1 {
            let Terminator::Branch { cond, .. } = g.blocks[0].term else {
                unreachable!()
            };
            assert_eq!(g.scalar_literal(cond), Some(expected.into()));
        }
    }
}

#[test]
fn any_unknown_noncanonical_or_mismatched_input_blocks_rewriting() {
    let abi = ScalarAbi {
        bits: 1,
        is_float: false,
        extension: CastExtension::Zero,
    };
    let f = helper(abi, false);
    let a = caller("a", &f, Some(1));
    let b = caller("b", &f, Some(1));
    let mut mismatch = b.clone();
    mismatch.callees[0].abi.args[0] = PassMode::Direct;
    let mut atomic = b.clone();
    let mut indirect = b.clone();
    indirect.data_objects.push(static_function_table());
    atomic.callees[0].atomic_kind = Some(kfrc_cfg_ir::ir::AtomicCallKind::Load {
        bytes: 1,
        signed: false,
    });
    for other in [
        caller("b", &f, None),
        caller("b", &f, Some(0)),
        caller("b", &f, Some(3)),
        mismatch,
        atomic,
        indirect,
    ] {
        assert_eq!(propagate(f.clone(), a.clone(), other).0, 0);
    }
}

fn static_function_table() -> DataObject {
    DataObject {
        symbol: "callbacks".into(),
        bytes: vec![0; 8].into(),
        align: 8,
        relocations: vec![kfrc_body::DataRelocation {
            offset: 0,
            target: "helper".into(),
            addend: 0,
        }],
        ..Default::default()
    }
}

#[test]
fn hidden_callers_or_different_integer_types_prevent_a_uniform_fact() {
    let abi = ScalarAbi {
        bits: 32,
        is_float: false,
        extension: CastExtension::None,
    };
    let f = helper(abi, true);
    let a = caller("a", &f, Some(7));
    let b = caller("b", &helper(abi, false), Some(7));
    assert_eq!(propagate(f.clone(), a.clone(), b).0, 0);
    let mut funcs = HashMap::default();
    for g in [f, a] {
        funcs.insert(g.symbol.clone(), g);
    }
    let local = ["helper".to_owned()].into_iter().collect();
    assert_eq!(
        run_module_ipcp(&mut funcs, &local, &local).const_args_propagated,
        0
    );
    let table = static_function_table();
    let data = [(table.symbol.clone(), table)].into_iter().collect();
    let st = run_module_ipsccp(
        &mut funcs,
        &local,
        &HashSet::default(),
        None,
        Some(&data),
        None,
        LtoScope::WholeProgramFat,
    );
    assert_eq!(st.const_args_propagated, 0);
}
