//! Stage 2a Bank-1 (`Float` + `Simd128`) regression tests covering landmines L6–L12, L17, L53,
//! Bank-1 Wimmer SSA allocation across loops, and zero-implicit-clobber encoding.

mod common;
#[allow(unused_imports)]
use common::*;

use kfrc_body::{
    CastAbi, CastExtension, CastKind, CastLane, FloatIntrinsic, ScalarAbi, Simd128Op, UnaryOp,
};
use kfrc_cfg::ir::{
    CalleeDecl, encode_float_intrinsic,
};
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::{MInst, Reg, XmmReg};
use kfrc_cfg_x64::wimmer::RegClass;

fn make_float_types() -> (RecordedTypes, TyId, TyId, TyId, TyId, TyId, TyId, TyId) {
    let mut types = RecordedTypes::new();
    let f32_ty = types.intern_float(32);
    let f64_ty = types.intern_float(64);
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let i64_ty = types.intern_int(IntegerWidth::W64, true);
    let bool_ty = types.intern_bool();
    let unit_ty = types.intern_unit();
    (types, f32_ty, f64_ty, u32_ty, u64_ty, i64_ty, bool_ty, unit_ty)
}

fn f64_scalar() -> ScalarAbi {
    ScalarAbi {
        bits: 64,
        is_float: true,
        extension: CastExtension::None,
    }
}

/// L6: SROA + reduce must preserve `Float` type when promoting a float StackSlot and never
/// collapse cross-bank `f64` <-> `u64` accesses across banks.
#[test]
fn test_stage2a_l6_float_sroa_preserves_float_type_and_transmute() {
    let (mut types, _f32_ty, f64_ty, _u32_ty, u64_ty, _i64_ty, _bool_ty, _unit_ty) =
        make_float_types();
    let ptr_f64 = types.intern_thin_ptr(f64_ty, Mutability::Mut);
    let abi = FunctionAbi::fixed(vec![PassMode::DirectScalar(f64_scalar())], PassMode::Direct);
    let mut f = Function::new("l6_sroa_f64_slot", abi, u64_ty, types);
    let p0 = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), f64_ty);
    f.param_values = vec![p0];
    f.param_tys = vec![f64_ty];

    let slot = f.add_slot(StackSlotDecl {
        ty: f64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::unique(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let saddr =
        f.emit(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::unique(1), slot.0, 0, 0), ptr_f64);
    f.emit_store(bb0, AliasDomain::unique(1), saddr, 0, p0, f64_ty);
    let loaded = f.emit_load(bb0, AliasDomain::unique(1), saddr, 0, f64_ty);
    let bits = f.emit_cast(bb0, CastKind::Transmute, loaded, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(bits));

    let opt = optimize_function(f, &NoCallees, OptConfig::default()).0;
    verify_function(&opt).expect("L6 optimized IR must verify");
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt.clone())).unwrap());
    let has_mov_from_xmm = lowered.mfunc.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|i| matches!(i, MInst::MovFromXmm { is_f32: false, .. }))
    });
    assert!(
        has_mov_from_xmm,
        "L6/L8: f64->u64 bit transfer must emit MovFromXmm: {:?}",
        lowered.mfunc.blocks
    );
}

/// L7: Function merging fingerprints (`safe_icf_fingerprint`) must distinguish `f64 -> i64` vs
/// `f64 -> u64` and `f32` vs `u32` so Bank-1 float signatures never collide with Bank-0 integers.
#[test]
fn test_stage2a_l7_merge_fingerprint_distinguishes_float_casts() {
    let build_cast = |sym: &str, to_signed: bool| {
        let (types, _f32_ty, f64_ty, _u32_ty, u64_ty, i64_ty, _bool_ty, _unit_ty) =
            make_float_types();
        let dst_ty = if to_signed { i64_ty } else { u64_ty };
        let abi = FunctionAbi::fixed(vec![PassMode::DirectScalar(f64_scalar())], PassMode::Direct);
        let mut f = Function::new(sym, abi, dst_ty, types);
        let p0 = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), f64_ty);
        f.param_values = vec![p0];
        f.param_tys = vec![f64_ty];
        let bb0 = f.new_block();
        let c = f.emit_cast(bb0, CastKind::FloatToInt, p0, dst_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(c));
        f
    };
    let f_signed = build_cast("f64_to_i64", true);
    let f_unsigned = build_cast("f64_to_u64", false);
    assert_ne!(
        ShapeKey::compute(&f_signed),
        ShapeKey::compute(&f_unsigned),
        "L7: f64->i64 and f64->u64 must have distinct ShapeKey signatures"
    );
}

