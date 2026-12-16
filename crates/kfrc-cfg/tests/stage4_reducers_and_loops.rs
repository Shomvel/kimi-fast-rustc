//! Stage 4 regression suite:
//! - 5-dim `AnalysisCache`: CFG edge-arg mutation invalidates `FactLattice`/`EscapeState`;
//!   `set_fact` does not self-invalidate; double-buffered `graph_id` isolation
//! - Immediate terminator folding: dead branches never trigger inlining
//! - L42/L48: live-slot compaction remaps `SlotAddr`/`StackSlotDecl.alias`/`Local(k)` consistently
//!   and preserves live addressable `#[repr(align(64))]` ZST slots
//! - L26: LICM blocks hoisting past header `BoundsCheck` (empty slice) and invalidates `dom_deref`
//!   across `HeapFree`
//! - L27: `promote` blocks promotion across `HeapFree`
//! - L28: Copy-Pair store merge flushes on aliasing intermediate `Load` (`dst[0]=src[0]; x=dst[0]; dst[1]=src[1]`)
//! - L29: `fold_unsigned_range_branches` rejects folding when `next_bb` edge args use local defs
//! - `pre_opt_fast` tight constant-trip unroll clears `has_loops` while staying <= 64 live insts

use std::sync::atomic::{AtomicUsize, Ordering};

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::analysis::AnalysisCache;
use kfrc_cfg::codegen::eval::eval_machine;
use kfrc_cfg::codegen::lower_to_x86_64;
use kfrc_cfg::eval::{EvalError, EvalValue, Memory, eval_function, eval_function_with_memory};
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, SlotId,
    StackSlotDecl, Terminator, TrapKind, ValueFact, inst_flags,
};
use kfrc_cfg::opt::forward::{CalleeProvider, NoCallees, fused_forward_reduce};
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::verify::verify_sir_data;
use kfrc_cfg::SirFunction;

fn make_types() -> (
    RecordedTypes,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
) {
    let mut types = RecordedTypes::new();
    let unit = types.intern_unit();
    let bool_ty = types.intern_bool();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let ptr_u8 = types.intern_thin_ptr(u8_ty, Mutability::Mut);
    (types, unit, bool_ty, u8_ty, u64_ty, ptr_u8)
}

#[test]
fn test_stage4_analysis_cache_edge_arg_mutation_and_graph_id_isolation() {
    let (types, _unit, _bool, _u8, u64_ty, _ptr) = make_types();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("cache_edge_test", abi, u64_ty, types);
    let _p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb1 = f.new_block();
    let bp = f.add_block_param(bb1, u64_ty);
    let c0 = f.add_const(ConstData::Scalar(0));
    let c1 = f.add_const(ConstData::Scalar(1));
    let v0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let v1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let edge = f.push_edge_args(&[v0]);
    f.set_term(bb0, Terminator::Goto(JumpTarget::new(bb1, edge)));
    f.set_term(bb1, Terminator::Return(Some(bp)));

    let mut cache = AnalysisCache::new(&f);
    let _ = cache.dom(&f);
    let _ = cache.preds(&f);
    let _ = cache.ensure_escapes(&mut f);
    cache.mark_lattice_fresh(&f);
    assert!(cache.is_lattice_fresh(&f));

    // `set_fact` must NOT bump `def_epoch` (no self-invalidation during lattice solving!).
    let def_before = f.def_epoch;
    f.set_fact(bp, ValueFact::Const(0));
    assert_eq!(f.def_epoch, def_before);
    assert!(
        cache.is_lattice_fresh(&f),
        "set_fact must not self-invalidate FactLattice cache"
    );

    // Mutating ONLY a CFG edge arg (without modifying any instruction) MUST invalidate
    // `FactLattice` and `EscapeState` via `cfg_epoch`!
    let cfg_before = f.cfg_epoch;
    f.set_edge_arg(edge.start as usize, v1);
    assert_ne!(f.cfg_epoch, cfg_before);
    assert!(
        !cache.is_lattice_fresh(&f),
        "mutating CFG edge arg must invalidate FactLattice cache"
    );
    let _ = cache.ensure_escapes(&mut f);

    // Double-buffered `CopyingPhase` (`fused_forward_reduce`) outputs a fresh `graph_id`,
    // automatically isolating old-graph `ValueId`-indexed cache entries!
    let old_gid = f.graph_id;
    cache.mark_lattice_fresh(&f);
    let (out, _) = fused_forward_reduce(f, None, &NoCallees, false);
    assert_ne!(
        out.graph_id, old_gid,
        "CopyingPhase output graph must have a fresh graph_id"
    );
    assert!(
        !cache.is_lattice_fresh(&out),
        "AnalysisCache must invalidate stale graph_id entries across double-buffered graph swap"
    );
}

