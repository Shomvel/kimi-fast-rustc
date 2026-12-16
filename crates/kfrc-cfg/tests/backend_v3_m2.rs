//! Backend v3 Milestone 2 verification tests:
//! 1. Wimmer `OperandKind::TiedDef(u8)`: zero-copy `dst == lhs` coalescing + strict `dst != rhs`
//!    non-aliasing on non-commutative legacy SSE2 (`f64::sub`/`f64::div`) and GPR (`sub`/`shl`).
//! 2. Pillar 2 bottom-up CGSCC `IpraClobberMask`: exact post-RA clobber mask computation and
//!    caller-side clobber shrinking across crate-internal direct calls.
//! 3. V8 Reverse-RPO Block-Local DAG Pattern-Matching ISel:
//!    - In-place RMW updates (`AluMI`, `AluMR`)
//!    - Narrow extending loads (`LoadSx` for signed `i8`/`i16`/`i32` & `Cast(Load)`)
//!    - Memory-source ALU (`AluRM` with `TiedDef(1)`)
//!    - 3-op compound `lea` (`Add(Add(a, Shl(b, 2)), disp)`)
//!    - S4 Memory Alias Epoch guard (blocks unsafe load sinking across aliasing `Store`,
//!      allows load sinking across provably disjoint 1B `AliasDomain` locals).

use std::collections::BTreeSet;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, CastExtension, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode,
    RecordedTypes, ScalarAbi, SizeAlign, TypeShape,
};
use kfrc_cfg::codegen::eval::eval_machine;
use kfrc_cfg::codegen::isel::{AluOp, MInst, PReg};
use kfrc_cfg::codegen::{lower_to_x86_64, lower_to_x86_64_with_ipra};
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, CompileTier, ConstData, Function, InstRec, Opcode, StackSlotDecl,
    Terminator, ValueFact, encode_binop, encode_cast,
};
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::pipeline::{CratePipelineInput, SerialExecutor, run_crate_pipeline};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::{SirFunction, alias::AliasDomain};

fn make_int_types() -> (
    RecordedTypes,
    kfrc_body::TyId, // u64
    kfrc_body::TyId, // i64
    kfrc_body::TyId, // i32
    kfrc_body::TyId, // i16
    kfrc_body::TyId, // i8
    kfrc_body::TyId, // u32
    kfrc_body::TyId, // unit
) {
    let mut types = RecordedTypes::default();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let i64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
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
    let i16_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W16,
            signed: true,
        },
        Some(SizeAlign { size: 2, align: 2 }),
    );
    let i8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    (types, u64_ty, i64_ty, i32_ty, i16_ty, i8_ty, u32_ty, unit_ty)
}