/// L8 + L9: `f64::from_bits`, `Neg`, `Abs`, `CopySign`, and `f64::to_bits` all run cleanly on
/// Bank-1 `RegClass::Float` VRegs and evaluate to exact IEEE-754 bit patterns.
#[test]
fn test_stage2a_l8_l9_float_transmute_neg_abs_copysign() {
    let (types, _f32_ty, f64_ty, _u32_ty, u64_ty, _i64_ty, _bool_ty, _unit_ty) =
        make_float_types();
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("l8_l9_bits_ops", abi, u64_ty, types);
    let p_a = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let p_b = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    f.param_values = vec![p_a, p_b];
    f.param_tys = vec![u64_ty, u64_ty];

    let bb0 = f.new_block();
    // fa = from_bits(p_a); fb = from_bits(p_b)
    let fa = f.emit_cast(bb0, CastKind::Transmute, p_a, f64_ty);
    let fb = f.emit_cast(bb0, CastKind::Transmute, p_b, f64_ty);
    // neg_a = -fa; abs_a = abs(neg_a); cs = copysign(abs_a, fb); sum = cs + fb; to_bits(sum)
    let neg_a = f.emit(bb0, InstRec::unary(UnaryOp::Neg, fa), f64_ty);
    let abs_args = f.push_extra(&[neg_a.0]);
    let abs_a = f.emit(
        bb0,
        InstRec::new(Opcode::FloatIntrinsic, AliasDomain::NONE, encode_float_intrinsic(FloatIntrinsic::Abs), abs_args.0, abs_args.1),
        f64_ty,
    );
    let cs_args = f.push_extra(&[abs_a.0, fb.0]);
    let cs = f.emit(
        bb0,
        InstRec::new(Opcode::FloatIntrinsic, AliasDomain::NONE, encode_float_intrinsic(FloatIntrinsic::CopySign), cs_args.0, cs_args.1),
        f64_ty,
    );
    let sum = f.emit_binop(bb0, BinaryOp::Add, cs, fb, f64_ty);
    let out_bits = f.emit_cast(bb0, CastKind::Transmute, sum, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(out_bits));

    verify_function(&f).unwrap();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    let a = 3.5f64.to_bits();
    let b = (-2.0f64).to_bits();
    // copysign(abs(-3.5), -2.0) + (-2.0) = -3.5 + -2.0 = -5.5
    let res = eval_machine(&lowered.mfunc, &[a, b]).unwrap().0;
    assert_eq!(f64::from_bits(res), -5.5);
}

