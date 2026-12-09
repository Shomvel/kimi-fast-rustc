mod common;
#[allow(unused_imports)]
use common::*;

#[test]
fn test_shape_polymorphism_dedup_dual_channel_abi_and_f14_cache_key() {
    // Compile 10 monomorphized copies of an identical layout-shape function -> 9 deduplicated!
    let bodies: Vec<Body> = (0..10)
        .map(|i| build_sum_loop_body(&format!("mono_sum_T{i}")))
        .collect();
    let mut cache = CodeCache::new();
    let report1 = compile_crate(
        &bodies,
        &HashSet::default(),
        &HashSet::default(),
        OptConfig::default(),
        &mut cache,
    )
    .unwrap();
    assert_eq!(report1.encoded.len(), 10);
    // First compiles, remaining 9 hit cache/shape dedup!
    assert_eq!(report1.cache_hits + report1.shape_deduplicated as u64, 9);

    // Second build with warm function-level cache: 10/10 instant O(1) cache hits!
    let report2 = compile_crate(
        &bodies,
        &HashSet::default(),
        &HashSet::default(),
        OptConfig::default(),
        &mut cache,
    )
    .unwrap();
    assert_eq!(report2.cache_hits, 10);
    assert_eq!(
        safe_icf_fingerprint(&report1.encoded["mono_sum_T0"]),
        safe_icf_fingerprint(&report2.encoded["mono_sum_T9"])
    );

    // Verify internal 2-variant Result function selects DualChannelResult ABI!
    let (types, u64_ty, _, res_ty) = make_result_u64_types();
    let mut rb = BodyBuilder::new(
        "internal_res",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Pair,
            c_variadic: false,
        },
        types,
    );
    rb.add_local(LocalDecl { ty: res_ty, mutability: Mutability::Mut, name: None });
    rb.add_local(LocalDecl { ty: u64_ty, mutability: Mutability::Not, name: None });
    rb.set_arg_count(1);
    rb.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Aggregate(
            AggregateKind::Adt { ty: res_ty, variant: VariantIndex(0) },
            vec![Operand::Copy(Place::local(LocalId(1)))],
        ),
    ));
    rb.finish_block(BodyTerm::Return, false);
    let rbody = rb.finish();

    let mut cache2 = CodeCache::new();
    let internal_out = kfrc_cfg::compile_body_with_context(
        &rbody,
        &NoCallees,
        &HashMap::default(),
        true,
        false,
        OptConfig::default(),
        &mut cache2,
    )
    .unwrap();
    assert!(matches!(
        internal_out.ir.calling_conv,
        CallingConv::DualChannelResult { .. }
    ));

    // Public or address-taken function must remain strict SysV!
    let public_out = kfrc_cfg::compile_body_with_context(
        &rbody,
        &NoCallees,
        &HashMap::default(),
        false,
        false,
        OptConfig::default(),
        &mut cache2,
    )
    .unwrap();
    assert_eq!(public_out.ir.calling_conv, CallingConv::SysV);
    assert_ne!(
        ShapeKey::compute(&internal_out.ir),
        ShapeKey::compute(&public_out.ir)
    );
}


