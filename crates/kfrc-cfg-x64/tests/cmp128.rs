use kfrc_body::{BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes, TypeShape};
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{Function, InstRec, Opcode, Terminator, ValueFact};
use kfrc_cfg_x64::encode::{encode_x86_64, eval_machine};
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::MInst;
use kfrc_cfg_x64::regalloc::allocate_registers;

fn build_cmp128_func(op: BinaryOp, signed: bool, via_select: bool) -> Function {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let ty128 = types.intern_int(IntegerWidth::W128, signed);
    let bool_ty = types.intern_shape(TypeShape::Bool);
    let ret_ty = if via_select { u64_ty } else { bool_ty };
    let mut f = Function::new("cmp128", FunctionAbi::direct(4), ret_ty, types);
    let a_lo = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let a_hi = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let b_lo = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let b_hi = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb = f.new_block();
    let a = f.emit(bb, InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, a_lo.0, a_hi.0), ty128);
    let b = f.emit(bb, InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, b_lo.0, b_hi.0), ty128);
    let cmp = f.emit(bb, InstRec::binop(op, signed, a.0, b.0), bool_ty);
    let res = if via_select {
        let t = f.emit_scalar(bb, 111, u64_ty);
        let e = f.emit_scalar(bb, 222, u64_ty);
        f.emit(bb, InstRec::select(cmp, t, e), u64_ty)
    } else {
        cmp
    };
    f.set_term(bb, Terminator::Return(Some(res)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn cmp128_lowering_and_select_fusion_match_exact_semantics() {
    let hi_vals: &[u64] = &[
        0,
        1,
        0x7fff_ffff_ffff_ffff, // i64::MAX
        0x8000_0000_0000_0000, // i64::MIN
        u64::MAX - 1,
        u64::MAX,
    ];
    let lo_vals: &[u64] = &[0, 1, u64::MAX];

    for signed in [false, true] {
        for op in [BinaryOp::Lt, BinaryOp::Le, BinaryOp::Gt, BinaryOp::Ge] {
            for via_select in [false, true] {
                let func = build_cmp128_func(op, signed, via_select);
                let lir = LirFunction::try_seal(func).expect("valid L-IR");
                let mut mfunc = select_instructions(&lir);
                assert!(
                    mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MInst::Cmp128 { .. })),
                    "expected MInst::Cmp128 for {op:?} signed={signed} select={via_select}"
                );
                if via_select {
                    assert!(
                        mfunc.blocks.iter().flat_map(|b| &b.insts).all(|i| !matches!(i, MInst::SetCc { .. })),
                        "Select(Cmp128) should fuse directly to CMov without SetCc"
                    );
                }
                allocate_registers(&mut mfunc);
                let enc = encode_x86_64(&mfunc);
                assert!(!enc.bytes.is_empty());

                for &ahi in hi_vals {
                    for &alo in lo_vals {
                        for &bhi in hi_vals {
                            for &blo in lo_vals {
                                let av = (u128::from(ahi) << 64) | u128::from(alo);
                                let bv = (u128::from(bhi) << 64) | u128::from(blo);
                                let cond = if signed {
                                    let (as_, bs_) = (av as i128, bv as i128);
                                    match op {
                                        BinaryOp::Lt => as_ < bs_,
                                        BinaryOp::Le => as_ <= bs_,
                                        BinaryOp::Gt => as_ > bs_,
                                        BinaryOp::Ge => as_ >= bs_,
                                        _ => unreachable!(),
                                    }
                                } else {
                                    match op {
                                        BinaryOp::Lt => av < bv,
                                        BinaryOp::Le => av <= bv,
                                        BinaryOp::Gt => av > bv,
                                        BinaryOp::Ge => av >= bv,
                                        _ => unreachable!(),
                                    }
                                };
                                let expected = if via_select {
                                    if cond { 111 } else { 222 }
                                } else {
                                    u64::from(cond)
                                };
                                let (got, _) = eval_machine(&mfunc, &[alo, ahi, blo, bhi]).expect("eval_machine failed");
                                assert_eq!(
                                    got, expected,
                                    "op={op:?} signed={signed} select={via_select} a=({ahi:#x},{alo:#x}) b=({bhi:#x},{blo:#x})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn cmp128_followed_by_add_imm_preserves_flags_into_cmov() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let u128_ty = types.intern_int(IntegerWidth::W128, false);
    let bool_ty = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new("cmp128_bsearch_step", FunctionAbi::direct(5), u64_ty, types);
    let a_lo = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let a_hi = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let b_lo = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let b_hi = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let mid = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb = f.new_block();
    let a = f.emit(bb, InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, a_lo.0, a_hi.0), u128_ty);
    let b = f.emit(bb, InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, b_lo.0, b_hi.0), u128_ty);
    let cmp = f.emit(bb, InstRec::binop(BinaryOp::Ge, false, a.0, b.0), bool_ty);
    let one = f.emit_scalar(bb, 1, u64_ty);
    let mid_plus_1 = f.emit(bb, InstRec::binop(BinaryOp::Add, false, mid.0, one.0), u64_ty);
    let res = f.emit(bb, InstRec::select(cmp, mid_plus_1, mid), u64_ty);
    f.set_term(bb, Terminator::Return(Some(res)));
    f.analyze_cfg_and_uses();

    let lir = LirFunction::try_seal(f).expect("valid L-IR");
    let mut mfunc = select_instructions(&lir);
    let all_insts: Vec<_> = mfunc.blocks.iter().flat_map(|b| b.insts.iter()).collect();
    assert!(all_insts.iter().any(|i| matches!(i, MInst::Cmp128 { .. })));
    assert!(all_insts.iter().any(|i| matches!(i, MInst::Lea { .. })), "Add 1 under live flags should emit Lea");
    assert!(
        all_insts.iter().all(|i| !matches!(i, MInst::SetCc { .. })),
        "Cmp128 + Lea(mid+1) + Select must fuse directly to CMov without SetCc: {all_insts:?}"
    );
    assert!(
        all_insts.iter().all(|i| !matches!(i, MInst::CmpRI { .. })),
        "Cmp128 + Lea(mid+1) + Select must not emit redundant test/cmp $0: {all_insts:?}"
    );
    allocate_registers(&mut mfunc);
    let enc = encode_x86_64(&mfunc);
    assert!(!enc.bytes.is_empty());
    let (ge_res, _) = eval_machine(&mfunc, &[10, 2, 5, 2, 41]).unwrap();
    let (lt_res, _) = eval_machine(&mfunc, &[5, 2, 10, 2, 41]).unwrap();
    assert_eq!(ge_res, 42);
    assert_eq!(lt_res, 41);
}