struct CountingCalleeProvider {
    callee: Function,
    summary: FunctionSummary,
    lookups: AtomicUsize,
}

impl CalleeProvider for CountingCalleeProvider {
    fn get_body(&self, symbol: &str) -> Option<&Function> {
        if symbol == self.callee.symbol {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Some(&self.callee)
        } else {
            None
        }
    }

    fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary> {
        if symbol == self.callee.symbol {
            Some(&self.summary)
        } else {
            None
        }
    }

    fn is_always_inline(&self, symbol: &str) -> bool {
        symbol == self.callee.symbol
    }
}

#[test]
fn test_stage4_dead_branch_never_triggers_inlining() {
    let (types, _unit, bool_ty, _u8, u64_ty, _ptr) = make_types();
    let abi_1 = FunctionAbi::direct(1);

    // Callee: `dead_helper(x) = x + 999` (marked always_inline!).
    let mut callee = Function::new("dead_helper", abi_1.clone(), u64_ty, types.clone());
    let cp0 = callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let cbb0 = callee.new_block();
    let v999 = callee.emit_scalar(cbb0, 999, u64_ty);
    let csum = callee.emit_binop(cbb0, BinaryOp::Add, cp0, v999, u64_ty);
    callee.blocks[cbb0.index()].term = Terminator::Return(Some(csum));
    let summary = FunctionSummary::compute(&callee);

    // Caller: `if (1 == 0) { dead_helper(x) } else { x + 1 }`
    // Note: run `fused_forward_reduce` directly WITHOUT a prior lattice so the branch
    // is folded on-the-fly during `CopyingPhase`!
    let mut caller = Function::new("caller_dead_arm", abi_1, u64_ty, types);
    let p0 = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = caller.new_block();
    let bb_dead = caller.new_block();
    let bb_live = caller.new_block();

    let c1 = caller.add_const(ConstData::Scalar(1));
    let c0 = caller.add_const(ConstData::Scalar(0));
    let v1 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let v0 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let cond = caller.emit_binop(bb0, BinaryOp::Eq, v1, v0, bool_ty);
    caller.blocks[bb0.index()].term =
        Terminator::branch(cond, JumpTarget::empty(bb_dead), JumpTarget::empty(bb_live));

    let cid = caller.add_callee(CalleeDecl {
        symbol: "dead_helper".to_owned(),
        abi: FunctionAbi::direct(1),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (es, el) = caller.push_extra(&[p0.0]);
    let dead_call = caller.emit(
        bb_dead,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        u64_ty,
    );
    caller.blocks[bb_dead.index()].term = Terminator::Return(Some(dead_call));

    let live_res = caller.emit_binop(bb_live, BinaryOp::Add, p0, v1, u64_ty);
    caller.blocks[bb_live.index()].term = Terminator::Return(Some(live_res));
    caller.analyze_cfg_and_escapes();

    let provider = CountingCalleeProvider {
        callee,
        summary,
        lookups: AtomicUsize::new(0),
    };
    let (out, stats) = fused_forward_reduce(caller, None, &provider, true);
    assert_eq!(
        stats.calls_inlined, 0,
        "dead branch folded during CopyingPhase must NEVER trigger inlining"
    );
    assert_eq!(
        provider.lookups.load(Ordering::SeqCst),
        0,
        "dead_helper callee must never even be looked up for a folded dead arm"
    );
    let ir_v = eval_function(&out, &[EvalValue::Scalar(41)], &HashMap::default())
        .unwrap()
        .value
        .as_u64()
        .unwrap();
    assert_eq!(ir_v, 42);
}

#[test]
fn test_stage4_l48_live_zst_align64_and_l42_slot_compaction() {
    let (mut types, unit_ty, _bool, _u8, u64_ty, ptr_u8) = make_types();
    let zst64_ty = types.intern_adt("Align64Zst", 0, 64);
    let abi = FunctionAbi::direct(1);

    // Slot 0: promotable u64 slot (retired by SROA -> compacted away!)
    // Slot 1: live addressable #[repr(align(64))] ZST (size=0, align=64) -> MUST stay live & 64B-aligned!
    // Slot 2: live escaped u64 slot -> compacted from Local(2) to Local(1) with alias rewritten!
    let mut f = Function::new("l48_zst_and_l42_compact", abi, u64_ty, types);
    let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let s0 = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1_zst = f.add_slot(StackSlotDecl {
        ty: zst64_ty,
        size: 0,
        align: 64,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let s2_live = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(2),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let p_s0 = f.emit_slot_addr(bb0, s0, AliasDomain::local(0), ptr_u8);
    f.emit_store(bb0, AliasDomain::local(0), p_s0, 0, p0, unit_ty);
    let loaded_s0 = f.emit_load(bb0, AliasDomain::local(0), p_s0, 0, u64_ty);

    // Take address of live ZST slot 1 and mask low 6 bits (must be 0 because 64B-aligned!).
    let p_zst = f.emit_slot_addr(bb0, s1_zst, AliasDomain::local(1), ptr_u8);
    let zst_addr = f.emit_cast(bb0, CastKind::IntToInt, p_zst, u64_ty);

    // Keep slot 2 alive via Opaque escape + Store + Load.
    let p_s2 = f.emit_slot_addr(bb0, s2_live, AliasDomain::local(2), ptr_u8);
    let _esc = f.emit(bb0, InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, p_s2.0, 0), ptr_u8);
    f.emit_store(bb0, AliasDomain::local(2), p_s2, 0, loaded_s0, unit_ty);
    let loaded_s2 = f.emit_load(bb0, AliasDomain::local(2), p_s2, 0, u64_ty);
    let v63 = f.emit_scalar(bb0, 63, u64_ty);
    let misalign = f.emit_binop(bb0, BinaryOp::BitAnd, zst_addr, v63, u64_ty);
    let out_v = f.emit_binop(bb0, BinaryOp::Add, loaded_s2, misalign, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(out_v));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    // Slot 0 retired & compacted out; only 2 live slots remain: ZST(align=64) @ 0, live u64 @ 1!
    assert_eq!(
        opt_f.slots.len(),
        2,
        "retired slot 0 must be compacted out while keeping ZST and live slot"
    );
    assert_eq!(opt_f.slots[0].size, 0);
    assert_eq!(opt_f.slots[0].align, 64);
    assert!(!opt_f.is_slot_retired(SlotId(0)));
    assert_eq!(opt_f.slots[0].alias, AliasDomain::local(0));
    assert_eq!(opt_f.slots[1].alias, AliasDomain::local(1));
    // Every live Store/Load on the compacted slot must now carry `Local(1)` (never stale `Local(2)`!).
    for blk in &opt_f.blocks {
        for &v in &blk.insts {
            let r = opt_f.inst(v);
            if !r.is_dead() && matches!(r.op, Opcode::Load | Opcode::Store) {
                assert_ne!(
                    r.alias,
                    AliasDomain::local(2),
                    "L42: compacted slot access must not retain stale Local(2)"
                );
            }
        }
    }

    let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("L42/L48 function must seal");
    let lowered = lower_to_x86_64(&lir);
    assert!(
        lowered.mfunc.max_local_slot_align >= 64,
        "L48: live #[repr(align(64))] ZST must force >=64B stack frame alignment, got {}",
        lowered.mfunc.max_local_slot_align
    );
    let (got, _) = eval_machine(&lowered.mfunc, &[1234]).unwrap();
    // `misalign == 0` because ZST stack address is 64-byte aligned, so `1234 + 0 == 1234`!
    assert_eq!(got, 1234);
}

#[test]
fn test_stage4_l26_licm_never_hoists_load_above_header_bounds_check() {
    let (types, unit_ty, bool_ty, _u8, u64_ty, ptr_u8) = make_types();
    let abi = FunctionAbi::direct(2);

    // Loop header: `BoundsCheck(0, len); x = Load(ptr); if i < len { goto header(i+1) } else { return x }`
    // When `len == 0` and `ptr == 0`, executing `header` MUST trap on `BoundsCheck` BEFORE
    // dereferencing `ptr`! Hoisting `Load(ptr)` into `preheader` would SIGSEGV on null `ptr`!
    let mut f = Function::new("l26_empty_slice_header", abi, u64_ty, types);
    let ptr = f.add_param(ptr_u8, ValueFact::Unknown, 0);
    let len = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_exit = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let c1 = f.add_const(ConstData::Scalar(1));
    let v0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let v1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let bp_i = f.add_block_param(bb_hdr, u64_ty);
    let init_e = f.push_edge_args(&[v0]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, init_e));

    // Header: BoundsCheck BEFORE Load(ptr)!
    let mut bc = InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, v0.0, len.0);
    bc.flags |= inst_flags::PINNED;
    f.emit(bb_hdr, bc, unit_ty);
    let ld = f.emit_load(bb_hdr, AliasDomain::frozen(0), ptr, 0, u64_ty);
    let next_i = f.emit_binop(bb_hdr, BinaryOp::Add, bp_i, v1, u64_ty);
    let cond = f.emit_binop(bb_hdr, BinaryOp::Lt, next_i, len, bool_ty);
    let back_e = f.push_edge_args(&[next_i]);
    let exit_bp = f.add_block_param(bb_exit, u64_ty);
    let exit_e = f.push_edge_args(&[ld]);
    f.blocks[bb_hdr.index()].term =
        Terminator::branch(cond, JumpTarget::new(bb_hdr, back_e), JumpTarget::new(bb_exit, exit_e));
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(exit_bp));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    // Evaluating with `ptr = 0, len = 0` MUST trap with BoundsCheck (NOT OOB memory load at 0!).
    let mut mem = Memory::new();
    let res = eval_function_with_memory(
        &opt_f,
        &[EvalValue::Scalar(0), EvalValue::Scalar(0)],
        &HashMap::default(),
        &mut mem,
    );
    assert!(
        matches!(res, Err(EvalError::Trap(TrapKind::BoundsCheck))),
        "L26: Load after header BoundsCheck must NOT be hoisted above BoundsCheck; got {res:?}"
    );
}

