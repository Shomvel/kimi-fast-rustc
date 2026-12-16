//! Wave 11 tests: interprocedural `return_fact` propagation (`ipa_return_fact`),
//! constant/single-variant return inline credit (`const_return_inline_credit`),
//! and `fsched` constant sinking to nearest dominating loop preheader (`fsched_sink_to_preheader`).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, Function, InstRec, JumpTarget, Opcode,
    Terminator, ValueFact,
};
use kfrc_cfg_ir::summary::{FunctionSummary, compute_module_fnattrs};
use kfrc_cfg_opt::fsched::run_fsched;

fn make_result_types() -> (RecordedTypes, kfrc_body::TyId, kfrc_body::TyId, kfrc_body::TyId) {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let res_ty = types.intern_adt("Result<(), u64>", 8, 8);
    types.record_semantic_enum(res_ty, vec![0, 1]);
    types.record_result_err(res_ty, 1);
    (types, u64_ty, bool_ty, res_ty)
}

#[test]
fn wave11_ipa_return_fact_propagates_across_tail_wrappers_and_guards_mixed_returns() {
    let (types, u64_ty, bool_ty, res_ty) = make_result_types();
    let abi = FunctionAbi::direct(1);

    // 1. `inner_ok(x)`: unconditionally returns `MakeVariant(0)` (`Ok`).
    let mut inner = Function::new("inner_ok", abi.clone(), res_ty, types.clone());
    let b0 = inner.new_block();
    let _x = inner.add_param(u64_ty, ValueFact::Unknown, 0);
    let ok = inner.emit(b0, InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 0, 0, 0), res_ty);
    inner.set_term(b0, Terminator::Return(Some(ok)));

    // 2. `mid_wrap(x)`: tail-calls `inner_ok(x)` and returns its result directly.
    let mut mid = Function::new("mid_wrap", abi.clone(), res_ty, types.clone());
    let mb0 = mid.new_block();
    let mx = mid.add_param(u64_ty, ValueFact::Unknown, 0);
    let cid = mid.add_callee(CalleeDecl {
        symbol: "inner_ok".to_owned(),
        abi: abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (es, el) = mid.push_extra(&[mx.0]);
    let call_v = mid.emit(mb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, es, el), res_ty);
    mid.set_term(mb0, Terminator::Return(Some(call_v)));

    // 3. `mixed_fn(x)`: returns `inner_ok(x)` on one arm and `MakeVariant(1)` (`Err`) on the other.
    let mut mixed = Function::new("mixed_fn", abi.clone(), res_ty, types);
    let xb0 = mixed.new_block();
    let xb_ok = mixed.new_block();
    let xb_err = mixed.new_block();
    let xx = mixed.add_param(u64_ty, ValueFact::Unknown, 0);
    let v0 = mixed.emit_scalar(xb0, 0, u64_ty);
    let cmp = mixed.emit_binop(xb0, BinaryOp::Eq, xx, v0, bool_ty);
    mixed.set_term(xb0, Terminator::branch(cmp, JumpTarget::empty(xb_ok), JumpTarget::empty(xb_err)));
    let xcid = mixed.add_callee(CalleeDecl {
        symbol: "inner_ok".to_owned(),
        abi: abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (xes, xel) = mixed.push_extra(&[xx.0]);
    let xcall =
        mixed.emit(xb_ok, InstRec::new(Opcode::Call, AliasDomain::NONE, xcid.0, xes, xel), res_ty);
    mixed.set_term(xb_ok, Terminator::Return(Some(xcall)));
    let err_v =
        mixed.emit(xb_err, InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, 0, 0), res_ty);
    mixed.set_term(xb_err, Terminator::Return(Some(err_v)));

    let mut irs = HashMap::default();
    let mut sums = HashMap::default();
    for f in [inner, mid, mixed] {
        let sym = f.symbol.clone();
        sums.insert(sym.clone(), FunctionSummary::compute(&f));
        irs.insert(sym, f);
    }
    assert_eq!(sums["inner_ok"].return_fact, ValueFact::KnownVariant(0));
    assert_eq!(sums["mid_wrap"].return_fact, ValueFact::Unknown);

    compute_module_fnattrs(&irs, &mut sums);
    assert_eq!(
        sums["mid_wrap"].return_fact,
        ValueFact::KnownVariant(0),
        "ipa_return_fact must propagate KnownVariant(0) through tail wrapper"
    );
    assert_eq!(
        sums["mixed_fn"].return_fact,
        ValueFact::Unknown,
        "mixed Ok/Err return function must remain Unknown"
    );
}

#[test]
fn wave11_fsched_sinks_large_swar_const_to_loop_preheader_after_early_exit() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let abi = FunctionAbi::direct(1);

    let mut f = Function::new("swar_early_exit", abi, u64_ty, types);
    let bb0 = f.new_block(); // entry (depth 0): defines SWAR const, checks early exit
    let bb_early = f.new_block(); // early exit (depth 0)
    let bb_pre = f.new_block(); // loop preheader (depth 0)
    let bb_loop = f.new_block(); // hot loop (depth 1): uses SWAR const
    let bb_done = f.new_block(); // loop exit (depth 0)
    f.blocks[bb_loop.index()].loop_depth = 1;
    f.has_loops = true;
    f.single_natural_loop = true;

    let n = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let swar_v = f.emit_scalar(bb0, 0x0101_0101_0101_0101, u64_ty);
    let v8 = f.emit_scalar(bb0, 8, u64_ty);
    let short = f.emit_binop(bb0, BinaryOp::Lt, n, v8, bool_ty);
    f.set_term(
        bb0,
        Terminator::branch(short, JumpTarget::empty(bb_early), JumpTarget::empty(bb_pre)),
    );

    f.set_term(bb_early, Terminator::Return(Some(n)));

    let pre_args = f.push_edge_args(&[n]);
    f.set_term(bb_pre, Terminator::Goto(JumpTarget::new(bb_loop, pre_args)));

    let acc = f.add_block_param(bb_loop, u64_ty);
    let xored = f.emit_binop(bb_loop, BinaryOp::BitXor, acc, swar_v, u64_ty);
    let v1 = f.emit_scalar(bb_loop, 1, u64_ty);
    let next = f.emit_binop(bb_loop, BinaryOp::Sub, xored, v1, u64_ty);
    let v0 = f.emit_scalar(bb_loop, 0, u64_ty);
    let cont = f.emit_binop(bb_loop, BinaryOp::Ne, next, v0, bool_ty);
    let back_args = f.push_edge_args(&[next]);
    f.set_term(
        bb_loop,
        Terminator::branch(cont, JumpTarget::new(bb_loop, back_args), JumpTarget::empty(bb_done)),
    );

    f.set_term(bb_done, Terminator::Return(Some(xored)));

    let stats = run_fsched(&mut f);
    assert!(
        stats.constants_sunk >= 1,
        "expected SWAR constant to sink from entry into loop preheader"
    );
    assert!(
        !f.blocks[bb0.index()].insts.contains(&swar_v),
        "SWAR constant must no longer reside in entry block bb0 before early exit"
    );
    assert!(
        f.blocks[bb_pre.index()].insts.contains(&swar_v),
        "SWAR constant must be placed in dominating depth-0 loop preheader bb_pre"
    );
    assert!(
        !f.blocks[bb_loop.index()].insts.contains(&swar_v),
        "SWAR constant must never be sunk inside the depth-1 hot loop body"
    );
    let _ = BlockId(0);
}
