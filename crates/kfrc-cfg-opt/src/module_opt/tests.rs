use super::*;
use kfrc_body::fx_hash::{HashMap as FxHashMap, HashSet as FxHashSet};
use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{BlockId, CalleeDecl, CallingConv, InstRec, JumpTarget, RangeU32, Terminator, ValueFact};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{StackSlotDecl, encode_binop};
use kfrc_cfg_ir::verify::verify_function;

fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
    FunctionAbi {
        args: vec![PassMode::Direct; n_args],
        ret: if has_ret { PassMode::Direct } else { PassMode::Ignore },
        c_variadic: false,
    }
}

fn emit_const(f: &mut Function, bb: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
    let cid = f.add_const(ConstData::Scalar(u128::from(val)));
    f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
        ty,
        ValueFact::Const(val),
    )
}

fn add_param(f: &mut Function, ty: kfrc_body::TyId) -> ValueId {
    let idx = f.param_values.len() as u32;
    let v = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
        ty,
        ValueFact::Unknown,
    );
    f.param_values.push(v);
    f.param_tys.push(ty);
    v
}

#[test]
fn ipcp_propagates_uniform_const_arg_into_internal_callee() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut callee = Function::new("helper_internal", test_abi(2, true), u64_ty, types.clone());
    let p0 = add_param(&mut callee, u64_ty);
    let p1 = add_param(&mut callee, u64_ty);
    let cbb = callee.new_block();
    let sum = callee.append_inst(
        cbb,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), p0.0, p1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    callee.blocks[cbb.index()].term = Terminator::Return(Some(sum));
    callee.recompute_uses();

    let mut caller = Function::new("entry_caller", test_abi(1, true), u64_ty, types);
    let x = add_param(&mut caller, u64_ty);
    let bb0 = caller.new_block();
    let c42 = emit_const(&mut caller, bb0, 42, u64_ty);
    let cid = caller.add_callee(CalleeDecl {
        symbol: "helper_internal".into(),
        calling_conv: CallingConv::SysV,
        abi: test_abi(2, true),
        atomic_kind: None,
    });
    let (es, el) = caller.push_extra(&[x.0, c42.0]);
    let r = caller.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty, ValueFact::Unknown);
    caller.blocks[bb0.index()].term = Terminator::Return(Some(r));
    caller.recompute_uses();

    let mut funcs = FxHashMap::default();
    funcs.insert("helper_internal".into(), callee);
    funcs.insert("entry_caller".into(), caller);
    let mut internals = FxHashSet::default();
    internals.insert("helper_internal".into());
    let taken = FxHashSet::default();

    let st = run_module_ipcp(&mut funcs, &internals, &taken);
    assert_eq!(st.const_args_propagated, 1);
    verify_function(&funcs["helper_internal"]).unwrap();

    let helper_ref = &funcs["helper_internal"];
    let mut callees_map = FxHashMap::default();
    callees_map.insert("helper_internal".into(), helper_ref);
    let res = eval_function(&funcs["entry_caller"], &[EvalValue::Scalar(10)], &callees_map).unwrap();
    assert_eq!(res.value, EvalValue::Scalar(52));
}

