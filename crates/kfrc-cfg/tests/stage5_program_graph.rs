//! Stage 5 regression suite (`program-graph.md` + `migration-plan.md` Stage 5 gates):
//! 1. Safe ICF address uniqueness (`&f1 != &f2` & `&g1 != &g2`) + L35 code-level `SymbolAddr`
//! 2. Multi-crate `STB_LOCAL` alpha-rename + L50 `Pending` raw inline-asm protection
//! 3. Thin-Import & inliner `unnamed_address` guard (never duplicate named `&up_X` statics)
//! 4. Fat LTO strict ELF strong-beats-weak for BOTH `Func` and `Data`
//! 5. Post-sharding cross-object `STB_LOCAL` co-location/promotion + 3-point `verify_program_graph`
//! 6. L51 `RefBinding::Weak` undefined external references (null-check preserved + `STB_WEAK` ELF)

use std::collections::BTreeSet;
use std::sync::Arc;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    AsmOptions, AsmTemplatePiece, BinaryOp, CastKind, CodeRelocation, CodeRelocationKind,
    DataBinding, DataObject, DataRelocation, EncodedFunction, FunctionAbi, IntegerWidth,
    Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::cross_crate::{
    CrossCrateBinding, InMemCrateUnit, WholeProgramLocalInput, apply_inmem_thin_import,
    merge_whole_program_lto,
};
use kfrc_cfg::ir::{
    ConstData, Function, InlineAsmDecl, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    ValueFact, encode_binop, encode_cast,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::pipeline::{CratePipelineInput, SerialExecutor, run_crate_pipeline};
use kfrc_cfg::program::{
    FuncNode, FuncStage, ObjectShard, ProgramGraph, ProgramVerifyPhase, RefBinding, SymbolFlags,
    SymbolLinkage, SymbolOrigin, alpha_rename_unit_locals, has_pending_raw_asm_template,
    promote_cross_shard_locals, verify_program_graph,
};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::{SirFunction, TargetFeatureSet};
use kfrc_object::{ObjectFunction, SymbolBinding, write_object_with_data, write_object_with_data_and_weak_refs};

/// Minimal pure-Rust ELF64 symbol table lookup (zero external dependencies).
/// Returns `Some((st_shndx, st_bind))` where `st_bind = st_info >> 4` (0=LOCAL, 1=GLOBAL, 2=WEAK).
fn find_elf64_sym(elf: &[u8], target: &str) -> Option<(u16, u8)> {
    assert!(elf.len() >= 64 && &elf[0..4] == b"\x7fELF" && elf[4] == 2);
    let u16_le = |off: usize| u16::from_le_bytes(elf[off..off + 2].try_into().unwrap());
    let u32_le = |off: usize| u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
    let u64_le = |off: usize| u64::from_le_bytes(elf[off..off + 8].try_into().unwrap());
    let e_shoff = u64_le(40) as usize;
    let e_shentsize = u16_le(58) as usize;
    let e_shnum = u16_le(60) as usize;
    for i in 0..e_shnum {
        let sh = e_shoff + i * e_shentsize;
        let sh_type = u32_le(sh + 4);
        if sh_type != 2 {
            // SHT_SYMTAB = 2
            continue;
        }
        let sh_offset = u64_le(sh + 24) as usize;
        let sh_size = u64_le(sh + 32) as usize;
        let sh_link = u32_le(sh + 40) as usize;
        let sh_entsize = u64_le(sh + 56) as usize;
        let str_sh = e_shoff + sh_link * e_shentsize;
        let str_off = u64_le(str_sh + 24) as usize;
        let str_size = u64_le(str_sh + 32) as usize;
        let strtab = &elf[str_off..str_off + str_size];
        let count = sh_size / sh_entsize;
        for j in 0..count {
            let sym = sh_offset + j * sh_entsize;
            let st_name = u32_le(sym) as usize;
            let st_info = elf[sym + 4];
            let st_shndx = u16_le(sym + 6);
            if st_name < strtab.len() {
                let end = strtab[st_name..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| st_name + p)
                    .unwrap_or(strtab.len());
                if &strtab[st_name..end] == target.as_bytes() {
                    return Some((st_shndx, st_info >> 4));
                }
            }
        }
    }
    None
}

fn make_types() -> (
    RecordedTypes,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
) {
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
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
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Not,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    (types, bool_ty, u8_ty, u64_ty, ptr_ty)
}

fn make_const_fn(name: &str, ret_val: u64) -> Function {
    let (types, _bool, _u8, u64_ty, _ptr) = make_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new(name, abi, u64_ty, types);
    let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let c = f.add_const(ConstData::Scalar(u128::from(ret_val)));
    let vc = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        u64_ty,
        ValueFact::Const(ret_val),
    );
    let sum = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            p0.0,
            vc.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(sum));
    f.analyze_cfg_and_escapes();
    f
}

