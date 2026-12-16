use super::*;
use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{encode_cast, inst_flags};
use kfrc_cfg_ir::verify::verify_function;

// Chase a permutation, return a widened index and a byte with padding.
// The first 128 keys are specialized; the others must still run the loop.
fn search() -> Function {
    let mut types = RecordedTypes::new();
    let result = types.intern(
        TypeShape::Adt { name: "Row".into() },
        Some(SizeAlign { size: 8, align: 4 }),
    );
    let ptr = types.intern(
        TypeShape::PlaceAddress { pointee: result },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("lookup", abi, ptr, types);
    let key_ty = intern_u32(&mut f);
    let byte = intern_u8(&mut f);
    let addr = intern_ptr_u8(&mut f);
    let boolean = intern_bool(&mut f);
    let unit = f.types.intern_shape(TypeShape::Unit);
    let out = f.add_param(ptr, ValueFact::NonNull, 8);
    let key = f.add_param(key_ty, ValueFact::Unknown, 0);
    let start = f.new_block();
    let body = f.new_block();
    let done = f.new_block();
    let index = f.add_block_param(body, key_ty);
    let count = f.add_block_param(body, key_ty);
    let id = f.intern_symbol("permutation");
    f.data_objects.push(DataObject {
        symbol: "permutation".into(),
        bytes: (0..=255u8)
            .map(|n| n.wrapping_mul(5).wrapping_add(3))
            .collect::<Vec<_>>()
            .into(),
        binding: DataBinding::Local,
        align: 1,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        relocations: vec![],
    });
    let ro = AliasDomain::READONLY_CONST;
    let base = f.append_inst(
        start,
        InstRec::new(Opcode::SymbolAddr, ro, id.0, 0, 0),
        addr,
        ValueFact::NonNull,
    );
    let steps = emit_scalar_const(&mut f, start, 9, key_ty);
    let one = emit_scalar_const(&mut f, start, 1, key_ty);
    f.blocks[start.index()].term = Terminator::Goto(JumpTarget {
        block: body,
        args: f.push_edge_args(&[key, steps]),
    });
    let p = f.append_inst(
        body,
        InstRec::new(Opcode::IndexAddr, ro, 1, base.0, index.0),
        addr,
        ValueFact::NonNull,
    );
    let x = f.append_inst(
        body,
        InstRec::new(Opcode::Load, ro, 0, p.0, 0),
        byte,
        ValueFact::Unknown,
    );
    let next = f.append_inst(
        body,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            x.0,
            0,
        ),
        key_ty,
        ValueFact::Unknown,
    );
    let remaining = f.append_inst(
        body,
        InstRec::binop(BinaryOp::Sub, false, count.0, one.0),
        key_ty,
        ValueFact::Unknown,
    );
    let more = f.append_inst(
        body,
        InstRec::binop(BinaryOp::Gt, false, count.0, one.0),
        boolean,
        ValueFact::Unknown,
    );
    f.blocks[body.index()].term = Terminator::Branch {
        cond: more,
        then_target: JumpTarget {
            block: body,
            args: f.push_edge_args(&[next, remaining]),
        },
        else_target: plain_target(done),
    };
    for (offset, v) in [(0, index), (4, x)] {
        f.append_inst(
            done,
            InstRec::new(Opcode::Store, AliasDomain::unique(0), offset, out.0, v.0),
            unit,
            ValueFact::Unknown,
        );
    }
    f.blocks[done.index()].term = Terminator::Return(Some(out));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).unwrap();
    f
}

fn execute(f: &Function, k: u64) -> (u64, u64) {
    let mut mem = Memory::new();
    let dest = mem.alloc(8, 8);
    mem.write_u64(dest, u64::MAX).unwrap();
    let args = [EvalValue::Scalar(dest), EvalValue::Scalar(k)];
    let result = eval_function_with_memory(f, &args, &HashMap::default(), &mut mem).unwrap();
    assert_eq!(result.value.as_u64().unwrap(), dest);
    (mem.read_u64(dest).unwrap(), result.stats.loads_executed)
}

#[test]
fn preserves_padding_and_large_keys() {
    let old = search();
    let mut new = old.clone();
    assert!(run(&mut new));
    verify_function(&new).unwrap();
    for k in 0..256 {
        let (expected, slow) = execute(&old, k);
        let (got, loads) = execute(&new, k);
        assert_eq!(got, expected, "key {k}");
        assert_eq!(got >> 40, 0xff_ffff);
        assert_eq!(loads, if k < KEYS as u64 { 2 } else { slow });
    }
}

#[test]
fn entry_requirements_and_frequency_survive_both_paths() {
    let mut f = search();
    let avx2 = kfrc_cfg_ir::TargetFeatureSet::AVX2;
    f.target_features = f.target_features.with_known_bits(avx2);
    f.blocks[0].required_features = avx2;
    f.blocks[0].cold_path_hint = true;
    let old = f.clone();
    assert!(run(&mut f));
    let Terminator::Branch { then_target, else_target, .. } = f.blocks[0].term else {
        unreachable!()
    };
    for bb in [BlockId(0), then_target.block, else_target.block] {
        let b = &f.blocks[bb.index()];
        assert_eq!(b.required_features, avx2);
        assert!(b.cold_path_hint);
        assert!(!b.is_feature_guard);
    }
    verify_function(&f).unwrap();
    for k in [0, 127, 128, 255] {
        assert_eq!(execute(&old, k).0, execute(&f, k).0);
    }
}

#[test]
fn rejects_unsafe_or_incomplete_traces_before_rewriting() {
    let base = search();
    for mutate in [
        (|f: &mut Function| f.data_objects[0].writable = true) as fn(&mut Function),
        |f| f.data_objects[0].thread_local = true,
        |f| f.data_objects.push(f.data_objects[0].clone()),
        |f| f.blocks[0].is_feature_guard = true,
        |f| f.blocks[1].is_feature_guard = true,
        |f| f.blocks[1].required_features = kfrc_cfg_ir::TargetFeatureSet::AVX2,
        |f| {
            f.weak_extern_symbols.insert("permutation".into());
        },
        |f| f.data_objects[0].bytes = (0..127u8).collect::<Vec<_>>().into(),
        |f| {
            let v = f.blocks[1].insts[1];
            f.inst_mut(v).flags |= inst_flags::PINNED;
        },
        |f| {
            let Terminator::Branch { then_target, .. } = f.blocks[1].term else {
                unreachable!()
            };
            f.blocks[1].term = Terminator::Goto(then_target);
        },
    ] {
        let mut f = base.clone();
        mutate(&mut f);
        let counts = |f: &Function| (f.blocks.len(), f.num_insts(), f.data_objects.len());
        let before = counts(&f);
        assert!(!run(&mut f));
        assert_eq!(counts(&f), before);
    }
}