#[test]
fn test_v3_m2_tied_def_coalesces_lhs_and_forbids_rhs_on_sse2_and_gpr() {
    // Part 1: Legacy SSE2 non-commutative `f64::sub(a, b)`:
    // With `TiedDef(1)` (instead of `EarlyDef`), `a` (xmm0) is reused in-place as `dst` (xmm0)
    // while strictly forbidding `dst == rhs` (xmm1) -> zero `movdqa`/`movapd` before `subsd`!
    let mut types = RecordedTypes::default();
    let f64_ty = types.intern(
        TypeShape::Float { bits: 64 },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let f64_pass = PassMode::DirectScalar(ScalarAbi {
        bits: 64,
        extension: CastExtension::None,
        is_float: true,
    });
    let abi_f = FunctionAbi {
        args: vec![f64_pass, f64_pass],
        ret: f64_pass,
        c_variadic: false,
    };
    let mut f = Function::new("sse2_sub_tied", abi_f, f64_ty, types);
    let a = f.add_param(f64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(f64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let diff = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            a.0,
            b.0,
        ),
        f64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(diff));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("seal LIR");
    let mach = lower_to_x86_64(&lir);
    let mut saw_sub = false;
    for blk in &mach.mfunc.blocks {
        for inst in &blk.insts {
            if let MInst::FloatBinOpXmm {
                op: BinaryOp::Sub,
                dst,
                lhs,
                rhs,
                ..
            } = *inst
            {
                saw_sub = true;
                assert_ne!(dst, rhs, "TiedDef(1) must strictly forbid dst == rhs");
                assert_eq!(
                    dst, lhs,
                    "TiedDef(1) should coalesce dying lhs into dst (zero movdqa!)"
                );
            }
        }
    }
    assert!(saw_sub, "expected FloatBinOpXmm(Sub)");

    // Part 2: Non-commutative GPR `sub(a, b)` where `lhs` dies and `rhs` stays live:
    // Verifies `dst != rhs` and exact `eval_machine` execution.
    let (types, u64_ty, _, _, _, _, _, _) = make_int_types();
    let abi_g = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut g = Function::new("gpr_sub_tied", abi_g, u64_ty, types);
    let ga = g.add_param(u64_ty, ValueFact::Unknown, 0);
    let gb = g.add_param(u64_ty, ValueFact::Unknown, 0);
    let gbb = g.new_block();
    let gdiff = g.append_inst(
        gbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            ga.0,
            gb.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let gxor = g.append_inst(
        gbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitXor),
            gdiff.0,
            gb.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    g.blocks[gbb.index()].term = Terminator::Return(Some(gxor));
    g.analyze_cfg_and_escapes();
    g.recompute_uses();
    let glir = lower_sir_to_lir(SirFunction::new(g)).expect("seal LIR");
    let gmach = lower_to_x86_64(&glir);
    for blk in &gmach.mfunc.blocks {
        for inst in &blk.insts {
            if let MInst::AluRR {
                op: AluOp::Sub,
                dst,
                rhs,
                ..
            } = *inst
            {
                assert_ne!(dst, rhs, "TiedDef(1) must prevent dst == rhs on GPR Sub");
            }
        }
    }
    for &(av, bv) in &[(100u64, 37u64), (0, 1), (0x1234_5678, 0x9abc_def0)] {
        let got = eval_machine(&gmach.mfunc, &[av, bv]).expect("eval").0;
        assert_eq!(got, av.wrapping_sub(bv) ^ bv);
    }
}

#[test]
fn test_v3_m2_ipra_bottom_up_shrinks_caller_clobber_and_preserves_regs() {
    let (types, u64_ty, _, _, _, _, _, _) = make_int_types();
    let abi1 = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let abi4 = FunctionAbi {
        args: vec![
            PassMode::Direct,
            PassMode::Direct,
            PassMode::Direct,
            PassMode::Direct,
        ],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Internal leaf callee: `leaf_inc(x) = x + 42` (touches only Rax/Rdi, zero XMMs!).
    let mut leaf = Function::new("leaf_inc", abi1.clone(), u64_ty, types.clone());
    let lp = leaf.add_param(u64_ty, ValueFact::Unknown, 0);
    let lbb = leaf.new_block();
    let c42 = leaf.add_const(ConstData::Scalar(42));
    let v42 = leaf.append_inst(
        lbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c42.0, 0, 0),
        u64_ty,
        ValueFact::Const(42),
    );
    let lsum = leaf.append_inst(
        lbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            lp.0,
            v42.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    leaf.blocks[lbb.index()].term = Terminator::Return(Some(lsum));
    leaf.analyze_cfg_and_escapes();
    leaf.recompute_uses();

    // Caller holds `b`, `c`, `d` live across `Call(leaf_inc(a))` and combines all 4!
    let mut caller = Function::new("caller_uses_ipra", abi4, u64_ty, types);
    let a = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let c = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let d = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let cbb = caller.new_block();
    let cid = caller.add_callee(CalleeDecl {
        symbol: "leaf_inc".into(),
        abi: abi1,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (es, el) = caller.push_extra(&[a.0]);
    let r0 = caller.append_inst(
        cbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    let s1 = caller.append_inst(
        cbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            r0.0,
            b.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let s2 = caller.append_inst(
        cbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            s1.0,
            c.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let s3 = caller.append_inst(
        cbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            s2.0,
            d.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.blocks[cbb.index()].term = Terminator::Return(Some(s3));
    caller.analyze_cfg_and_escapes();
    caller.recompute_uses();

    // 1. Verify full bottom-up crate pipeline publishes exact IPRA mask for `leaf_inc`.
    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    summaries.insert(leaf.symbol.clone(), FunctionSummary::compute(&leaf));
    summaries.insert(caller.symbol.clone(), FunctionSummary::compute(&caller));
    s_irs.insert(leaf.symbol.clone(), leaf.clone());
    s_irs.insert(caller.symbol.clone(), caller.clone());

    let mut internal = HashSet::default();
    internal.insert("leaf_inc".into());
    let mut no_inline = HashSet::default();
    no_inline.insert("leaf_inc".into());
    let mut roots = BTreeSet::new();
    roots.insert("caller_uses_ipra".into());

    let out = run_crate_pipeline(
        CratePipelineInput {
            s_irs,
            summaries,
            work_symbols: vec!["caller_uses_ipra".into(), "leaf_inc".into()],
            internal_symbols: internal,
            address_taken: HashSet::default(),
            no_inline_symbols: no_inline,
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
            enable_merge_functions: false,
        },
        None,
        &SerialExecutor,
    )
    .expect("crate pipeline must succeed");

    let leaf_mask = out
        .ipra_clobbers
        .get("leaf_inc")
        .copied()
        .expect("internal leaf_inc must record IpraClobberMask");
    assert!(leaf_mask.is_leaf, "leaf_inc must be marked is_leaf");
    assert_eq!(leaf_mask.xmm_mask, 0, "integer leaf_inc clobbers zero XMMs");
    assert_eq!(
        leaf_mask.gpr_mask & (1 << (PReg::Rsi as u8)),
        0,
        "leaf_inc does not clobber Rsi"
    );
    assert_eq!(
        leaf_mask.gpr_mask & (1 << (PReg::Rdx as u8)),
        0,
        "leaf_inc does not clobber Rdx"
    );
    assert_eq!(
        leaf_mask.gpr_mask & (1 << (PReg::Rcx as u8)),
        0,
        "leaf_inc does not clobber Rcx"
    );

    // 2. Compare caller register pressure WITHOUT vs WITH IPRA:
    // Without IPRA, `b/c/d` (in rsi/rdx/rcx) must move to 3 callee-saved regs (`rbx/r12/r13`).
    // With IPRA, `rsi/rdx/rcx` survive across `call leaf_inc` with ZERO callee-saved pushes!
    let caller_lir = lower_sir_to_lir(SirFunction::new(caller)).expect("seal caller");
    let no_ipra = lower_to_x86_64_with_ipra(&caller_lir, None);
    let with_ipra = lower_to_x86_64_with_ipra(&caller_lir, Some(&out.ipra_clobbers));
    assert!(
        with_ipra.mfunc.used_callee_saved.len() < no_ipra.mfunc.used_callee_saved.len(),
        "IPRA must shrink callee-saved pushes: with={} vs without={}",
        with_ipra.mfunc.used_callee_saved.len(),
        no_ipra.mfunc.used_callee_saved.len(),
    );
    assert_eq!(
        with_ipra.mfunc.used_callee_saved.len(),
        0,
        "caller_uses_ipra should need ZERO callee-saved pushes with IPRA!"
    );
}

#[test]
fn test_v3_m2_dag_isel_rmw_alumem_loadsx_and_lea3op_bit_exact() {
    let (mut types, u64_ty, i64_ty, _, _, i8_ty, _, unit_ty) = make_int_types();
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_i8 = types.intern(
        TypeShape::RawPointer {
            pointee: i8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Exercises ALL 5 DAG patterns in one function:
    // 1. In-place RMW imm (`*slot0 += 7` -> `AluMI`)
    // 2. In-place RMW reg (`*slot0 ^= b` -> `AluMR`)
    // 3. Narrow signed load (`LoadSx` on `i8` -> `i64`)
    // 4. Memory-source ALU (`a + *slot0` -> `AluRM`)
    // 5. 3-op LEA (`(a + (b << 2)) + 13` -> `Lea [a + b*4 + 13]`)
    let mut f = Function::new("dag_isel_all_patterns", abi, u64_ty, types);
    let a = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let c = f.add_param(u64_ty, ValueFact::Unknown, 0);

    let slot0 = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let slot_i8 = f.add_slot(StackSlotDecl {
        ty: i8_ty,
        size: 1,
        align: 1,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    let bb0 = f.new_block();
    let p0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, slot0.0, 0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let p_i8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, slot_i8.0, 0, 0),
        ptr_i8,
        ValueFact::Unknown,
    );
    // Init *slot0 = a, *slot_i8 = (c as i8)
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p0.0, a.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let c_i8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), c.0, 0),
        i8_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(1), 0, p_i8.0, c_i8.0),
        unit_ty,
        ValueFact::Unknown,
    );

    // Pattern 1: `*slot0 += 7` -> `AluMI`
    let ld1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c7 = f.add_const(ConstData::Scalar(7));
    let v7 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0),
        u64_ty,
        ValueFact::Const(7),
    );
    let add7 = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), ld1.0, v7.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p0.0, add7.0),
        unit_ty,
        ValueFact::Unknown,
    );

    // Pattern 2: `*slot0 ^= b` -> `AluMR`
    let ld2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let xorb = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), ld2.0, b.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p0.0, xorb.0),
        unit_ty,
        ValueFact::Unknown,
    );

    // Pattern 3: `(*slot_i8) as i64` -> `LoadSx`
    let ld_i8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, p_i8.0, 0),
        i8_ty,
        ValueFact::Unknown,
    );
    let sext_i64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), ld_i8.0, 0),
        i64_ty,
        ValueFact::Unknown,
    );

    // Pattern 4: `sext_i64 + *slot0` -> `AluRM`
    let ld3 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum_rm = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            sext_i64.0,
            ld3.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );

    // Pattern 5: `((a + (b << 2)) + 13)` -> `Lea [a + b*4 + 13]`
    let c2 = f.add_const(ConstData::Scalar(2));
    let v2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c2.0, 0, 0),
        u64_ty,
        ValueFact::Const(2),
    );
    let b_shl2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shl), b.0, v2.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let a_plus_4b = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), a.0, b_shl2.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c13 = f.add_const(ConstData::Scalar(13));
    let v13 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c13.0, 0, 0),
        u64_ty,
        ValueFact::Const(13),
    );
    let lea_val = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            a_plus_4b.0,
            v13.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );

    let final_res = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            sum_rm.0,
            lea_val.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(final_res));
    f.compile_tier = CompileTier::Tier2Hot;
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("seal LIR");
    let mach = lower_to_x86_64(&lir);

    let mut has_alumi = false;
    let mut has_alumr = false;
    let mut has_alurm = false;
    let mut has_loadsx = false;
    let mut has_lea_scaled = false;
    let mut has_lea_disp = false;
    for blk in &mach.mfunc.blocks {
        for inst in &blk.insts {
            match inst {
                MInst::AluMI { op: AluOp::Add, imm: 7, bytes: 8, .. } => has_alumi = true,
                MInst::AluMR { op: AluOp::Xor, bytes: 8, .. } => has_alumr = true,
                MInst::AluRM { op: AluOp::Add, bytes: 8, .. } => has_alurm = true,
                MInst::LoadSx { src_bytes: 1, .. } => has_loadsx = true,
                MInst::Lea { mem, .. } if mem.index.is_some_and(|(_, sc)| sc == 4) => {
                    has_lea_scaled = true;
                }
                MInst::Lea { mem, .. } if mem.index.is_some() && mem.disp == 13 => {
                    has_lea_disp = true;
                }
                _ => {}
            }
        }
    }
    assert!(has_alumi, "expected fused AluMI (+7)");
    assert!(has_alumr, "expected fused AluMR (^b)");
    assert!(has_alurm, "expected fused AluRM (+ *slot0)");
    assert!(has_loadsx, "expected fused LoadSx (i8 -> i64)");
    assert!(has_lea_scaled, "expected fused scaled Lea [a + b*4]");
    assert!(has_lea_disp, "expected fused 3-op Lea [base + idx + 13]");

    for &(av, bv, cv) in &[
        (0u64, 0u64, 0u64),
        (10, 5, 0xFF), // -1i8 sign-extended!
        (100, 77, 0x80), // -128i8 sign-extended!
        (0x1234_5678, 0x00ff_00aa, 127),
    ] {
        let slot_val = av.wrapping_add(7) ^ bv;
        let sext_c = (cv as u8 as i8 as i64) as u64;
        let lea_expected = av.wrapping_add(bv.wrapping_shl(2)).wrapping_add(13);
        let expect = sext_c.wrapping_add(slot_val).wrapping_add(lea_expected);
        let got = eval_machine(&mach.mfunc, &[av, bv, cv]).expect("eval").0;
        assert_eq!(got, expect, "bit-exact mismatch for ({av}, {bv}, {cv})");
    }
}

