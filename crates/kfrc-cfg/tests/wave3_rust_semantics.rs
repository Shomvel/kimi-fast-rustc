//! Wave 3 regression tests (Rust semantics funnel):
//! - SCEV BCE on real rustc MIR `Terminator::Branch` bounds checks (no `Opcode::BoundsCheck`),
//!   plus negative soundness check on potentially-underflowing `Sub(len, 1)`.
//! - Typed `Switch` (`JumpTable` & `Bt` bitset) bounds-guard elimination from `ValueFact`
//!   (positive + out-of-window negative + `eval_machine` execution).
//! - `body.callee_hints.*.noreturn` truncation to `Terminator::Unreachable` + `cold_path_hint`.
//! - Block-local `Opcode::Assume` narrowing `Terminator::Switch` in `lattice`.

use kfrc_body::{
    BinaryOp, BodyBuilder, Callee, CalleeHints, Constant, ConstantKind, FunctionAbi, IntegerWidth,
    LocalDecl, Mutability, Operand, PassMode, Place, RecordedTypes, Rvalue,
    StatementKind, Terminator as BodyTerm, UnwindAction,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::build::build_function;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, ValueFact, ValueId,
};
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;
use kfrc_cfg_x64::mir::{CondCode, MInst};

fn jt(block: BlockId) -> JumpTarget {
    JumpTarget::new(block, RangeU32::default())
}

fn jt_args(func: &mut Function, block: BlockId, args: &[ValueId]) -> JumpTarget {
    let range = func.push_edge_args(args);
    JumpTarget::new(block, range)
}

#[test]
fn scev_bce_eliminates_rustc_mir_branch_bounds_check_without_bounds_check_opcode() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let ptr_ty = types.intern_thin_ptr(u64_ty, Mutability::Not);
    let unit_ty = types.intern_unit();

    let mut f = Function::new(
        "sum_mir_branch_bce",
        FunctionAbi::direct(2),
        u64_ty,
        types,
    );
    let base_ptr = f.add_param(ptr_ty, ValueFact::NonNull, 0);
    let len = f.add_param(u64_ty, ValueFact::Unknown, 1);
    let panic_cid = f.add_callee(CalleeDecl {
        symbol: "panic_bounds_check".into(),
        abi: FunctionAbi::fixed(vec![PassMode::Direct, PassMode::Direct], PassMode::Ignore),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });

    let bb_pre = f.new_block();
    let bb_hdr = f.new_block();
    let bb_chk = f.new_block();
    let bb_body = f.new_block();
    let bb_panic = f.new_block();
    let bb_exit = f.new_block();

    // Preheader: i = 0, acc = 0 -> hdr(0, 0)
    let c0_id = f.add_const(ConstData::Scalar(0));
    let c1_id = f.add_const(ConstData::Scalar(1));
    let zero = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let one = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    f.blocks[bb_pre.index()].term = Terminator::Goto(jt_args(&mut f, bb_hdr, &[zero, zero]));

    // Header: (i, acc); if i != len -> chk else exit
    // Using `Ne` (`0..len` iterator style) so GVN/PathBranch cannot fold `i < len` —
    // ONLY SCEV BCE proves `i < len` from `{0, +, 1}` + `i != len`!
    let iv = f.add_block_param(bb_hdr, u64_ty);
    let acc = f.add_block_param(bb_hdr, u64_ty);
    let hdr_cmp = f.emit_binop(bb_hdr, BinaryOp::Ne, iv, len, bool_ty);
    f.blocks[bb_hdr.index()].term = Terminator::branch(hdr_cmp, jt(bb_chk), jt(bb_exit));

    // MIR-style bounds check inside loop body: `if i < len { body } else { panic_bounds_check(i, len) }`
    let bce_cmp = f.emit_binop(bb_chk, BinaryOp::Lt, iv, len, bool_ty);
    f.blocks[bb_chk.index()].term = Terminator::branch(bce_cmp, jt(bb_body), jt(bb_panic));

    // Body: load base[i], acc += elem, i += 1 -> hdr(next_i, next_acc)
    let elem_ptr = f.append_inst(
        bb_body,
        InstRec::index_addr(AliasDomain::SHARED_UNKNOWN, base_ptr, iv, 8),
        ptr_ty,
        ValueFact::NonNull,
    );
    let val = f.emit_load(bb_body, AliasDomain::SHARED_UNKNOWN, elem_ptr, 0, u64_ty);
    let next_acc = f.emit_binop(bb_body, BinaryOp::Add, acc, val, u64_ty);
    let next_i = f.emit_binop(bb_body, BinaryOp::Add, iv, one, u64_ty);
    f.blocks[bb_body.index()].term = Terminator::Goto(jt_args(&mut f, bb_hdr, &[next_i, next_acc]));

    // Panic block
    let (ps, pl) = f.push_extra(&[iv.0, len.0]);
    f.emit(
        bb_panic,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, panic_cid.0, ps, pl),
        unit_ty,
    );
    f.blocks[bb_panic.index()].term = Terminator::Unreachable;

    // Exit
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(acc));

    let (opt, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    assert!(
        stats.loops.bounds_checks_eliminated >= 1,
        "SCEV BCE must fold real rustc MIR Branch bounds check even with zero Opcode::BoundsCheck (stats={:?})",
        stats.loops
    );
    let has_live_panic = opt.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::Call)
    });
    assert!(
        !has_live_panic,
        "panic_bounds_check call must become dead once Branch bounds check is eliminated"
    );
}

