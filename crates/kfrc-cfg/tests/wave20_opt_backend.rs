//! Wave 20 regression & soundness tests:
//! - `inline_recursion_guard` (`FunctionSummary::{is_self_recursive, calls_drop_glue}` + policy caps)
//! - `fastpath_no_hot_call` & `fastpath_remat_field_addr`
//! - `promote_cold_call` & `promote_post_loop_escape` (cold-block flush/reload & local promotion across non-capturing calls + `Return` exits)
//! - `cfg_switchify` (cascaded equality branch chains -> `Terminator::Switch`)
//! - `x64_select_cmp_fuse` (`Select(Not(Cmp))`, 16B pair `Select(Cmp)`)
//! - `x64_mul_lea_3x` (`*12`, `*24`, `IndexAddr` stride 24 via fast `Lea` + SIB)
//! - `x64_cmp_mem_zero` (`Branch(Load(bool))` and `Cmp(0, Load(u8))` -> `CmpMI`)

mod common;
#[allow(unused_imports)]
use common::*;

use kfrc_body::fx_hash::HashMap as FxHashMap;
use kfrc_body::{Mutability, UnaryOp};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, JumpTarget, StackSlotDecl,
};
use kfrc_cfg_ir::summary::FunctionSummary;
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_opt::forward::{NoCallees, fused_forward_reduce};
use kfrc_cfg_opt::loops::optimize_loops_and_heap_with_callees;
use kfrc_cfg_opt::module_opt::try_split_fastpath;
use kfrc_cfg_opt::policy::inline::{InlineDecision, InlinePolicy, InlineSiteContext};
use kfrc_cfg_x64::codegen::encode::encode_x86_64;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::{AluOp, MInst};
use kfrc_cfg_x64::regalloc::allocate_registers;

fn direct_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
    FunctionAbi::fixed(
        vec![PassMode::Direct; n_args],
        if has_ret { PassMode::Direct } else { PassMode::Ignore },
    )
}

#[test]
fn wave20_inline_recursion_and_compound_drop_guard() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let unit_ty = types.intern_unit();

    // 1. Self-recursive callee `median3_rec`: calls itself directly.
    let mut rec_fn = Function::new("median3_rec", direct_abi(1, true), u64_ty, types.clone());
    let rx = rec_fn.add_param(u64_ty, ValueFact::Unknown, 8);
    let rbb = rec_fn.new_block();
    let rcid = rec_fn.add_callee(CalleeDecl {
        symbol: "median3_rec".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(1, true),
        atomic_kind: None,
    });
    let (es, el) = rec_fn.push_extra(&[rx.0]);
    let call_v = rec_fn.emit(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, rcid.0, es, el),
        u64_ty,
    );
    rec_fn.blocks[rbb.index()].term = Terminator::Return(Some(call_v));
    rec_fn.analyze_cfg_and_escapes();
    let rec_sum = FunctionSummary::compute(&rec_fn);
    assert!(rec_sum.is_self_recursive, "must detect direct self recursion");
    assert!(!rec_sum.calls_drop_glue);

    // Caller calling `median3_rec` inside a loop must reject inlining.
    let mut caller = Function::new("sort_caller", direct_abi(1, true), u64_ty, types.clone());
    let cx = caller.add_param(u64_ty, ValueFact::Unknown, 8);
    let cbb = caller.new_block();
    caller.blocks[cbb.index()].term = Terminator::Return(Some(cx));
    let cfg = kfrc_cfg_ir::PassEnv::get();
    let ctx = InlineSiteContext {
        caller: &caller,
        callee_sym: "median3_rec",
        callee_fn: &rec_fn,
        summary: &rec_sum,
        args: &[cx],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: true,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 40,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    let dec = InlinePolicy::evaluate(&ctx, &NoCallees, cfg);
    assert!(
        matches!(dec, InlineDecision::Reject(_)),
        "self-recursive callee must not inline into a loop, got {dec:?}"
    );

    // 2. Compound `drop_in_place` calling nested `drop_in_place` from another `drop_in_place`
    //    caller (`> 36` insts) -> `calls_drop_glue == true` and rejected.
    let mut comp_drop = Function::new(
        "core::ptr::drop_in_place::<Ast>",
        direct_abi(1, false),
        unit_ty,
        types.clone(),
    );
    let dp = comp_drop.add_param(u64_ty, ValueFact::Unknown, 8);
    let dbb = comp_drop.new_block();
    let dcid = comp_drop.add_callee(CalleeDecl {
        symbol: "core::ptr::drop_in_place::<Box<Ast>>".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(1, false),
        atomic_kind: None,
    });
    let mut acc = dp;
    let c1v = comp_drop.emit_scalar(dbb, 1, u64_ty);
    for _ in 0..40 {
        acc = comp_drop.emit_binop(dbb, BinaryOp::Add, acc, c1v, u64_ty);
    }
    let (des, del) = comp_drop.push_extra(&[acc.0]);
    comp_drop.emit(
        dbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, dcid.0, des, del),
        unit_ty,
    );
    comp_drop.blocks[dbb.index()].term = Terminator::Return(None);
    comp_drop.analyze_cfg_and_escapes();
    let comp_sum = FunctionSummary::compute(&comp_drop);
    assert!(comp_sum.calls_drop_glue);
    let mut drop_caller = Function::new(
        "core::ptr::drop_in_place::<Vec<Ast>>",
        direct_abi(1, false),
        unit_ty,
        types.clone(),
    );
    let dcx = drop_caller.add_param(u64_ty, ValueFact::Unknown, 8);
    let dcbb = drop_caller.new_block();
    drop_caller.blocks[dcbb.index()].term = Terminator::Return(None);
    let dctx = InlineSiteContext {
        caller: &drop_caller,
        callee_sym: "core::ptr::drop_in_place::<Ast>",
        callee_fn: &comp_drop,
        summary: &comp_sum,
        args: &[dcx],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 40,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    let ddec = InlinePolicy::evaluate(&dctx, &NoCallees, cfg);
    assert!(
        matches!(ddec, InlineDecision::Reject(_)),
        "compound recursive drop_in_place called from drop_in_place must be rejected, got {ddec:?}"
    );
}