#[test]
fn test_stage5_safe_icf_address_uniqueness_and_l35_code_symbol_addr() {
    let (types, _bool, _u8, u64_ty, ptr_ty) = make_types();
    // Two identical internal functions `f1` and `f2`, whose addresses are taken via
    // code-level `Opcode::SymbolAddr` inside `caller` (L35)!
    let f1 = make_const_fn("f1", 0x1234_5678);
    let f2 = make_const_fn("f2", 0x1234_5678);

    // Caller takes addresses of `f1` and `f2` and returns `(f1 as usize) ^ (f2 as usize)`.
    let abi_0 = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut caller = Function::new("caller", abi_0, u64_ty, types);
    let bb0 = caller.new_block();
    let s1 = caller.intern_symbol("f1");
    let s2 = caller.intern_symbol("f2");
    let a1 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, s1.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let a2 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, s2.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let i1 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), a1.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let i2 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), a2.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let diff = caller.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), i1.0, i2.0),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.blocks[bb0.index()].term = Terminator::Return(Some(diff));
    caller.analyze_cfg_and_escapes();

    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    for func in [f1, f2, caller] {
        summaries.insert(func.symbol.clone(), FunctionSummary::compute(&func));
        s_irs.insert(func.symbol.clone(), func);
    }
    let mut internal = HashSet::default();
    internal.insert("f1".to_owned());
    internal.insert("f2".to_owned());
    let mut roots = BTreeSet::new();
    roots.insert("caller".to_owned());

    // Note: intentionally pass EMPTY `address_taken` to prove L35 discovers `f1`/`f2` from code!
    let out = run_crate_pipeline(
        CratePipelineInput {
            s_irs,
            summaries,
            work_symbols: vec!["caller".into(), "f1".into(), "f2".into()],
            internal_symbols: internal,
            address_taken: HashSet::default(),
            no_inline_symbols: HashSet::default(),
            always_inline_symbols: HashSet::default(),
            hint_inline_symbols: HashSet::default(),
            target_feature_masks: HashMap::default(),
            root_symbols: roots,
            adapter_targets: HashSet::default(),
            data_reloc_targets: HashMap::default(),
            import_only_symbols: HashSet::default(),
            freeze_private_statics: HashSet::default(),
            freeze_pinned_statics: HashSet::default(),
            lazy_cold_only_symbols: HashSet::default(),
            cha_table: kfrc_cfg::ClosedChaTable::default(),
            optimize: true,
            inline: true,
            pre_opt: false,
            enable_merge_functions: true,
        },
        None,
        &SerialExecutor,
    )
    .expect("pipeline must succeed");

    // Both `f1` and `f2` MUST survive separately (never collapsed into one symbol by Safe ICF)!
    assert!(out.encoded_map.contains_key("f1"), "L35: f1 must survive");
    assert!(out.encoded_map.contains_key("f2"), "L35: f2 must survive");

    // Emitting through `kfrc_object` must place `f1` and `f2` in distinct `.text` sections
    // (unconditional object-level ICF is disabled!).
    let obj_fns = vec![
        ObjectFunction {
            function: out.encoded_map["f1"].clone(),
            binding: SymbolBinding::Local,
        },
        ObjectFunction {
            function: out.encoded_map["f2"].clone(),
            binding: SymbolBinding::Local,
        },
    ];
    let elf = write_object_with_data(&obj_fns, &[]).expect("ELF write must succeed");
    let (shndx1, _) = find_elf64_sym(&elf, "f1").expect("f1 in ELF symtab");
    let (shndx2, _) = find_elf64_sym(&elf, "f2").expect("f2 in ELF symtab");
    assert_ne!(
        shndx1, shndx2,
        "Safe ICF + kfrc-object must preserve distinct addresses (&f1 != &f2)"
    );
}

