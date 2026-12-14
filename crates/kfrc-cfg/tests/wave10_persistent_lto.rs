//! Wave 10 tests: persistent `.kfrc.ir` binary codec, ELF `SHF_EXCLUDE` section embedding,
//! corruption handling, and cross-process Thin-Import / Whole-Program Fat LTO round-trips.

use std::collections::BTreeSet;
use std::sync::Arc;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, DataBinding, DataObject, DataRelocation, EncodedFunction, FieldPerm, FunctionAbi,
    HeapAllocDecl, HeapAllocKind, IntegerWidth, PassMode, RecordedTypes, ScalarValidRange,
    ScalarValidity, SemanticLoopHint, SemanticLoopKind, SizeAlign, TypeShape,
};
use kfrc_cfg::cross_crate::{
    CrossCrateBinding, InMemCrateUnit, RuntimeRoutineSpec, WholeProgramLocalInput,
    apply_inmem_thin_import, merge_whole_program_lto,
};
use kfrc_cfg::cross_crate_codec::{decode_crate_unit, encode_crate_unit};
use kfrc_cfg::pipeline::{CratePipelineInput, ParExecutor, run_crate_pipeline};

struct SeqExecutor;
impl ParExecutor for SeqExecutor {
    fn par_map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static,
    {
        items.into_iter().map(f).collect()
    }
}
use kfrc_cfg::runtime::{AtomicOperation, VolatileOperation};
use kfrc_cfg_ir::TargetFeatureSet;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, Opcode, Terminator, ValueFact,
    encode_binop,
};
use kfrc_cfg_ir::summary::{FunctionSummary, compute_module_fnattrs};
use kfrc_object::{
    ObjectFunction, SymbolBinding, extract_kfrc_ir_from_elf, write_object_with_options,
};

fn build_upstream_unit() -> InMemCrateUnit {
    let mut base_types = RecordedTypes::new();
    let u64_ty = base_types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = base_types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    base_types.record_scalar_validity(
        bool_ty,
        ScalarValidity::Scalar(ScalarValidRange::new(8, 0, 1).unwrap()),
    );
    base_types.record_freeze(u64_ty);
    base_types.record_unpin(u64_ty);
    base_types.record_field_freeze_mask(u64_ty, 0);
    base_types.record_field_permissions(u64_ty, vec![FieldPerm::Frozen]);
    let shared_base = Arc::new(base_types);

    // Function 1: `dep_add_mul(x: u64) -> u64 { x * 3 + 7 }` (pub, small -> eligible for Thin & Fat)
    let abi_u64 = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut overlay1 = RecordedTypes::with_base(Arc::clone(&shared_base));
    let _extra_u8 = overlay1.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let mut f1 = Function::new("dep_add_mul", abi_u64.clone(), u64_ty, overlay1);
    f1.protected_frozen_mask = 1;
    f1.heap_allocs.push(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    f1.semantic_loops.push(SemanticLoopHint {
        kind: SemanticLoopKind::CountedSlice,
        header_bb: 0,
        step_bytes: 8,
    });
    let mut avx2_tf = TargetFeatureSet::baseline();
    avx2_tf.enable("avx2");
    f1.target_features = TargetFeatureSet::baseline();

    let bb0 = f1.new_block();
    let x = f1.add_param(u64_ty, ValueFact::Unknown, 0);
    let c3 = f1.add_const(ConstData::Scalar(3));
    let v3 = f1.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c3.0, 0, 0),
        u64_ty,
        ValueFact::Const(3),
    );
    let mul = f1.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Mul),
            x.0,
            v3.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let c7 = f1.add_const(ConstData::Scalar(7));
    let v7 = f1.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0),
        u64_ty,
        ValueFact::Const(7),
    );
    let add = f1.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            mul.0,
            v7.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f1.set_term(bb0, Terminator::Return(Some(add)));

    let ro_static = DataObject {
        symbol: "dep_priv_table".to_owned(),
        binding: DataBinding::Global { hidden: true },
        bytes: Arc::new(vec![1, 2, 3, 4, 5, 6, 7, 8]),
        align: 8,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        relocations: vec![DataRelocation {
            offset: 0,
            target: "dep_add_mul".to_owned(),
            addend: 0,
        }],
    };
    f1.data_objects.push(ro_static.clone());

    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    summaries.insert("dep_add_mul".to_owned(), FunctionSummary::compute(&f1));
    s_irs.insert("dep_add_mul".to_owned(), f1);
    compute_module_fnattrs(&s_irs, &mut summaries);

    let mut all_data = HashMap::default();
    all_data.insert(ro_static.symbol.clone(), ro_static);

    let mut rust_private_symbols = HashSet::default();
    rust_private_symbols.insert("dep_add_mul".to_owned());
    rust_private_symbols.insert("dep_priv_table".to_owned());

    let mut target_feature_masks = HashMap::default();
    target_feature_masks.insert("dep_avx2_helper".to_owned(), avx2_tf);

    InMemCrateUnit {
        crate_name: "upstream_dep".to_owned(),
        crate_id: 0xDEAD_BEEF_CAFE_BABE,
        rlib_path: None,
        s_irs,
        summaries,
        all_data,
        data_order: vec!["dep_priv_table".to_owned()],
        fn_bindings: vec![(
            "dep_add_mul".to_owned(),
            CrossCrateBinding::Global { hidden: false },
        )],
        internal_symbols: HashSet::default(),
        rust_private_symbols,
        discardable_symbols: HashSet::default(),
        address_taken: HashSet::default(),
        asm_symbols: HashSet::default(),
        no_inline_symbols: HashSet::default(),
        always_inline_symbols: HashSet::default(),
        hint_inline_symbols: HashSet::default(),
        target_feature_masks,
        runtime_specs: vec![
            (
                "__kfrc_atomic_load_u64".to_owned(),
                RuntimeRoutineSpec::Atomic(AtomicOperation::Load, 64, false),
            ),
            (
                "__kfrc_volatile_store_u8".to_owned(),
                RuntimeRoutineSpec::Volatile(VolatileOperation::Store, 8, false),
            ),
            ("__kfrc_clmul".to_owned(), RuntimeRoutineSpec::Clmul),
        ],
        is_deferred_stub: false,
    }
}