/// L10: `Select(Cmp(x, y), f1, f2)` must NEVER pass Bank-1 `Float` VRegs to GPR `CMov` directly;
/// it must lower cleanly via Bank-0 `CMov` + `MovToXmm` and compute the exact selected float.
#[test]
fn test_stage2a_l10_float_select_bank_safe() {
    let (types, _f32_ty, f64_ty, _u32_ty, u64_ty, _i64_ty, bool_ty, _unit_ty) =
        make_float_types();
    let abi = FunctionAbi::direct(3);
    let mut f = Function::new("l10_float_select", abi, u64_ty, types);
    let p_c = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let p_t = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    let p_e = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0), u64_ty);
    f.param_values = vec![p_c, p_t, p_e];
    f.param_tys = vec![u64_ty, u64_ty, u64_ty];

    let bb0 = f.new_block();
    let v0 = f.emit_scalar(bb0, 0, u64_ty);
    let cmp = f.emit_binop(bb0, BinaryOp::Ne, p_c, v0, bool_ty);
    let ft = f.emit_cast(bb0, CastKind::Transmute, p_t, f64_ty);
    let fe = f.emit_cast(bb0, CastKind::Transmute, p_e, f64_ty);
    let sel = f.emit(bb0, InstRec::select(cmp, ft, fe), f64_ty);
    let bits = f.emit_cast(bb0, CastKind::Transmute, sel, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(bits));

    let mf_pre = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    for blk in &mf_pre.blocks {
        for inst in &blk.insts {
            if let MInst::CMov {
                dst: Reg::Virt(v), ..
            } = inst
            {
                assert_eq!(
                    mf_pre.vreg_classes[v.0 as usize],
                    RegClass::Int,
                    "L10: CMov dst must be Bank-0 Int"
                );
            }
        }
    }
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    assert_eq!(
        eval_machine(&lowered.mfunc, &[1, 1.25f64.to_bits(), (-7.5f64).to_bits()])
            .unwrap()
            .0,
        1.25f64.to_bits()
    );
    assert_eq!(
        eval_machine(&lowered.mfunc, &[0, 1.25f64.to_bits(), (-7.5f64).to_bits()])
            .unwrap()
            .0,
        (-7.5f64).to_bits()
    );
}

/// L11: Bank-1 `Float` loop accumulator (`BlockParam`), `Const(0.0)` -> `ZeroXmm` (not GPR
/// `remat_consts`), and `Float` `LoadFloat`/`StoreFloat` exact 4B/8B widths.
#[test]
fn test_stage2a_l11_float_loop_and_zero_const_and_load_store() {
    let (mut types, f32_ty, f64_ty, _u32_ty, u64_ty, _i64_ty, bool_ty, _unit_ty) =
        make_float_types();
    let ptr_f32 = types.intern_thin_ptr(f32_ty, Mutability::Mut);
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("l11_float_loop", abi, u64_ty, types);
    let p_n = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let p_step = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    f.param_values = vec![p_n, p_step];
    f.param_tys = vec![u64_ty, u64_ty];

    let slot_f32 = f.add_slot(StackSlotDecl {
        ty: f32_ty,
        size: 4,
        align: 4,
        alias: AliasDomain::NONE,
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_exit = f.new_block();

    // Exercise 4B LoadFloat / StoreFloat on f32 slot.
    let c_f32 = f.add_const(ConstData::Scalar(1.5f32.to_bits() as u128));
    let vf32 = f.emit(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c_f32.0, 0, 0), f32_ty);
    let saddr =
        f.emit(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, slot_f32.0, 0, 0), ptr_f32);
    f.emit_store(bb0, AliasDomain::NONE, saddr, 0, vf32, f32_ty);
    let loaded_f32 = f.emit_load(bb0, AliasDomain::NONE, saddr, 0, f32_ty);
    let _widened = f.emit_cast(bb0, CastKind::FloatToFloat, loaded_f32, f64_ty);

    let v0_u = f.emit_scalar(bb0, 0, u64_ty);
    let c0_f = f.add_const(ConstData::Scalar(0.0f64.to_bits() as u128));
    let v0_f = f.emit(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_f.0, 0, 0), f64_ty);
    let step_f = f.emit_cast(bb0, CastKind::Transmute, p_step, f64_ty);
    let init_args = f.push_edge_args(&[v0_u, v0_f]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, init_args));

    let bp_i = f.add_block_param(bb_hdr, u64_ty);
    let bp_acc = f.add_block_param(bb_hdr, f64_ty);
    let cond = f.emit_binop(bb_hdr, BinaryOp::Lt, bp_i, p_n, bool_ty);
    f.blocks[bb_hdr.index()].term =
        Terminator::branch(cond, JumpTarget::empty(bb_body), JumpTarget::empty(bb_exit));

    let v1_u = f.emit_scalar(bb_body, 1, u64_ty);
    let next_i = f.emit_binop(bb_body, BinaryOp::Add, bp_i, v1_u, u64_ty);
    let next_acc = f.emit_binop(bb_body, BinaryOp::Add, bp_acc, step_f, f64_ty);
    let back_args = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, back_args));

    let ret_bits = f.emit_cast(bb_exit, CastKind::Transmute, bp_acc, u64_ty);
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(ret_bits));

    let mf_pre = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    assert!(
        mf_pre.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, MInst::ZeroXmm { .. }))),
        "L11: 0.0 float constant must emit ZeroXmm"
    );
    assert!(
        mf_pre.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, MInst::StoreFloat { is_f32: true, .. }))),
        "L11: f32 store must emit 4B StoreFloat"
    );
    assert!(
        mf_pre.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, MInst::LoadFloat { is_f32: true, .. }))),
        "L11: f32 load must emit 4B LoadFloat"
    );
    for (&vr, _) in &mf_pre.remat_consts {
        assert_eq!(
            mf_pre.vreg_classes[vr.0 as usize],
            RegClass::Int,
            "L11: Bank-1 float VReg must never enter GPR remat_consts"
        );
    }

    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    let res = eval_machine(&lowered.mfunc, &[10, 0.5f64.to_bits()]).unwrap().0;
    assert_eq!(f64::from_bits(res), 5.0);
}

