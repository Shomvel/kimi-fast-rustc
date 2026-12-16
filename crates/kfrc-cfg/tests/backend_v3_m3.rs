//! Backend v3 Milestone 3 Integration Tests (`migration-roadmap.md` §1 & `backend-core-upgrades.md` §1):
//!
//! 1. Static 3-Phase `CopyingPhase` Reducer Stack (`phase::run_phase3_late_lower`): zero vtable,
//!    zero `rewrite_val_everywhere`, fused `CopyChain` + `SmallCopy` + `SliceCmp` + `SwitchLut`.
//! 2. Pillar 7 `ClosedChaTable` (`Uninhabited`, `SingleImpl`, `SmallImplSet`) + 3-state `LtoScope`
//!    (`SingleCrate` / `ThinImport` / `WholeProgramFat`) degradation enforcement.
//! 3. Tier 2 speculative vtable-pointer dispatch guard + direct fast-path calls with fallback.
//! 4. `IpLattice` whole-program lightweight IPSCCP: fat-pointer `&[T]` constant slice stride,
//!    unsigned range propagation, uniform return constant propagation, and root protection.
//! 5. Stock `rustc` closed-world vtable fallback: `ProgramGraph::run_ipsccp_and_cha` discovers
//!    2-vtable `SymSet` across callers, resolves `.rodata` vtable slots, populates `ClosedChaTable`,
//!    and speculatively devirtualizes hot `CallIndirect` sites.

use kfrc_body::{
    BinaryOp, DataBinding, DataObject, DataRelocation, FunctionAbi, IntegerWidth, Mutability,
    PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::cha::{ChaResolution, ClosedChaTable, LtoScope};
use kfrc_cfg::codegen::lower_to_x86_64;
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, CompileTier, ConstData, Function, InstRec, JumpTarget, Opcode,
    RangeU32, Terminator, ValueFact, encode_binop,
};
use kfrc_cfg::opt::devirt::run_devirt_with_cha;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::phase::run_phase3_late_lower;
use kfrc_cfg::program::{FuncNode, FuncStage, ProgramGraph, SymbolFlags, SymbolLinkage, SymbolOrigin};
use kfrc_cfg::verify::verify_function;
use kfrc_cfg::{SirFunction, TargetFeatureSet};

