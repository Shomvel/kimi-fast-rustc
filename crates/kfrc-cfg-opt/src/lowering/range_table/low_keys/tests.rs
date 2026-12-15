use super::*;
use kfrc_body::{DataObject, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{JumpTarget, RangeU32};
use kfrc_cfg_ir::verify::verify_function;

fn fixture(reverse: bool, start: u64) -> Function {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            signed: false,
            width: IntegerWidth::W64,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern_shape(TypeShape::Bool);
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
    let mut f = Function::new(
        "index",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let key = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, head, exit] = [(); 3].map(|_| f.new_block());
    let [size, base] = [(); 2].map(|_| f.add_block_param(head, word));
    let bytes = (0..33u64)
        .flat_map(|n| (n * 32 + 16).to_le_bytes())
        .collect::<Vec<_>>();
    f.data_objects.push(DataObject {
        symbol: "bounds".into(),
        bytes: bytes.into(),
        align: 8,
        unnamed_address: true,
        ..DataObject::default()
    });
    let p = f.alloc_symbol_address("bounds", 0, ptr);
    f.blocks[0].insts.push(p);
    let [n, initial, one] = [33, start, 1].map(|val| {
        let c = f.add_const(ConstData::Scalar(val.into()));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word,
            ValueFact::Const(val),
        )
    });
    let args = f.push_edge_args(&[n, initial]);
    let dest = JumpTarget { block: head, args };
    f.set_term(
        entry,
        Terminator::Switch {
            discriminant: key,
            cases: vec![(1, dest)],
            otherwise: dest,
        },
    );
    let mut add = |r, ty| f.append_inst(head, r, ty, ValueFact::Unknown);
    let half = add(InstRec::binop(BinaryOp::Shr, false, size.0, one.0), word);
    let mid = add(InstRec::binop(BinaryOp::Add, false, base.0, half.0), word);
    let row = add(
        InstRec::new(
            Opcode::IndexAddr,
            AliasDomain::READONLY_CONST,
            8,
            p.0,
            mid.0,
        ),
        ptr,
    );
    let low = add(
        InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 0, row.0, 0),
        word,
    );
    let (cmp, t, e) = if reverse {
        (InstRec::binop(BinaryOp::Le, false, low.0, key.0), mid, base)
    } else {
        (InstRec::binop(BinaryOp::Lt, false, key.0, low.0), base, mid)
    };
    let cmp = add(cmp, bit);
    let result = add(
        InstRec::new(Opcode::Select, AliasDomain::NONE, cmp.0, t.0, e.0),
        word,
    );
    let next = add(InstRec::binop(BinaryOp::Sub, false, size.0, half.0), word);
    let cond = add(InstRec::binop(BinaryOp::Gt, false, next.0, one.0), bit);
    let args = f.push_edge_args(&[next, result]);
    f.set_term(
        head,
        Terminator::Branch {
            cond,
            then_target: JumpTarget { block: head, args },
            else_target: JumpTarget {
                block: exit,
                args: RangeU32::EMPTY,
            },
        },
    );
    f.set_term(exit, Terminator::Return(Some(result)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn shortcut_only_below_the_first_possible_nonzero_index() {
    for reverse in [true, false] {
        let mut f = fixture(reverse, 0);
        let original = f.clone();
        run(&mut f);
        verify_function(&f).unwrap();
        for k in (0..=1100).chain([u64::MAX]) {
            let eval = |g| eval_function(g, &[EvalValue::Scalar(k)], &Default::default()).unwrap();
            let (old, new) = (eval(&original), eval(&f));
            assert_eq!(old.value, new.value);
            assert_eq!(
                new.stats.loads_executed,
                if k < 48 { 1 } else { old.stats.loads_executed }
            );
        }
    }
}

#[test]
fn dynamic_storage_and_other_observed_results_are_not_shortened() {
    for mutation in 0..6 {
        let mut f = fixture(false, u64::from(mutation == 0));
        match mutation {
            0 => {}
            1 => f.data_objects[0].writable = true,
            2 => {
                std::sync::Arc::make_mut(&mut f.data_objects[0].bytes).pop();
            }
            3 => f.set_term(BlockId(2), Terminator::Return(Some(f.blocks[1].params[0]))),
            4 => {
                let v = f.blocks[1].insts[3];
                f.inst_mut(v).alias = AliasDomain::SHARED_UNKNOWN;
            }
            _ => {
                let v = f.blocks[1].insts[4];
                f.inst_mut(v).flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
            }
        }
        let n = f.num_insts();
        run(&mut f);
        assert_eq!(f.num_insts(), n, "mutation {mutation}");
    }
}

#[test]
fn bypass_skips_only_proven_default_lookups() {
    for reverse in [false, true] {
        for special in [1, 47, 48, 713, u64::MAX] {
            let mut f = fixture(reverse, 0);
            let other = f.new_block();
            let key = f.param_values[0];
            f.set_term(other, Terminator::Return(Some(key)));
            let Terminator::Switch { cases, .. } = &mut f.blocks[0].term else {
                unreachable!()
            };
            cases[0] = (
                special,
                JumpTarget {
                    block: other,
                    args: RangeU32::EMPTY,
                },
            );
            f.analyze_cfg_and_uses();
            let old = f.clone();
            run(&mut f);
            verify_function(&f).unwrap();
            for k in (0..=1100).chain([u64::MAX]) {
                let eval =
                    |g| eval_function(g, &[EvalValue::Scalar(k)], &Default::default()).unwrap();
                let (before, after) = (eval(&old), eval(&f));
                assert_eq!(after.value, before.value, "key={k} special={special}");
                let loads = if k == special || (k < 48 && special >= 48) {
                    0
                } else if k < 48 {
                    1
                } else {
                    before.stats.loads_executed
                };
                assert_eq!(after.stats.loads_executed, loads);
            }
        }
    }
}

fn subslice(reverse: bool, observed: bool) -> Function {
    let mut f = fixture(reverse, 0);
    let [entry, head, exit] = [0, 1, 2].map(BlockId);
    let plan = search(&f, head).unwrap();
    let Terminator::Switch { otherwise, .. } = f.blocks[0].term else {
        panic!()
    };
    let zero = f.edge_arg_slice(otherwise.args)[1];
    let one = ValueId(f.inst(plan.local[7]).b);
    let word = f.ty(zero);
    f.abi.args.push(PassMode::Direct);
    let n = f.add_param(word, ValueFact::Unknown, 0);
    let table = f.append_inst(
        entry,
        InstRec::new(
            Opcode::IndexAddr,
            AliasDomain::READONLY_CONST,
            8,
            plan.table.0,
            zero.0,
        ),
        f.ty(plan.table),
        ValueFact::NonNull,
    );
    f.inst_table.get_mut(plan.local[2]).a = table.0;
    let cond = f.append_inst(
        entry,
        InstRec::binop(BinaryOp::Gt, false, n.0, one.0),
        f.ty(plan.local[7]),
        ValueFact::Unknown,
    );
    let [start, empty, done] = [
        f.push_edge_args(&[n, zero]),
        f.push_edge_args(&[zero]),
        f.push_edge_args(&[plan.local[5]]),
    ];
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: head,
                args: start,
            },
            else_target: JumpTarget {
                block: exit,
                args: empty,
            },
        },
    );
    let Terminator::Branch { else_target, .. } = &mut f.blocks[1].term else {
        panic!()
    };
    else_target.args = done;
    let result = f.add_block_param(exit, word);
    f.set_term(exit, Terminator::Return(Some(result)));
    if observed {
        let _ = f.append_inst(
            head,
            InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, plan.local[5].0, 0),
            word,
            ValueFact::Unknown,
        );
    }
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn final_probe_preserves_dynamic_search_results_and_read_count() {
    for reverse in [false, true] {
        let mut f = subslice(reverse, false);
        verify_function(&f).unwrap();
        let old = f.clone();
        run(&mut f);
        verify_function(&f).unwrap();
        assert!(f.blocks.len() > old.blocks.len());
        for len in 0..=33 {
            for key in (0..=33)
                .flat_map(|i| [32 * i + 15, 32 * i + 16, 32 * i + 17])
                .chain([0, u64::MAX])
            {
                let eval = |g| {
                    eval_function(
                        g,
                        &[EvalValue::Scalar(key), EvalValue::Scalar(len)],
                        &Default::default(),
                    )
                    .unwrap()
                };
                let a = eval(&old);
                let b = eval(&f);
                assert_eq!(a.value, b.value, "len={len}, key={key}");
                assert_eq!(a.stats.loads_executed, b.stats.loads_executed);
            }
        }
        let mut observed = subslice(reverse, true);
        let count = observed.blocks.len();
        run(&mut observed);
        assert_eq!(observed.blocks.len(), count);
    }
}
