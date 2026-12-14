mod common;

use common::*;
use kfrc_body::CastKind;
use kfrc_cfg::{
    ir::{BlockId, CalleeDecl, ValueId, encode_cast},
    opt::module_opt::run_module_ipcp,
    pipeline::{CratePipelineInput, SerialExecutor, run_crate_pipeline},
    summary::{FunctionSummary, compute_module_fnattrs},
};

fn function<const N: usize>(
    name: &str,
    types: &RecordedTypes,
    word: TyId,
    params: [TyId; N],
) -> (Function, [ValueId; N]) {
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; N],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new(name, abi, word, types.clone());
    let args = params.map(|ty| f.add_param(ty, ValueFact::Unknown, 0));
    f.new_block();
    (f, args)
}

fn emit(f: &mut Function, rec: InstRec) -> ValueId {
    f.append_inst(BlockId(0), rec, f.return_ty, ValueFact::Unknown)
}

fn constant(f: &mut Function, n: u64) -> ValueId {
    let id = f.add_const(ConstData::Scalar(n.into()));
    emit(
        f,
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
    )
}

fn call(f: &mut Function, callee: &Function, args: &[u32]) -> ValueId {
    let id = f.add_callee(CalleeDecl {
        symbol: callee.symbol.clone(),
        abi: callee.abi.clone(),
        calling_conv: callee.calling_conv,
        atomic_kind: None,
    });
    let (start, len) = f.push_extra(args);
    emit(
        f,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, id.0, start, len),
    )
}

fn prepare(mut f: Function, result: ValueId) -> Function {
    f.set_term(BlockId(0), Terminator::Return(Some(result)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).unwrap();
    let (prepared, _) = optimize_function(f, &NoCallees, OptConfig::pre_opt_fast());
    verify_function(&prepared).unwrap();
    prepared
}

#[test]
fn untracked_forwarded_argument_prevents_constant_specialization() {
    let (mut types, word, _, _) = make_u64_types();
    let float = types.intern(
        TypeShape::Float { bits: 64 },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let (id, [x]) = function("identity", &types, word, [word]);
    let id = prepare(id, x);

    // The second argument makes relay a candidate, but x has no tracked integer slot.
    let (mut relay, [x, salt]) = function("relay", &types, word, [float, word]);
    let cast = encode_cast(CastKind::Transmute);
    let bits = emit(
        &mut relay,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, cast, x.0, 0),
    );
    let y = call(&mut relay, &id, &[bits.0]);
    let result = emit(
        &mut relay,
        InstRec::binop(BinaryOp::Add, false, y.0, salt.0),
    );
    let relay = prepare(relay, result);

    let (mut root, [x, salt]) = function("root", &types, word, [float, word]);
    let seven = constant(&mut root, 7);
    let a = call(&mut root, &id, &[seven.0]);
    let b = call(&mut root, &relay, &[x.0, salt.0]);
    let result = emit(&mut root, InstRec::binop(BinaryOp::BitXor, false, a.0, b.0));
    let mut funcs = [prepare(root, result), relay, id]
        .into_iter()
        .map(|f| (f.symbol.clone(), f))
        .collect::<HashMap<_, _>>();
    let internal = HashSet::from_iter(["relay".into(), "identity".into()]);
    run_module_ipcp(&mut funcs, &internal, &HashSet::default());
    for f in funcs.values() {
        verify_function(f).unwrap();
    }
    let callees = funcs.iter().map(|(s, f)| (s.clone(), f)).collect();
    for x in [0.0_f64, 1.0, 2.5] {
        let args = [x.to_bits(), 1].map(EvalValue::Scalar);
        let out = eval_function(&funcs["root"], &args, &callees).unwrap();
        assert_eq!(
            out.value,
            EvalValue::Scalar(7 ^ x.to_bits().wrapping_add(1))
        );
    }
}

#[test]
fn preoptimized_leaf_uses_new_argument_range() {
    let (types, word, _, _) = make_u64_types();
    let (mut worker, [x]) = function("worker", &types, word, [word]);
    let identity = prepare(worker.clone(), x);
    let mask = constant(&mut worker, 255);
    let masked = emit(
        &mut worker,
        InstRec::binop(BinaryOp::BitAnd, false, x.0, mask.0),
    );
    let worker = prepare(worker, masked);
    let (mut root, []) = function("root", &types, word, []);
    let [a, b] = [4, 12].map(|n| {
        let arg = constant(&mut root, n);
        call(&mut root, &worker, &[arg.0])
    });
    let sum = emit(&mut root, InstRec::binop(BinaryOp::Add, false, a.0, b.0));
    let root = prepare(root, sum);

    // An independent identity body also catches a missed optimization on both paths.
    let (expected, ..) = kfrc_cfg::compile_prepared_function(
        identity,
        &NoCallees,
        &HashMap::default(),
        true,
        false,
        true,
        OptConfig::default(),
    )
    .unwrap();
    for pre_opt in [false, true] {
        let s_irs = [root.clone(), worker.clone()]
            .into_iter()
            .map(|f| (f.symbol.clone(), f))
            .collect::<HashMap<_, _>>();
        let mut summaries = s_irs
            .iter()
            .map(|(s, f)| (s.clone(), FunctionSummary::compute(f)))
            .collect();
        compute_module_fnattrs(&s_irs, &mut summaries);
        let input = CratePipelineInput {
            s_irs,
            summaries,
            work_symbols: vec!["root".into(), "worker".into()],
            internal_symbols: HashSet::from_iter(["worker".into()]),
            no_inline_symbols: HashSet::from_iter(["worker".into()]),
            root_symbols: ["root".into()].into_iter().collect(),
            address_taken: Default::default(),
            always_inline_symbols: Default::default(),
            hint_inline_symbols: Default::default(),
            target_feature_masks: Default::default(),
            adapter_targets: Default::default(),
            data_reloc_targets: Default::default(),
            import_only_symbols: Default::default(),
            freeze_private_statics: Default::default(),
            freeze_pinned_statics: Default::default(),
            lazy_cold_only_symbols: Default::default(),
            cha_table: Default::default(),
            optimize: true,
            inline: true,
            pre_opt,
            enable_merge_functions: true,
        };
        let out = run_crate_pipeline(input, None, &SerialExecutor).unwrap();
        assert_eq!(out.ipa_revisits, usize::from(pre_opt));
        let sites = out.encoded_map["root"]
            .references()
            .filter(|&s| s == "worker")
            .count();
        assert_eq!(sites, 2);
        assert_eq!(
            out.encoded_map["worker"].bytes, expected.bytes,
            "pre_opt={pre_opt}"
        );
    }
}

#[test]
fn ipsccp_tracks_physical_words_through_reordered_fields() {
    let (mut types, word, _, _) = make_u64_types();
    let pair = types.intern(
        TypeShape::Adt {
            name: "Reordered".into(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_aggregate(
        pair,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: word,
                    offset: 8,
                },
                FieldLayout {
                    ty: word,
                    offset: 0,
                },
            ],
            variants: vec![],
        },
    );
    let (mut worker, [p]) = function("worker", &types, word, [pair]);
    worker.abi.args[0] = PassMode::Pair;
    let lo = emit(
        &mut worker,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, p.0, 0),
    );
    let hi = emit(
        &mut worker,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 0, p.0, 0),
    );
    let diff = emit(
        &mut worker,
        InstRec::binop(BinaryOp::Sub, false, hi.0, lo.0),
    );
    worker.set_term(BlockId(0), Terminator::Return(Some(diff)));
    let (mut root, []) = function("root", &types, word, []);
    let a = constant(&mut root, 19);
    let b = constant(&mut root, 3);
    let (start, len) = root.push_extra(&[a.0, b.0]);
    let value = root.append_inst(
        BlockId(0),
        InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
        pair,
        ValueFact::Unknown,
    );
    let result = call(&mut root, &worker, &[value.0]);
    root.set_term(BlockId(0), Terminator::Return(Some(result)));
    let mut funcs = HashMap::from_iter([("root".into(), root), ("worker".into(), worker)]);
    let internal = HashSet::from_iter(["worker".into()]);
    let st = run_module_ipcp(&mut funcs, &internal, &HashSet::default());
    assert_eq!(st.pair_words_propagated, 2);
    let worker = &funcs["worker"];
    let op = worker.inst(diff);
    assert_eq!(worker.fact(ValueId(op.a)), ValueFact::Const(19));
    assert_eq!(worker.fact(ValueId(op.b)), ValueFact::Const(3));
}