#[test]
fn wave10_codec_roundtrip_and_corruption_guards() {
    let orig = build_upstream_unit();
    let encoded = encode_crate_unit(&orig);
    assert!(
        encoded.starts_with(kfrc_body::codec::KFRC_IR_MAGIC),
        "encoded payload must start with KFRC_IR_MAGIC"
    );

    let decoded = decode_crate_unit(&encoded, None).expect("decode valid crate unit");
    assert_eq!(decoded.crate_name, orig.crate_name);
    assert_eq!(decoded.crate_id, orig.crate_id);
    assert_eq!(decoded.fn_bindings, orig.fn_bindings);
    assert_eq!(decoded.data_order, orig.data_order);
    assert_eq!(decoded.all_data, orig.all_data);
    assert_eq!(decoded.rust_private_symbols, orig.rust_private_symbols);
    assert_eq!(decoded.target_feature_masks, orig.target_feature_masks);
    assert_eq!(decoded.runtime_specs, orig.runtime_specs);
    assert_eq!(decoded.s_irs.len(), orig.s_irs.len());

    let f_orig = &orig.s_irs["dep_add_mul"];
    let f_dec = &decoded.s_irs["dep_add_mul"];
    assert_eq!(f_dec.inst_table.len(), f_orig.inst_table.len());
    assert_eq!(f_dec.blocks.len(), f_orig.blocks.len());
    assert_eq!(f_dec.protected_frozen_mask, f_orig.protected_frozen_mask);
    assert_eq!(f_dec.heap_allocs, f_orig.heap_allocs);
    assert_eq!(f_dec.semantic_loops, f_orig.semantic_loops);
    assert_eq!(f_dec.data_objects, f_orig.data_objects);
    assert_eq!(f_dec.types.base_len(), f_orig.types.base_len());
    assert_eq!(f_dec.types.total_len(), f_orig.types.total_len());
    assert!(f_dec.types.is_freeze(f_dec.return_ty));
    assert!(f_dec.types.is_unpin(f_dec.return_ty));
    assert_eq!(
        decoded.summaries["dep_add_mul"].no_write,
        orig.summaries["dep_add_mul"].no_write
    );

    // Corruption guards: flipped bit, bad magic, and truncated buffer MUST return Err.
    let mut bad_ck = encoded.clone();
    let last = bad_ck.len() - 1;
    bad_ck[last] ^= 0x01;
    assert!(decode_crate_unit(&bad_ck, None).is_err());

    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(decode_crate_unit(&bad_magic, None).is_err());

    assert!(decode_crate_unit(&encoded[..encoded.len() / 2], None).is_err());
}

