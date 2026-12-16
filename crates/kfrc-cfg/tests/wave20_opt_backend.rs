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
    CalleeDecl, CallingConv, JumpTarget, RangeU32, StackSlotDecl, encode_unop,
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
    FunctionAbi {
        args: vec![PassMode::Direct; n_args],
        ret: if has_ret {
            PassMode::Direct
        } else {
            PassMode::Ignore
        },
        c_variadic: false,
    }
}

#[test]
fn wave20_inline_recursion_and_compound_drop_guard() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));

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
    let call_v = rec_fn.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, rcid.0, es, el),
        u64_ty,
        ValueFact::Unknown,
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
    let c1 = comp_drop.add_const(ConstData::Scalar(1));
    let c1v = comp_drop.append_inst(
        dbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    for _ in 0..40 {
        acc = comp_drop.append_inst(
            dbb,
            InstRec::binop(BinaryOp::Add, false, acc.0, c1v.0),
            u64_ty,
            ValueFact::Unknown,
        );
    }
    let (des, del) = comp_drop.push_extra(&[acc.0]);
    comp_drop.append_inst(
        dbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, dcid.0, des, del),
        unit_ty,
        ValueFact::Unknown,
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
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 1. Hot non-cold returning call (`Shlex::next -> parse_word` shape) must NOT be split!
    let mut hot_f = Function::new("shlex_next_like", direct_abi(1, true), u64_ty, types.clone());
    let px = hot_f.add_param(ptr_ty, ValueFact::NonNull, 8);
    let bb0 = hot_f.new_block();
    let bb_empty = hot_f.new_block();
    let bb_parse = hot_f.new_block();
    let len_v = hot_f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, px.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0 = hot_f.add_const(ConstData::Scalar(0));
    let c0v = hot_f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let is_empty = hot_f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::Eq, false, len_v.0, c0v.0),
        bool_ty,
        ValueFact::Unknown,
    );
    hot_f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_empty,
        then_target: JumpTarget {
            block: bb_empty,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_parse,
            args: RangeU32::EMPTY,
        },
    };
    hot_f.blocks[bb_empty.index()].term = Terminator::Return(Some(c0v));
    let pcid = hot_f.add_callee(CalleeDecl {
        symbol: "parse_word".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(1, true),
        atomic_kind: None,
    });
    let (es, el) = hot_f.push_extra(&[px.0]);
    let pv = hot_f.append_inst(
        bb_parse,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, pcid.0, es, el),
        u64_ty,
        ValueFact::Unknown,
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
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 8, base.0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let f2 = cold_f.append_inst(
        cbb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 16, base.0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let v0 = cold_f.append_inst(
        cbb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, base.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let k0 = cold_f.add_const(ConstData::Scalar(0));
    let k0v = cold_f.append_inst(
        cbb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, k0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let cond = cold_f.append_inst(
        cbb0,
        InstRec::binop(BinaryOp::Eq, false, v0.0, k0v.0),
        bool_ty,
        ValueFact::Unknown,
    );
    cold_f.blocks[cbb0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: cbb_fast,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: cbb_slow,
            args: RangeU32::EMPTY,
        },
    };
    cold_f.blocks[cbb_fast.index()].term = Terminator::Return(Some(v0));
    let scid = cold_f.add_callee(CalleeDecl {
        symbol: "slow_sink".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(2, true),
        atomic_kind: None,
    });
    let (ses, sel) = cold_f.push_extra(&[f1.0, f2.0]);
    let sr = cold_f.append_inst(
        cbb_slow,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, scid.0, ses, sel),
        u64_ty,
        ValueFact::Unknown,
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
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let buf_ty = types.intern(
        TypeShape::Adt { name: "Buf".into() },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let ref_buf_ty = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Mut,
            pointee: buf_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // Helper `grow_one(&mut buf)`: cap += 4, len += 100
    let mut grow = Function::new("grow_one", direct_abi(1, false), unit_ty, types.clone());
    let gp = grow.add_param(ref_buf_ty, ValueFact::NonNull, 8);
    let gbb = grow.new_block();
    let gl = grow.append_inst(
        gbb,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, gp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let gc = grow.append_inst(
        gbb,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 8, gp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let k100 = grow.add_const(ConstData::Scalar(100));
    let k100v = grow.append_inst(
        gbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, k100.0, 0, 0),
        u64_ty,
        ValueFact::Const(100),
    );
    let k4 = grow.add_const(ConstData::Scalar(4));
    let k4v = grow.append_inst(
        gbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, k4.0, 0, 0),
        u64_ty,
        ValueFact::Const(4),
    );
    let gl2 = grow.append_inst(
        gbb,
        InstRec::binop(BinaryOp::Add, false, gl.0, k100v.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let gc2 = grow.append_inst(
        gbb,
        InstRec::binop(BinaryOp::Add, false, gc.0, k4v.0),
        u64_ty,
        ValueFact::Unknown,
    );
    grow.append_inst(
        gbb,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, gp.0, gl2.0),
        unit_ty,
        ValueFact::Unknown,
    );
    grow.append_inst(
        gbb,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 8, gp.0, gc2.0),
        unit_ty,
        ValueFact::Unknown,
    );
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

    let sp = f.append_inst(
        pre,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
        ref_buf_ty,
        ValueFact::NonNull,
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let c0v = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c2 = f.add_const(ConstData::Scalar(2));
    let c2v = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c2.0, 0, 0),
        u64_ty,
        ValueFact::Const(2),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let c1v = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    f.append_inst(
        pre,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, c0v.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        pre,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 8, sp.0, c2v.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let pre_args = f.push_edge_args(&[c0v]);
    f.blocks[pre.index()].term = Terminator::Goto(JumpTarget {
        block: hdr,
        args: pre_args,
    });

    let i_bp = f.add_block_param(hdr, u64_ty);
    let cond_loop = f.append_inst(
        hdr,
        InstRec::binop(BinaryOp::Lt, false, i_bp.0, n.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[hdr.index()].term = Terminator::Branch {
        cond: cond_loop,
        then_target: JumpTarget {
            block: check_cap,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: exit,
            args: RangeU32::EMPTY,
        },
    };

    let len_v = f.append_inst(
        check_cap,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cap_v = f.append_inst(
        check_cap,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 8, sp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let need_grow = f.append_inst(
        check_cap,
        InstRec::binop(BinaryOp::Eq, false, len_v.0, cap_v.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[check_cap.index()].term = Terminator::Branch {
        cond: need_grow,
        then_target: JumpTarget {
            block: cold_grow,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: merge,
            args: RangeU32::EMPTY,
        },
    };

    let gcid = f.add_callee(CalleeDecl {
        symbol: "grow_one".into(),
        calling_conv: CallingConv::SysV,
        abi: direct_abi(1, false),
        atomic_kind: None,
    });
    let (ges, gel) = f.push_extra(&[sp.0]);
    f.append_inst(
        cold_grow,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, gcid.0, ges, gel),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[cold_grow.index()].term = Terminator::Goto(JumpTarget {
        block: merge,
        args: RangeU32::EMPTY,
    });
    f.blocks[cold_grow.index()].cold_path_hint = true;

    let m_len = f.append_inst(
        merge,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let m_len2 = f.append_inst(
        merge,
        InstRec::binop(BinaryOp::Add, false, m_len.0, c1v.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        merge,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, m_len2.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let i_next = f.append_inst(
        merge,
        InstRec::binop(BinaryOp::Add, false, i_bp.0, c1v.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[i_next]);
    f.blocks[merge.index()].term = Terminator::Goto(JumpTarget {
        block: hdr,
        args: back_args,
    });

    let ex_len = f.append_inst(
        exit,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ex_cap = f.append_inst(
        exit,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 8, sp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let res = f.append_inst(
        exit,
        InstRec::binop(BinaryOp::Add, false, ex_len.0, ex_cap.0),
        u64_ty,
        ValueFact::Unknown,
    );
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
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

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
        let cmp = f.append_inst(
            checks[i],
            InstRec::binop(BinaryOp::Eq, false, x.0, kv.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let next_bb = if i + 1 < keys.len() {
            checks[i + 1]
        } else {
            def_bb
        };
        f.blocks[checks[i].index()].term = Terminator::Branch {
            cond: cmp,
            then_target: JumpTarget {
                block: arms[i],
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: next_bb,
                args: RangeU32::EMPTY,
            },
        };
        let rv_c = f.add_const(ConstData::Scalar(rets[i] as u128));
        let rv = f.append_inst(
            arms[i],
            InstRec::new(Opcode::Const, AliasDomain::NONE, rv_c.0, 0, 0),
            u32_ty,
            ValueFact::Const(rets[i]),
        );
        f.blocks[arms[i].index()].term = Terminator::Return(Some(rv));
    }
    let c0 = f.add_const(ConstData::Scalar(0));
    let c0v = f.append_inst(
        def_bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u32_ty,
        ValueFact::Const(0),
    );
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
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr_bool_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Not,
            pointee: bool_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 1. `Select(Not(Lt(a, b)), t, e)` -> `CmpRR + CMov`, zero `SetCc`!
    let mut f_sel = Function::new("select_not_cmp", direct_abi(4, true), u64_ty, types.clone());
    let a = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let b = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let t = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let e = f_sel.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f_sel.new_block();
    let cmp = f_sel.append_inst(
        bb0,
        InstRec::binop(BinaryOp::Lt, false, a.0, b.0),
        bool_ty,
        ValueFact::Unknown,
    );
    let not_c = f_sel.append_inst(
        bb0,
        InstRec::new(
            Opcode::UnaryOp,
            AliasDomain::NONE,
            encode_unop(UnaryOp::Not),
            cmp.0,
            0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let sel = f_sel.append_inst(
        bb0,
        InstRec::new(Opcode::Select, AliasDomain::NONE, not_c.0, t.0, e.0),
        u64_ty,
        ValueFact::Unknown,
    );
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
    let k24 = f_mul.add_const(ConstData::Scalar(24));
    let k24v = f_mul.append_inst(
        mbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, k24.0, 0, 0),
        u64_ty,
        ValueFact::Const(24),
    );
    let m1 = f_mul.append_inst(
        mbb,
        InstRec::binop(BinaryOp::Mul, false, idx.0, k24v.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ia = f_mul.append_inst(
        mbb,
        InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 24, base.0, idx.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = f_mul.append_inst(
        mbb,
        InstRec::binop(BinaryOp::Add, false, m1.0, ia.0),
        u64_ty,
        ValueFact::Unknown,
    );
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
    let flag = f_cmp.append_inst(
        b0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0),
        bool_ty,
        ValueFact::Unknown,
    );
    f_cmp.blocks[b0.index()].term = Terminator::Branch {
        cond: flag,
        then_target: JumpTarget {
            block: bt,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: be,
            args: RangeU32::EMPTY,
        },
    };
    let c10 = f_cmp.add_const(ConstData::Scalar(10));
    let c10v = f_cmp.append_inst(
        bt,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0),
        u64_ty,
        ValueFact::Const(10),
    );
    f_cmp.blocks[bt.index()].term = Terminator::Return(Some(c10v));
    let c20 = f_cmp.add_const(ConstData::Scalar(20));
    let c20v = f_cmp.append_inst(
        be,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c20.0, 0, 0),
        u64_ty,
        ValueFact::Const(20),
    );
    f_cmp.blocks[be.index()].term = Terminator::Return(Some(c20v));
    // A loop polling one byte may compare it directly. An ordered load
    // or a write between the read and the branch must keep the snapshot.
    for (pinned, overwrite) in [(false, false), (true, false), (false, true)] {
        let mut g = f_cmp.clone();
        g.set_term(bt, Terminator::Goto(JumpTarget { block: b0, args: RangeU32::EMPTY }));
        if pinned {
            g.inst_mut(flag).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        }
        if overwrite {
            let k = g.add_const(ConstData::Scalar(0));
            let no = g.append_inst(
                b0, InstRec::new(Opcode::Const, AliasDomain::NONE, k.0, 0, 0),
                bool_ty, ValueFact::Const(0),
            );
            g.append_inst(
                b0, InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p.0, no.0),
                bool_ty, ValueFact::Unknown,
            );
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