#[test]
fn test_stage5_stb_local_alpha_rename_and_l50_pending_asm_protection() {
    let mut fns_a = HashMap::default();
    let mut data_a = HashMap::default();
    let mut local_fn_names = HashSet::default();
    local_fn_names.insert("helper".to_owned());

    let mut fa = make_const_fn("helper", 10);
    let sym_tbl = fa.intern_symbol(".Llocal_tbl");
    let _ = sym_tbl;
    fns_a.insert("helper".to_owned(), fa);
    data_a.insert(
        ".Llocal_tbl".to_owned(),
        DataObject {
            symbol: ".Llocal_tbl".to_owned(),
            bytes: vec![1, 2, 3, 4].into(),
            align: 4,
            writable: false,
            binding: DataBinding::Local,
            relocations: vec![DataRelocation {
                offset: 0,
                target: "helper".to_owned(),
                addend: 0,
            }],
            ..Default::default()
        },
    );

    let mut fns_b = fns_a.clone();
    let mut data_b = data_a.clone();

    let rn_a = alpha_rename_unit_locals(0x1111, 0, &local_fn_names, &mut fns_a, &mut data_a)
        .expect("unit A alpha-rename must succeed");
    let rn_b = alpha_rename_unit_locals(0x2222, 0, &local_fn_names, &mut fns_b, &mut data_b)
        .expect("unit B alpha-rename must succeed");
    assert_ne!(rn_a["helper"], rn_b["helper"]);
    assert_ne!(rn_a[".Llocal_tbl"], rn_b[".Llocal_tbl"]);
    // DataObject relocation inside unit A must point to unit A's renamed `helper`!
    assert_eq!(data_a[&rn_a[".Llocal_tbl"]].relocations[0].target, rn_a["helper"]);
    assert_eq!(data_b[&rn_b[".Llocal_tbl"]].relocations[0].target, rn_b["helper"]);

    // L50: A unit containing raw-text inline asm referencing a symbol (`call helper(%rip)`)
    // MUST be detected as Pending and refuse unsafe local alpha-renaming!
    let mut f_asm = make_const_fn("asm_user", 1);
    f_asm.inline_asms.push(InlineAsmDecl {
        template: vec![AsmTemplatePiece::Str("call helper(%rip)".to_owned())],
        operands: vec![],
        options: AsmOptions::default(),
    });
    assert!(has_pending_raw_asm_template(&f_asm));
    let mut fns_pending = HashMap::default();
    fns_pending.insert("asm_user".to_owned(), f_asm);
    fns_pending.insert("helper".to_owned(), make_const_fn("helper", 2));
    let mut data_pending = HashMap::default();
    assert!(
        alpha_rename_unit_locals(0x3333, 0, &local_fn_names, &mut fns_pending, &mut data_pending)
            .is_err(),
        "L50: must refuse alpha-renaming local symbols when unit has Pending raw inline asm"
    );

    // L50: verify_program_graph must reject dropping a symbol protected by Pending raw asm!
    let mut g = ProgramGraph::new();
    let hid = g
        .define_func(
            "helper",
            SymbolLinkage::Local,
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
            FuncNode {
                summary: None,
                target_features: TargetFeatureSet::default(),
                stage: FuncStage::Dropped,
            },
        )
        .unwrap();
    g.asm_refs.pending = true;
    g.asm_refs.protected.insert(hid);
    assert!(
        verify_program_graph(&g, ProgramVerifyPhase::Wave0, None).is_err(),
        "L50: verify_program_graph must catch Dropped symbol under Pending asm protection"
    );
}