#[test]
fn wave10_elf_kfrc_ir_section_embed_extract_and_cross_process_lto() {
    let orig = build_upstream_unit();
    let ir_bytes = encode_crate_unit(&orig);

    // 1. Embed `.kfrc.ir` inside an ELF64 object via `write_object_with_options`.
    let dummy_fn = ObjectFunction {
        function: EncodedFunction {
            symbol: "dep_add_mul".to_owned(),
            bytes: vec![0xC3],
            align: 16,
            relocations: Vec::new(),
            section_tier: kfrc_body::CodeSectionTier::Normal,
        },
        binding: SymbolBinding::Global { hidden: false },
    };
    let elf_bytes = write_object_with_options(
        &[dummy_fn],
        &[],
        &HashSet::default(),
        &[],
        Some(&ir_bytes),
    )
    .expect("write ELF with .kfrc.ir section");

    let extracted = extract_kfrc_ir_from_elf(&elf_bytes).expect("extract .kfrc.ir from ELF");
    assert_eq!(extracted, ir_bytes);
    let dep = Arc::new(decode_crate_unit(&extracted, None).expect("decode extracted .kfrc.ir"));

    // 2. Build a downstream executable `caller_main` calling `dep_add_mul(10)` -> 37.
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi_main = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut main_fn = Function::new("caller_main", abi_main, u64_ty, types);
    let callee_id = main_fn.add_callee(CalleeDecl {
        symbol: "dep_add_mul".to_owned(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let bb0 = main_fn.new_block();
    let c10 = main_fn.add_const(ConstData::Scalar(10));
    let v10 = main_fn.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0),
        u64_ty,
        ValueFact::Const(10),
    );
    let (ea, eb) = main_fn.push_extra(&[v10.0]);
    let res = main_fn.append_inst(
        bb0,
        InstRec::new(
            Opcode::Call,
            AliasDomain::SHARED_UNKNOWN,
            callee_id.0,
            ea,
            eb,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    main_fn.set_term(bb0, Terminator::Return(Some(res)));

    let make_input = |f: Function| {
        let mut s_irs = HashMap::default();
        let mut summaries = HashMap::default();
        summaries.insert("caller_main".to_owned(), FunctionSummary::compute(&f));
        s_irs.insert("caller_main".to_owned(), f);
        let mut root_symbols = BTreeSet::new();
        root_symbols.insert("caller_main".to_owned());
        CratePipelineInput {
            s_irs,
            summaries,
            work_symbols: vec!["caller_main".to_owned()],
            internal_symbols: HashSet::default(),
            address_taken: HashSet::default(),
            no_inline_symbols: HashSet::default(),
            always_inline_symbols: HashSet::default(),
            hint_inline_symbols: HashSet::default(),
            target_feature_masks: HashMap::default(),
            root_symbols,
            adapter_targets: HashSet::default(),
            data_reloc_targets: HashMap::default(),
            import_only_symbols: HashSet::default(),
            freeze_private_statics: HashSet::default(),
            freeze_pinned_statics: HashSet::default(),
            lazy_cold_only_symbols: HashSet::default(),
            cha_table: Default::default(),
            optimize: true,
            inline: true,
            pre_opt: true,
            enable_merge_functions: false,
        }
    };

    // 3a. Cross-process Thin-Import path:
    let mut thin_in = make_input(main_fn.clone());
    let mut thin_helpers = Vec::new();
    let thin_stats = apply_inmem_thin_import(&mut thin_in, &[Arc::clone(&dep)], &mut thin_helpers);
    assert_eq!(thin_stats.deps_used, 1);
    assert_eq!(thin_stats.thin_bodies_imported, 1);
    let thin_out = run_crate_pipeline(thin_in, None, &SeqExecutor).expect("thin pipeline");
    assert!(
        thin_out.total_inlined >= 1,
        "Thin-Import should inline dep_add_mul into caller_main"
    );

    // 3b. Cross-process Whole-Program Fat LTO path:
    let fat_local = WholeProgramLocalInput {
        pipeline_input: make_input(main_fn),
        all_fns: vec![(
            "caller_main".to_owned(),
            CrossCrateBinding::Global { hidden: false },
        )],
        all_data: HashMap::default(),
        data_order: Vec::new(),
        discardable_symbols: HashSet::default(),
        asm_symbols: HashSet::default(),
    };
    let merged = merge_whole_program_lto(fat_local, &[dep], &HashSet::default());
    assert_eq!(merged.stats.deps_used, 1);
    assert_eq!(merged.stats.internalized_fns, 1);
    let mut all_data = merged.all_data;
    let fat_out =
        run_crate_pipeline(merged.pipeline_input, Some(&mut all_data), &SeqExecutor)
            .expect("fat pipeline");
    // In Fat LTO, `dep_add_mul` is internalized so IPSCCP or inlining eliminates the call
    // completely, leaving `caller_main` with zero remaining call relocations!
    assert!(
        fat_out.encoded_map["caller_main"]
            .references()
            .next()
            .is_none(),
        "caller_main should inline/fold internalized dep_add_mul(10) with zero remaining call relocations"
    );
}