#[test]
fn indexed_copy_merges_only_address_width_adds_and_independent_accesses() {
    for (narrow, overlap, pinned) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let (types, unit, _, byte, word, ptr) = make_types();
        let abi = FunctionAbi::fixed(vec![PassMode::Direct; 3], PassMode::Ignore);
        let mut f = Function::new("indexed_copy", abi, unit, types);
        let dst = f.add_param(ptr, ValueFact::NonNull, 0);
        let src = f.add_param(ptr, ValueFact::NonNull, 0);
        let ty = if narrow { byte } else { word };
        let index = f.add_param(ty, ValueFact::Unknown, 0);
        let b = f.new_block();
        let shared = AliasDomain::SHARED_UNKNOWN;
        let reader = if overlap { shared } else { AliasDomain::frozen(0) };
        let one = f.emit_scalar(b, 1, ty);
        let next = f.emit_binop(b, BinaryOp::Add, index, one, ty);
        for (off, i) in [(0, index), (1, next)] {
            let at = f.emit(b, InstRec::index_addr(shared, dst, i, 1), ptr);
            let mut read = InstRec::load(reader, src, off);
            if pinned && off == 1 {
                read.flags |= inst_flags::PINNED;
            }
            let value = f.emit(b, read, byte);
            f.emit_store(b, shared, at, 0, value, unit);
        }
        f.blocks[b.index()].term = Terminator::Return(None);
        f.recompute_uses();
        let original = f.clone();
        let merged = kfrc_cfg::opt::memcpyopt::run_store_merge(&mut f);
        assert_eq!(merged, u32::from(!narrow && !overlap && !pinned));
        // At MAX the two full-width addresses are dst-1 and dst; u8 wraps
        // to dst after writing dst+255 instead. Compare the entire allocation.
        for i in [0, 1, if narrow { 255 } else { u64::MAX }] {
            let run = |func: &Function| {
                let mut mem = Memory::new();
                let start = mem.alloc(288, 8);
                let dst = start + 9;
                let src = if overlap { dst.wrapping_add(i) - 1 } else { start + 276 };
                mem.write_bytes(src, &[0xa1, 0xb2]).unwrap();
                let args = [dst, src, i].map(EvalValue::Scalar);
                eval_function_with_memory(func, &args, &HashMap::default(), &mut mem).unwrap();
                mem.read_bytes(start, 288).unwrap().to_vec()
            };
            assert_eq!(run(&f), run(&original));
        }
    }
}

