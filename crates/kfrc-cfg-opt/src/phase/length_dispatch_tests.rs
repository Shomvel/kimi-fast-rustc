use super::*;
use crate::reducers::emit_scalar_const;
use kfrc_body::{FunctionAbi, Mutability, PassMode, RecordedTypes};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};

#[test]
fn repeated_lengths_preserve_priority_and_stop_at_pinned_work() {
    let mut types = RecordedTypes::new();
    let text = types.intern_shape(TypeShape::Str);
    let slice = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: text,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Pair, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new("dispatch", abi, word, types);
    let boolean = intern_bool(&mut f);
    let [s, x] = [slice, word].map(|ty| {
        let r = InstRec::new(
            Opcode::Param,
            AliasDomain::NONE,
            f.param_values.len() as u32,
            0,
            0,
        );
        let v = f.alloc_inst(r, ty, ValueFact::Unknown);
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    });
    let mut guard = f.new_block();
    let len = f.append_inst(
        guard,
        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, s.0, 0),
        word,
        ValueFact::Unknown,
    );
    let mut guards = Vec::new();
    for (i, k) in [3, 1, 3, 2, 1, 2, 3].into_iter().enumerate() {
        guards.push(guard);
        let cmp = f.new_block();
        let hit = f.new_block();
        let next = f.new_block();
        let k = emit_scalar_const(&mut f, guard, k, word);
        let test = if i % 2 == 0 {
            BinaryOp::Ne
        } else {
            BinaryOp::Eq
        };
        let cond = f.append_inst(
            guard,
            InstRec::binop(test, false, k.0, len.0),
            boolean,
            ValueFact::Unknown,
        );
        let (yes, no) = if test == BinaryOp::Eq {
            (cmp, next)
        } else {
            (next, cmp)
        };
        f.set_term(
            guard,
            Terminator::Branch {
                cond,
                then_target: plain_target(yes),
                else_target: plain_target(no),
            },
        );
        let key = emit_scalar_const(&mut f, cmp, (i % 4) as u64, word);
        let cond = f.append_inst(
            cmp,
            InstRec::binop(BinaryOp::Eq, false, key.0, x.0),
            boolean,
            ValueFact::Unknown,
        );
        f.set_term(
            cmp,
            Terminator::Branch {
                cond,
                then_target: plain_target(hit),
                else_target: plain_target(next),
            },
        );
        let val = emit_scalar_const(&mut f, hit, i as u64, word);
        f.set_term(hit, Terminator::Return(Some(val)));
        guard = next;
    }
    let miss = emit_scalar_const(&mut f, guard, 99, word);
    f.set_term(guard, Terminator::Return(Some(miss)));
    f.recompute_uses();
    let mut blocked = f.clone();
    let v = blocked.blocks[guards[3].index()].insts[0];
    blocked.inst_mut(v).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
    assert!(!group(&mut blocked));
    let original = f.clone();
    assert!(group(&mut f));
    let (f, _) = run_copying_phase(f, &mut IdentityReducer);
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();
    for len in [0, 1, 2, 3, 4, 257] {
        for x in 0..5 {
            let args = [EvalValue::Slice { ptr: 1, len }, EvalValue::Scalar(x)];
            let eval = |func| {
                eval_function(func, &args, &Default::default())
                    .unwrap()
                    .value
            };
            assert_eq!(eval(&f), eval(&original));
        }
    }
}