#[test]
fn test_stage5_thin_unnamed_address_guard_blocks_named_local_static() {
    let (types, _bool, _u8, u64_ty, ptr_ty) = make_types();
    let abi_0 = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Helper 1: returns address of NAMED `Local` static `up_named_static` (`unnamed_address: false`).
    let mut f_named = Function::new("up_get_named", abi_0.clone(), u64_ty, types.clone());
    let bb0 = f_named.new_block();
    let s_named = f_named.intern_symbol("up_named_static");
    let p_named = f_named.append_inst(
        bb0,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, s_named.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let i_named = f_named.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), p_named.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f_named.blocks[bb0.index()].term = Terminator::Return(Some(i_named));
    f_named.analyze_cfg_and_escapes();

    // Helper 2: returns address of ANONYMOUS `Local` `.rodata` `up_anon_rodata` (`unnamed_address: true`).
    let mut f_anon = Function::new("up_get_anon", abi_0, u64_ty, types);
    let bb0 = f_anon.new_block();
    let s_anon = f_anon.intern_symbol("up_anon_rodata");
    let p_anon = f_anon.append_inst(
        bb0,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, s_anon.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let i_anon = f_anon.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), p_anon.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f_anon.blocks[bb0.index()].term = Terminator::Return(Some(i_anon));
    f_anon.analyze_cfg_and_escapes();

    let mut dep_sirs = HashMap::default();
    let mut dep_sums = HashMap::default();
    dep_sums.insert("up_get_named".into(), FunctionSummary::compute(&f_named));
    dep_sums.insert("up_get_anon".into(), FunctionSummary::compute(&f_anon));
    dep_sirs.insert("up_get_named".into(), f_named);
    dep_sirs.insert("up_get_anon".into(), f_anon);

    let mut dep_data = HashMap::default();
    dep_data.insert(
        "up_named_static".into(),
        DataObject {
            symbol: "up_named_static".into(),
            bytes: vec![1, 2, 3, 4].into(),
            align: 4,
            writable: false,
            unnamed_address: false,
            binding: DataBinding::Local,
            ..Default::default()
        },
    );
    dep_data.insert(
        "up_anon_rodata".into(),
        DataObject {
            symbol: "up_anon_rodata".into(),
            bytes: vec![5, 6, 7, 8].into(),
            align: 4,
            writable: false,
            unnamed_address: true,
            binding: DataBinding::Local,
            ..Default::default()
        },
    );

    let dep = Arc::new(InMemCrateUnit {
        crate_id: 0xAA,
        crate_name: "upstream".into(),
        rlib_path: None,
        is_deferred_stub: false,
        s_irs: dep_sirs,
        summaries: dep_sums,
        fn_bindings: vec![
            ("up_get_named".into(), CrossCrateBinding::Global { hidden: false }),
            ("up_get_anon".into(), CrossCrateBinding::Global { hidden: false }),
        ],
        internal_symbols: HashSet::default(),
        rust_private_symbols: HashSet::default(),
        discardable_symbols: HashSet::default(),
        address_taken: HashSet::default(),
        no_inline_symbols: HashSet::default(),
        always_inline_symbols: HashSet::default(),
        hint_inline_symbols: HashSet::default(),
        target_feature_masks: HashMap::default(),
        all_data: dep_data,
        data_order: vec!["up_named_static".into(), "up_anon_rodata".into()],
        asm_symbols: HashSet::default(),
        runtime_specs: Vec::new(),
    });

    // Downstream caller calls both `up_get_named` and `up_get_anon`.
    let mut down = make_const_fn("down_main", 0);
    down.callees.push(kfrc_cfg::ir::CalleeDecl {
        symbol: "up_get_named".into(),
        abi: FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false },
        calling_conv: kfrc_cfg::ir::CallingConv::SysV,
        atomic_kind: None,
    });
    down.callees.push(kfrc_cfg::ir::CalleeDecl {
        symbol: "up_get_anon".into(),
        abi: FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false },
        calling_conv: kfrc_cfg::ir::CallingConv::SysV,
        atomic_kind: None,
    });
    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    summaries.insert("down_main".into(), FunctionSummary::compute(&down));
    s_irs.insert("down_main".into(), down);
    let mut roots = BTreeSet::new();
    roots.insert("down_main".into());
    let mut pipeline_input = CratePipelineInput {
        s_irs,
        summaries,
        work_symbols: vec!["down_main".into()],
        internal_symbols: HashSet::default(),
        address_taken: HashSet::default(),
        no_inline_symbols: HashSet::default(),
        always_inline_symbols: HashSet::default(),
        hint_inline_symbols: HashSet::default(),
        target_feature_masks: HashMap::default(),
        root_symbols: roots,
        adapter_targets: HashSet::default(),
        data_reloc_targets: HashMap::default(),
        import_only_symbols: HashSet::default(),
        freeze_private_statics: HashSet::default(),
        freeze_pinned_statics: HashSet::default(),
        lazy_cold_only_symbols: HashSet::default(),
        cha_table: kfrc_cfg::ClosedChaTable::default(),
        optimize: true,
        inline: true,
        pre_opt: false,
        enable_merge_functions: true,
    };
    let mut imported_local_helpers = Vec::new();
    apply_inmem_thin_import(&mut pipeline_input, &[dep], &mut imported_local_helpers);

    assert!(
        !pipeline_input.s_irs.contains_key("up_get_named"),
        "Thin import must REJECT callee referencing !unnamed_address local static `up_named_static`"
    );
    assert!(
        pipeline_input.s_irs.contains_key("up_get_anon"),
        "Thin import must ALLOW callee referencing unnamed_address local `.rodata` `up_anon_rodata`"
    );
}