#[test]
fn test_v3_m2_s4_memory_alias_epoch_blocks_unsafe_sink_and_allows_disjoint_alias() {
    let (mut types, u64_ty, _, _, _, _, _, unit_ty) = make_int_types();
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Negative S4 test: Load from slot0 (SHARED_UNKNOWN), then Store 999 to SAME slot0
    // (SHARED_UNKNOWN), then Add(a, loaded). Must NOT sink Load past the aliasing Store!
    let mut bad = Function::new("s4_aliasing_blocks_sink", abi.clone(), u64_ty, types.clone());
    let a = bad.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = bad.add_param(u64_ty, ValueFact::Unknown, 0);
    let s0 = bad.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::SHARED_UNKNOWN,
        is_indirect_ret: false,
    });
    let bb0 = bad.new_block();
    let p0 = bad.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, s0.0, 0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    bad.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p0.0, b.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let old_val = bad.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c999 = bad.add_const(ConstData::Scalar(999));
    let v999 = bad.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c999.0, 0, 0),
        u64_ty,
        ValueFact::Const(999),
    );
    // Clobbering store between Load and Add!
    let clobber = bad.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p0.0, v999.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let res = bad.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            a.0,
            old_val.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    bad.blocks[bb0.index()].term = Terminator::Return(Some(res));
    bad.compile_tier = CompileTier::Tier2Hot;
    bad.analyze_cfg_and_escapes();
    bad.recompute_uses();

    // Late address substitution may expose a single local behind two
    // differently tagged accesses. Neither direction permits sinking.
    for read_is_local in [true, false] {
        let mut mixed = bad.clone();
        let local = AliasDomain::local(s0.0);
        mixed.slots[s0.0 as usize].alias = local;
        mixed.inst_mut(p0).alias = local;
        mixed.inst_mut(if read_is_local { old_val } else { clobber }).alias = local;
        mixed.analyze_cfg_and_uses();
        let lir = lower_sir_to_lir(SirFunction::new(mixed)).unwrap();
        let mach = lower_to_x86_64(&lir);
        assert_eq!(eval_machine(&mach.mfunc, &[10, 20]).unwrap().0, 30);
    }

    let bad_lir = lower_sir_to_lir(SirFunction::new(bad)).expect("seal bad");
    let bad_mach = lower_to_x86_64(&bad_lir);
    // Must return `a + b` (10 + 20 = 30), NEVER `a + 999`!
    let got = eval_machine(&bad_mach.mfunc, &[10, 20]).expect("eval").0;
    assert_eq!(
        got, 30,
        "S4 violation: Load was unsafely sunk past aliasing Store (got {got})"
    );
    assert!(
        !bad_mach
            .mfunc
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, MInst::AluRM { .. })),
        "S4 must refuse AluRM fusion across an aliasing Store"
    );

    // Positive S4 test: Load from unescaped `Local(0)`, Store 999 to disjoint unescaped
    // `Local(1)`, then Add(a, loaded) -> S4 alias-domain exemption ALLOWS `AluRM` fusion!
    let mut ok = Function::new("s4_disjoint_allows_sink", abi, u64_ty, types);
    let oa = ok.add_param(u64_ty, ValueFact::Unknown, 0);
    let ob = ok.add_param(u64_ty, ValueFact::Unknown, 0);
    let os0 = ok.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let os1 = ok.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let obb = ok.new_block();
    let op0 = ok.append_inst(
        obb,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, os0.0, 0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let op1 = ok.append_inst(
        obb,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, os1.0, 0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    ok.append_inst(
        obb,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, op0.0, ob.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let old_l0 = ok.append_inst(
        obb,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, op0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let oc999 = ok.add_const(ConstData::Scalar(999));
    let ov999 = ok.append_inst(
        obb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, oc999.0, 0, 0),
        u64_ty,
        ValueFact::Const(999),
    );
    // Disjoint store to `Local(1)` does NOT alias `Local(0)`!
    ok.append_inst(
        obb,
        InstRec::new(Opcode::Store, AliasDomain::local(1), 0, op1.0, ov999.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let ores = ok.append_inst(
        obb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            oa.0,
            old_l0.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    ok.blocks[obb.index()].term = Terminator::Return(Some(ores));
    ok.compile_tier = CompileTier::Tier2Hot;
    ok.analyze_cfg_and_escapes();
    ok.recompute_uses();

    let ok_lir = lower_sir_to_lir(SirFunction::new(ok)).expect("seal ok");
    let ok_mach = lower_to_x86_64(&ok_lir);
    assert!(
        ok_mach
            .mfunc
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, MInst::AluRM { op: AluOp::Add, .. })),
        "S4 disjoint Local(0) vs Local(1) should allow AluRM fusion!"
    );
    let got_ok = eval_machine(&ok_mach.mfunc, &[10, 20]).expect("eval").0;
    assert_eq!(got_ok, 30);
}

#[test]
fn narrowing_cmp_requires_a_representable_constant() {
    for (width, bytes) in [(IntegerWidth::W8, 1), (IntegerWidth::W16, 2)] {
        let (mut types, u64_ty, _, _, _, _, _, unit_ty) = make_int_types();
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let narrow =
            types.intern(TypeShape::Int { width, signed: false }, Some(SizeAlign { size: bytes, align: bytes }));
        let ptr = types.intern(
            TypeShape::RawPointer { pointee: u64_ty, mutability: Mutability::Mut },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let limit = 1u64 << (bytes * 8);
        for k in [limit - 1, limit] {
            let mut f = Function::new(
                "narrow_cmp",
                FunctionAbi { args: vec![PassMode::Direct; 2], ret: PassMode::Direct, c_variadic: false },
                bool_ty,
                types.clone(),
            );
            let addr = f.add_param(ptr, ValueFact::Unknown, 0);
            let bits = f.add_param(u64_ty, ValueFact::Unknown, 0);
            let bb = f.new_block();
            f.append_inst(
                bb,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, addr.0, bits.0),
                unit_ty,
                ValueFact::Unknown,
            );
            let ld = f.append_inst(
                bb,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, addr.0, 0),
                narrow,
                ValueFact::Unknown,
            );
            let wide = f.append_inst(
                bb,
                InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), ld.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            let cid = f.add_const(ConstData::Scalar(k.into()));
            let imm = f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u64_ty,
                ValueFact::Const(k),
            );
            let res = f.append_inst(
                bb,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), wide.0, imm.0),
                bool_ty,
                ValueFact::Unknown,
            );
            f.blocks[bb.index()].term = Terminator::Return(Some(res));
            f.recompute_uses();
            let lir = lower_sir_to_lir(SirFunction::new(f)).unwrap();
            let lowered = lower_to_x86_64(&lir);
            let folded = lowered
                .mfunc
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i,MInst::CmpMI { bytes:w,.. } if u64::from(*w)==bytes));
            assert_eq!(folded, k < limit);
            for x in [0, k, k - 1, k + 1, u64::MAX] {
                let got = eval_machine(&lowered.mfunc, &[1024, x]).unwrap().0;
                assert_eq!(got, u64::from(x & (limit - 1) == k));
            }
        }
    }
}