fn make_base_types() -> (
    RecordedTypes,
    kfrc_body::TyId, // u64
    kfrc_body::TyId, // i32
    kfrc_body::TyId, // ptr u8
    kfrc_body::TyId, // pair (slice / &dyn Trait)
    kfrc_body::TyId, // bool
) {
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let slice_u8 = types.intern(
        TypeShape::Slice { element: u8_ty },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    (types, u64_ty, i32_ty, ptr_u8, slice_u8, bool_ty)
}

fn make_rodata_vtable(vtable_sym: &str, method_sym: &str) -> DataObject {
    DataObject {
        symbol: vtable_sym.to_owned(),
        bytes: vec![0u8; 32].into(),
        align: 8,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        binding: DataBinding::Local,
        relocations: vec![DataRelocation {
            offset: 24,
            target: method_sym.to_owned(),
            addend: 0,
        }],
    }
}

fn push_indirect_abi(f: &mut Function, abi: FunctionAbi) -> u32 {
    let idx = f.indirect_abis.len() as u32;
    f.indirect_abis.push(abi);
    idx
}

fn make_sir_node(f: Function) -> FuncNode {
    FuncNode {
        summary: None,
        target_features: TargetFeatureSet::default(),
        stage: FuncStage::Sir(SirFunction::new(f)),
    }
}

#[test]
fn test_v3_m3_static_copying_phase_reducer_stack_fused_and_bit_exact() {
    let (types, u64_ty, i32_ty, ptr_u8, _, _) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("phase3_fused", abi, u64_ty, types);
    let tag = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_a = f.add_param(ptr_u8, ValueFact::Unknown, 0);
    let p_b = f.add_param(ptr_u8, ValueFact::Unknown, 0);
    let len = f.add_param(u64_ty, ValueFact::Unknown, 0);

    let bb0 = f.new_block();
    // Redundant Copy chain (must be collapsed in O(1) by `CopyChainReducer`).
    let tag_c1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, tag.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let tag_c2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, tag_c1.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );

    // Unknown-length `memcmp` call (must be expanded by `SliceCmpReducer` without `rewrite_val_everywhere`).
    let memcmp_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let cid = f.add_callee(CalleeDecl {
        symbol: "memcmp".into(),
        abi: memcmp_abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (es, el) = f.push_extra(&[p_a.0, p_b.0, len.0]);
    let cmp_res = f.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        i32_ty,
        ValueFact::Unknown,
    );
    // Keep `cmp_res` live via a simple use in `bb_merge`.
    let bb_merge = f.new_block();
    let merge_p = f.add_block_param(bb_merge, u64_ty);
    let cmp_u64 = f.append_inst(
        bb_merge,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg::ir::encode_cast(kfrc_body::CastKind::IntToInt),
            cmp_res.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb_merge,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            merge_p.0,
            cmp_u64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_merge.index()].term = Terminator::Return(Some(sum));

    // Dense 5-arm constant Switch (must be lowered by `SwitchLutReducer`).
    let vals = [11u64, 29, 47, 83, 131];
    let mut cases = Vec::new();
    for (k, &val) in vals.iter().enumerate() {
        let arm = f.new_block();
        let cid_k = f.add_const(ConstData::Scalar(u128::from(val)));
        let cv = f.append_inst(
            arm,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid_k.0, 0, 0),
            u64_ty,
            ValueFact::Const(val),
        );
        let ea = f.push_edge_args(&[cv]);
        f.blocks[arm.index()].term = Terminator::Goto(JumpTarget {
            block: bb_merge,
            args: ea,
        });
        cases.push((k as u64, JumpTarget {
            block: arm,
            args: RangeU32::EMPTY,
        }));
    }
    let def_blk = f.new_block();
    let cid_d = f.add_const(ConstData::Scalar(999));
    let cv_d = f.append_inst(
        def_blk,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cid_d.0, 0, 0),
        u64_ty,
        ValueFact::Const(999),
    );
    let ea_d = f.push_edge_args(&[cv_d]);
    f.blocks[def_blk.index()].term = Terminator::Goto(JumpTarget {
        block: bb_merge,
        args: ea_d,
    });
    f.blocks[bb0.index()].term = Terminator::Switch {
        discriminant: tag_c2,
        cases,
        otherwise: JumpTarget {
            block: def_blk,
            args: RangeU32::EMPTY,
        },
    };
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).expect("pre-phase3 IR valid");

    let flags = f.compute_flags();
    let (out, stats) = run_phase3_late_lower(f, flags, true, true, true);
    verify_function(&out).expect("post-phase3 IR valid");

    assert!(stats.copies_elided >= 2, "CopyChainReducer must collapse copies: {stats:?}");
    assert_eq!(stats.slice_cmps_inlined, 1, "SliceCmpReducer must expand memcmp: {stats:?}");
    assert_eq!(stats.switches_lut_lowered, 1, "SwitchLutReducer must lower dense switch: {stats:?}");

    // Verify bit-exact execution via S-IR reference interpreter (supports `.rodata` LUT loads!)
    // and verify full LIR sealing + x86-64 machine code emission succeed cleanly.
    let no_callees = kfrc_body::fx_hash::HashMap::default();
    for (k, &expect) in vals.iter().enumerate() {
        let got = kfrc_cfg::eval::eval_function(
            &out,
            &[
                kfrc_cfg::eval::EvalValue::Scalar(k as u64),
                kfrc_cfg::eval::EvalValue::Scalar(0),
                kfrc_cfg::eval::EvalValue::Scalar(0),
                kfrc_cfg::eval::EvalValue::Scalar(0),
            ],
            &no_callees,
        )
        .expect("eval_function");
        assert_eq!(
            got.value,
            kfrc_cfg::eval::EvalValue::Scalar(expect),
            "LUT mismatch for tag={k}"
        );
    }
    let got_def = kfrc_cfg::eval::eval_function(
        &out,
        &[
            kfrc_cfg::eval::EvalValue::Scalar(99),
            kfrc_cfg::eval::EvalValue::Scalar(0),
            kfrc_cfg::eval::EvalValue::Scalar(0),
            kfrc_cfg::eval::EvalValue::Scalar(0),
        ],
        &no_callees,
    )
    .expect("eval_function default");
    assert_eq!(got_def.value, kfrc_cfg::eval::EvalValue::Scalar(999));

    let lir = lower_sir_to_lir(SirFunction::new(out)).expect("LIR sealing must succeed");
    let lowered = lower_to_x86_64(&lir);
    assert!(!lowered.encoded.bytes.is_empty());
}