/// L17: `>8` float arguments must place 9th float into `stack_args` (never stealing `%rdi`),
/// `CallIndirect` with `PassMode::Cast` float return must emit `xmm_rets`, and `can_sibling_tco`
/// must reject TCO when return ABI mismatches.
#[test]
fn test_stage2a_l17_overflow_floats_indirect_cast_and_tco_ret_guard() {
    let (types, _f32_ty, f64_ty, _u32_ty, u64_ty, _i64_ty, _bool_ty, _unit_ty) =
        make_float_types();

    // 1. 9 f64 args + 1 u64 arg -> 8 in xmm_args, 1 in gpr_args (%rdi), 9th f64 in stack_args!
    let mut callee_args = vec![PassMode::DirectScalar(f64_scalar()); 9];
    callee_args.push(PassMode::Direct);
    let callee_abi = FunctionAbi::fixed(callee_args, PassMode::Direct);
    let caller_abi = FunctionAbi::fixed(
        vec![PassMode::DirectScalar(f64_scalar()), PassMode::Direct],
        PassMode::Direct,
    );
    let mut f = Function::new("l17_nine_floats_plus_gpr", caller_abi, u64_ty, types.clone());
    let pf = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), f64_ty);
    let pg = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    f.param_values = vec![pf, pg];
    f.param_tys = vec![f64_ty, u64_ty];

    let bb0 = f.new_block();
    let cid = f.add_callee(CalleeDecl {
        symbol: "nine_floats_callee".into(),
        abi: callee_abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let args_r = f.push_extra(&[pf.0, pf.0, pf.0, pf.0, pf.0, pf.0, pf.0, pf.0, pf.0, pg.0]);
    let call_v =
        f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, args_r.0, args_r.1), u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(call_v));

    let mf_pre = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    let call_inst = mf_pre.blocks[0]
        .insts
        .iter()
        .find_map(|i| match i {
            MInst::CallDirect {
                args,
                stack_args,
                xmm_args,
                ..
            } => Some((args.len(), stack_args.len(), xmm_args.len())),
            _ => None,
        })
        .expect("expected CallDirect (not TCO since >8 xmm args)");
    assert_eq!(
        call_inst,
        (1, 1, 8),
        "L17 #2: 9 floats + 1 GPR must produce 1 gpr_arg, 1 stack_arg (9th float), 8 xmm_args"
    );
    let _ = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());

    // 2. CallIndirect with PassMode::Cast float return must populate xmm_rets!
    let mut f2 = Function::new(
        "l17_indirect_cast_float_ret",
        FunctionAbi::direct(1),
        u64_ty,
        types.clone(),
    );
    let p_fn = f2.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    f2.param_values = vec![p_fn];
    f2.param_tys = vec![u64_ty];
    let bb0 = f2.new_block();
    let ind_idx = f2.indirect_abis.len() as u32;
    f2.indirect_abis.push(FunctionAbi {
        args: Vec::new(),
        ret: PassMode::Cast(CastAbi {
            size: 8,
            lanes: [
                Some(CastLane {
                    offset: 0,
                    bytes: 8,
                    is_float: true,
                }),
                None,
            ],
            consecutive: false,
            pad_i32: false,
            extension: CastExtension::None,
        }),
        c_variadic: false,
    });
    let call_r = f2.push_extra(&[p_fn.0]);
    let ind_v = f2.emit(
        bb0,
        InstRec::new(Opcode::CallIndirect, AliasDomain::NONE, ind_idx, call_r.0, call_r.1),
        u64_ty,
    );
    f2.blocks[bb0.index()].term = Terminator::Return(Some(ind_v));
    let mf2 = select_instructions(&kfrc_cfg::LirFunction::try_seal(f2.clone()).unwrap());
    assert!(
        mf2.blocks[0].insts.iter().any(|i| matches!(
            i,
            MInst::CallIndirect { xmm_rets, .. } if xmm_rets.len() == 1
        )),
        "L17 #1: CallIndirect with Cast(float) return must populate xmm_rets"
    );
    let _ = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f2.clone())).unwrap());

    // 3. L17 #4: can_sibling_tco must reject TCO when callee.abi.ret != func.abi.ret!
    let mut f3 = Function::new(
        "l17_tco_ret_mismatch",
        FunctionAbi::fixed(vec![PassMode::DirectScalar(f64_scalar())], PassMode::Direct),
        u64_ty,
        types,
    );
    let p0 = f3.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), f64_ty);
    f3.param_values = vec![p0];
    f3.param_tys = vec![f64_ty];
    let bb0 = f3.new_block();
    let cid = f3.add_callee(CalleeDecl {
        symbol: "returns_float_in_xmm0".into(),
        abi: FunctionAbi::fixed(
        vec![PassMode::DirectScalar(f64_scalar())],
        PassMode::DirectScalar(f64_scalar()),
    ),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let ar = f3.push_extra(&[p0.0]);
    let cv = f3.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, ar.0, ar.1), u64_ty);
    f3.blocks[bb0.index()].term = Terminator::Return(Some(cv));
    let mf3 = select_instructions(&kfrc_cfg::LirFunction::try_seal(f3.clone()).unwrap());
    assert!(
        mf3.blocks[0]
            .insts
            .iter()
            .all(|i| !matches!(i, MInst::TailCallDirect { .. })),
        "L17 #4: mismatched return ABI must NOT sibling tail-call"
    );
}