#[test]
fn test_stage5_fat_lto_strong_beats_weak_for_both_func_and_data() {
    // Local crate defines WEAK `shared_fn` (adds 1) and WEAK `SHARED_DATA` ([1]).
    let local_weak_fn = make_const_fn("shared_fn", 1);
    let mut local_sirs = HashMap::default();
    let mut local_sums = HashMap::default();
    local_sums.insert("shared_fn".into(), FunctionSummary::compute(&local_weak_fn));
    local_sirs.insert("shared_fn".into(), local_weak_fn);

    let mut local_data = HashMap::default();
    local_data.insert(
        "SHARED_DATA".into(),
        DataObject {
            symbol: "SHARED_DATA".into(),
            bytes: vec![1, 0, 0, 0].into(),
            align: 4,
            writable: false,
            binding: DataBinding::Weak { hidden: false },
            ..Default::default()
        },
    );

    // Dependency defines STRONG (Global) `shared_fn` (adds 42) and STRONG `SHARED_DATA` ([42]).
    let dep_strong_fn = make_const_fn("shared_fn", 42);
    let mut dep_sirs = HashMap::default();
    let mut dep_sums = HashMap::default();
    dep_sums.insert("shared_fn".into(), FunctionSummary::compute(&dep_strong_fn));
    dep_sirs.insert("shared_fn".into(), dep_strong_fn);

    let mut dep_data = HashMap::default();
    dep_data.insert(
        "SHARED_DATA".into(),
        DataObject {
            symbol: "SHARED_DATA".into(),
            bytes: vec![42, 0, 0, 0].into(),
            align: 4,
            writable: false,
            binding: DataBinding::Global { hidden: false },
            ..Default::default()
        },
    );

    let dep = Arc::new(InMemCrateUnit {
        crate_id: 0xBB,
        crate_name: "strong_dep".into(),
        rlib_path: None,
        is_deferred_stub: false,
        s_irs: dep_sirs,
        summaries: dep_sums,
        fn_bindings: vec![(
            "shared_fn".into(),
            CrossCrateBinding::Global { hidden: false },
        )],
        internal_symbols: HashSet::default(),
        rust_private_symbols: HashSet::default(),
        discardable_symbols: HashSet::default(),
        address_taken: HashSet::default(),
        no_inline_symbols: HashSet::default(),
        always_inline_symbols: HashSet::default(),
        hint_inline_symbols: HashSet::default(),
        target_feature_masks: HashMap::default(),
        all_data: dep_data,
        data_order: vec!["SHARED_DATA".into()],
        asm_symbols: HashSet::default(),
        runtime_specs: Vec::new(),
    });

    let mut roots = BTreeSet::new();
    roots.insert("shared_fn".into());
    roots.insert("SHARED_DATA".into());
    let mut discardable = HashSet::default();
    discardable.insert("shared_fn".into());

    let merged = merge_whole_program_lto(
        WholeProgramLocalInput {
            pipeline_input: CratePipelineInput {
                s_irs: local_sirs,
                summaries: local_sums,
                work_symbols: vec!["shared_fn".into()],
                internal_symbols: HashSet::default(),
                address_taken: HashSet::default(),
                no_inline_symbols: HashSet::default(),
                always_inline_symbols: HashSet::default(),
                hint_inline_symbols: HashSet::default(),
                target_feature_masks: HashMap::default(),
                root_symbols: roots,
                adapter_targets: HashSet::default(),
                data_reloc_targets: HashMap::default(),
                import_only_symbols: HashSet::default(),
                freeze_private_statics: HashSet::default(),
                freeze_pinned_statics: HashSet::default(),
                lazy_cold_only_symbols: HashSet::default(),
                cha_table: kfrc_cfg::ClosedChaTable::default(),
                optimize: true,
                inline: true,
                pre_opt: false,
                enable_merge_functions: true,
            },
            all_fns: vec![("shared_fn".into(), CrossCrateBinding::Weak { hidden: false })],
            all_data: local_data,
            data_order: vec!["SHARED_DATA".into()],
            discardable_symbols: discardable,
            asm_symbols: HashSet::default(),
        },
        &[dep],
        &HashSet::default(),
    );

    // Verify strong dependency won for BOTH `shared_fn` (const 42) AND `SHARED_DATA` ([42, 0, 0, 0])!
    let winning_fn = &merged.pipeline_input.s_irs["shared_fn"];
    assert!(
        winning_fn.consts.contains(&ConstData::Scalar(42)),
        "Fat LTO must select strong dependency `shared_fn` (42) over local weak (1)"
    );
    let winning_data = &merged.all_data["SHARED_DATA"];
    assert_eq!(
        winning_data.bytes.as_slice(),
        vec![42, 0, 0, 0],
        "Fat LTO must select strong dependency `SHARED_DATA` ([42]) over local weak ([1])"
    );
}