#[test]
fn scev_branch_bce_refuses_wrapping_sub_underflow_on_unknown_len() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let unit_ty = types.intern_unit();

    let mut f = Function::new(
        "wrapping_sub_must_not_fold",
        FunctionAbi::direct(1),
        u64_ty,
        types,
    );
    let len = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let panic_cid = f.add_callee(CalleeDecl {
        symbol: "panic_bounds_check".into(),
        abi: FunctionAbi::fixed(vec![PassMode::Direct], PassMode::Ignore),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });

    let bb_pre = f.new_block();
    let bb_hdr = f.new_block();
    let bb_chk = f.new_block();
    let bb_body = f.new_block();
    let bb_panic = f.new_block();
    let bb_exit = f.new_block();

    let c0_id = f.add_const(ConstData::Scalar(0));
    let c1_id = f.add_const(ConstData::Scalar(1));
    let zero = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let one = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    // Wrapping `len - 1` when `len == 0` underflows to `u64::MAX`!
    let limit = f.emit_binop(bb_pre, BinaryOp::Sub, len, one, u64_ty);
    f.blocks[bb_pre.index()].term = Terminator::Goto(jt_args(&mut f, bb_hdr, &[zero]));

    let iv = f.add_block_param(bb_hdr, u64_ty);
    let hdr_cmp = f.emit_binop(bb_hdr, BinaryOp::Lt, iv, limit, bool_ty);
    f.blocks[bb_hdr.index()].term = Terminator::branch(hdr_cmp, jt(bb_chk), jt(bb_exit));

    // Check `iv + 1 < len` — UNSOUND to eliminate if `len == 0`!
    let idx = f.emit_binop(bb_chk, BinaryOp::Add, iv, one, u64_ty);
    let bce_cmp = f.emit_binop(bb_chk, BinaryOp::Lt, idx, len, bool_ty);
    f.blocks[bb_chk.index()].term = Terminator::branch(bce_cmp, jt(bb_body), jt(bb_panic));

    f.blocks[bb_body.index()].term = Terminator::Goto(jt_args(&mut f, bb_hdr, &[idx]));
    let (ps, pl) = f.push_extra(&[idx.0]);
    f.emit(
        bb_panic,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, panic_cid.0, ps, pl),
        unit_ty,
    );
    f.blocks[bb_panic.index()].term = Terminator::Unreachable;
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(iv));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let has_live_panic = opt.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::Call)
    });
    assert!(
        has_live_panic,
        "wrapping Sub(len, 1) with unknown len can underflow; panic check MUST NOT be eliminated"
    );
}