#[test]
fn argfacts_upgrades_deref_and_unique_domain_from_private_slot() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_ty = types.intern(
        TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut callee = Function::new("read_slot", test_abi(1, true), u64_ty, types.clone());
    let p = add_param(&mut callee, ptr_ty);
    let cbb = callee.new_block();
    let ld = callee.append_inst(cbb, InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0), u64_ty, ValueFact::Unknown);
    callee.blocks[cbb.index()].term = Terminator::Return(Some(ld));
    callee.recompute_uses();

    let mut caller = Function::new("pass_slot", test_abi(0, true), u64_ty, types);
    let bb0 = caller.new_block();
    let slot = caller.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 16,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let sp = caller.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), ptr_ty, ValueFact::NonNull);
    let cid = caller.add_callee(CalleeDecl {
        symbol: "read_slot".into(),
        calling_conv: CallingConv::SysV,
        abi: test_abi(1, true),
        atomic_kind: None,
    });
    let (es, el) = caller.push_extra(&[sp.0]);
    let r = caller.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty, ValueFact::Unknown);
    caller.blocks[bb0.index()].term = Terminator::Return(Some(r));
    caller.recompute_uses();

    let mut funcs = FxHashMap::default();
    funcs.insert("read_slot".into(), callee);
    funcs.insert("pass_slot".into(), caller);
    let mut internals = FxHashSet::default();
    internals.insert("read_slot".into());
    let taken = FxHashSet::default();

    let st = run_module_argfacts(&mut funcs, &internals, &taken);
    assert_eq!(st.deref_args_upgraded, 1);
    assert_eq!(st.noalias_domains_promoted, 1);
    assert_eq!(funcs["read_slot"].deref_args[0], 16);
    assert!(funcs["read_slot"].inst(ld).alias.unique_index().is_some());
    verify_function(&funcs["read_slot"]).unwrap();
}

#[test]
fn fastpath_splits_leaf_fast_return_from_calling_slow_path_and_matches_eval() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

    // Helper callee `@slow_work(x) = x + 100`
    let mut work = Function::new("slow_work", test_abi(1, true), u64_ty, types.clone());
    let wx = add_param(&mut work, u64_ty);
    let wbb = work.new_block();
    let c100 = emit_const(&mut work, wbb, 100, u64_ty);
    let wres = work.append_inst(wbb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), wx.0, c100.0), u64_ty, ValueFact::Unknown);
    work.blocks[wbb.index()].term = Terminator::Return(Some(wres));

    // `f(x)`: if `x < 10` return `x + 1` (fast leaf path!) else `return slow_work(x) + 5` (slow path!)
    let mut f = Function::new("lookup", test_abi(1, true), u64_ty, types);
    let x = add_param(&mut f, u64_ty);
    let bb0 = f.new_block();
    let bb_fast = f.new_block();
    let bb_slow = f.new_block();

    let c10 = emit_const(&mut f, bb0, 10, u64_ty);
    let cond = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), x.0, c10.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget { block: bb_fast, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_slow, args: RangeU32::EMPTY },
    };

    let c1 = emit_const(&mut f, bb_fast, 1, u64_ty);
    let fast_r = f.append_inst(bb_fast, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), x.0, c1.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_fast.index()].term = Terminator::Return(Some(fast_r));

    let cid = f.add_callee(CalleeDecl {
        symbol: "slow_work".into(),
        calling_conv: CallingConv::SysV,
        abi: test_abi(1, true),
        atomic_kind: None,
    });
    let (es, el) = f.push_extra(&[x.0]);
    let called = f.append_inst(bb_slow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty, ValueFact::Unknown);
    let c5 = emit_const(&mut f, bb_slow, 5, u64_ty);
    let slow_r = f.append_inst(bb_slow, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), called.0, c5.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_slow.index()].term = Terminator::Return(Some(slow_r));
    f.blocks[bb_slow.index()].cold_path_hint = true;

    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).unwrap();

    let orig = f.clone();
    let slow = try_split_fastpath(&mut f).expect("must split fastpath");
    assert_eq!(slow.symbol, "lookup.slow");
    verify_function(&f).unwrap();
    verify_function(&slow).unwrap();

    let mut callees_orig = FxHashMap::default();
    callees_orig.insert("slow_work".into(), &work);
    let mut callees_split = FxHashMap::default();
    callees_split.insert("slow_work".into(), &work);
    callees_split.insert("lookup.slow".into(), &slow);

    for x_val in [0u64, 5, 9, 10, 42] {
        let r1 = eval_function(&orig, &[EvalValue::Scalar(x_val)], &callees_orig).unwrap();
        let r2 = eval_function(&f, &[EvalValue::Scalar(x_val)], &callees_split).unwrap();
        assert_eq!(r1.value, r2.value, "fastpath mismatch for x={x_val}");
    }
}