#[test]
fn test_stage5_cross_shard_local_promotion_and_3point_verify_program_graph() {
    let mut graph = ProgramGraph::new();
    let shared_loc = graph
        .define_func(
            "shared_loc",
            SymbolLinkage::Local,
            SymbolOrigin::Synthesized,
            SymbolFlags::EMPTY,
            FuncNode {
                summary: None,
                target_features: TargetFeatureSet::default(),
                stage: FuncStage::Encoded(EncodedFunction {
                    symbol: "shared_loc".into(),
                    bytes: vec![0xC3],
                    align: 1,
                    relocations: vec![],
                    section_tier: kfrc_body::CodeSectionTier::Normal,
                }),
            },
        )
        .unwrap();
    let sole_loc = graph
        .define_func(
            "sole_loc",
            SymbolLinkage::Local,
            SymbolOrigin::Synthesized,
            SymbolFlags::EMPTY,
            FuncNode {
                summary: None,
                target_features: TargetFeatureSet::default(),
                stage: FuncStage::Encoded(EncodedFunction {
                    symbol: "sole_loc".into(),
                    bytes: vec![0xC3],
                    align: 1,
                    relocations: vec![],
                    section_tier: kfrc_body::CodeSectionTier::Normal,
                }),
            },
        )
        .unwrap();
    let caller0 = graph
        .define_func(
            "caller0",
            SymbolLinkage::Global { hidden: false },
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
            FuncNode {
                summary: None,
                target_features: TargetFeatureSet::default(),
                stage: FuncStage::Encoded(EncodedFunction {
                    symbol: "caller0".into(),
                    bytes: vec![0xE8, 0, 0, 0, 0, 0xC3],
                    align: 1,
                    relocations: vec![CodeRelocation {
                        offset: 1,
                        target: "shared_loc".into(),
                        kind: CodeRelocationKind::Call,
                        addend: -4,
                    }],
                    section_tier: kfrc_body::CodeSectionTier::Normal,
                }),
            },
        )
        .unwrap();
    let caller1 = graph
        .define_func(
            "caller1",
            SymbolLinkage::Global { hidden: false },
            SymbolOrigin::Defined,
            SymbolFlags::EMPTY,
            FuncNode {
                summary: None,
                target_features: TargetFeatureSet::default(),
                stage: FuncStage::Encoded(EncodedFunction {
                    symbol: "caller1".into(),
                    bytes: vec![0xE8, 0, 0, 0, 0, 0xE8, 0, 0, 0, 0, 0xC3],
                    align: 1,
                    relocations: vec![
                        CodeRelocation {
                            offset: 1,
                            target: "shared_loc".into(),
                            kind: CodeRelocationKind::Call,
                            addend: -4,
                        },
                        CodeRelocation {
                            offset: 6,
                            target: "sole_loc".into(),
                            kind: CodeRelocationKind::Call,
                            addend: -4,
                        },
                    ],
                    section_tier: kfrc_body::CodeSectionTier::Normal,
                }),
            },
        )
        .unwrap();

    // PostLir verification passes on encoded graph (zero FuncStage::Sir!).
    verify_program_graph(&graph, ProgramVerifyPhase::PostLir, None)
        .expect("PostLir graph must verify");

    let mut shards = vec![
        ObjectShard {
            name: "shard0".into(),
            symbols: vec![caller0, shared_loc, sole_loc],
        },
        ObjectShard {
            name: "shard1".into(),
            symbols: vec![caller1],
        },
    ];

    // Before cross-shard promotion, PreEmit MUST reject cross-shard STB_LOCAL relocations!
    assert!(
        verify_program_graph(&graph, ProgramVerifyPhase::PreEmit, Some(&shards)).is_err(),
        "PreEmit must reject cross-shard STB_LOCAL relocations before promotion"
    );

    let promoted = promote_cross_shard_locals(&mut graph, &mut shards, 0xCAFE_BABE_1234_5678)
        .expect("cross-shard promotion + PreEmit verify must succeed");
    assert_eq!(promoted, 1, "shared_loc promoted; sole_loc co-located");
    assert_eq!(graph.node(sole_loc).linkage(), SymbolLinkage::Local);
    assert!(shards[1].symbols.contains(&sole_loc), "sole_loc co-located into shard1");
    assert_eq!(
        graph.node(shared_loc).linkage(),
        SymbolLinkage::Global { hidden: true }
    );
    assert_eq!(
        graph.node(shared_loc).name,
        "__kfrc_xsh_cafebabe12345678_shared_loc"
    );
    // Both caller0 and caller1 relocations rewritten to the crate_id-qualified name!
    if let kfrc_cfg::program::SymbolKind::Func(f) = graph.node(caller1).kind()
        && let FuncStage::Encoded(enc) = &f.stage
    {
        assert_eq!(
            enc.relocations[0].target,
            "__kfrc_xsh_cafebabe12345678_shared_loc"
        );
    } else {
        panic!("expected encoded caller1");
    }
}