/// L53: `Call(may_return)` followed by `Terminator::Trap` must retain `MInst::Trap`, whereas
/// `Call(Never)` followed by `Terminator::Trap` may optimize/omit `MInst::Trap`.
#[test]
fn test_stage2a_l53_trap_after_may_return_vs_never_call() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let never_ty = types.intern(TypeShape::Never, Some(SizeAlign { size: 0, align: 1 }));

    let build = |sym: &str, call_ty: TyId| {
        let mut f = Function::new(
            sym,
            FunctionAbi::fixed(Vec::new(), PassMode::Ignore),
            unit_ty,
            types.clone(),
        );
        // Add a local slot so TCO is disabled and we test `suppress_trap_after_diverge_call`.
        let _s = f.add_slot(StackSlotDecl {
            ty: unit_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::NONE,
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let cid = f.add_callee(CalleeDecl {
            symbol: "side_effect_fn".into(),
            abi: FunctionAbi::fixed(Vec::new(), PassMode::Ignore),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let _ = f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, 0, 0), call_ty);
        f.blocks[bb0.index()].term = Terminator::Trap {
            reason: kfrc_cfg::ir::TrapKind::AssertFailed,
        };
        f
    };

    let mf_may_return = select_instructions(
        &kfrc_cfg::LirFunction::try_seal(build("l53_may_return", unit_ty)).unwrap(),
    );
    assert!(
        mf_may_return.blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i, MInst::Trap)),
        "L53: Call(Unit); Trap MUST retain MInst::Trap"
    );

    let mf_never = select_instructions(
        &kfrc_cfg::LirFunction::try_seal(build("l53_never", never_ty)).unwrap(),
    );
    assert!(
        mf_never.blocks[0]
            .insts
            .iter()
            .all(|i| !matches!(i, MInst::Trap)),
        "L53: Call(Never); Trap may suppress MInst::Trap"
    );
}