#[test]
fn test_stage4_l28_copy_pair_flushes_on_aliasing_load() {
    let (types, unit_ty, _bool, u8_ty, u64_ty, ptr_u8) = make_types();
    let abi = FunctionAbi::direct(2);

    // `dst[0] = src[0]; mid = dst[0]; dst[1] = src[1]; return mid as u64`
    let mut f = Function::new("l28_copy_pair_mid_load", abi, u64_ty, types);
    let dst = f.add_param(ptr_u8, ValueFact::NonNull, 2);
    let src = f.add_param(ptr_u8, ValueFact::NonNull, 2);
    let bb0 = f.new_block();

    let s0 = f.emit_load(bb0, AliasDomain::frozen(1), src, 0, u8_ty);
    f.emit_store(bb0, AliasDomain::unique(0), dst, 0, s0, unit_ty);
    // Intermediate aliasing Load from `dst[0]`!
    let mid = f.emit_load(bb0, AliasDomain::unique(0), dst, 0, u8_ty);
    let s1 = f.emit_load(bb0, AliasDomain::frozen(1), src, 1, u8_ty);
    f.emit_store(bb0, AliasDomain::unique(0), dst, 1, s1, unit_ty);
    let mid64 = f.emit_cast(bb0, CastKind::IntToInt, mid, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(mid64));
    f.inst_mut(dst).alias = AliasDomain::unique(0);
    for tag in [AliasDomain::unique(0), AliasDomain::SHARED_UNKNOWN, AliasDomain::NONE] {
        let mut f = f.clone();
        f.inst_mut(mid).alias = tag;
        f.analyze_cfg_and_uses();

        // Run `run_store_merge` directly (without forwarding `mid` first) to test L28 directly!
        let _ = kfrc_cfg::opt::memcpyopt::run_store_merge(&mut f);

        let mut mem = Memory::new();
        let dst_p = mem.alloc(8, 8);
        let src_p = mem.alloc(8, 8);
        mem.write_u64(dst_p, 0x2211).unwrap();
        mem.write_u64(src_p, 0xBBAA).unwrap();
        let got = eval_function_with_memory(
            &f,
            &[EvalValue::Scalar(dst_p), EvalValue::Scalar(src_p)],
            &HashMap::default(),
            &mut mem,
        )
        .unwrap()
        .value
        .as_u64()
        .unwrap();
        assert_eq!(
            got, 0xAA,
            "L28: Copy-Pair must flush before aliasing Load(dst[0]), expected 0xAA, got {got:#x}"
        );
        assert_eq!(mem.read_u64(dst_p).unwrap() & 0xFFFF, 0xBBAA);
    }
}