#[test]
fn fastpath_moves_slow_only_slot_and_splits_two_slow_targets() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr_ty = types.intern(
        TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut helper = Function::new("slow_h", test_abi(1, true), u64_ty, types.clone());
    let hx = add_param(&mut helper, u64_ty);
    let hbb = helper.new_block();
    let c7 = emit_const(&mut helper, hbb, 7, u64_ty);
    let hres = helper.append_inst(hbb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), hx.0, c7.0), u64_ty, ValueFact::Unknown);
    helper.blocks[hbb.index()].term = Terminator::Return(Some(hres));

    // `multi(x)`: x == 0 -> return 1 (fast leaf!), x == 1 -> use stack slot + call slow_h(x),
    // else -> call slow_h(x) + 100!
    let mut f = Function::new("multi", test_abi(1, true), u64_ty, types);
    let x = add_param(&mut f, u64_ty);
    let slot = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let bb_fast = f.new_block();
    let bb_check1 = f.new_block();
    let bb_s1 = f.new_block();
    let bb_s2 = f.new_block();

    let c0 = emit_const(&mut f, bb0, 0, u64_ty);
    let is0 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), x.0, c0.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is0,
        then_target: JumpTarget { block: bb_fast, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_check1, args: RangeU32::EMPTY },
    };

    let c1f = emit_const(&mut f, bb_fast, 1, u64_ty);
    f.blocks[bb_fast.index()].term = Terminator::Return(Some(c1f));

    let c1 = emit_const(&mut f, bb_check1, 1, u64_ty);
    let is1 = f.append_inst(bb_check1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), x.0, c1.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb_check1.index()].term = Terminator::Branch {
        cond: is1,
        then_target: JumpTarget { block: bb_s1, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_s2, args: RangeU32::EMPTY },
    };

    // `bb_s1`: uses slow-only stack slot + calls `slow_h(x)`
    let sp = f.append_inst(bb_s1, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), ptr_ty, ValueFact::NonNull);
    let cid = f.add_callee(CalleeDecl {
        symbol: "slow_h".into(),
        calling_conv: CallingConv::SysV,
        abi: test_abi(1, true),
        atomic_kind: None,
    });
    let (es1, el1) = f.push_extra(&[x.0]);
    let r1 = f.append_inst(bb_s1, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es1, el1), u64_ty, ValueFact::Unknown);
    f.append_inst(bb_s1, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, r1.0), u64_ty, ValueFact::Unknown);
    let ld1 = f.append_inst(bb_s1, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_s1.index()].term = Terminator::Return(Some(ld1));

    // `bb_s2`: calls `slow_h(x) + 100`
    let (es2, el2) = f.push_extra(&[x.0]);
    let r2 = f.append_inst(bb_s2, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es2, el2), u64_ty, ValueFact::Unknown);
    let c100 = emit_const(&mut f, bb_s2, 100, u64_ty);
    let r2p = f.append_inst(bb_s2, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), r2.0, c100.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_s2.index()].term = Terminator::Return(Some(r2p));
    f.blocks[bb_s1.index()].cold_path_hint = true;
    f.blocks[bb_s2.index()].cold_path_hint = true;

    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).unwrap();

    let orig = f.clone();
    // Two terminal calls with a single local frame fit in the original
    // cold exits. The returning variant below must
    // still split, since its slow blocks do real work after the calls.
    let mut exits = orig.clone();
    let store = exits.blocks[bb_s1.index()].insts[2];
    exits.inst_mut(store).b = x.0;
    exits.blocks[bb_s1.index()].insts = vec![sp, store, ld1, r1];
    exits.blocks[bb_s2.index()].insts = vec![r2];
    exits.mark_dead(c100);
    exits.mark_dead(r2p);
    for b in [bb_s1, bb_s2] {
        exits.set_term(b, Terminator::Unreachable);
    }
    // If both calls share a cold decision there is just one slow entry:
    // keep the original outlining policy for that entire subgraph.
    exits.analyze_cfg_and_uses();
    verify_function(&exits).unwrap();
    let mut shared = exits.clone();
    assert!(try_split_fastpath(&mut shared).is_some());

    // Two independent guards each have a path to the leaf return.
    let edge = |block| JumpTarget { block, args: RangeU32::EMPTY };
    exits.set_term(bb0, Terminator::Branch {
        cond: is0,
        then_target: edge(bb_s1),
        else_target: edge(bb_check1),
    });
    exits.set_term(bb_check1, Terminator::Branch {
        cond: is1,
        then_target: edge(bb_fast),
        else_target: edge(bb_s2),
    });
    exits.analyze_cfg_and_uses();
    verify_function(&exits).unwrap();
    assert!(try_split_fastpath(&mut exits).is_none());
    assert_eq!(exits.slots.len(), 1);

    let slow = try_split_fastpath(&mut f).expect("must split slow-only slot + 2 targets");
    assert!(f.slots.is_empty(), "fastpath must have 0 stack slots!");
    assert_eq!(slow.slots.len(), 1, "slow helper must own the stack slot!");
    verify_function(&f).unwrap();
    verify_function(&slow).unwrap();

    let mut c_orig = FxHashMap::default();
    c_orig.insert("slow_h".into(), &helper);
    let mut c_split = FxHashMap::default();
    c_split.insert("slow_h".into(), &helper);
    c_split.insert("multi.slow".into(), &slow);
    for x_val in [0u64, 1, 2, 50] {
        let e1 = eval_function(&orig, &[EvalValue::Scalar(x_val)], &c_orig).unwrap();
        let e2 = eval_function(&f, &[EvalValue::Scalar(x_val)], &c_split).unwrap();
        assert_eq!(e1.value, e2.value, "multi-target fastpath mismatch for x={x_val}");
    }
}