/// Bank-1 `Simd128` loop: a 16-byte loop accumulator (`BlockParam` + `Add8`) stays completely
/// in Bank-1 `Vec128` across the loop backedge with ZERO `MovFromXmm`/`MovHiFromXmm` unpacks!
#[test]
fn test_stage2a_bank1_simd128_loop_stays_in_xmm() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let vec128_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 16,
            nominal: None,
        },
        Some(SizeAlign { size: 16, align: 16 }),
    );
    let bool_ty = types.intern_bool();
    let abi = FunctionAbi {
        args: vec![
            PassMode::Direct,
            PassMode::Vector { bytes: 16 },
            PassMode::Vector { bytes: 16 },
        ],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("bank1_simd128_loop", abi, u64_ty, types);
    let p_n = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let p_init = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), vec128_ty);
    let p_step = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0), vec128_ty);
    f.param_values = vec![p_n, p_init, p_step];
    f.param_tys = vec![u64_ty, vec128_ty, vec128_ty];

    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_exit = f.new_block();

    let v0 = f.emit_scalar(bb0, 0, u64_ty);
    let init_args = f.push_edge_args(&[v0, p_init]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, init_args));

    let bp_i = f.add_block_param(bb_hdr, u64_ty);
    let bp_acc = f.add_block_param(bb_hdr, vec128_ty);
    let cond = f.emit_binop(bb_hdr, BinaryOp::Lt, bp_i, p_n, bool_ty);
    f.blocks[bb_hdr.index()].term =
        Terminator::branch(cond, JumpTarget::empty(bb_body), JumpTarget::empty(bb_exit));

    let v1 = f.emit_scalar(bb_body, 1, u64_ty);
    let next_i = f.emit_binop(bb_body, BinaryOp::Add, bp_i, v1, u64_ty);
    let next_acc = f.emit(bb_body, InstRec::vec_binary(Simd128Op::Add8, bp_acc, p_step), vec128_ty);
    let back_args = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, back_args));

    let bm = f.emit(bb_exit, InstRec::vec_unary(Simd128Op::Bitmask8, bp_acc), u64_ty);
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(bm));

    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f.clone())).unwrap());
    for blk in &lowered.mfunc.blocks {
        for inst in &blk.insts {
            assert!(
                !matches!(
                    inst,
                    MInst::MovFromXmm { .. }
                        | MInst::MovHiFromXmm { .. }
                        | MInst::MovToXmm { .. }
                        | MInst::MovHiToXmm { .. }
                ),
                "Bank-1 Simd128 loop must have zero XMM<->GPR unpack/repack traffic, found {inst:?}"
            );
        }
    }
    // Check that `entry_bindings_xmm` captured both `Vector { bytes: 16 }` params in `xmm0`, `xmm1`.
    let mf_pre = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    assert!(
        mf_pre.entry_bindings_xmm.values().any(|&x| x == XmmReg(0))
            && mf_pre.entry_bindings_xmm.values().any(|&x| x == XmmReg(1)),
        "Vector(16) entry params must bind to xmm0 & xmm1 in entry_bindings_xmm"
    );
}