#[test]
fn test_stage4_l29_unsigned_range_branch_rejects_local_def_edge_arg() {
    let (types, _unit, bool_ty, _u8, u64_ty, _ptr) = make_types();
    let abi = FunctionAbi::direct(1);

    // bb0: if x >= 10 goto bb1 else bb_fail
    // bb1: y = x + 7; if x <= 20 goto bb_pass(y) else bb_fail
    let mut f = Function::new("l29_range_edge_arg", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb1 = f.new_block();
    let bb_pass = f.new_block();
    let bb_fail = f.new_block();
    let pass_bp = f.add_block_param(bb_pass, u64_ty);

    let c10 = f.add_const(ConstData::Scalar(10));
    let c20 = f.add_const(ConstData::Scalar(20));
    let c7 = f.add_const(ConstData::Scalar(7));
    let c0 = f.add_const(ConstData::Scalar(0));
    let v10 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0), u64_ty, ValueFact::Const(10));
    let ge10 = f.emit_binop(bb0, BinaryOp::Ge, x, v10, bool_ty);
    f.blocks[bb0.index()].term =
        Terminator::branch(ge10, JumpTarget::empty(bb1), JumpTarget::empty(bb_fail));

    let v7 = f.append_inst(bb1, InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0), u64_ty, ValueFact::Const(7));
    let y = f.emit_binop(bb1, BinaryOp::Add, x, v7, u64_ty);
    let v20 = f.append_inst(bb1, InstRec::new(Opcode::Const, AliasDomain::NONE, c20.0, 0, 0), u64_ty, ValueFact::Const(20));
    let le20 = f.emit_binop(bb1, BinaryOp::Le, x, v20, bool_ty);
    let pass_args = f.push_edge_args(&[y]);
    f.blocks[bb1.index()].term =
        Terminator::branch(le20, JumpTarget::new(bb_pass, pass_args), JumpTarget::empty(bb_fail));

    f.blocks[bb_pass.index()].term = Terminator::Return(Some(pass_bp));
    let v0 = f.append_inst(bb_fail, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    f.blocks[bb_fail.index()].term = Terminator::Return(Some(v0));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_sir_data(&opt_f).expect("L29: range folding must preserve SSA dominance of edge args");
    let empty = HashMap::default();
    for (inp, exp) in [(5u64, 0u64), (10, 17), (15, 22), (20, 27), (25, 0)] {
        let got = eval_function(&opt_f, &[EvalValue::Scalar(inp)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        assert_eq!(got, exp, "input={inp}");
    }
}

#[test]
fn test_stage4_pre_opt_fast_tight_unroll_clears_has_loops_within_thin_limit() {
    let (types, _unit, bool_ty, _u8, u64_ty, _ptr) = make_types();
    let abi = FunctionAbi::direct(1);

    // Tiny 4-iteration loop: `acc = seed; for i in 0..4 { acc += i }; return acc`
    let mut f = Function::new("tiny_4trip_helper", abi, u64_ty, types);
    let seed = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb_loop = f.new_block();
    let bb_exit = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let c1 = f.add_const(ConstData::Scalar(1));
    let c4 = f.add_const(ConstData::Scalar(4));
    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let v1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
    let v4 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c4.0, 0, 0), u64_ty, ValueFact::Const(4));
    let bp_i = f.add_block_param(bb_loop, u64_ty);
    let bp_acc = f.add_block_param(bb_loop, u64_ty);
    let init_e = f.push_edge_args(&[v0, seed]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_loop, init_e));

    let acc2 = f.emit_binop(bb_loop, BinaryOp::Add, bp_acc, bp_i, u64_ty);
    let next_i = f.emit_binop(bb_loop, BinaryOp::Add, bp_i, v1, u64_ty);
    let cond = f.emit_binop(bb_loop, BinaryOp::Lt, next_i, v4, bool_ty);
    let back_e = f.push_edge_args(&[next_i, acc2]);
    let exit_bp = f.add_block_param(bb_exit, u64_ty);
    let exit_e = f.push_edge_args(&[acc2]);
    f.blocks[bb_loop.index()].term =
        Terminator::branch(cond, JumpTarget::new(bb_loop, back_e), JumpTarget::new(bb_exit, exit_e));
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(exit_bp));

    let (opt_f, _stats) = optimize_function(f, &NoCallees, OptConfig::pre_opt_fast());
    assert!(
        !opt_f.has_loops,
        "pre_opt_fast tight unroll must clear has_loops on small 4-trip helper"
    );
    assert!(
        opt_f.live_inst_count() <= 64,
        "pre_opt_fast unrolled helper must stay <= 64 live insts (below Thin-Import 80 threshold), got {}",
        opt_f.live_inst_count()
    );
    let got = eval_function(&opt_f, &[EvalValue::Scalar(100)], &HashMap::default())
        .unwrap()
        .value
        .as_u64()
        .unwrap();
    assert_eq!(got, 106);
}

