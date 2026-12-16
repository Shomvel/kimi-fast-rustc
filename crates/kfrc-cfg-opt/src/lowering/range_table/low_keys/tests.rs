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
    for mutation in 0..9 {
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
            5 => {
                let v = f.blocks[1].insts[4];
                f.inst_mut(v).flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
            }
            6 => f.blocks[0].is_feature_guard = true,
            7 => f.blocks[1].is_feature_guard = true,
            _ => f.blocks[1].required_features = kfrc_cfg_ir::TargetFeatureSet::AVX2,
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