#[test]
fn wave20_fastpath_skips_hot_call_and_remats_field_addr() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let ptr_ty = types.intern_thin_ptr(u64_ty, Mutability::Mut);

    // 1. Hot non-cold returning call (`Shlex::next -> parse_word` shape) must NOT be split!
    let mut hot_f = Function::new("shlex_next_like", direct_abi(1, true), u64_ty, types.clone());
    let px = hot_f.add_param(ptr_ty, ValueFact::NonNull, 8);
    let bb0 = hot_f.new_block();
    let bb_empty = hot_f.new_block();
    let bb_parse = hot_f.new_block();
    let len_v = hot_f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, px, 0, u64_ty);
    let c0v = hot_f.emit_scalar(bb0, 0, u64_ty);
    let is_empty = hot_f.emit_binop(bb0, BinaryOp::Eq, len_v, c0v, bool_ty);
    hot_f.blocks[bb0.index()].term =
        Terminator::branch(is_empty, JumpTarget::empty(bb_empty), JumpTarget::empty(bb_parse));
    hot_f.blocks[bb_empty.index()].term = Terminator::Return(Some(c0v));
    let pcid = hot_f.add_callee(CalleeDecl {
        symbol: "parse_word".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(1, true),
        atomic_kind: None,
    });
    let (es, el) = hot_f.push_extra(&[px.0]);
    let pv = hot_f.emit(
        bb_parse,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, pcid.0, es, el),
        u64_ty,
    );
    hot_f.blocks[bb_parse.index()].term = Terminator::Return(Some(pv));
    hot_f.analyze_cfg_and_escapes();
    assert!(
        try_split_fastpath(&mut hot_f).is_none(),
        "must NOT outline non-cold returning hot call into .slow!"
    );

    // 2. Cold slow path using `FieldAddr(base, 8)` + `FieldAddr(base, 16)`: rematerialize both
    //    inside `.slow` so `.slow` takes only 1 pointer param (`base`) instead of 3!
    let mut cold_f = Function::new("cold_field_remat", direct_abi(1, true), u64_ty, types.clone());
    let base = cold_f.add_param(ptr_ty, ValueFact::NonNull, 8);
    let cbb0 = cold_f.new_block();
    let cbb_fast = cold_f.new_block();
    let cbb_slow = cold_f.new_block();
    let f1 = cold_f.append_inst(
        cbb0,
        InstRec::field_addr(AliasDomain::SHARED_UNKNOWN, base, 8),
        ptr_ty,
        ValueFact::NonNull,
    );
    let f2 = cold_f.append_inst(
        cbb0,
        InstRec::field_addr(AliasDomain::SHARED_UNKNOWN, base, 16),
        ptr_ty,
        ValueFact::NonNull,
    );
    let v0 = cold_f.emit_load(cbb0, AliasDomain::SHARED_UNKNOWN, base, 0, u64_ty);
    let k0v = cold_f.emit_scalar(cbb0, 0, u64_ty);
    let cond = cold_f.emit_binop(cbb0, BinaryOp::Eq, v0, k0v, bool_ty);
    cold_f.blocks[cbb0.index()].term =
        Terminator::branch(cond, JumpTarget::empty(cbb_fast), JumpTarget::empty(cbb_slow));
    cold_f.blocks[cbb_fast.index()].term = Terminator::Return(Some(v0));
    let scid = cold_f.add_callee(CalleeDecl {
        symbol: "slow_sink".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(2, true),
        atomic_kind: None,
    });
    let (ses, sel) = cold_f.push_extra(&[f1.0, f2.0]);
    let sr = cold_f.emit(
        cbb_slow,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, scid.0, ses, sel),
        u64_ty,
    );
    cold_f.blocks[cbb_slow.index()].term = Terminator::Return(Some(sr));
    cold_f.blocks[cbb_slow.index()].cold_path_hint = true;
    cold_f.analyze_cfg_and_escapes();
    verify_function(&cold_f).unwrap();

    let slow = try_split_fastpath(&mut cold_f).expect("cold slowpath must split");
    verify_function(&cold_f).unwrap();
    verify_function(&slow).unwrap();
    assert_eq!(
        slow.param_values.len(),
        1,
        "shared FieldAddr base must be passed once and FieldAddrs rematerialized inside .slow!"
    );
}