#[test]
fn forward_keeps_a_loop_entry_reached_from_a_later_predecessor() {
    let (types, _, boolean, _, _, _) = make_types();
    let abi = FunctionAbi::direct(0);
    let mut f = Function::new("two_entries", abi, boolean, types);
    let entry = f.new_block();
    let head = f.new_block();
    let other_entry = f.new_block();
    let exit = f.new_block();
    let ready = f.add_block_param(head, boolean);
    let mut constant = |value: u64| {
        let c = f.add_const(ConstData::Scalar(u128::from(value)));
        f.append_inst(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                      boolean, ValueFact::Const(value))
    };
    let no = constant(0);
    let yes = constant(1);
    let init = f.push_edge_args(&[no]);
    let next = f.push_edge_args(&[yes]);
    let jump = |block| JumpTarget::empty(block);
    // Folding the first edge to head leaves other_entry as the only initial
    // path to head, even though the forward traversal processes head first.
    f.set_term(entry, Terminator::branch(no, JumpTarget::new(head, init), jump(other_entry)));
    f.set_term(head, Terminator::branch(ready, jump(exit), jump(other_entry)));
    f.set_term(other_entry, Terminator::Goto(JumpTarget::new(head, next)));
    f.set_term(exit, Terminator::Return(Some(ready)));
    f.analyze_cfg_and_escapes();
    let eval = |f: &Function| eval_function(f, &[], &HashMap::default()).unwrap().value.as_u64().unwrap();
    assert_eq!(eval(&f), 1);
    let (reduced, _) = fused_forward_reduce(f, None, &NoCallees, false);
    assert_eq!(eval(&reduced), 1);
}