#[test]
fn cold_calls_share_setup_without_changing_site_arguments() {
    use kfrc_cfg_ir::LirFunction;
    let mut types = RecordedTypes::new();
    let ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut work = Function::new("construct_error", test_abi(3, true), ty, types.clone());
    let args: Vec<_> = (0..3).map(|_| add_param(&mut work, ty)).collect();
    let bb = work.new_block();
    let mut v = args[0];
    for a in &args[1..] {
        v = work.append_inst(
            bb,
            InstRec::binop(BinaryOp::Add, false, v.0, a.0),
            ty,
            ValueFact::Unknown,
        );
    }
    work.blocks[bb.index()].term = Terminator::Return(Some(v));
    let mut funcs = FxHashMap::default();
    let syms: Vec<_> = (0..3).map(|i| format!("caller{i}")).collect();
    for (i, s) in syms.iter().enumerate() {
        let mut f = Function::new(s, test_abi(0, true), ty, types.clone());
        let entry = f.new_block();
        let cold = f.new_block();
        f.blocks[entry.index()].term = Terminator::Goto(JumpTarget {
            block: cold,
            args: RangeU32::EMPTY,
        });
        f.blocks[cold.index()].is_cold = true;
        let args = [9, 33, i as u64].map(|x| emit_const(&mut f, cold, x, ty).0);
        let (a, b) = f.push_extra(&args);
        let c = f.add_callee(CalleeDecl {
            symbol: work.symbol.clone(),
            abi: work.abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let v = f.append_inst(
            cold,
            InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c.0, a, b),
            ty,
            ValueFact::Unknown,
        );
        f.blocks[cold.index()].term = Terminator::Return(Some(v));
        f.recompute_uses();
        funcs.insert(s.clone(), LirFunction::try_seal(f).unwrap());
    }
    let helpers = outline_cold_call_args(&mut funcs, &syms).unwrap();
    assert_eq!(helpers.len(), 1);
    let helper = &helpers[0];
    assert_eq!(helper.param_values.len(), 1);
    let callees = [
        (work.symbol.clone(), &work),
        (helper.symbol.clone(), helper.as_data()),
    ]
    .into_iter()
    .collect();
    for (i, s) in syms.iter().enumerate() {
        assert_eq!(
            eval_function(&funcs[s], &[], &callees).unwrap().value,
            EvalValue::Scalar(42 + i as u64)
        );
    }
}