#[test]
fn test_p1_atomic_identity_and_acquire_load_barrier() {
    // Regression for Codex Review P1 #4 & #5:
    // 1. User function whose name contains `__kfrc_atomic_fence_` (atomic_kind: None) MUST remain a real CallDirect!
    // 2. Two loads of `x` separated by `AtomicCallKind::Load` MUST NOT be merged into one load!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("atomic_probe", abi.clone(), u64_ty, types);
    let px = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 0, 0, 0),
        u64_ty,
        ValueFact::NonNull,
    );
    let pready = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 1, 0, 0),
        u64_ty,
        ValueFact::NonNull,
    );
    f.param_values = vec![px, pready];
    f.param_tys = vec![u64_ty, u64_ty];
    let bb0 = f.new_block();

    // Ordinary user call whose symbol happens to contain `__kfrc_atomic_fence_`!
    let user_cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
        symbol: "user__kfrc_atomic_fence_probe".to_owned(),
        abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Ignore, c_variadic: false },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (cs, cl) = f.push_extra(&[px.0]);
    f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, user_cid.0, cs, cl), unit_ty, ValueFact::Unknown);

    // Real atomic load (x -> ready_acquire -> x): both loads of x must survive post-RA peepholes!
    let atomic_cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
        symbol: "__kfrc_atomic_load_u64".to_owned(),
        abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
        calling_conv: CallingConv::SysV,
        atomic_kind: Some(kfrc_cfg::ir::AtomicCallKind::Load { bytes: 8, signed: false }),
    });
    let (as1, al1) = f.push_extra(&[px.0]);
    let x1 = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, atomic_cid.0, as1, al1), u64_ty, ValueFact::Unknown);
    let (as2, al2) = f.push_extra(&[pready.0]);
    let r = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, atomic_cid.0, as2, al2), u64_ty, ValueFact::Unknown);
    let (as3, al3) = f.push_extra(&[px.0]);
    let x2 = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, atomic_cid.0, as3, al3), u64_ty, ValueFact::Unknown);
    let s1 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), x1.0, r.0), u64_ty, ValueFact::Unknown);
    let s2 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), s1.0, x2.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Return(Some(s2));

    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    let mut saw_user_call = false;
    let mut atomic_loads = 0usize;
    for blk in &lowered.mfunc.blocks {
        for inst in &blk.insts {
            match inst {
                kfrc_cfg::codegen::isel::MInst::CallDirect { symbol, .. }
                    if symbol == "user__kfrc_atomic_fence_probe" =>
                {
                    saw_user_call = true;
                }
                kfrc_cfg::codegen::isel::MInst::AtomicLoad { .. } => {
                    atomic_loads += 1;
                }
                _ => {}
            }
        }
    }
    assert!(saw_user_call, "ordinary function name must NOT be replaced with MFence!");
    assert_eq!(atomic_loads, 3, "all 3 atomic loads (including both x reads around acquire) must survive!");
}


#[test]
fn test_p1_shape_key_call_arg_order_and_mem_width_distinct() {
    // Regression for Codex Review P1 #6 & #7:
    // 1. `ShapeKey` distinguishes `diff(x, y)` from `diff(y, x)`!
    // 2. `merge_parameterized_functions` does NOT merge 1-byte vs 4-byte non-int aggregate Load/Store!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let make_call_fn = |name: &str, swap: bool| {
        let mut f = Function::new(name, abi.clone(), u64_ty, types.clone());
        let p0 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        let p1 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values = vec![p0, p1];
        f.param_tys = vec![u64_ty, u64_ty];
        let bb0 = f.new_block();
        let cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "ext_diff".to_owned(),
            abi: abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let args = if swap { [p1.0, p0.0] } else { [p0.0, p1.0] };
        let (s, l) = f.push_extra(&args);
        let res = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, s, l), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));
        f
    };
    let k_xy = ShapeKey::compute(&make_call_fn("f_xy", false));
    let k_yx = ShapeKey::compute(&make_call_fn("f_yx", true));
    assert_ne!(k_xy, k_yx, "ShapeKey must distinguish swapped call arguments!");

    // Non-int 1B vs 4B aggregate copy functions must NOT merge into one parameterized helper!
    let make_copy_fn = |name: &str, bytes: u64| {
        let mut t = RecordedTypes::new();
        let ptr_ty = t.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let agg_ty = t.intern(
            TypeShape::Adt { name: format!("Bytes{bytes}") },
            Some(SizeAlign { size: bytes, align: bytes }),
        );
        let u_ty = t.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new(
            name,
            FunctionAbi { args: vec![PassMode::Direct, PassMode::Direct], ret: PassMode::Ignore, c_variadic: false },
            u_ty,
            t,
        );
        let p_dst = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 0, 0, 0), ptr_ty, ValueFact::NonNull);
        let p_src = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 1, 0, 0), ptr_ty, ValueFact::NonNull);
        f.param_values = vec![p_dst, p_src];
        f.param_tys = vec![ptr_ty, ptr_ty];
        let bb0 = f.new_block();
        let v = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p_src.0, 0), agg_ty, ValueFact::Unknown);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p_dst.0, v.0), u_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(None);
        f
    };
    let mut map = HashMap::default();
    map.insert("copy1".to_owned(), make_copy_fn("copy1", 1));
    map.insert("copy4".to_owned(), make_copy_fn("copy4", 4));
    let _ = unit_ty;
    let groups = kfrc_cfg::summary::merge_parameterized_functions(
        &map,
        &["copy1".to_owned(), "copy4".to_owned()],
    );
    assert!(groups.is_empty(), "1B and 4B aggregate copies MUST NOT be merged!");
}


