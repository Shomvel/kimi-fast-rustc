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
    Terminator, ValueFact, encode_cast,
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
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let i64_ty = types.intern_int(IntegerWidth::W64, true);
    let i32_ty = types.intern_int(IntegerWidth::W32, true);
    let i16_ty = types.intern_int(IntegerWidth::W16, true);
    let i8_ty = types.intern_int(IntegerWidth::W8, true);
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let unit_ty = types.intern_unit();
    (types, u64_ty, i64_ty, i32_ty, i16_ty, i8_ty, u32_ty, unit_ty)
}

#[test]
fn test_v3_m2_tied_def_coalesces_lhs_and_forbids_rhs_on_sse2_and_gpr() {
    // Part 1: Legacy SSE2 non-commutative `f64::sub(a, b)`:
    // With `TiedDef(1)` (instead of `EarlyDef`), `a` (xmm0) is reused in-place as `dst` (xmm0)
    // while strictly forbidding `dst == rhs` (xmm1) -> zero `movdqa`/`movapd` before `subsd`!
    let mut types = RecordedTypes::default();
    let f64_ty = types.intern_float(64);
    let f64_pass = PassMode::DirectScalar(ScalarAbi {
        bits: 64,
        extension: CastExtension::None,
        is_float: true,
    });
    let abi_f = FunctionAbi::fixed(vec![f64_pass, f64_pass], f64_pass);
    let mut f = Function::new("sse2_sub_tied", abi_f, f64_ty, types);
    let a = f.add_param(f64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(f64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let diff = f.emit_binop(bb0, BinaryOp::Sub, a, b, f64_ty);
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
    let abi_g = FunctionAbi::direct(2);
    let mut g = Function::new("gpr_sub_tied", abi_g, u64_ty, types);
    let ga = g.add_param(u64_ty, ValueFact::Unknown, 0);
    let gb = g.add_param(u64_ty, ValueFact::Unknown, 0);
    let gbb = g.new_block();
    let gdiff = g.emit_binop(gbb, BinaryOp::Sub, ga, gb, u64_ty);
    let gxor = g.emit_binop(gbb, BinaryOp::BitXor, gdiff, gb, u64_ty);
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
    let abi1 = FunctionAbi::direct(1);
    let abi4 = FunctionAbi::direct(4);

    // Internal leaf callee: `leaf_inc(x) = x + 42` (touches only Rax/Rdi, zero XMMs!).
    let mut leaf = Function::new("leaf_inc", abi1.clone(), u64_ty, types.clone());
    let lp = leaf.add_param(u64_ty, ValueFact::Unknown, 0);
    let lbb = leaf.new_block();
    let v42 = leaf.emit_scalar(lbb, 42, u64_ty);
    let lsum = leaf.emit_binop(lbb, BinaryOp::Add, lp, v42, u64_ty);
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
    let r0 =
        caller.emit(cbb, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty);
    let s1 = caller.emit_binop(cbb, BinaryOp::Add, r0, b, u64_ty);
    let s2 = caller.emit_binop(cbb, BinaryOp::Add, s1, c, u64_ty);
    let s3 = caller.emit_binop(cbb, BinaryOp::Add, s2, d, u64_ty);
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
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Mut);
    let ptr_i8 = types.intern_thin_ptr(i8_ty, Mutability::Mut);
    let abi = FunctionAbi::direct(3);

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
    let p0 = f.emit(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, slot0.0, 0, 0), ptr_u64);
    let p_i8 = f.emit(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, slot_i8.0, 0, 0), ptr_i8);
    // Init *slot0 = a, *slot_i8 = (c as i8)
    f.emit_store(bb0, AliasDomain::local(0), p0, 0, a, unit_ty);
    let c_i8 = f.emit_cast(bb0, CastKind::IntToInt, c, i8_ty);
    f.emit_store(bb0, AliasDomain::local(1), p_i8, 0, c_i8, unit_ty);

    // Pattern 1: `*slot0 += 7` -> `AluMI`
    let ld1 = f.emit_load(bb0, AliasDomain::local(0), p0, 0, u64_ty);
    let v7 = f.emit_scalar(bb0, 7, u64_ty);
    let add7 = f.emit_binop(bb0, BinaryOp::Add, ld1, v7, u64_ty);
    f.emit_store(bb0, AliasDomain::local(0), p0, 0, add7, unit_ty);

    // Pattern 2: `*slot0 ^= b` -> `AluMR`
    let ld2 = f.emit_load(bb0, AliasDomain::local(0), p0, 0, u64_ty);
    let xorb = f.emit_binop(bb0, BinaryOp::BitXor, ld2, b, u64_ty);
    f.emit_store(bb0, AliasDomain::local(0), p0, 0, xorb, unit_ty);

    // Pattern 3: `(*slot_i8) as i64` -> `LoadSx`
    let ld_i8 = f.emit_load(bb0, AliasDomain::local(1), p_i8, 0, i8_ty);
    let sext_i64 = f.emit_cast(bb0, CastKind::IntToInt, ld_i8, i64_ty);

    // Pattern 4: `sext_i64 + *slot0` -> `AluRM`
    let ld3 = f.emit_load(bb0, AliasDomain::local(0), p0, 0, u64_ty);
    let sum_rm = f.emit_binop(bb0, BinaryOp::Add, sext_i64, ld3, u64_ty);

    // Pattern 5: `((a + (b << 2)) + 13)` -> `Lea [a + b*4 + 13]`
    let v2 = f.emit_scalar(bb0, 2, u64_ty);
    let b_shl2 = f.emit_binop(bb0, BinaryOp::Shl, b, v2, u64_ty);
    let a_plus_4b = f.emit_binop(bb0, BinaryOp::Add, a, b_shl2, u64_ty);
    let v13 = f.emit_scalar(bb0, 13, u64_ty);
    let lea_val = f.emit_binop(bb0, BinaryOp::Add, a_plus_4b, v13, u64_ty);

    let final_res = f.emit_binop(bb0, BinaryOp::Add, sum_rm, lea_val, u64_ty);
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
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Mut);
    let abi = FunctionAbi::direct(2);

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
    let p0 = bad.emit(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, s0.0, 0, 0), ptr_u64);
    bad.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, p0, 0, b, unit_ty);
    let old_val = bad.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, p0, 0, u64_ty);
    let v999 = bad.emit_scalar(bb0, 999, u64_ty);
    // Clobbering store between Load and Add!
    let clobber = bad.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, p0, 0, v999, unit_ty);
    let res = bad.emit_binop(bb0, BinaryOp::Add, a, old_val, u64_ty);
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
    let op0 = ok.emit(obb, InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, os0.0, 0, 0), ptr_u64);
    let op1 = ok.emit(obb, InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, os1.0, 0, 0), ptr_u64);
    ok.emit_store(obb, AliasDomain::local(0), op0, 0, ob, unit_ty);
    let old_l0 = ok.emit_load(obb, AliasDomain::local(0), op0, 0, u64_ty);
    let ov999 = ok.emit_scalar(obb, 999, u64_ty);
    // Disjoint store to `Local(1)` does NOT alias `Local(0)`!
    ok.emit_store(obb, AliasDomain::local(1), op1, 0, ov999, unit_ty);
    let ores = ok.emit_binop(obb, BinaryOp::Add, oa, old_l0, u64_ty);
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
        let bool_ty = types.intern_bool();
        let narrow =
            types.intern(TypeShape::Int { width, signed: false }, Some(SizeAlign { size: bytes, align: bytes }));
        let ptr = types.intern_thin_ptr(u64_ty, Mutability::Mut);
        let limit = 1u64 << (bytes * 8);
        for k in [limit - 1, limit] {
            let mut f = Function::new(
                "narrow_cmp",
                FunctionAbi::direct(2),
                bool_ty,
                types.clone(),
            );
            let addr = f.add_param(ptr, ValueFact::Unknown, 0);
            let bits = f.add_param(u64_ty, ValueFact::Unknown, 0);
            let bb = f.new_block();
            f.emit_store(bb, AliasDomain::SHARED_UNKNOWN, addr, 0, bits, unit_ty);
            let ld = f.emit_load(bb, AliasDomain::SHARED_UNKNOWN, addr, 0, narrow);
            let wide = f.emit_cast(bb, CastKind::IntToInt, ld, u64_ty);
            let imm = f.emit_scalar(bb, k.into(), u64_ty);
            let res = f.emit_binop(bb, BinaryOp::Eq, wide, imm, bool_ty);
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
        let byte = types.intern_int(IntegerWidth::W8, false);
        let ptr = types.intern_thin_ptr(byte, Mutability::Mut);
        let mut f = Function::new(
            "scaled_load",
            FunctionAbi::direct(2),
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
            f.emit_store(b, alias, base, index * stride + 1, data, unit);
        }
        let one = f.emit_scalar(b, 1, word);
        let twice = f.emit_binop(b, BinaryOp::Shl, i, one, word);
        let odd = f.emit_binop(b, BinaryOp::Add, twice, one, word);
        let addr = f.emit(b, InstRec::index_addr(alias, base, odd, stride), ptr);
        let load = f.emit_load(b, alias, addr, 1, byte);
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
            let ptr = types.intern_thin_ptr(word, Mutability::Mut);
            let mut f = Function::new("low_alu", FunctionAbi::direct(2), word, types);
            let addr = f.add_param(ptr, ValueFact::NonNull, 0);
            let x = f.add_param(word, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let alias = AliasDomain::SHARED_UNKNOWN;
            let cast = encode_cast(CastKind::IntToInt);
            f.emit_store(bb, alias, addr, 0, x, unit);
            let a = f.emit(bb, InstRec::new(Opcode::Cast, AliasDomain::NONE, cast, x.0, 0), ty);
            let b = f.emit_scalar(bb, 3, ty);
            let val = f.emit_binop(bb, op, a, b, ty);
            f.emit_store(bb, alias, addr, 1, val, unit);
            let read = if shared {
                InstRec::new(Opcode::Cast, AliasDomain::NONE, cast, val.0, 0)
            } else {
                InstRec::load(alias, addr, 0)
            };
            let ret = f.emit(bb, read, word);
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
    use kfrc_cfg::ir::JumpTarget;
    for (width, bytes) in [(IntegerWidth::W8, 1), (IntegerWidth::W16, 2)] {
        for immediate in [false, true] {
            let (mut types, u64_ty, _, _, _, _, _, unit_ty) = make_int_types();
            let bool_ty = types.intern_bool();
            let ty =
                types.intern(TypeShape::Int { width, signed: false }, Some(SizeAlign { size: bytes, align: bytes }));
            let ptr = types.intern_thin_ptr(u64_ty, Mutability::Mut);
            let mut f = Function::new(
                "narrow_rmw_test",
                FunctionAbi::direct(3),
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
            f.emit_store(b, alias, addr, 0, seed, unit_ty);
            let ld = f.emit_load(b, alias, addr, 1, ty);
            let three =
                f.emit_scalar(b, 3, ty);
            let rhs = if immediate { three } else { mask };
            let add = f.emit_binop(b, BinaryOp::Add, ld, rhs, ty);
            f.emit_store(b, alias, addr, 1, add, unit_ty);
            let reloaded = f.emit_load(b, alias, addr, 1, ty);
            let and = f.emit_binop(b, BinaryOp::BitAnd, reloaded, rhs, ty);
            let zero = f.add_const(ConstData::Scalar(0));
            let zero =
                f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, zero.0, 0, 0), ty, ValueFact::Const(0));
            let cond = f.emit_binop(b, BinaryOp::Ne, and, zero, bool_ty);
            let jt = |block| JumpTarget::empty(block);
            f.blocks[b.index()].term = Terminator::branch(cond, jt(yes), jt(no));
            let wide = f.emit_load(yes, alias, addr, 0, u64_ty);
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