#[test]
fn scaled_index_combines_stride_without_rescaling_the_displacement() {
    for stride in [2, 4, 8] {
        let (mut types, word, _, _, _, _, _, unit) = make_int_types();
        let byte = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let ptr = types.intern(
            TypeShape::RawPointer { pointee: byte, mutability: Mutability::Mut },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "scaled_load",
            FunctionAbi { args: vec![PassMode::Direct; 2], ret: PassMode::Direct, c_variadic: false },
            byte, types,
        );
        let base = f.add_param(ptr, ValueFact::NonNull, 0);
        let i = f.add_param(word, ValueFact::Unknown, 0);
        let b = f.new_block();
        let alias = AliasDomain::SHARED_UNKNOWN;
        for (index, value) in [(1, 42u8), (3, 89u8)] {
            let c = f.add_const(ConstData::Scalar(value.into()));
            let data = f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                byte, ValueFact::Const(value.into()));
            f.append_inst(b, InstRec::new(Opcode::Store, alias, index * stride + 1, base.0, data.0),
                unit, ValueFact::Unknown);
        }
        let c = f.add_const(ConstData::Scalar(1));
        let one = f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word, ValueFact::Const(1));
        let twice = f.append_inst(b, InstRec::binop(BinaryOp::Shl, false, i.0, one.0), word, ValueFact::Unknown);
        let odd = f.append_inst(b, InstRec::binop(BinaryOp::Add, false, twice.0, one.0), word, ValueFact::Unknown);
        let addr = f.append_inst(b, InstRec::new(Opcode::IndexAddr, alias, stride, base.0, odd.0), ptr, ValueFact::Unknown);
        let load = f.append_inst(b, InstRec::new(Opcode::Load, alias, 1, addr.0, 0), byte, ValueFact::Unknown);
        f.blocks[b.index()].term = Terminator::Return(Some(load));
        f.compile_tier = CompileTier::Tier2Hot;
        f.recompute_uses();
        let lowered = lower_to_x86_64(&lower_sir_to_lir(SirFunction::new(f)).unwrap());
        // 16 is not an x86 scale: retain the shift for stride 8.
        let scale = (stride * 2).min(8) as u8;
        assert!(lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|inst| {
            matches!(inst, MInst::Load { mem, bytes: 1, .. }
                if mem.disp == stride as i32 + 1 && mem.index.is_some_and(|(_, s)| s == scale))
        }));
        for (i, want) in [(0, 42), (1, 89), (1 << 63, 42)] {
            assert_eq!(eval_machine(&lowered.mfunc, &[1024, i]).unwrap().0, want);
        }
    }
}

