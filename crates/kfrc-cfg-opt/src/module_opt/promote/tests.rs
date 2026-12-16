use super::*;
use crate::reducers::{emit_scalar_const, intern_bool, intern_ptr_u8, plain_target};
use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign, TyId};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{CalleeDecl, InstRec, StackSlotDecl, Terminator},
};

fn body(name: &str) -> (Function, TyId, TyId, TyId) {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        name,
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let ptr = intern_ptr_u8(&mut f);
    let cond = intern_bool(&mut f);
    (f, word, ptr, cond)
}

// A failed lookup does not read the argument at all.
fn reader() -> Function {
    let (mut f, word, ptr, cond) = body("reader");
    let p = f.add_param(ptr, ValueFact::NonNull, 8);
    let pred = f.add_param(cond, ValueFact::Unknown, 0);
    let [entry, yes, no] = [(); 3].map(|_| f.new_block());
    f.set_term(
        entry,
        Terminator::Branch {
            cond: pred,
            then_target: plain_target(yes),
            else_target: plain_target(no),
        },
    );
    let read = f.append_inst(
        yes,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(yes, Terminator::Return(Some(read)));
    let zero = emit_scalar_const(&mut f, no, 0, word);
    f.set_term(no, Terminator::Return(Some(zero)));
    f.analyze_cfg_and_uses();
    f
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Ok,
    Alias,
    ReadBack,
    MissingStore,
    Partial,
    OrderedRead,
    NonLeaf,
    UnknownAbi,
}

fn caller(name: &str, reader: &Function, case: Case) -> Function {
    let (mut f, word, ptr, cond) = body(name);
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let pred = f.add_param(cond, ValueFact::Unknown, 0);
    let [entry, left, join] = [(); 3].map(|_| f.new_block());
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias,
        is_indirect_ret: false,
    });

    let unit = f.types.intern_shape(TypeShape::Unit);
    let address = InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0);
    let p = f.append_inst(entry, address, ptr, ValueFact::Unknown);
    let home = if case == Case::MissingStore {
        left
    } else {
        entry
    };
    let value = if case == Case::Partial { pred } else { x };
    f.append_inst(
        home,
        InstRec::new(Opcode::Store, alias, 0, p.0, value.0),
        unit,
        ValueFact::Unknown,
    );
    f.set_term(
        entry,
        Terminator::Branch {
            cond: pred,
            then_target: plain_target(left),
            else_target: plain_target(join),
        },
    );
    f.set_term(left, Terminator::Goto(plain_target(join)));
    if case == Case::Alias {
        let q = f.append_inst(join, address, ptr, ValueFact::Unknown);
        let c = emit_scalar_const(&mut f, join, 7, word);
        f.append_inst(
            join,
            InstRec::new(Opcode::Store, alias, 0, q.0, c.0),
            unit,
            ValueFact::Unknown,
        );
    }
    let mut abi = reader.abi.clone();
    if case == Case::UnknownAbi {
        abi.ret = PassMode::Ignore;
    }
    let target = f.add_callee(CalleeDecl {
        symbol: reader.symbol.clone(),
        abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (start, len) = f.push_extra(&[p.0, pred.0]);
    let v = f.append_inst(
        join,
        InstRec::new(Opcode::Call, AliasDomain::NONE, target.0, start, len),
        word,
        ValueFact::Unknown,
    );
    let result = if case == Case::ReadBack {
        f.append_inst(
            join,
            InstRec::new(Opcode::Load, alias, 0, p.0, 0),
            word,
            ValueFact::Unknown,
        )
    } else {
        v
    };
    f.set_term(join, Terminator::Return(Some(result)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn promote_only_when_all_callers_supply_the_exact_scalar() {
    for case in [
        Case::Ok,
        Case::Alias,
        Case::ReadBack,
        Case::MissingStore,
        Case::Partial,
        Case::OrderedRead,
        Case::NonLeaf,
        Case::UnknownAbi,
    ] {
        let mut g = reader();
        let param = g.param_values[0];
        g.inst_mut(param).alias = AliasDomain::frozen(0);
        g.frozen_ref_params = 1;
        g.protected_frozen_mask = 1;
        if case == Case::NonLeaf {
            let id = g.add_callee(CalleeDecl {
                symbol: "callback".into(),
                abi: FunctionAbi {
                    args: vec![],
                    ret: PassMode::Ignore,
                    c_variadic: false,
                },
                calling_conv: CallingConv::SysV,
                atomic_kind: None,
            });
            let unit = g.types.intern_shape(TypeShape::Unit);
            g.append_inst(
                BlockId(1),
                InstRec::new(Opcode::Call, AliasDomain::NONE, id.0, 0, 0),
                unit,
                ValueFact::Unknown,
            );
        }
        if case == Case::OrderedRead {
            let read = g.blocks[1].insts[0];
            g.inst_mut(read).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        }
        let a = caller("a", &g, Case::Ok);
        let b = caller("b", &g, case);
        let mut funcs = FxHashMap::default();
        for f in [&g, &a, &b] {
            funcs.insert(f.symbol.clone(), LirFunction::try_seal(f.clone()).unwrap());
        }
        let internal = ["reader".to_string()].into_iter().collect();
        let n = run(&mut funcs, &internal, &HashSet::default(), |_| false).unwrap();
        assert_eq!(n, usize::from(case == Case::Ok), "{case:?}");
        for name in ["a", "b"] {
            assert_eq!(funcs[name].is_slot_retired(SlotId(0)), n == 1, "{case:?}");
        }
        if n == 0 {
            continue;
        }
        assert_eq!(funcs["reader"].protected_frozen_mask, 0);
        assert_eq!(funcs["reader"].frozen_ref_params, 0);
        let evaluate = |f: &Function, r: &Function, args: &[EvalValue]| {
            let mut map = FxHashMap::default();
            map.insert(r.symbol.clone(), r);
            eval_function(f, args, &map).unwrap()
        };
        for x in [1, u64::MAX, 0x8500_0000_cafe_babe] {
            for flag in [0, 1] {
                let args = [x, flag].map(EvalValue::Scalar);
                let before = evaluate(&a, &g, &args);
                let after = evaluate(&funcs["a"], &funcs["reader"], &args);
                assert_eq!(before.value, after.value);
                assert_eq!(before.stats.calls_executed, after.stats.calls_executed);
                assert_eq!(after.stats.loads_executed, 0);
            }
        }
    }
}