#[test]
fn test_v3_m3_pillar7_cha_single_impl_uninhabited_and_lto_scope_degradation() {
    let (types, u64_ty, _, ptr_u8, _, _) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let call_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let build_indirect_fn = |name: &str| {
        let mut f = Function::new(name, abi.clone(), u64_ty, types.clone());
        let fn_ptr = f.add_param(ptr_u8, ValueFact::Unknown, 0);
        let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let abi_id = push_indirect_abi(&mut f, call_abi.clone());
        let (es, el) = f.push_extra(&[fn_ptr.0, x.0]);
        let r = f.append_inst(
            bb0,
            InstRec::new(Opcode::CallIndirect, AliasDomain::SHARED_UNKNOWN, abi_id, es, el),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(r));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        f
    };

    // 1. Public trait `SingleImpl { crate_private: false }` MUST degrade to `Open` under SingleCrate & ThinImport!
    let mut cha_single = ClosedChaTable::with_scope(LtoScope::SingleCrate);
    cha_single.insert_callsite(
        "caller_pub",
        0,
        ChaResolution::SingleImpl {
            method_symbol: "concrete_impl".into(),
            crate_private: false,
        },
    );
    let mut f_sc = build_indirect_fn("caller_pub");
    let st_sc = run_devirt_with_cha(&mut f_sc, None, Some(&cha_single));
    assert_eq!(st_sc.calls_devirtualized, 0, "SingleCrate must NOT devirt non-private trait");

    cha_single.scope = LtoScope::ThinImport;
    let mut f_thin = build_indirect_fn("caller_pub");
    let st_thin = run_devirt_with_cha(&mut f_thin, None, Some(&cha_single));
    assert_eq!(st_thin.calls_devirtualized, 0, "ThinImport must NOT devirt non-private trait");

    // 2. Under `WholeProgramFat`, the exact same entry MUST statically devirtualize to `Opcode::Call`!
    cha_single.scope = LtoScope::WholeProgramFat;
    let mut f_fat = build_indirect_fn("caller_pub");
    let st_fat = run_devirt_with_cha(&mut f_fat, None, Some(&cha_single));
    assert_eq!(st_fat.calls_devirtualized, 1, "WholeProgramFat must devirt SingleImpl");
    verify_function(&f_fat).expect("devirt SingleImpl IR valid");
    assert!(
        f_fat.blocks[0]
            .insts
            .iter()
            .any(|&v| !f_fat.inst(v).is_dead() && f_fat.inst(v).op == Opcode::Call),
        "CallIndirect must be rewritten to direct Call"
    );

    // 3. `Uninhabited { crate_private: true }` prunes unreachable indirect call even under SingleCrate!
    let mut cha_uninh = ClosedChaTable::with_scope(LtoScope::SingleCrate);
    cha_uninh.insert_callsite(
        "caller_uninh",
        0,
        ChaResolution::Uninhabited {
            crate_private: true,
        },
    );
    let mut f_un = build_indirect_fn("caller_uninh");
    let st_un = run_devirt_with_cha(&mut f_un, None, Some(&cha_uninh));
    assert_eq!(st_un.calls_pruned_uninhabited, 1);
    assert!(matches!(f_un.blocks[0].term, Terminator::Unreachable));
    verify_function(&f_un).expect("pruned Uninhabited IR valid");
}