#[test]
fn narrow_alu_stores_only_consume_low_bits() {
    for (width, bytes) in [(IntegerWidth::W8, 1), (IntegerWidth::W16, 2)] {
        for (op, shared) in [
            (BinaryOp::Add, false), (BinaryOp::Sub, false), (BinaryOp::Mul, false),
            (BinaryOp::BitXor, false), (BinaryOp::Shr, false), (BinaryOp::Add, true),
        ] {
            let (mut types, word, _, _, _, _, _, unit) = make_int_types();
            let ty = types.intern(TypeShape::Int { width, signed: false },
                Some(SizeAlign { size: bytes, align: bytes }));
            let ptr = types.intern(TypeShape::RawPointer { pointee: word, mutability: Mutability::Mut },
                Some(SizeAlign { size: 8, align: 8 }));
            let mut f = Function::new("low_alu", FunctionAbi {
                args: vec![PassMode::Direct; 2], ret: PassMode::Direct, c_variadic: false,
            }, word, types);
            let addr = f.add_param(ptr, ValueFact::NonNull, 0);
            let x = f.add_param(word, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let alias = AliasDomain::SHARED_UNKNOWN;
            let cast = encode_cast(CastKind::IntToInt);
            f.append_inst(bb, InstRec::new(Opcode::Store, alias, 0, addr.0, x.0), unit, ValueFact::Unknown);
            let a = f.append_inst(bb, InstRec::new(Opcode::Cast, AliasDomain::NONE, cast, x.0, 0), ty, ValueFact::Unknown);
            let c = f.add_const(ConstData::Scalar(3));
            let b = f.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0), ty, ValueFact::Const(3));
            let val = f.append_inst(bb, InstRec::binop(op, false, a.0, b.0), ty, ValueFact::Unknown);
            f.append_inst(bb, InstRec::new(Opcode::Store, alias, 1, addr.0, val.0), unit, ValueFact::Unknown);
            let read = if shared {
                InstRec::new(Opcode::Cast, AliasDomain::NONE, cast, val.0, 0)
            } else {
                InstRec::new(Opcode::Load, alias, 0, addr.0, 0)
            };
            let ret = f.append_inst(bb, read, word, ValueFact::Unknown);
            f.set_term(bb, Terminator::Return(Some(ret)));
            f.compile_tier = CompileTier::Tier2Hot;
            f.analyze_cfg_and_uses();
            let m = lower_to_x86_64(&kfrc_cfg_ir::LirFunction::try_seal(f).unwrap()).mfunc;
            let mask = (1u64 << (8 * bytes)) - 1;
            if !shared && op != BinaryOp::Shr {
                assert!(!m.blocks[0].insts.iter().any(|i| matches!(i,
                    MInst::AluRI { op: AluOp::And, imm, .. } if *imm as u64 == mask)));
            }
            for x in [0, 1, mask, mask + 1, 0xfedc_ba98_7654_3210, u64::MAX] {
                let y = match op {
                    BinaryOp::Add => x.wrapping_add(3),
                    BinaryOp::Sub => x.wrapping_sub(3),
                    BinaryOp::Mul => x.wrapping_mul(3),
                    BinaryOp::BitXor => x ^ 3,
                    BinaryOp::Shr => (x & mask) >> 3,
                    _ => unreachable!(),
                } & mask;
                let want = if shared { y } else { (x & !(mask << 8)) | (y << 8) };
                assert_eq!(eval_machine(&m, &[1024, x]).unwrap().0, want, "{op:?}, {bytes}, {x}");
            }
        }
    }
}