#[test]
fn test_p0_soundness_regressions_shape_key_canon_view_heap_and_eval() {
    use kfrc_body::fx_hash::HashMap;
    use kfrc_cfg::summary::{ShapeKey, merge_parameterized_functions};

    // 1. ShapeKey::compute must distinguish ConstData::SymbolAddress with different symbol names or addends.
    let build_sym_const_fn = |fn_name: &str, target_sym: &str, addend: i64| -> Function {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            fn_name,
            FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let bb0 = f.new_block();
        let sid = f.intern_symbol(target_sym);
        let cid = f.add_const(ConstData::SymbolAddress { symbol: sid, addend });
        let v = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u64_ty, ValueFact::NonNull);
        f.blocks[bb0.index()].term = Terminator::Return(Some(v));
        f
    };
    let fa = build_sym_const_fn("sym_a", "STATIC_A", 0);
    let fb = build_sym_const_fn("sym_b", "STATIC_B", 0);
    let fc = build_sym_const_fn("sym_a_off", "STATIC_A", 16);
    assert_ne!(ShapeKey::compute(&fa), ShapeKey::compute(&fb), "distinct SymbolAddress targets must have distinct ShapeKey");
    assert_ne!(ShapeKey::compute(&fa), ShapeKey::compute(&fc), "distinct SymbolAddress addends must have distinct ShapeKey");

    // 2. CanonView / merge_parameterized_functions must NOT merge distinct IntIntrinsics
    //    (e.g. ByteSwap vs BitReverse) and MUST keep `deref_args` in sync when merging valid groups.
    let build_intr_fn = |fn_name: &str, intr: kfrc_body::IntegerIntrinsic| -> Function {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            fn_name,
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let mut cur = p0;
        for _ in 0..12 {
            let iid = f.add_intrinsic(intr.clone());
            let (s, l) = f.push_extra(&[cur.0]);
            cur = f.append_inst(bb0, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, iid, s, l), u64_ty, ValueFact::Unknown);
        }
        f.blocks[bb0.index()].term = Terminator::Return(Some(cur));
        f
    };
    let mut intr_map = HashMap::default();
    intr_map.insert("bswap_fn".to_string(), build_intr_fn("bswap_fn", kfrc_body::IntegerIntrinsic::ByteSwap));
    intr_map.insert("bitrev_fn".to_string(), build_intr_fn("bitrev_fn", kfrc_body::IntegerIntrinsic::BitReverse));
    let merged_intr = merge_parameterized_functions(
        &intr_map,
        &["bswap_fn".to_string(), "bitrev_fn".to_string()],
    );
    assert!(merged_intr.is_empty(), "ByteSwap and BitReverse must NEVER merge in merge_parameterized_functions");

    // Verify valid parameterized merge with non-empty `deref_args` passes `verify_function_strict`!
    let build_mergeable_fn = |fn_name: &str, k: u128| -> Function {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            fn_name,
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let cid = f.add_const(ConstData::Scalar(k));
        let ck = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u64_ty, ValueFact::Const(k as u64));
        let mut cur = p0;
        for _ in 0..28 {
            cur = f.append_inst(
                bb0,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur.0, ck.0),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        f.blocks[bb0.index()].term = Terminator::Return(Some(cur));
        f
    };
    let mut merge_map = HashMap::default();
    merge_map.insert("m_a".to_string(), build_mergeable_fn("m_a", 111));
    merge_map.insert("m_b".to_string(), build_mergeable_fn("m_b", 222));
    let merged_ok = merge_parameterized_functions(&merge_map, &["m_a".to_string(), "m_b".to_string()]);
    assert_eq!(merged_ok.len(), 1, "expected 1 merged group for parameterized add functions");
    kfrc_cfg::verify::verify_function_strict(&merged_ok[0].helper)
        .expect("merged helper with deref_args must pass verify_function_strict");

    // 3. `eval::mask_or_sext` handles `bits == 0` without shift overflow.
    assert_eq!(kfrc_cfg::eval::mask_or_sext(0xdeadbeef, 0, false), 0);
    assert_eq!(kfrc_cfg::eval::mask_or_sext(0xdeadbeef, 0, true), 0);

    // 4. `build_function` assigns distinct `AliasDomain::unique(...)` IDs to distinct `HeapAlloc`s.
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8_ty = types.intern(
        TypeShape::RawPointer { pointee: u64_ty, mutability: Mutability::Mut },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let fn_ty = types.intern(TypeShape::Other { name: "__rust_alloc".into() }, Some(SizeAlign { size: 0, align: 1 }));
    let abi = FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false };
    let mut bb = BodyBuilder::new("two_allocs", abi, types);
    bb.add_local(LocalDecl { ty: u64_ty, mutability: Mutability::Mut, name: None });
    bb.add_local(LocalDecl { ty: ptr_u8_ty, mutability: Mutability::Mut, name: None });
    bb.add_local(LocalDecl { ty: ptr_u8_ty, mutability: Mutability::Mut, name: None });
    bb.set_arg_count(0);
    let c_sz = bb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(16) });
    let c_al = bb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(8) });
    let c_alloc = bb.add_constant(Constant {
        ty: fn_ty,
        kind: ConstantKind::Function(Callee::Intrinsic {
            name: "__rust_alloc".into(),
        }),
    });
    bb.finish_block(
        BodyTerm::Call {
            callee: Operand::Constant(c_alloc),
            args: vec![Operand::Constant(c_sz), Operand::Constant(c_al)],
            destination: Place::local(LocalId(1)),
            target: Some(BodyBlockId(1)),
            unwind: kfrc_body::UnwindAction::Unreachable,
        },
        false,
    );
    bb.finish_block(
        BodyTerm::Call {
            callee: Operand::Constant(c_alloc),
            args: vec![Operand::Constant(c_sz), Operand::Constant(c_al)],
            destination: Place::local(LocalId(2)),
            target: Some(BodyBlockId(2)),
            unwind: kfrc_body::UnwindAction::Unreachable,
        },
        false,
    );
    bb.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Cast(
            kfrc_body::CastKind::PtrToPtr,
            Operand::Copy(Place::local(LocalId(1))),
            u64_ty,
        ),
    ));
    bb.finish_block(BodyTerm::Return, false);
    let body = bb.finish();
    let built = kfrc_cfg::build::build_function(&body).unwrap();
    let alloc_domains: Vec<AliasDomain> = built
        .insts()
        .iter()
        .filter(|r| !r.is_dead() && r.op == Opcode::HeapAlloc)
        .map(|r| r.alias)
        .collect();
    assert_eq!(alloc_domains.len(), 2);
    assert_ne!(alloc_domains[0], alloc_domains[1], "distinct HeapAllocs must receive distinct unique AliasDomains");
}