#[test]
fn test_v3_m3_pillar7_cha_small_impl_set_tier2_speculative_guard() {
    let (types, u64_ty, _, ptr_u8, _, _) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let call_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let mut f = Function::new("hot_dyn_dispatch", abi, u64_ty, types);
    f.compile_tier = CompileTier::Tier2Hot;
    let vt_ptr = f.add_param(ptr_u8, ValueFact::NonNull, 0);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let method_ptr = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 24, vt_ptr.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let abi_id = push_indirect_abi(&mut f, call_abi);
    let (es, el) = f.push_extra(&[method_ptr.0, x.0]);
    let res = f.append_inst(
        bb0,
        InstRec::new(Opcode::CallIndirect, AliasDomain::SHARED_UNKNOWN, abi_id, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(res));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let mut cha = ClosedChaTable::with_scope(LtoScope::SingleCrate);
    cha.insert_callsite(
        "hot_dyn_dispatch",
        0,
        ChaResolution::SmallImplSet {
            targets: vec![
                ("vt_add".into(), "impl_add".into()),
                ("vt_mul".into(), "impl_mul".into()),
            ],
            compare_vtable: true,
            crate_private: true,
        },
    );

    let st = run_devirt_with_cha(&mut f, None, Some(&cha));
    assert_eq!(st.calls_speculated, 1, "SmallImplSet must emit Tier 2 speculative guard");
    verify_function(&f).expect("speculative dispatch IR must verify");

    let direct_callees: Vec<&str> = f
        .callees
        .iter()
        .map(|c| c.symbol.as_str())
        .collect();
    assert!(direct_callees.contains(&"impl_add"));
    assert!(direct_callees.contains(&"impl_mul"));
    assert!(f.symbols.iter().any(|s| s == "vt_add"));
    assert!(f.symbols.iter().any(|s| s == "vt_mul"));
    // Indirect fallback must still exist for any unexpected concrete type!
    assert!(
        f.blocks.iter().any(|b| b
            .insts
            .iter()
            .any(|&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::CallIndirect)),
        "CallIndirect fallback must be preserved"
    );
}

#[test]
fn test_v3_m3_ipsccp_fat_pointer_slice_stride_range_and_return_const() {
    let (types, u64_ty, _, ptr_u8, slice_u8, _) = make_base_types();

    // Internal callee: `fn internal_worker(s: &[u8], n: u64) -> u64 { return s.len() + n; }`
    let worker_abi = FunctionAbi {
        args: vec![PassMode::Pair, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut worker = Function::new("internal_worker", worker_abi.clone(), u64_ty, types.clone());
    let s_param = worker.add_param(slice_u8, ValueFact::Unknown, 0);
    let n_param = worker.add_param(u64_ty, ValueFact::Unknown, 0);
    let wbb = worker.new_block();
    let slen = worker.append_inst(
        wbb,
        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, s_param.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let wsum = worker.append_inst(
        wbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            slen.0,
            n_param.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    worker.blocks[wbb.index()].term = Terminator::Return(Some(wsum));
    worker.analyze_cfg_and_escapes();
    worker.recompute_uses();

    // Helper returning uniform constant enum tag `1`.
    let tag_abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut const_tag_fn = Function::new("always_ok_tag", tag_abi.clone(), u64_ty, types.clone());
    let tbb = const_tag_fn.new_block();
    let c1_id = const_tag_fn.add_const(ConstData::Scalar(1));
    let c1 = const_tag_fn.append_inst(
        tbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    const_tag_fn.blocks[tbb.index()].term = Terminator::Return(Some(c1));
    const_tag_fn.analyze_cfg_and_escapes();
    const_tag_fn.recompute_uses();

    // Root caller passing `MakeSlice(p, 16)` twice with `n = 4` and `n = 12`, plus calling `always_ok_tag()`.
    let root_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut root = Function::new("root_entry", root_abi, u64_ty, types.clone());
    let p = root.add_param(ptr_u8, ValueFact::NonNull, 0);
    let rbb = root.new_block();
    let c16_id = root.add_const(ConstData::Scalar(16));
    let c16 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(16),
    );
    let slice_val = root.append_inst(
        rbb,
        InstRec::new(Opcode::MakeSlice, AliasDomain::NONE, 0, p.0, c16.0),
        slice_u8,
        ValueFact::Unknown,
    );
    let c4_id = root.add_const(ConstData::Scalar(4));
    let c4 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c4_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(4),
    );
    let c12_id = root.add_const(ConstData::Scalar(12));
    let c12 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c12_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(12),
    );
    let w_cid = root.add_callee(CalleeDecl {
        symbol: "internal_worker".into(),
        abi: worker_abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (e1s, e1l) = root.push_extra(&[slice_val.0, c4.0]);
    let r1 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, w_cid.0, e1s, e1l),
        u64_ty,
        ValueFact::Unknown,
    );
    let (e2s, e2l) = root.push_extra(&[slice_val.0, c12.0]);
    let r2 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, w_cid.0, e2s, e2l),
        u64_ty,
        ValueFact::Unknown,
    );
    let t_cid = root.add_callee(CalleeDecl {
        symbol: "always_ok_tag".into(),
        abi: tag_abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let rtag = root.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, t_cid.0, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let s1 = root.append_inst(
        rbb,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), r1.0, r2.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let s2 = root.append_inst(
        rbb,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), s1.0, rtag.0),
        u64_ty,
        ValueFact::Unknown,
    );
    root.blocks[rbb.index()].term = Terminator::Return(Some(s2));
    root.analyze_cfg_and_escapes();
    root.recompute_uses();

    let mut graph = ProgramGraph::new();
    graph.cha_table.scope = LtoScope::WholeProgramFat;
    let root_id = graph
        .define_func(
            "root_entry",
            SymbolLinkage::Global { hidden: false },
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
            make_sir_node(root),
        )
        .unwrap();
    graph.roots.insert(root_id);
    graph
        .define_func(
            "internal_worker",
            SymbolLinkage::Local,
            SymbolOrigin::Defined,
            SymbolFlags(SymbolFlags::RUST_PRIVATE),
            make_sir_node(worker),
        )
        .unwrap();
    graph
        .define_func(
            "always_ok_tag",
            SymbolLinkage::Local,
            SymbolOrigin::Defined,
            SymbolFlags(SymbolFlags::RUST_PRIVATE),
            make_sir_node(const_tag_fn),
        )
        .unwrap();

    let (ipcp_st, _) = graph.run_ipsccp_and_cha();
    assert_eq!(ipcp_st.pair_words_propagated, 1, "SliceLen(s) must fold to Const(16)");
    assert!(ipcp_st.range_facts_propagated >= 1, "n param must receive UnsignedRange[4..=12]");
    assert_eq!(ipcp_st.const_returns_propagated, 1, "always_ok_tag return must fold to Const(1)");

    let wid = graph.lookup("internal_worker").unwrap();
    if let kfrc_cfg::program::SymbolKind::Func(fnode) = graph.node(wid).kind()
        && let kfrc_cfg::program::FuncStage::Sir(ref sir) = fnode.stage
    {
        verify_function(sir).expect("IPSCCP worker IR valid");
        let n_pv = sir.param_values[1];
        assert_eq!(
            sir.fact(n_pv),
            ValueFact::UnsignedRange { min: 4, max: 12 },
            "exact joined unsigned range must be stamped on param"
        );
        assert!(
            sir.blocks[0]
                .insts
                .iter()
                .all(|&v| sir.inst(v).is_dead() || sir.inst(v).op != Opcode::SliceLen),
            "SliceLen must be replaced by Const(16)"
        );
    } else {
        panic!("expected Sir node for internal_worker");
    }
}

#[test]
fn test_v3_m3_ipsccp_stock_rustc_vtable_fallback_discovers_cha_and_devirtualizes() {
    let (types, u64_ty, _, ptr_u8, dyn_pair_ty, _) = make_base_types();

    // Internal `Tier2Hot` dispatcher taking `&dyn Trait` (`PassMode::Pair`), loading slot 24, calling indirectly.
    let disp_abi = FunctionAbi {
        args: vec![PassMode::Pair, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let method_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut disp = Function::new("dyn_dispatch", disp_abi.clone(), u64_ty, types.clone());
    disp.compile_tier = CompileTier::Tier2Hot;
    let obj_p = disp.add_param(dyn_pair_ty, ValueFact::Unknown, 0);
    let arg_x = disp.add_param(u64_ty, ValueFact::Unknown, 0);
    let dbb = disp.new_block();
    let data_ptr = disp.append_inst(
        dbb,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, obj_p.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let vt_ptr = disp.append_inst(
        dbb,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, obj_p.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let mptr = disp.append_inst(
        dbb,
        InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 24, vt_ptr.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let abi_id = push_indirect_abi(&mut disp, method_abi);
    let (es, el) = disp.push_extra(&[mptr.0, data_ptr.0, arg_x.0]);
    let res = disp.append_inst(
        dbb,
        InstRec::new(Opcode::CallIndirect, AliasDomain::SHARED_UNKNOWN, abi_id, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    disp.blocks[dbb.index()].term = Terminator::Return(Some(res));
    disp.analyze_cfg_and_escapes();
    disp.recompute_uses();

    // Root caller passes TWO distinct concrete vtables (`vt_alpha`, `vt_beta`) into `dyn_dispatch`.
    let root_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut root = Function::new("stock_root", root_abi, u64_ty, types.clone());
    let dp = root.add_param(ptr_u8, ValueFact::NonNull, 0);
    let xv = root.add_param(u64_ty, ValueFact::Unknown, 0);
    let rbb = root.new_block();
    let sid_a = root.intern_symbol("vt_alpha");
    let vta = root.append_inst(
        rbb,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid_a.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let fat_a = root.append_inst(
        rbb,
        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, dp.0, vta.0),
        dyn_pair_ty,
        ValueFact::Unknown,
    );
    let sid_b = root.intern_symbol("vt_beta");
    let vtb = root.append_inst(
        rbb,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid_b.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let fat_b = root.append_inst(
        rbb,
        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, dp.0, vtb.0),
        dyn_pair_ty,
        ValueFact::Unknown,
    );
    let d_cid = root.add_callee(CalleeDecl {
        symbol: "dyn_dispatch".into(),
        abi: disp_abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (e1s, e1l) = root.push_extra(&[fat_a.0, xv.0]);
    let r1 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, d_cid.0, e1s, e1l),
        u64_ty,
        ValueFact::Unknown,
    );
    let (e2s, e2l) = root.push_extra(&[fat_b.0, xv.0]);
    let r2 = root.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, d_cid.0, e2s, e2l),
        u64_ty,
        ValueFact::Unknown,
    );
    let tot = root.append_inst(
        rbb,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), r1.0, r2.0),
        u64_ty,
        ValueFact::Unknown,
    );
    root.blocks[rbb.index()].term = Terminator::Return(Some(tot));
    root.analyze_cfg_and_escapes();
    root.recompute_uses();

    // Empty initial `ClosedChaTable` (Stock `rustc` mode!) + `.rodata` vtables in `ProgramGraph`.
    let mut graph = ProgramGraph::new();
    graph.cha_table.scope = LtoScope::SingleCrate;
    graph
        .define_data(
            make_rodata_vtable("vt_alpha", "alpha_method"),
            SymbolLinkage::Local,
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
        )
        .unwrap();
    graph
        .define_data(
            make_rodata_vtable("vt_beta", "beta_method"),
            SymbolLinkage::Local,
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
        )
        .unwrap();
    let root_id = graph
        .define_func(
            "stock_root",
            SymbolLinkage::Global { hidden: false },
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
            make_sir_node(root),
        )
        .unwrap();
    graph.roots.insert(root_id);
    graph
        .define_func(
            "dyn_dispatch",
            SymbolLinkage::Local,
            SymbolOrigin::Defined,
            SymbolFlags(SymbolFlags::RUST_PRIVATE),
            make_sir_node(disp),
        )
        .unwrap();

    let (ipcp_st, devirt_st) = graph.run_ipsccp_and_cha();
    assert_eq!(
        ipcp_st.cha_vtable_sets_discovered, 1,
        "IPSCCP Stock rustc fallback must discover 2-vtable SymSet"
    );
    assert_eq!(
        devirt_st.calls_speculated, 1,
        "devirt must emit speculative guard from IPSCCP-populated ClosedChaTable"
    );

    let did = graph.lookup("dyn_dispatch").unwrap();
    if let kfrc_cfg::program::SymbolKind::Func(fnode) = graph.node(did).kind()
        && let kfrc_cfg::program::FuncStage::Sir(ref sir) = fnode.stage
    {
        verify_function(sir).expect("Stock rustc speculated dyn_dispatch IR valid");
        let callees: Vec<&str> = sir.callees.iter().map(|c| c.symbol.as_str()).collect();
        assert!(callees.contains(&"alpha_method"));
        assert!(callees.contains(&"beta_method"));
    } else {
        panic!("expected Sir node for dyn_dispatch");
    }
}

#[test]
fn test_v3_tier0_excludes_alloc_raw_vec_and_display_drop() {
    use std::collections::BTreeSet;
    use kfrc_body::fx_hash::{HashMap, HashSet};
    use kfrc_cfg::opt::{is_alloc_fast_symbol, is_cold_symbol_name};
    use kfrc_cfg::pipeline::classify_crate_compile_tiers;
    use kfrc_cfg::summary::FunctionSummary;

    assert!(!is_cold_symbol_name(
        "_RINvNtCs_4core3ptr13drop_in_placeINtNtCs_5alloc3vec3VechEE"
    ));
    assert!(!is_cold_symbol_name(
        "_RNvXs_16percent_encodingNtB4_13PercentEncodeNtNtCs_4core3fmt7Display3fmt"
    ));
    assert!(is_cold_symbol_name(
        "_ZN4core9panicking18panic_bounds_check17h1234E"
    ));
    assert!(is_alloc_fast_symbol(
        "_RNvMs4_NtCs_5alloc7raw_vecNtB5_11RawVecInner11finish_grow"
    ));
    assert!(is_alloc_fast_symbol(
        "_RINvNvMs2_NtCs_5alloc7raw_vecINtB8_11RawVecInnerpE7reserve21do_reserve_and_handle"
    ));

    // Even when `do_reserve_and_handle` has `#[cold]` on its entry block and calls `finish_grow`,
    // neither allocator fast-path function may be demoted to `Tier0Cold`.
    let (types, u64_ty, _, _, _, _) = make_base_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let reserve_sym =
        "_RINvNvMs2_NtCs_5alloc7raw_vecINtB8_11RawVecInnerpE7reserve21do_reserve_and_handle";
    let grow_sym = "_RNvMs4_NtCs_5alloc7raw_vecNtB5_11RawVecInner11finish_grow";

    let mut f_res = Function::new(reserve_sym, abi.clone(), u64_ty, types.clone());
    let p0 = f_res.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f_res.new_block();
    f_res.blocks[bb0.index()].is_cold = true;
    let cid = f_res.add_callee(CalleeDecl {
        symbol: grow_sym.into(),
        abi: abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (as0, al0) = f_res.push_extra(&[p0.0]);
    let r0 = f_res.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, as0, al0),
        u64_ty,
        ValueFact::Unknown,
    );
    f_res.blocks[bb0.index()].term = Terminator::Return(Some(r0));
    f_res.analyze_cfg_and_escapes();
    f_res.recompute_uses();

    let mut f_grow = Function::new(grow_sym, abi, u64_ty, types);
    let pg = f_grow.add_param(u64_ty, ValueFact::Unknown, 0);
    let gbb = f_grow.new_block();
    f_grow.blocks[gbb.index()].term = Terminator::Return(Some(pg));
    f_grow.analyze_cfg_and_escapes();
    f_grow.recompute_uses();

    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    summaries.insert(reserve_sym.into(), FunctionSummary::compute(&f_res));
    summaries.insert(grow_sym.into(), FunctionSummary::compute(&f_grow));
    s_irs.insert(reserve_sym.into(), f_res);
    s_irs.insert(grow_sym.into(), f_grow);

    let mut internal = HashSet::default();
    internal.insert(reserve_sym.into());
    internal.insert(grow_sym.into());
    let mut roots = BTreeSet::new();
    roots.insert(reserve_sym.into());

    classify_crate_compile_tiers(
        &mut s_irs,
        &summaries,
        &internal,
        &HashSet::default(),
        &roots,
        &HashSet::default(),
        &HashSet::default(),
        &HashMap::default(),
        &HashSet::default(),
    );
    assert_eq!(s_irs[reserve_sym].compile_tier, CompileTier::Tier1Warm);
    assert_eq!(s_irs[grow_sym].compile_tier, CompileTier::Tier1Warm);
}

#[test]
fn test_v3_propagate_noreturn_cold_calls_truncates_caller() {
    use kfrc_body::fx_hash::{HashMap, HashSet};
    use kfrc_cfg::pipeline::propagate_noreturn_cold_calls;

    let (types, u64_ty, _, _, _, bool_ty) = make_base_types();
    let abi_panic = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let abi_caller = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Diverging Tier0Cold panic closure (zero Return terminators).
    let mut panic_fn = Function::new("panic_closure", abi_panic.clone(), u64_ty, types.clone());
    let pbb = panic_fn.new_block();
    panic_fn.blocks[pbb.index()].term = Terminator::Unreachable;
    panic_fn.compile_tier = CompileTier::Tier0Cold;
    panic_fn.analyze_cfg_and_escapes();

    // Hot caller that calls `panic_closure` on one branch and previously merged back to `bb_join`.
    let mut caller = Function::new("hot_caller", abi_caller, u64_ty, types);
    let x = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = caller.new_block();
    let bb_cold = caller.new_block();
    let bb_join = caller.new_block();
    let jp = caller.add_block_param(bb_join, u64_ty);

    let c0_idx = caller.add_const(ConstData::Scalar(0));
    let c0 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_idx.0, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cond = caller.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Eq),
            x.0,
            c0.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let else_args = caller.push_edge_args(&[x]);
    caller.blocks[bb0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: bb_cold,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_join,
            args: else_args,
        },
    };
    let cid = caller.add_callee(CalleeDecl {
        symbol: "panic_closure".into(),
        abi: abi_panic,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let r = caller.append_inst(
        bb_cold,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cold_args = caller.push_edge_args(&[r]);
    caller.blocks[bb_cold.index()].term = Terminator::Goto(JumpTarget {
        block: bb_join,
        args: cold_args,
    });
    caller.blocks[bb_join.index()].term = Terminator::Return(Some(jp));
    caller.compile_tier = CompileTier::Tier2Hot;
    caller.analyze_cfg_and_escapes();
    caller.recompute_uses();

    let mut s_irs = HashMap::default();
    s_irs.insert("panic_closure".into(), panic_fn);
    s_irs.insert("hot_caller".into(), caller);

    let truncated = propagate_noreturn_cold_calls(&mut s_irs, &HashSet::default());
    assert_eq!(truncated, 1);
    let c_after = &s_irs["hot_caller"];
    assert!(matches!(
        c_after.blocks[bb_cold.index()].term,
        Terminator::Unreachable
    ));
    assert!(c_after.blocks[bb_cold.index()].is_cold);
    verify_function(c_after).expect("truncated noreturn caller must remain verifier-clean");
}

#[test]
fn test_v3_mem_cache_store_to_loadsx_stlf_forwarding() {
    use kfrc_body::CastKind;
    use kfrc_cfg::codegen::eval::eval_machine;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::ir::{StackSlotDecl, encode_cast};

    // Store an 8-byte value containing a negative i32 in its low 32 bits (`0x1234_5678_ffff_ffe5`),
    // then immediately perform a 4-byte sign-extending load (`Load` of i32 -> `LoadSx`), and verify
    // mem_cache forwards `Store(8B) -> LoadSx(4B)` into `Movsx(32)` bit-exact (-27i64) with zero
    // `LoadSx` remaining in the final machine code.
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_i32 = types.intern(
        TypeShape::RawPointer {
            pointee: i32_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("stlf_loadsx_forward", abi, u64_ty, types);
    let p = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let slot = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let saddr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, saddr.0, p.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let p32 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::PtrToPtr),
            saddr.0,
            0,
        ),
        ptr_i32,
        ValueFact::Unknown,
    );
    let v32 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p32.0, 0),
        i32_ty,
        ValueFact::Unknown,
    );
    let v64 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            v32.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(v64));
    f.compile_tier = CompileTier::Tier2Hot;
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let sir = SirFunction::new(f);
    let lir = lower_sir_to_lir(sir).expect("L-IR lower");
    let mach = lower_to_x86_64(&lir);
    let has_loadsx = mach
        .mfunc
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| matches!(i, MInst::LoadSx { .. })));
    assert!(
        !has_loadsx,
        "mem_cache must forward Store(8B) -> LoadSx(4B) into Movsx to prevent Zen 4 STLF stalls"
    );
    for (input, expect) in [
        (0x1234_5678_ffff_ffe5u64, (-27i64) as u64),
        (0xffff_ffff_0000_002au64, 42u64),
        (0x0000_0000_8000_0000u64, (i32::MIN as i64) as u64),
    ] {
        let got = eval_machine(&mach.mfunc, &[input]).expect("eval").0;
        assert_eq!(got, expect, "LoadSx forwarding mismatch for {input:#x}");
    }
}