#[test]
fn subword_rmw_preserves_neighbors_and_tests_see_only_the_loaded_word() {
    use kfrc_cfg::ir::{JumpTarget, RangeU32};
    for (width, bytes) in [(IntegerWidth::W8, 1), (IntegerWidth::W16, 2)] {
        for immediate in [false, true] {
            let (mut types, u64_ty, _, _, _, _, _, unit_ty) = make_int_types();
            let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
            let ty =
                types.intern(TypeShape::Int { width, signed: false }, Some(SizeAlign { size: bytes, align: bytes }));
            let ptr = types.intern(
                TypeShape::RawPointer { pointee: u64_ty, mutability: Mutability::Mut },
                Some(SizeAlign { size: 8, align: 8 }),
            );
            let mut f = Function::new(
                "narrow_rmw_test",
                FunctionAbi { args: vec![PassMode::Direct; 3], ret: PassMode::Direct, c_variadic: false },
                u64_ty,
                types,
            );
            let addr = f.add_param(ptr, ValueFact::Unknown, 0);
            let seed = f.add_param(u64_ty, ValueFact::Unknown, 0);
            let mask = f.add_param(ty, ValueFact::Unknown, 0);
            let b = f.new_block();
            let yes = f.new_block();
            let no = f.new_block();
            let alias = AliasDomain::SHARED_UNKNOWN;
            f.append_inst(b, InstRec::new(Opcode::Store, alias, 0, addr.0, seed.0), unit_ty, ValueFact::Unknown);
            let ld = f.append_inst(b, InstRec::new(Opcode::Load, alias, 1, addr.0, 0), ty, ValueFact::Unknown);
            let cid = f.add_const(ConstData::Scalar(3));
            let three =
                f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), ty, ValueFact::Const(3));
            let rhs = if immediate { three } else { mask };
            let add = f.append_inst(
                b,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), ld.0, rhs.0),
                ty,
                ValueFact::Unknown,
            );
            f.append_inst(b, InstRec::new(Opcode::Store, alias, 1, addr.0, add.0), unit_ty, ValueFact::Unknown);
            let reloaded = f.append_inst(b, InstRec::new(Opcode::Load, alias, 1, addr.0, 0), ty, ValueFact::Unknown);
            let and = f.append_inst(
                b,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), reloaded.0, rhs.0),
                ty,
                ValueFact::Unknown,
            );
            let zero = f.add_const(ConstData::Scalar(0));
            let zero =
                f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, zero.0, 0, 0), ty, ValueFact::Const(0));
            let cond = f.append_inst(
                b,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), and.0, zero.0),
                bool_ty,
                ValueFact::Unknown,
            );
            let jt = |block| JumpTarget { block, args: RangeU32::EMPTY };
            f.blocks[b.index()].term = Terminator::Branch { cond, then_target: jt(yes), else_target: jt(no) };
            let wide = f.append_inst(yes, InstRec::new(Opcode::Load, alias, 0, addr.0, 0), u64_ty, ValueFact::Unknown);
            f.blocks[yes.index()].term = Terminator::Return(Some(wide));
            f.blocks[no.index()].term = Terminator::Return(Some(seed));
            f.compile_tier = CompileTier::Tier2Hot;
            f.recompute_uses();
            let lowered = lower_to_x86_64(&lower_sir_to_lir(SirFunction::new(f)).unwrap());
            let insts = || lowered.mfunc.blocks.iter().flat_map(|b| &b.insts);
            assert!(insts().any(|i| match i {
                MInst::TestMI { bytes: w, .. } => immediate && u64::from(*w) == bytes,
                MInst::TestRM { bytes: w, .. } => !immediate && u64::from(*w) == bytes,
                _ => false,
            }));
            assert!(insts().any(|i| match i {
                MInst::AluMI { bytes: w, .. } => immediate && u64::from(*w) == bytes,
                MInst::AluMR { bytes: w, .. } => !immediate && u64::from(*w) == bytes,
                _ => false,
            }));
            let m = (1u64 << (bytes * 8)) - 1;
            for x in [0, 0xabcdefabcdefabcd, u64::MAX] {
                for arg in [0, 1, 0x1234, 0xff, u64::MAX] {
                    let rhs = if immediate { 3 } else { arg & m };
                    let value = ((x >> 8).wrapping_add(rhs)) & m;
                    let want = if value & rhs == 0 { x } else { (x & !(m << 8)) | (value << 8) };
                    assert_eq!(eval_machine(&lowered.mfunc, &[1024, x, arg]).unwrap().0, want);
                }
            }
        }
    }
}
