use super::*;
use kfrc_body::{BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, eval_function},
    ir::{AtomicCallKind, CalleeDecl, CallingConv, InstRec, JumpTarget, StackSlotDecl, ValueFact},
};

fn abi(n: usize) -> FunctionAbi {
    FunctionAbi {
        args: vec![PassMode::Direct; n],
        ret: PassMode::Direct,
        c_variadic: false,
    }
}

fn edge(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: Default::default(),
    }
}

fn fixture(case: usize) -> (Function, Function) {
    let mut types = RecordedTypes::new();
    let ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern_shape(TypeShape::Unit);
    let mut read = Function::new("read", abi(1), ty, types.clone());
    let param = read.add_param(ty, ValueFact::Unknown, 0);
    let [first, normal, panic] = [(); 3].map(|_| read.new_block());
    let local = AliasDomain::local(0);
    let slot = |f: &mut Function, block| {
        let s = f.add_slot(StackSlotDecl {
            ty,
            size: 8,
            align: 8,
            alias: local,
            is_indirect_ret: false,
        });
        f.append_inst(
            block,
            InstRec::new(Opcode::SlotAddr, local, s.0, 0, 0),
            ty,
            ValueFact::Unknown,
        )
    };
    let tmp = slot(&mut read, first);
    let x = read.append_inst(
        first,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, param.0, 0),
        ty,
        ValueFact::Unknown,
    );
    let put = |f: &mut Function, b, ptr: ValueId, y: ValueId| {
        f.append_inst(
            b,
            InstRec::new(Opcode::Store, local, 0, ptr.0, y.0),
            unit,
            ValueFact::Unknown,
        )
    };
    put(&mut read, first, if case == 1 { param } else { tmp }, x);
    read.set_term(
        first,
        Terminator::Branch {
            cond: if case == 2 { tmp } else { x },
            then_target: edge(normal),
            else_target: edge(panic),
        },
    );
    read.set_term(
        normal,
        Terminator::Return(Some(if case == 3 { tmp } else { x })),
    );
    put(&mut read, panic, param, x);
    read.set_term(
        panic,
        if case == 4 {
            Terminator::Return(Some(x))
        } else {
            Terminator::Unreachable
        },
    );
    if case == 5 {
        read.append_inst(
            normal,
            InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, x.0, 0),
            ty,
            ValueFact::Unknown,
        );
    }
    if case == 6 {
        read.set_term(panic, Terminator::Goto(edge(first)));
    }
    read.analyze_cfg_and_uses();
    let mut f = Function::new("caller", abi(2), ty, types);
    let [value, side] = [(); 2].map(|_| f.add_param(ty, ValueFact::Unknown, 0));
    let [entry, left, right, join] = [(); 4].map(|_| f.new_block());
    let ptr = slot(&mut f, entry);
    put(&mut f, entry, ptr, value);
    let callee = f.add_callee(CalleeDecl {
        symbol: "read".into(),
        calling_conv: CallingConv::SysV,
        abi: abi(1),
        atomic_kind: (case == 7).then_some(AtomicCallKind::Load {
            bytes: 8,
            signed: false,
        }),
    });
    let call = |f: &mut Function, b, v: ValueId| {
        let (a, n) = f.push_extra(&[v.0]);
        f.append_inst(
            b,
            InstRec::new(Opcode::Call, AliasDomain::NONE, callee.0, a, n),
            ty,
            ValueFact::Unknown,
        )
    };
    let a = call(&mut f, entry, ptr);
    f.set_term(
        entry,
        Terminator::Branch {
            cond: side,
            then_target: edge(left),
            else_target: edge(right),
        },
    );
    if case == 8 {
        put(&mut f, right, ptr, side);
    }
    if case == 9 {
        f.append_inst(
            left,
            InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, side.0, 0),
            ty,
            ValueFact::Unknown,
        );
    }
    for b in [left, right] {
        f.set_term(b, Terminator::Goto(edge(join)));
    }
    let b = call(&mut f, join, if case == 10 { side } else { ptr });
    let sum = f.append_inst(
        join,
        InstRec::binop(BinaryOp::Add, false, a.0, b.0),
        ty,
        ValueFact::Unknown,
    );
    f.set_term(join, Terminator::Return(Some(sum)));
    f.analyze_cfg_and_uses();
    (read, f)
}

#[test]
fn reuse_after_return_requires_identical_inputs_and_unmodified_memory() {
    for case in 0..13 {
        let (read, caller) = fixture(case);
        let mut internal = HashSet::default();
        if case != 11 {
            internal.insert(String::from("read"));
        }
        let mut taken = HashSet::default();
        if case == 12 {
            taken.insert(String::from("read"));
        }
        let mut map = FxHashMap::default();
        for f in [read.clone(), caller.clone()] {
            map.insert(f.symbol.clone(), LirFunction::try_seal(f).unwrap());
        }
        assert_eq!(
            fold(&mut map, &internal, &taken).unwrap(),
            usize::from(case == 0),
            "case {case}"
        );
        if case != 0 {
            continue;
        }
        let mut bodies = FxHashMap::default();
        bodies.insert(String::from("read"), &read);
        for x in (1..=1024u64).chain([u64::MAX, 1 << 63]) {
            for side in [0, 1] {
                let args = [x, side].map(EvalValue::Scalar);
                for (g, n) in [(&caller, 2), (map["caller"].as_data(), 1)] {
                    let run = eval_function(g, &args, &bodies).unwrap();
                    assert_eq!(run.value, EvalValue::Scalar(x.wrapping_mul(2)));
                    assert_eq!(run.stats.calls_executed, n);
                }
            }
        }
    }
}