#[test]
fn typed_switch_guard_eliminates_redundant_cmp_ja_on_bounded_table_and_bitset() {
    let build_switch_fn = |name: &str, max_fact: u64, is_bitset: bool| {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let mut f = Function::new(
            name,
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        let p = f.add_param(
            u64_ty,
            ValueFact::UnsignedRange {
                min: 0,
                max: max_fact,
            },
            0,
        );
        let entry = f.new_block();
        let def_bb = f.new_block();
        let v99 = f.emit_scalar(def_bb, 99, u64_ty);
        f.blocks[def_bb.index()].term = Terminator::Return(Some(v99));

        if is_bitset {
            let hit_bb = f.new_block();
            let v1 = f.emit_scalar(hit_bb, 1, u64_ty);
            f.blocks[hit_bb.index()].term = Terminator::Return(Some(v1));
            f.blocks[entry.index()].term = Terminator::Switch {
                discriminant: p,
                cases: vec![(0, jt(hit_bb)), (2, jt(hit_bb)), (5, jt(hit_bb))],
                otherwise: jt(def_bb),
            };
        } else {
            // 5 distinct targets (0..=4) -> JumpTable
            let mut cases = Vec::new();
            for k in 0..5u64 {
                let bb = f.new_block();
                let cid = f.add_const(ConstData::Scalar(u128::from((k + 1) * 10)));
                let cv = f.append_inst(
                    bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    u64_ty,
                    ValueFact::Const((k + 1) * 10),
                );
                f.blocks[bb.index()].term = Terminator::Return(Some(cv));
                cases.push((k, jt(bb)));
            }
            f.blocks[entry.index()].term = Terminator::Switch {
                discriminant: p,
                cases,
                otherwise: jt(def_bb),
            };
        }
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        LirFunction::try_seal(f).unwrap()
    };

    // 1. JumpTable with UnsignedRange [0, 4]: must omit `Jcc(A)` guard and eval exact results.
    let lir_tbl = build_switch_fn("bounded_table", 4, false);
    let lowered_tbl = lower_to_x86_64(&lir_tbl);
    let has_ja_tbl = lowered_tbl.mfunc.blocks[0]
        .insts
        .iter()
        .any(|i| matches!(i, MInst::Jcc { cc: CondCode::A, .. }));
    assert!(
        !has_ja_tbl,
        "JumpTable with UnsignedRange [0, 4] must omit redundant Ja bounds guard"
    );
    for k in 0..5u64 {
        assert_eq!(eval_machine(&lowered_tbl.mfunc, &[k]).unwrap().0, (k + 1) * 10);
    }

    // 2. Bitset (`Bt`) with UnsignedRange [0, 15]: must omit `Jcc(A)` guard and eval exact results.
    let lir_bt = build_switch_fn("bounded_bitset", 15, true);
    let lowered_bt = lower_to_x86_64(&lir_bt);
    let has_ja_bt = lowered_bt.mfunc.blocks[0]
        .insts
        .iter()
        .any(|i| matches!(i, MInst::Jcc { cc: CondCode::A, .. }));
    assert!(
        !has_ja_bt,
        "Bitset switch with UnsignedRange [0, 15] must omit redundant Ja bounds guard"
    );
    for k in 0..=15u64 {
        let expected = if matches!(k, 0 | 2 | 5) { 1 } else { 99 };
        assert_eq!(eval_machine(&lowered_bt.mfunc, &[k]).unwrap().0, expected);
    }

    // 3. Bitset with UnsignedRange [0, 64] (out of 64-bit Bt window!): MUST KEEP `Jcc(A)` guard!
    let lir_bt_oob = build_switch_fn("oob_bitset", 64, true);
    let lowered_bt_oob = lower_to_x86_64(&lir_bt_oob);
    let has_ja_oob = lowered_bt_oob.mfunc.blocks[0]
        .insts
        .iter()
        .any(|i| matches!(i, MInst::Jcc { cc: CondCode::A, .. }));
    assert!(
        has_ja_oob,
        "Bitset switch with UnsignedRange [0, 64] must keep Ja bounds guard (64 wraps mod 64 to bit 0!)"
    );
    assert_eq!(
        eval_machine(&lowered_bt_oob.mfunc, &[64]).unwrap().0,
        99,
        "input 64 must take otherwise (99), not alias bit 0 (1)"
    );
}

#[test]
fn callee_hints_noreturn_truncates_block_to_unreachable_and_marks_cold() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);

    let mut builder = BodyBuilder::new(
        "calls_noreturn",
        FunctionAbi::direct(1),
        types,
    );
    let ret_local = builder.add_local(LocalDecl {
        ty: u64_ty,
        mutability: Mutability::Mut,
        name: None,
    });
    let _arg0 = builder.add_local(LocalDecl {
        ty: u64_ty,
        mutability: Mutability::Not,
        name: None,
    });
    let call_ret = builder.add_local(LocalDecl {
        ty: unit_ty,
        mutability: Mutability::Mut,
        name: None,
    });
    builder.set_arg_count(1);
    builder.record_callee_hints(
        "my_diverging_abort".into(),
        CalleeHints {
            noreturn: true,
            cold: true,
            ..Default::default()
        },
    );

    let callee_const = builder.add_constant(Constant {
        ty: unit_ty,
        kind: ConstantKind::Function(Callee::Function {
            symbol: "my_diverging_abort".into(),
            abi: FunctionAbi::fixed(vec![], PassMode::Ignore),
        }),
    });
    let val42 = builder.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(42),
    });

    // Block 0: calls `my_diverging_abort` with a dummy normal continuation target bb1!
    builder.finish_block(
        BodyTerm::Call {
            callee: Operand::Constant(callee_const),
            args: vec![],
            destination: Place::local(call_ret),
            target: Some(kfrc_body::BlockId(1)),
            unwind: UnwindAction::Unreachable,
        },
        false,
    );
    // Block 1 (unreachable continuation): returns 42
    builder.push_statement(StatementKind::Assign(
        Place::local(ret_local),
        Rvalue::Use(Operand::Constant(val42)),
    ));
    builder.finish_block(BodyTerm::Return, false);

    let body = builder.finish();
    let func = build_function(&body).unwrap();
    assert_eq!(
        func.blocks[0].term,
        Terminator::Unreachable,
        "block calling noreturn callee must terminate with Terminator::Unreachable"
    );
    assert!(
        func.blocks[0].cold_path_hint,
        "block calling noreturn callee must be marked cold_path_hint"
    );
}