#[test]
fn weak_address_is_not_specialized_as_a_non_null_argument() {
    let (types, word, _, _) = make_u64_types();
    let (worker, [x]) = function("worker", &types, word, [word]);
    let worker = prepare(worker, x);
    let (mut root, []) = function("root", &types, word, []);
    root.weak_extern_symbols.insert("optional".into());
    let id = root.intern_symbol("optional");
    let addr = emit(
        &mut root,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, id.0, 0, 0),
    );
    let ret = call(&mut root, &worker, &[addr.0]);
    root.set_term(BlockId(0), Terminator::Return(Some(ret)));
    let mut funcs = HashMap::from_iter([("root".into(), root), ("worker".into(), worker)]);
    let internal = HashSet::from_iter(["worker".into()]);
    let st = run_module_ipcp(&mut funcs, &internal, &HashSet::default());
    assert_eq!(st.sym_args_propagated, 0);
    assert_eq!(funcs["worker"].fact(x), ValueFact::Unknown);
}

#[test]
fn constant_static_address_does_not_prove_immutable_storage() {
    use kfrc_body::{DataBinding, DataObject};
    let (mut types, word, _, _) = make_u64_types();
    let ptr = types.intern(
        TypeShape::RawPointer {
            pointee: word,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    for writable in [false, true] {
        let (mut worker, [p]) = function("worker", &types, word, [ptr]);
        worker.data_objects.push(DataObject {
            symbol: "table".into(),
            bytes: vec![0; 16].into(),
            align: 8,
            writable,
            binding: DataBinding::Local,
            ..DataObject::default()
        });
        let val = emit(
            &mut worker,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0),
        );
        worker.set_term(BlockId(0), Terminator::Return(Some(val)));
        let (mut root, []) = function("root", &types, word, []);
        let addr = root.alloc_symbol_address("table", 8, ptr);
        root.blocks[0].insts.push(addr);
        let ret = call(&mut root, &worker, &[addr.0]);
        root.set_term(BlockId(0), Terminator::Return(Some(ret)));
        let mut funcs = HashMap::from_iter([("root".into(), root), ("worker".into(), worker)]);
        let internal = HashSet::from_iter(["worker".into()]);
        let st = run_module_ipcp(&mut funcs, &internal, &HashSet::default());
        assert_eq!(st.sym_args_propagated, 1);
        let f = &funcs["worker"];
        let alias = f.ptr_access_alias(ValueId(f.inst(val).a));
        assert_eq!(alias == AliasDomain::READONLY_CONST, !writable);
    }
}

#[test]
fn readonly_wrapper_preserves_loads_both_inlined_and_out_of_line() {
    use kfrc_cfg::opt::forward::{MapCalleeProvider, fused_forward_reduce};

    let (mut types, word, _, unit) = make_u64_types();
    let ptr = types.intern(
        TypeShape::RawPointer {
            pointee: word,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let load = |p: ValueId| InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0);
    for writes in [false, true] {
        let (mut leaf, [p]) = function("leaf", &types, word, [ptr]);
        let old = emit(&mut leaf, load(p));
        if writes {
            let n = constant(&mut leaf, 99);
            leaf.append_inst(
                BlockId(0),
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p.0, n.0),
                unit,
                ValueFact::Unknown,
            );
        }
        let leaf = prepare(leaf, old);
        let (mut wrapper, [p]) = function("wrapper", &types, word, [ptr]);
        let r = call(&mut wrapper, &leaf, &[p.0]);
        let wrapper = prepare(wrapper, r);
        let leaf_sum = FunctionSummary::compute(&leaf);
        let wrapper_sum = FunctionSummary::compute_with_callees(&wrapper, |name| {
            (name == "leaf").then_some(&leaf_sum)
        });
        assert_eq!(wrapper_sum.no_write, !writes);
        assert!(
            !wrapper_sum.is_pure,
            "a read-only wrapper must still execute its call"
        );
        let (mut root, [p]) = function("root", &types, word, [ptr]);
        let before = emit(&mut root, load(p));
        call(&mut root, &wrapper, &[p.0]);
        let after = emit(&mut root, load(p));
        // Both reads contribute to the result even if they turn out to be equal.
        let sum = emit(
            &mut root,
            InstRec::binop(BinaryOp::Add, false, before.0, after.0),
        );
        let root = prepare(root, sum);

        // Expose only the wrapper's body; the nested call must survive either way.
        let provider = MapCalleeProvider {
            bodies: &HashMap::from_iter([("wrapper".into(), wrapper)]),
            summaries: &HashMap::from_iter([
                ("wrapper".into(), wrapper_sum),
                ("leaf".into(), leaf_sum),
            ]),
            sole_call_sites: None,
            no_inline: None,
            always_inline: Some(&HashSet::from_iter(["wrapper".into()])),
            hint_inline: None,
            target_features: None,
            incoming: None,
        };
        for inline in [false, true] {
            let (f, stats) = fused_forward_reduce(root.clone(), None, &provider, inline);
            verify_function(&f).unwrap();
            assert_eq!(stats.calls_inlined, u32::from(inline));
            let count = |op| {
                f.insts()
                    .iter()
                    .filter(|r| !r.is_dead() && r.op == op)
                    .count()
            };
            assert_eq!(count(Opcode::Call), 1);
            assert_eq!(
                count(Opcode::Load),
                if writes { 2 } else { 1 },
                "inline={inline} writes={writes}"
            );
        }
    }
}

#[test]
fn packed_scalars_are_fields_not_independent_machine_words() {
    use kfrc_body::{ScalarValidRange, ScalarValidity};
    use kfrc_cfg_opt::semantic::seed_value_facts;
    let (mut types, _, _, _) = make_u64_types();
    let byte = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let pair = types.intern(
        TypeShape::Adt {
            name: "Packed".into(),
        },
        Some(SizeAlign { size: 2, align: 1 }),
    );
    types.record_aggregate(
        pair,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: byte,
                    offset: 0,
                },
                FieldLayout {
                    ty: byte,
                    offset: 1,
                },
            ],
            variants: vec![],
        },
    );
    types.record_scalar_validity(
        pair,
        ScalarValidity::Pair {
            first: ScalarValidRange::new(8, 1, 7),
            second: ScalarValidRange::new(8, 2, 8),
            second_offset: 1,
        },
    );
    let (mut f, [p]) = function("packed", &types, byte, [pair]);
    for i in [0, 1] {
        let field = emit(
            &mut f,
            InstRec::new(Opcode::Field, AliasDomain::NONE, i, p.0, 0),
        );
        let word = emit(
            &mut f,
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, i, p.0, 0),
        );
        assert_eq!(seed_value_facts(&f, field).unwrap().umax, 7 + u64::from(i));
        assert!(seed_value_facts(&f, word).is_none());
    }
}