#[test]
fn ipsccp_preserves_callers_outside_the_sir_snapshot() {
    use kfrc_body::{CastExtension, ScalarAbi};
    use kfrc_cfg::program::SymbolKind;
    let (types, _, _, _, _, boolean) = make_base_types();
    let mode = PassMode::DirectScalar(ScalarAbi {
        bits: 1,
        extension: CastExtension::Zero,
        is_float: false,
    });
    let abi = FunctionAbi {
        args: vec![mode],
        ret: mode,
        c_variadic: false,
    };
    let mut helper = Function::new("identity", abi.clone(), boolean, types.clone());
    let param = helper.add_param(boolean, ValueFact::Unknown, 0);
    let bb = helper.new_block();
    helper.set_term(bb, Terminator::Return(Some(param)));
    helper.analyze_cfg_and_uses();
    let caller = |name: &str, value: u64| {
        let mut f = Function::new(
            name,
            FunctionAbi {
                args: vec![],
                ..abi.clone()
            },
            boolean,
            types.clone(),
        );
        let bb = f.new_block();
        let id = f.add_const(ConstData::Scalar(value.into()));
        let arg = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            boolean,
            ValueFact::Const(value),
        );
        let target = f.add_callee(CalleeDecl {
            symbol: helper.symbol.clone(),
            abi: abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (a, n) = f.push_extra(&[arg.0]);
        let result = f.append_inst(
            bb,
            InstRec::new(Opcode::Call, AliasDomain::NONE, target.0, a, n),
            boolean,
            ValueFact::Unknown,
        );
        f.set_term(bb, Terminator::Return(Some(result)));
        f.analyze_cfg_and_uses();
        f
    };
    let lir = lower_sir_to_lir(SirFunction::new(caller("other", 0))).unwrap();
    for (stage, pin, asm) in [
        (FuncStage::Encoded(kfrc_cfg::encode_lowered_function(&lir)), false, false),
        (FuncStage::Lir(lir), false, false),
        (FuncStage::Sir(SirFunction::new(caller("other", 1))), true, false),
        (FuncStage::Sir(SirFunction::new(caller("other", 1))), false, true),
    ] {
        let mut graph = ProgramGraph::new();
        let other = FuncNode {
            stage,
            summary: None,
            target_features: TargetFeatureSet::default(),
        };
        for (name, node) in [
            ("identity", make_sir_node(helper.clone())),
            ("visible", make_sir_node(caller("visible", 1))),
            ("other", other),
        ] {
            let id = graph
                .define_func(
                    name,
                    SymbolLinkage::Local,
                    SymbolOrigin::Defined,
                    SymbolFlags::EMPTY,
                    node,
                )
                .unwrap();
            if name != "identity" {
                graph.roots.insert(id);
            }
        }
        let target = graph.lookup("identity").unwrap();
        if pin {
            graph.opaque_pins.insert(target);
        }
        if asm {
            graph.asm_refs.pending = true;
            graph.asm_refs.protected.insert(target);
        }
        graph.refresh_symbol_flags();
        let (st, _) = graph.run_ipsccp_and_cha();
        assert_eq!(st.const_args_propagated, 0);
        let SymbolKind::Func(node) = graph.node(graph.lookup("identity").unwrap()).kind() else {
            panic!()
        };
        let FuncStage::Sir(f) = &node.stage else {
            panic!()
        };
        assert!(matches!(f.blocks[0].term, Terminator::Return(Some(v)) if v == param));
    }
}