#[test]
fn lattice_assume_narrows_same_block_switch_arms() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let unit_ty = types.intern_unit();

    let mut f = Function::new(
        "assume_narrows_switch",
        FunctionAbi::direct(1),
        u64_ty,
        types,
    );
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let entry = f.new_block();
    let bb0 = f.new_block();
    let bb1 = f.new_block();
    let bb2 = f.new_block();
    let bb_def = f.new_block();

    let c2 = f.emit_scalar(entry, 2, u64_ty);
    let lt2 = f.emit_binop(entry, BinaryOp::Lt, x, c2, bool_ty);
    f.emit(entry, InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, lt2.0, 0), unit_ty);
    f.blocks[entry.index()].term = Terminator::Switch {
        discriminant: x,
        cases: vec![(0, jt(bb0)), (1, jt(bb1)), (2, jt(bb2))],
        otherwise: jt(bb_def),
    };

    for (bb, val) in [(bb0, 10u128), (bb1, 20), (bb2, 30), (bb_def, 99)] {
        let cid = f.add_const(ConstData::Scalar(val));
        let cv = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u64_ty,
            ValueFact::Const(val as u64),
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(cv));
    }

    let res = kfrc_cfg_opt::lattice::solve_combined_lattice(&mut f);
    assert!(res.reachable_blocks[bb0.index()]);
    assert!(res.reachable_blocks[bb1.index()]);
    assert!(
        !res.reachable_blocks[bb2.index()],
        "Assume(x < 2) must prove switch arm 2 unreachable in the same block"
    );
    assert!(
        !res.reachable_blocks[bb_def.index()],
        "Assume(x < 2) must prove switch otherwise arm unreachable in the same block"
    );
}