#[test]
fn wave20_promote_cold_call_flushes_and_reloads_accurately() {
    // Models a Vec::push-style loop:
    //   slot `buf = { len: u64 (off 0), cap: u64 (off 8) }`
    //   loop 0..n:
    //     if buf.len == buf.cap { cold: grow_one(&mut buf); }  // doubles cap, adds 1000 to len
    //     merge: buf.len = buf.len + 1
    //   return buf.len + buf.cap
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let unit_ty = types.intern_unit();
    let buf_ty = types.intern_adt("Buf", 16, 8);
    let ref_buf_ty = types.intern_thin_ref(buf_ty, Mutability::Mut);

    // Helper `grow_one(&mut buf)`: cap += 4, len += 100
    let mut grow = Function::new("grow_one", direct_abi(1, false), unit_ty, types.clone());
    let gp = grow.add_param(ref_buf_ty, ValueFact::NonNull, 8);
    let gbb = grow.new_block();
    let gl = grow.emit_load(gbb, AliasDomain::SHARED_UNKNOWN, gp, 0, u64_ty);
    let gc = grow.emit_load(gbb, AliasDomain::SHARED_UNKNOWN, gp, 8, u64_ty);
    let k100v = grow.emit_scalar(gbb, 100, u64_ty);
    let k4v = grow.emit_scalar(gbb, 4, u64_ty);
    let gl2 = grow.emit_binop(gbb, BinaryOp::Add, gl, k100v, u64_ty);
    let gc2 = grow.emit_binop(gbb, BinaryOp::Add, gc, k4v, u64_ty);
    grow.emit_store(gbb, AliasDomain::SHARED_UNKNOWN, gp, 0, gl2, unit_ty);
    grow.emit_store(gbb, AliasDomain::SHARED_UNKNOWN, gp, 8, gc2, unit_ty);
    grow.blocks[gbb.index()].term = Terminator::Return(None);
    grow.analyze_cfg_and_escapes();

    let mut f = Function::new("vec_push_loop", direct_abi(1, true), u64_ty, types);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let slot = f.add_slot(StackSlotDecl {
        ty: buf_ty,
        size: 16,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let pre = f.new_block();
    let hdr = f.new_block();
    let check_cap = f.new_block();
    let cold_grow = f.new_block();
    let merge = f.new_block();
    let exit = f.new_block();

    let sp = f.emit_slot_addr(pre, slot, AliasDomain::local(0), ref_buf_ty);
    let c0v = f.emit_scalar(pre, 0, u64_ty);
    let c2v = f.emit_scalar(pre, 2, u64_ty);
    let c1v = f.emit_scalar(pre, 1, u64_ty);
    f.emit_store(pre, AliasDomain::local(0), sp, 0, c0v, unit_ty);
    f.emit_store(pre, AliasDomain::local(0), sp, 8, c2v, unit_ty);
    let pre_args = f.push_edge_args(&[c0v]);
    f.blocks[pre.index()].term = Terminator::Goto(JumpTarget::new(hdr, pre_args));

    let i_bp = f.add_block_param(hdr, u64_ty);
    let cond_loop = f.emit_binop(hdr, BinaryOp::Lt, i_bp, n, bool_ty);
    f.blocks[hdr.index()].term =
        Terminator::branch(cond_loop, JumpTarget::empty(check_cap), JumpTarget::empty(exit));

    let len_v = f.emit_load(check_cap, AliasDomain::local(0), sp, 0, u64_ty);
    let cap_v = f.emit_load(check_cap, AliasDomain::local(0), sp, 8, u64_ty);
    let need_grow = f.emit_binop(check_cap, BinaryOp::Eq, len_v, cap_v, bool_ty);
    f.blocks[check_cap.index()].term =
        Terminator::branch(need_grow, JumpTarget::empty(cold_grow), JumpTarget::empty(merge));

    let gcid = f.add_callee(CalleeDecl {
        symbol: "grow_one".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(1, false),
        atomic_kind: None,
    });
    let (ges, gel) = f.push_extra(&[sp.0]);
    f.emit(cold_grow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, gcid.0, ges, gel), unit_ty);
    f.blocks[cold_grow.index()].term = Terminator::Goto(JumpTarget::empty(merge));
    f.blocks[cold_grow.index()].cold_path_hint = true;

    let m_len = f.emit_load(merge, AliasDomain::local(0), sp, 0, u64_ty);
    let m_len2 = f.emit_binop(merge, BinaryOp::Add, m_len, c1v, u64_ty);
    f.emit_store(merge, AliasDomain::local(0), sp, 0, m_len2, unit_ty);
    let i_next = f.emit_binop(merge, BinaryOp::Add, i_bp, c1v, u64_ty);
    let back_args = f.push_edge_args(&[i_next]);
    f.blocks[merge.index()].term = Terminator::Goto(JumpTarget::new(hdr, back_args));

    let ex_len = f.emit_load(exit, AliasDomain::local(0), sp, 0, u64_ty);
    let ex_cap = f.emit_load(exit, AliasDomain::local(0), sp, 8, u64_ty);
    let res = f.emit_binop(exit, BinaryOp::Add, ex_len, ex_cap, u64_ty);
    f.blocks[exit.index()].term = Terminator::Return(Some(res));

    f.analyze_cfg_and_escapes();
    verify_function(&f).unwrap();

    let orig = f.clone();
    let stats = optimize_loops_and_heap_with_callees(&mut f, &NoCallees);
    verify_function(&f).unwrap();
    assert!(
        stats.scalars_promoted >= 2,
        "must promote buf.len and buf.cap across cold grow_one call! stats={stats:?}"
    );
    // Hot blocks `check_cap` and `merge` must have ZERO live Loads/Stores to local(0)!
    for &hb in &[check_cap, merge] {
        let hot_mem = f.blocks[hb.index()].insts.iter().any(|&v| {
            let r = f.inst(v);
            !r.is_dead() && matches!(r.op, Opcode::Load | Opcode::Store) && r.alias == AliasDomain::local(0)
        });
        assert!(!hot_mem, "hot block {hb:?} still has stack Load/Store after promote_cold_call!");
    }

    let mut callees_map = FxHashMap::default();
    callees_map.insert("grow_one".to_string(), &grow);
    for n_val in [0u64, 1, 2, 3, 5, 10] {
        let r_orig = eval_function(&orig, &[EvalValue::Scalar(n_val)], &callees_map).unwrap();
        let r_opt = eval_function(&f, &[EvalValue::Scalar(n_val)], &callees_map).unwrap();
        assert_eq!(
            r_orig.value, r_opt.value,
            "promote_cold_call semantic mismatch for n={n_val}"
        );
    }
}

#[test]
fn wave20_cfg_switchify_merges_cascaded_eq_branches() {
    let mut types = RecordedTypes::new();
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let bool_ty = types.intern_bool();

    // Cascade: if x == 10 { 1 } else if x == 12 { 2 } else if x == 13 { 3 } else if x == 15 { 4 } else { 0 }
    let mut f = Function::new("switchify_test", direct_abi(1, true), u32_ty, types);
    let x = f.add_param(u32_ty, ValueFact::Unknown, 4);
    let keys = [10u64, 12, 13, 15];
    let rets = [1u64, 2, 3, 4];
    let checks: Vec<_> = (0..keys.len()).map(|_| f.new_block()).collect();
    let arms: Vec<_> = (0..keys.len()).map(|_| f.new_block()).collect();
    let def_bb = f.new_block();

    for i in 0..keys.len() {
        let ck = f.add_const(ConstData::Scalar(keys[i] as u128));
        let kv = f.append_inst(
            checks[i],
            InstRec::new(Opcode::Const, AliasDomain::NONE, ck.0, 0, 0),
            u32_ty,
            ValueFact::Const(keys[i]),
        );
        let cmp = f.emit_binop(checks[i], BinaryOp::Eq, x, kv, bool_ty);
        let next_bb = if i + 1 < keys.len() {
            checks[i + 1]
        } else {
            def_bb
        };
        f.blocks[checks[i].index()].term =
            Terminator::branch(cmp, JumpTarget::empty(arms[i]), JumpTarget::empty(next_bb));
        let rv_c = f.add_const(ConstData::Scalar(rets[i] as u128));
        let rv = f.append_inst(
            arms[i],
            InstRec::new(Opcode::Const, AliasDomain::NONE, rv_c.0, 0, 0),
            u32_ty,
            ValueFact::Const(rets[i]),
        );
        f.blocks[arms[i].index()].term = Terminator::Return(Some(rv));
    }
    let c0v = f.emit_scalar(def_bb, 0, u32_ty);
    f.blocks[def_bb.index()].term = Terminator::Return(Some(c0v));
    f.analyze_cfg_and_escapes();
    verify_function(&f).unwrap();

    let orig = f.clone();
    let (opt, _) = fused_forward_reduce(f, None, &NoCallees, false);
    verify_function(&opt).unwrap();
    let has_switch = opt.blocks.iter().any(|b| {
        matches!(
            &b.term,
            Terminator::Switch { cases, .. } if cases.len() == 4
        )
    });
    assert!(has_switch, "cascaded 4-way equality chain must merge into a Switch!");

    let empty = FxHashMap::default();
    for v in [0u64, 9, 10, 11, 12, 13, 14, 15, 16, 100] {
        let r1 = eval_function(&orig, &[EvalValue::Scalar(v)], &empty).unwrap();
        let r2 = eval_function(&opt, &[EvalValue::Scalar(v)], &empty).unwrap();
        assert_eq!(r1.value, r2.value, "switchify mismatch for x={v}");
    }
}

#[test]
fn wave20_x64_select_cmp_not_and_mul_lea_3x_and_cmp_mem_zero() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let bool_ty = types.intern_bool();
    let ptr_bool_ty = types.intern_thin_ptr(bool_ty, Mutability::Not);

    // 1. `Select(Not(Lt(a, b)), t, e)` -> `CmpRR + CMov`, zero `SetCc`!
    let mut f_sel = Function::new("select_not_cmp", direct_abi(4, true), u64_ty, types.clone());
    let a = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let b = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let t = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let e = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f_sel.new_block();
    let cmp = f_sel.emit_binop(bb0, BinaryOp::Lt, a, b, bool_ty);
    let not_c = f_sel.emit(bb0, InstRec::unary(UnaryOp::Not, cmp), bool_ty);
    let sel =
        f_sel.emit(bb0, InstRec::select(not_c, t, e), u64_ty);
    f_sel.blocks[bb0.index()].term = Terminator::Return(Some(sel));
    f_sel.analyze_cfg_and_escapes();
    f_sel.recompute_uses();
    let lir_sel = LirFunction::try_seal(f_sel).unwrap();
    let mut mf_sel = select_instructions(&lir_sel);
    let has_setcc = mf_sel
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i, MInst::SetCc { .. }));
    assert!(!has_setcc, "Select(Not(Cmp)) must fuse without SetCc!");
    allocate_registers(&mut mf_sel);
    assert!(!encode_x86_64(&mf_sel).bytes.is_empty());
    assert_eq!(eval_machine(&mf_sel, &[3, 5, 111, 222]).unwrap().0, 222);
    assert_eq!(eval_machine(&mf_sel, &[5, 3, 111, 222]).unwrap().0, 111);
    assert_eq!(eval_machine(&mf_sel, &[5, 5, 111, 222]).unwrap().0, 111);

    // 2. `x * 24` and `IndexAddr(base, x, 24)` -> `Lea` (zero `Imul`)!
    let mut f_mul = Function::new("mul_lea_24", direct_abi(2, true), u64_ty, types.clone());
    let base = f_mul.add_param(u64_ty, ValueFact::Unknown, 8);
    let idx = f_mul.add_param(u64_ty, ValueFact::Unknown, 8);
    let mbb = f_mul.new_block();
    let k24v = f_mul.emit_scalar(mbb, 24, u64_ty);
    let m1 = f_mul.emit_binop(mbb, BinaryOp::Mul, idx, k24v, u64_ty);
    let ia = f_mul.emit(mbb, InstRec::index_addr(AliasDomain::SHARED_UNKNOWN, base, idx, 24), u64_ty);
    let sum = f_mul.emit_binop(mbb, BinaryOp::Add, m1, ia, u64_ty);
    f_mul.blocks[mbb.index()].term = Terminator::Return(Some(sum));
    f_mul.analyze_cfg_and_escapes();
    f_mul.recompute_uses();
    let lir_mul = LirFunction::try_seal(f_mul).unwrap();
    let mut mf_mul = select_instructions(&lir_mul);
    let has_imul = mf_mul.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i,
            MInst::AluRI {
                op: AluOp::Imul,
                ..
            }
        )
    });
    assert!(!has_imul, "x * 24 and IndexAddr(stride=24) must lower via Lea without Imul!");
    allocate_registers(&mut mf_mul);
    assert!(!encode_x86_64(&mf_mul).bytes.is_empty());
    for (bv, iv) in [(0u64, 0u64), (1000, 7), (4096, 123)] {
        assert_eq!(
            eval_machine(&mf_mul, &[bv, iv]).unwrap().0,
            bv + iv * 48,
            "mul_lea_24 mismatch for ({bv}, {iv})"
        );
    }

    // 3. `Branch(Load(bool))` -> `CmpMI { bytes: 1, imm: 0 }` with zero separate `Load`!
    let mut f_cmp = Function::new("branch_load_bool", direct_abi(1, true), u64_ty, types);
    let p = f_cmp.add_param(ptr_bool_ty, ValueFact::NonNull, 8);
    let b0 = f_cmp.new_block();
    let bt = f_cmp.new_block();
    let be = f_cmp.new_block();
    let flag = f_cmp.emit_load(b0, AliasDomain::SHARED_UNKNOWN, p, 0, bool_ty);
    f_cmp.blocks[b0.index()].term =
        Terminator::branch(flag, JumpTarget::empty(bt), JumpTarget::empty(be));
    let c10v = f_cmp.emit_scalar(bt, 10, u64_ty);
    f_cmp.blocks[bt.index()].term = Terminator::Return(Some(c10v));
    let c20v = f_cmp.emit_scalar(be, 20, u64_ty);
    f_cmp.blocks[be.index()].term = Terminator::Return(Some(c20v));
    // A loop polling one byte may compare it directly. An ordered load
    // or a write between the read and the branch must keep the snapshot.
    for (pinned, overwrite) in [(false, false), (true, false), (false, true)] {
        let mut g = f_cmp.clone();
        g.set_term(bt, Terminator::Goto(JumpTarget::empty(b0)));
        if pinned {
            g.inst_mut(flag).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        }
        if overwrite {
            let no = g.emit_scalar(b0, 0, bool_ty);
            g.emit_store(b0, AliasDomain::SHARED_UNKNOWN, p, 0, no, bool_ty);
        }
        g.analyze_cfg_and_uses();
        assert!(g.blocks[b0.index()].loop_depth > 0);
        let mf = select_instructions(&LirFunction::try_seal(g).unwrap());
        let code = &mf.blocks[0].insts;
        assert_eq!(
            code.iter().any(|i| matches!(i, MInst::CmpMI { imm: 0, bytes: 1, .. })),
            !pinned && !overwrite, "{code:?}"
        );
    }
    f_cmp.analyze_cfg_and_escapes();
    f_cmp.recompute_uses();
    let lir_cmp = LirFunction::try_seal(f_cmp).unwrap();
    let mut mf_cmp = select_instructions(&lir_cmp);
    let has_cmpmi_1 = mf_cmp
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i, MInst::CmpMI { imm: 0, bytes: 1, .. }));
    let has_load = mf_cmp
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i, MInst::Load { .. } | MInst::LoadSx { .. }));
    assert!(has_cmpmi_1, "Branch(Load(bool)) must emit CmpMI(0, bytes=1)!");
    assert!(!has_load, "Branch(Load(bool)) must fold Load into CmpMI!");
    allocate_registers(&mut mf_cmp);
    assert!(!encode_x86_64(&mf_cmp).bytes.is_empty());
}