#[test]
fn test_stage5_l51_weak_undefined_ref_preserves_null_branch_and_stb_weak() {
    let (types, bool_ty, _u8, u64_ty, ptr_ty) = make_types();
    let abi_0 = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // `if (&weak_opt_sym as *const u8).is_null() { 100 } else { 200 }`
    let mut f = Function::new("check_weak_sym", abi_0, u64_ty, types);
    f.weak_extern_symbols.insert("weak_opt_sym".to_owned());
    let bb0 = f.new_block();
    let bb_null = f.new_block();
    let bb_def = f.new_block();

    let sid = f.intern_symbol("weak_opt_sym");
    let addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid.0, 0, 0),
        ptr_ty,
        ValueFact::Unknown,
    );
    let addr_int = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), addr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let is_null = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), addr_int.0, v0.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_null,
        then_target: JumpTarget { block: bb_null, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_def, args: RangeU32::EMPTY },
    };
    let c100 = f.add_const(ConstData::Scalar(100));
    let v100 = f.append_inst(bb_null, InstRec::new(Opcode::Const, AliasDomain::NONE, c100.0, 0, 0), u64_ty, ValueFact::Const(100));
    f.blocks[bb_null.index()].term = Terminator::Return(Some(v100));
    let c200 = f.add_const(ConstData::Scalar(200));
    let v200 = f.append_inst(bb_def, InstRec::new(Opcode::Const, AliasDomain::NONE, c200.0, 0, 0), u64_ty, ValueFact::Const(200));
    f.blocks[bb_def.index()].term = Terminator::Return(Some(v200));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("L51 weak ref must seal");
    let has_cond = lir
        .blocks
        .iter()
        .any(|b| matches!(b.term, Terminator::Branch { .. }))
        || lir
            .insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::Select);
    assert!(
        has_cond,
        "L51: null check on weak undefined extern symbol must NOT be folded away as NonNull"
    );

    // ProgramGraph + kfrc_object ELF emission preserves `STB_WEAK` on `weak_opt_sym`!
    let mut g = ProgramGraph::new();
    let _ = g.declare_extern("weak_opt_sym", RefBinding::Weak, false);
    let weak_refs = g.weak_undefined_refs();
    assert!(weak_refs.contains("weak_opt_sym"));
    let enc = kfrc_cfg::encode_lowered_function(&lir);
    let elf = write_object_with_data_and_weak_refs(
        &[ObjectFunction {
            function: enc,
            binding: SymbolBinding::Global { hidden: false },
        }],
        &[],
        &weak_refs,
    )
    .expect("ELF write with weak ref must succeed");
    let (shndx, bind) =
        find_elf64_sym(&elf, "weak_opt_sym").expect("weak_opt_sym must appear in ELF symtab");
    assert_eq!(shndx, 0, "L51: unresolved weak extern ref must have SHN_UNDEF (0)");
    assert_eq!(bind, 2, "L51: unresolved weak extern ref must have STB_WEAK (2)");
}
