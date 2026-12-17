//! Backend v3 Milestone 4 Integration & Soundness Tests (`mir-heap-pea.md` & `migration-roadmap.md`):
//!
//! 1. `HeapAllocDecl` side-table + 1B `AliasDomain` + 16B `InstRec` + S1 `elidable_std_alloc` guard.
//! 2. Phase 1 PEA full scalar replacement (`Box<(u64, u64)>` + OOM null-check folding + `zeroed` reads).
//! 3. Phase 1 PEA `nocapture_mask` stack promotion + S1 pointer-identity (`ptr::eq`) escape guard.
//! 4. Phase 1 PEA Cold-Branch Allocation Sinking (partial escape: 0 heap allocs on hot path,
//!    on-demand materialization + field writeback on cold escape branch).
//! 5. S2 bounded loop re-walk guard: never sinks a pre-loop allocation into a deeper loop body.
//! 6. Tier 2 Loop-Carried Perceus + 128B inline stack scratch (`<= 128B`: 0 heap allocs across N
//!    iterations; `> 128B`: 1 heap alloc across N iterations) + S3 (`elem_needs_drop`, `nounwind`, ZST).

use std::mem::size_of;

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, HeapAllocDecl, HeapAllocKind, IntegerWidth, Mutability,
    PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::codegen::eval::eval_machine;
use kfrc_cfg::codegen::lower_to_x86_64;
use kfrc_cfg::eval::{EvalValue, Memory, eval_function, eval_function_with_memory};
use kfrc_cfg::ir::{
    CalleeDecl, CompileTier, Function, InstRec, JumpTarget, Opcode, Terminator, TrapKind, ValueFact,
};
use kfrc_cfg::opt::forward::{CalleeProvider, NoCallees};
use kfrc_cfg::opt::loops::heap_opt::run_loop_carried_perceus;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::reducers::run_partial_escape_analysis;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::verify::verify_function;
use kfrc_cfg::SirFunction;

fn make_m4_types() -> (
    RecordedTypes,
    kfrc_body::TyId, // u64
    kfrc_body::TyId, // ptr u64
    kfrc_body::TyId, // ptr u8
    kfrc_body::TyId, // bool
    kfrc_body::TyId, // unit
) {
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Mut);
    let ptr_u8 = types.intern_thin_ptr(u8_ty, Mutability::Mut);
    let bool_ty = types.intern_bool();
    let unit_ty = types.intern_unit();
    (types, u64_ty, ptr_u64, ptr_u8, bool_ty, unit_ty)
}

#[test]
fn test_v3_m4_heap_alloc_decl_side_table_and_s1_elidable_guard() {
    assert_eq!(size_of::<AliasDomain>(), 1);
    assert_eq!(size_of::<InstRec>(), 16);

    let (types, u64_ty, ptr_u64, _, _, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("non_elidable_alloc", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    let sz = f.emit_scalar(bb0, 8, u64_ty);
    // Mark `elidable_std_alloc = false` (custom/non-elidable allocator) and `zeroed = true`.
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::RawBytes,
        elem_ty: Some(u64_ty),
        zeroed: true,
        elem_needs_drop: false,
        elidable_std_alloc: false,
        alloc_sym: None,
    });
    assert!(hid >= 2);
    assert!(f.heap_alloc_decl(hid).zeroed);
    assert!(!f.heap_alloc_decl(hid).elidable_std_alloc);

    let p = f.emit(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz.0, sz.0), ptr_u64);
    f.emit_store(bb0, AliasDomain::unique(0), p, 0, x, unit_ty);
    let loaded = f.emit_load(bb0, AliasDomain::unique(0), p, 0, u64_ty);
    let (fs, fl) = f.push_extra(&[p.0, sz.0, sz.0]);
    f.emit(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    // S1 guard: PEA and heap2stack MUST preserve non-elidable allocations, and `abi_lower`
    // must lower `zeroed: true` to `__rust_alloc_zeroed`.
    let (opt, st) = optimize_function(f, &NoCallees, OptConfig::default());
    assert_eq!(st.pea.scalarized, 0);
    assert_eq!(st.pea.stack_promoted, 0);
    assert_eq!(st.loops.heap_elided_to_stack, 0);
    assert!(
        opt.insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::HeapAlloc)
    );
    verify_function(&opt).expect("non-elidable IR valid");

    let lir = lower_sir_to_lir(SirFunction::new(opt)).expect("L-IR lower");
    assert!(
        lir.callees.iter().any(|c| c.symbol == "__rust_alloc_zeroed"),
        "HeapAllocDecl.zeroed must lower to __rust_alloc_zeroed without aux==1 magic"
    );
}

#[test]
fn test_v3_m4_pea_full_scalar_replacement_with_oom_check_and_zeroed() {
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("pea_box_pair_scalarize", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    let sz16 = f.emit_scalar(bb0, 16, u64_ty);
    let al8 = f.emit_scalar(bb0, 8, u64_ty);
    let null_ptr = f.emit_scalar(bb0, 0, ptr_u64);

    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: None,
        zeroed: true,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p = f.emit(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz16.0, al8.0),
        ptr_u64,
    );
    // OOM null-check (`p != 0`) must NOT block PEA scalarization.
    let not_null = f.emit_binop(bb0, BinaryOp::Ne, p, null_ptr, bool_ty);
    let bb_use = f.new_block();
    let bb_oom = f.new_block();
    f.blocks[bb_oom.index()].is_cold = true;
    f.blocks[bb0.index()].term =
        Terminator::branch(not_null, JumpTarget::empty(bb_use), JumpTarget::empty(bb_oom));
    f.blocks[bb_oom.index()].term = Terminator::Unreachable;

    // Write only field 0 (`x`), leave field 8 unwritten (`zeroed: true` -> reads as 0).
    f.emit_store(bb_use, AliasDomain::unique(0), p, 0, x, unit_ty);
    let f0 = f.emit_load(bb_use, AliasDomain::unique(0), p, 0, u64_ty);
    let p8 = f.emit(bb_use, InstRec::field_addr(AliasDomain::unique(0), p, 8), ptr_u64);
    let f8 = f.emit_load(bb_use, AliasDomain::unique(0), p8, 0, u64_ty);
    let sum = f.emit_binop(bb_use, BinaryOp::Add, f0, f8, u64_ty);
    let (fs, fl) = f.push_extra(&[p.0, sz16.0, al8.0]);
    f.emit(bb_use, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
    f.blocks[bb_use.index()].term = Terminator::Return(Some(sum));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let (opt, st) = optimize_function(f, &NoCallees, OptConfig::default());
    assert_eq!(st.pea.scalarized, 1, "Box pair must be fully scalarized");
    assert_eq!(opt.live_slot_count(), 0, "zero stack slots needed");
    assert!(
        opt.insts()
            .iter()
            .all(|r| r.is_dead() || !matches!(r.op, Opcode::HeapAlloc | Opcode::HeapFree))
    );
    verify_function(&opt).expect("scalarized IR valid");

    let ev = eval_function(&opt, &[EvalValue::Scalar(777)], &HashMap::default()).unwrap();
    assert_eq!(ev.value, EvalValue::Scalar(777));
    assert_eq!(ev.stats.heap_allocs_executed, 0);

    let lir = lower_sir_to_lir(SirFunction::new(opt)).expect("L-IR");
    let mach = lower_to_x86_64(&lir);
    assert_eq!(eval_machine(&mach.mfunc, &[777]).unwrap().0, 777);
}

#[test]
fn test_v3_m4_pea_narrow_integer_forwarding_preserves_signedness() {
    for (width, bits) in [
        (IntegerWidth::W8, 8u8),
        (IntegerWidth::W16, 16),
        (IntegerWidth::W32, 32),
    ] {
        for src_signed in [false, true] {
            let dst_signed = !src_signed;
            let mut types = RecordedTypes::new();
            let src_ty = types.intern_int(width, src_signed);
            let dst_ty = types.intern_int(width, dst_signed);
            let word = types.intern_int(IntegerWidth::W64, false);
            let ptr_ty = types.intern_thin_ptr(src_ty, Mutability::Mut);
            let unit = types.intern_unit();
            let mut f = Function::new("pea_narrow_signedness", FunctionAbi::direct(1), word, types);
            assert!(!f.same_bank_and_scalar_width(dst_ty, src_ty));
            let input = f.add_param(src_ty, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let bytes = u128::from(bits / 8);
            let size = f.emit_scalar(bb, bytes, word);
            let align = f.emit_scalar(bb, bytes, word);
            let decl = f.add_heap_alloc(HeapAllocDecl {
                kind: HeapAllocKind::BoxedObject,
                elem_ty: Some(src_ty),
                zeroed: false,
                elem_needs_drop: false,
                elidable_std_alloc: true,
                alloc_sym: None,
            });
            let ptr = f.emit(
                bb,
                InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), decl, size.0, align.0),
                ptr_ty,
            );
            f.emit_store(bb, AliasDomain::unique(0), ptr, 0, input, unit);
            let loaded = f.emit_load(bb, AliasDomain::unique(0), ptr, 0, dst_ty);
            let result = f.emit_cast(bb, CastKind::IntToInt, loaded, word);
            f.blocks[bb.index()].term = Terminator::Return(Some(result));
            f.analyze_cfg_and_escapes();
            f.recompute_uses();

            let raw = (1u64 << (bits - 1)) | 0x25;
            let input_value = kfrc_cfg::eval::mask_or_sext(raw, bits, src_signed);
            let expected = kfrc_cfg::eval::mask_or_sext(raw, bits, dst_signed);
            let args = [EvalValue::Scalar(input_value)];
            let before = eval_function(&f, &args, &HashMap::default()).unwrap();
            assert_eq!(before.value, EvalValue::Scalar(expected));

            let stats = run_partial_escape_analysis(&mut f, &NoCallees);
            assert_eq!(stats.scalarized, 1, "{bits}-bit source signed={src_signed}");
            assert_eq!(f.inst(loaded).cast_kind(), Some(CastKind::IntToInt));
            verify_function(&f).expect("PEA narrow conversion IR valid");
            let after = eval_function(&f, &args, &HashMap::default()).unwrap();
            assert_eq!(after.value, before.value, "{bits}-bit source signed={src_signed}");

            let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
            verify_function(&opt).expect("optimized narrow conversion IR valid");
            let optimized = eval_function(&opt, &args, &HashMap::default()).unwrap();
            assert_eq!(optimized.value, before.value, "optimized {bits}-bit source signed={src_signed}");
            let lir = lower_sir_to_lir(SirFunction::new(opt)).expect("narrow conversion L-IR");
            let mach = lower_to_x86_64(&lir);
            assert_eq!(
                eval_machine(&mach.mfunc, &[input_value]).unwrap().0,
                expected,
                "machine {bits}-bit source signed={src_signed}"
            );
        }
    }
}

struct MockNoCaptureCallee {
    summaries: HashMap<String, FunctionSummary>,
}

impl CalleeProvider for MockNoCaptureCallee {
    fn get_body(&self, _symbol: &str) -> Option<&Function> {
        None
    }
    fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary> {
        self.summaries.get(symbol)
    }
}

#[test]
fn test_v3_m4_pea_nocapture_stack_promotion_and_ptr_identity_guard() {
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi_fn = FunctionAbi::direct(1);

    // Part A: `nocapture_mask = 1` callee -> PEA promotes `HeapAlloc` to a local `StackSlot`.
    let mut f = Function::new("pea_nocapture_stack", abi_fn.clone(), u64_ty, types.clone());
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let sz8 = f.emit_scalar(bb0, 8, u64_ty);
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p =
        f.emit(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz8.0, sz8.0), ptr_u64);
    f.emit_store(bb0, AliasDomain::unique(0), p, 0, x, unit_ty);
    let cid = f.add_callee(CalleeDecl::sysv("read_only_observer".into(), abi_fn.clone()));
    let (as0, al0) = f.push_extra(&[p.0]);
    let res =
        f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, as0, al0), u64_ty);
    let (fs, fl) = f.push_extra(&[p.0, sz8.0, sz8.0]);
    f.emit(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(res));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let mut mock = MockNoCaptureCallee {
        summaries: HashMap::default(),
    };
    let mut dummy_callee = Function::new(
        "read_only_observer",
        abi_fn,
        u64_ty,
        types.clone(),
    );
    let dp = dummy_callee.add_param(ptr_u64, ValueFact::Unknown, 0);
    let dbb = dummy_callee.new_block();
    let dl = dummy_callee.emit_load(dbb, AliasDomain::SHARED_UNKNOWN, dp, 0, u64_ty);
    dummy_callee.blocks[dbb.index()].term = Terminator::Return(Some(dl));
    dummy_callee.analyze_cfg_and_escapes();
    dummy_callee.recompute_uses();
    let sum = FunctionSummary::compute(&dummy_callee);
    assert_ne!(sum.nocapture_mask & 1, 0, "read-only callee must be nocapture");
    mock.summaries.insert("read_only_observer".into(), sum);

    let st = run_partial_escape_analysis(&mut f, &mock);
    assert_eq!(st.stack_promoted, 1, "nocapture call must allow stack promotion");
    assert_eq!(st.frees_eliminated, 1);
    assert!(
        f.insts()
            .iter()
            .all(|r| r.is_dead() || !matches!(r.op, Opcode::HeapAlloc | Opcode::HeapFree))
    );
    verify_function(&f).expect("nocapture stack-promoted IR valid");

    // Part B (S1 pointer-identity guard): comparing `p == ext_ptr` must NOT eliminate `HeapAlloc`.
    let abi2 = FunctionAbi::direct(1);
    let mut g = Function::new("pea_ptr_eq_guard", abi2, bool_ty, types);
    let ext_p = g.add_param(ptr_u64, ValueFact::Unknown, 0);
    let gb = g.new_block();
    let gsz8 = g.emit_scalar(gb, 8, u64_ty);
    let ghid = g.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let gp = g.emit(
        gb,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), ghid, gsz8.0, gsz8.0),
        ptr_u64,
    );
    let eq = g.emit_binop(gb, BinaryOp::Eq, gp, ext_p, bool_ty);
    let (gfs, gfl) = g.push_extra(&[gp.0, gsz8.0, gsz8.0]);
    g.emit(gb, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, gfs, gfl), unit_ty);
    g.blocks[gb.index()].term = Terminator::Return(Some(eq));
    g.analyze_cfg_and_escapes();
    g.recompute_uses();

    let gst = run_partial_escape_analysis(&mut g, &NoCallees);
    assert_eq!(gst.scalarized, 0);
    assert_eq!(gst.stack_promoted, 0);
    assert!(
        g.insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::HeapAlloc),
        "S1: ptr::eq against external pointer must block heap elimination"
    );
}

#[test]
fn test_v3_m4_pea_cold_branch_allocation_sinking_partial_escape() {
    // Pattern: `let err = Box::new((line, col)); if ok != 0 { free(err); return line + col } else { return err_ptr as u64 }`
    // Hot path (`ok != 0`) must execute ZERO heap allocations; cold path (`ok == 0`) materializes
    // `HeapAlloc` on demand and writes back both fields!
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(3);
    let mut f = Function::new("pea_sink_cold_error", abi, u64_ty, types);
    let ok_flag = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let line = f.add_param(u64_ty, ValueFact::Unknown, 1);
    let col = f.add_param(u64_ty, ValueFact::Unknown, 2);

    let bb0 = f.new_block();
    let bb_hot = f.new_block();
    let bb_cold = f.new_block();
    f.blocks[bb_cold.index()].is_cold = true;

    let sz16 = f.emit_scalar(bb0, 16, u64_ty);
    let al8 = f.emit_scalar(bb0, 8, u64_ty);
    let zero = f.emit_scalar(bb0, 0, u64_ty);
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: None,
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p = f.emit(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz16.0, al8.0),
        ptr_u64,
    );
    f.emit_store(bb0, AliasDomain::unique(0), p, 0, line, unit_ty);
    let p8 = f.emit(bb0, InstRec::field_addr(AliasDomain::unique(0), p, 8), ptr_u64);
    f.emit_store(bb0, AliasDomain::unique(0), p8, 0, col, unit_ty);
    let is_ok = f.emit_binop(bb0, BinaryOp::Ne, ok_flag, zero, bool_ty);
    f.blocks[bb0.index()].term =
        Terminator::branch(is_ok, JumpTarget::empty(bb_hot), JumpTarget::empty(bb_cold));

    // Hot branch: reads both fields, frees box, returns `line + col`.
    let hl = f.emit_load(bb_hot, AliasDomain::unique(0), p, 0, u64_ty);
    let hc = f.emit_load(bb_hot, AliasDomain::unique(0), p8, 0, u64_ty);
    let hsum = f.emit_binop(bb_hot, BinaryOp::Add, hl, hc, u64_ty);
    let (fs, fl) = f.push_extra(&[p.0, sz16.0, al8.0]);
    f.emit(bb_hot, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
    f.blocks[bb_hot.index()].term = Terminator::Return(Some(hsum));

    // Cold branch: escapes `p` via `PtrToInt` (or returning `Box`), and reads field 8 first to
    // prove materialized writebacks are live in `bb_cold`.
    let cold_c = f.emit_load(bb_cold, AliasDomain::unique(0), p8, 0, u64_ty);
    let p_int = f.emit_cast(bb_cold, CastKind::Transmute, p, u64_ty);
    let cold_res = f.emit_binop(bb_cold, BinaryOp::BitXor, cold_c, p_int, u64_ty);
    f.blocks[bb_cold.index()].term = Terminator::Return(Some(cold_res));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let st = run_partial_escape_analysis(&mut f, &NoCallees);
    assert_eq!(st.sunk_allocs, 1, "must sink allocation into cold branch");
    assert_eq!(st.frees_eliminated, 1, "hot-path HeapFree must be eliminated");
    verify_function(&f).expect("sunk allocation IR valid");

    // Hot path (`ok_flag = 1`): 0 heap allocations, exact `line + col = 30`.
    let hot_ev = eval_function(
        &f,
        &[
            EvalValue::Scalar(1),
            EvalValue::Scalar(12),
            EvalValue::Scalar(18),
        ],
        &HashMap::default(),
    )
    .unwrap();
    assert_eq!(hot_ev.value, EvalValue::Scalar(30));
    assert_eq!(
        hot_ev.stats.heap_allocs_executed, 0,
        "hot path must perform 0 heap allocations after sinking!"
    );

    // Cold path (`ok_flag = 0`): exactly 1 heap allocation materialized on demand!
    let cold_ev = eval_function(
        &f,
        &[
            EvalValue::Scalar(0),
            EvalValue::Scalar(12),
            EvalValue::Scalar(18),
        ],
        &HashMap::default(),
    )
    .unwrap();
    assert_eq!(cold_ev.stats.heap_allocs_executed, 1);
    assert_ne!(cold_ev.value, EvalValue::Scalar(0));
}

#[test]
fn test_v3_m4_pea_sibling_oom_sinks_keep_dominator_snapshot_bounded() {
    let (types, word, ptr, _, flag, unit) = make_m4_types();
    let mut f = Function::new("sibling_oom_sinks", FunctionAbi::direct(3), word, types);
    let choose = f.add_param(flag, ValueFact::Unknown, 0);
    let escape_choice = f.add_param(flag, ValueFact::Unknown, 1);
    let [entry, body, oom, hot, fork, cold_a, cold_b] =
        std::array::from_fn(|_| f.new_block());
    f.blocks[oom.index()].is_cold = true;
    f.blocks[cold_a.index()].is_cold = true;
    f.blocks[cold_b.index()].is_cold = true;

    let size = f.emit_scalar(entry, 16, word);
    let align = f.emit_scalar(entry, 8, word);
    let null = f.emit_scalar(entry, 0, ptr);
    let id = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: None,
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let alias = AliasDomain::unique(0);
    let object = f.emit(
        entry,
        InstRec::new(Opcode::HeapAlloc, alias, id, size.0, align.0),
        ptr,
    );
    let allocated = f.emit_binop(entry, BinaryOp::Ne, object, null, flag);
    f.set_term(
        entry,
        Terminator::branch(
            allocated,
            JumpTarget::empty(body),
            JumpTarget::empty(oom),
        ),
    );
    f.set_term(
        oom,
        Terminator::Trap {
            reason: TrapKind::UnwindAbort,
        },
    );

    let value = f.add_param(word, ValueFact::Unknown, 2);
    f.emit_store(body, alias, object, 0, value, unit);
    let tail = f.emit(body, InstRec::field_addr(alias, object, 8), ptr);
    f.emit_store(body, alias, tail, 0, value, unit);
    f.set_term(
        body,
        Terminator::branch(choose, JumpTarget::empty(hot), JumpTarget::empty(fork)),
    );
    let a = f.emit_load(hot, alias, object, 0, word);
    let b = f.emit_load(hot, alias, tail, 0, word);
    let sum = f.emit_binop(hot, BinaryOp::Add, a, b, word);
    let (free_args, free_len) = f.push_extra(&[object.0, size.0, align.0]);
    f.emit(
        hot,
        InstRec::new(Opcode::HeapFree, alias, 0, free_args, free_len),
        unit,
    );
    f.set_term(hot, Terminator::Return(Some(sum)));
    f.set_term(
        fork,
        Terminator::branch(
            escape_choice,
            JumpTarget::empty(cold_a),
            JumpTarget::empty(cold_b),
        ),
    );
    let escaped_a = f.emit_cast(cold_a, CastKind::Transmute, object, word);
    let escaped_b = f.emit_cast(cold_b, CastKind::Transmute, tail, word);
    f.set_term(cold_a, Terminator::Return(Some(escaped_a)));
    f.set_term(cold_b, Terminator::Return(Some(escaped_b)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let stats = run_partial_escape_analysis(&mut f, &NoCallees);
    assert_eq!(stats.sunk_allocs, 1, "one sunk candidate has two escape blocks");
    assert_eq!(
        f.insts()
            .iter()
            .filter(|rec| !rec.is_dead() && rec.op == Opcode::HeapAlloc)
            .count(),
        2,
        "each cold escape gets its own allocation"
    );
    verify_function(&f).expect("sibling sunk IR valid");

    let hot = eval_function(
        &f,
        &[EvalValue::Scalar(1), EvalValue::Scalar(0), EvalValue::Scalar(9)],
        &HashMap::default(),
    )
    .unwrap();
    assert_eq!(hot.value, EvalValue::Scalar(18));
    assert_eq!(hot.stats.heap_allocs_executed, 0);
    for escape_choice in [0, 1] {
        let mut memory = Memory::new();
        let cold = eval_function_with_memory(
            &f,
            &[
                EvalValue::Scalar(0),
                EvalValue::Scalar(escape_choice),
                EvalValue::Scalar(9),
            ],
            &HashMap::default(),
            &mut memory,
        )
        .unwrap();
        assert_eq!(cold.stats.heap_allocs_executed, 1);
        assert_eq!(memory.read_u64(cold.value.as_u64().unwrap()).unwrap(), 9);
    }
}

#[test]
fn test_v3_m4_pea_s2_never_sinks_into_deeper_loop() {
    // S2 guard: Allocation in preheader (`loop_depth = 0`) that escapes inside a loop body
    // (`loop_depth = 1`) MUST NOT be sunk into the loop!
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("pea_s2_no_loop_sink", abi, u64_ty, types);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 0);

    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_esc = f.new_block();
    let bb_exit = f.new_block();

    let sz8 = f.emit_scalar(bb0, 8, u64_ty);
    let zero = f.emit_scalar(bb0, 0, u64_ty);
    let one = f.emit_scalar(bb0, 1, u64_ty);
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p =
        f.emit(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz8.0, sz8.0), ptr_u64);
    f.emit_store(bb0, AliasDomain::unique(0), p, 0, n, unit_ty);
    let init_i = f.push_edge_args(&[zero]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, init_i));

    let i_bp = f.add_block_param(bb_hdr, u64_ty);
    let cond = f.emit_binop(bb_hdr, BinaryOp::Lt, i_bp, n, bool_ty);
    f.blocks[bb_hdr.index()].term =
        Terminator::branch(cond, JumpTarget::empty(bb_esc), JumpTarget::empty(bb_exit));

    // Inside loop body (`loop_depth = 1`): escapes `p` via opaque `Call`.
    let cid = f.add_callee(CalleeDecl::sysv(
        "external_sink".into(),
        FunctionAbi::fixed(vec![PassMode::Direct], PassMode::Ignore),
    ));
    let (as0, al0) = f.push_extra(&[p.0]);
    f.emit(bb_esc, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, as0, al0), unit_ty);
    let next_i = f.emit_binop(bb_esc, BinaryOp::Add, i_bp, one, u64_ty);
    let back_args = f.push_edge_args(&[next_i]);
    f.blocks[bb_esc.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, back_args));

    let (fs, fl) = f.push_extra(&[p.0, sz8.0, sz8.0]);
    f.emit(bb_exit, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(n));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    assert_eq!(f.blocks[bb0.index()].loop_depth, 0);
    assert!(f.blocks[bb_esc.index()].loop_depth >= 1);

    let st = run_partial_escape_analysis(&mut f, &NoCallees);
    assert_eq!(
        st.sunk_allocs, 0,
        "S2: PEA must NEVER sink a depth-0 HeapAlloc into a depth-1 loop body"
    );
    assert!(
        f.blocks[bb0.index()]
            .insts
            .iter()
            .any(|&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::HeapAlloc)
    );
}

#[test]
fn test_v3_m4_loop_carried_perceus_128b_scratch_and_s3_guards() {
    // Build a Tier 2 `nounwind` loop allocating a dynamic-size `GrowableBuf` (`size = buf_sz`)
    // each iteration, writing/reading `u64`, accumulating into `acc`, and freeing at end of loop.
    let build_loop_fn = |elem_needs_drop: bool, is_nounwind: bool, zst_elem: bool| -> Function {
        let (mut types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
        let elem_ty = if zst_elem {
            unit_ty
        } else {
            types.intern_int(IntegerWidth::W8, false)
        };
        let abi = FunctionAbi::direct(2);
        let mut f = Function::new("loop_perceus_buf", abi, u64_ty, types);
        let iters = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let buf_sz = f.add_param(u64_ty, ValueFact::Unknown, 1);
        f.compile_tier = CompileTier::Tier2Hot;
        f.is_nounwind = is_nounwind;

        let bb_pre = f.new_block();
        let bb_hdr = f.new_block();
        let bb_body = f.new_block();
        let bb_exit = f.new_block();

        let zero = f.emit_scalar(bb_pre, 0, u64_ty);
        let one = f.emit_scalar(bb_pre, 1, u64_ty);
        let al8 = f.emit_scalar(bb_pre, 8, u64_ty);
        let init_args = f.push_edge_args(&[zero, zero]);
        f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, init_args));

        let i_bp = f.add_block_param(bb_hdr, u64_ty);
        let acc_bp = f.add_block_param(bb_hdr, u64_ty);
        let cond = f.emit_binop(bb_hdr, BinaryOp::Lt, i_bp, iters, bool_ty);
        f.blocks[bb_hdr.index()].term =
            Terminator::branch(cond, JumpTarget::empty(bb_body), JumpTarget::empty(bb_exit));

        // Loop body: allocate `buf_sz` bytes (`GrowableBuf`), store `i + 3`, load back, free.
        let hid = f.add_heap_alloc(HeapAllocDecl {
            kind: HeapAllocKind::GrowableBuf,
            elem_ty: Some(elem_ty),
            zeroed: false,
            elem_needs_drop,
            elidable_std_alloc: true,
            alloc_sym: None,
        });
        let p = f.emit(
            bb_body,
            InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, buf_sz.0, al8.0),
            ptr_u64,
        );
        let three = f.emit_scalar(bb_body, 3, u64_ty);
        let val = f.emit_binop(bb_body, BinaryOp::Add, i_bp, three, u64_ty);
        f.emit_store(bb_body, AliasDomain::unique(0), p, 0, val, unit_ty);
        let got = f.emit_load(bb_body, AliasDomain::unique(0), p, 0, u64_ty);
        let (fs, fl) = f.push_extra(&[p.0, buf_sz.0, al8.0]);
        f.emit(bb_body, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
        let next_acc = f.emit_binop(bb_body, BinaryOp::Add, acc_bp, got, u64_ty);
        let next_i = f.emit_binop(bb_body, BinaryOp::Add, i_bp, one, u64_ty);
        let back_args = f.push_edge_args(&[next_i, next_acc]);
        f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, back_args));

        f.blocks[bb_exit.index()].term = Terminator::Return(Some(acc_bp));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        f
    };

    // 1. S3 guard checks: `elem_needs_drop`, `!is_nounwind`, and ZST `elem_ty` must all refuse!
    let mut f_drop = build_loop_fn(true, true, false);
    assert_eq!(run_loop_carried_perceus(&mut f_drop, &NoCallees), 0);

    let mut f_unwind = build_loop_fn(false, false, false);
    assert_eq!(run_loop_carried_perceus(&mut f_unwind, &NoCallees), 0);

    let mut f_zst = build_loop_fn(false, true, true);
    assert_eq!(run_loop_carried_perceus(&mut f_zst, &NoCallees), 0);

    // 2. Valid Tier 2 `nounwind` `GrowableBuf` loop -> hoisted with 128B inline stack scratch!
    let mut f_ok = build_loop_fn(false, true, false);
    let baseline_small = eval_function(
        &f_ok,
        &[EvalValue::Scalar(20), EvalValue::Scalar(64)],
        &HashMap::default(),
    )
    .unwrap();
    assert_eq!(baseline_small.stats.heap_allocs_executed, 20);

    let hoisted = run_loop_carried_perceus(&mut f_ok, &NoCallees);
    assert_eq!(hoisted, 1, "Tier 2 GrowableBuf loop must be hoisted");
    verify_function(&f_ok).expect("Loop-Carried Perceus IR must be verifier-clean");

    // <= 128B (`buf_sz = 64`): 20 iterations -> ZERO heap allocations!
    let opt_small = eval_function(
        &f_ok,
        &[EvalValue::Scalar(20), EvalValue::Scalar(64)],
        &HashMap::default(),
    )
    .unwrap();
    assert_eq!(opt_small.value, baseline_small.value);
    assert_eq!(
        opt_small.stats.heap_allocs_executed, 0,
        "<= 128B iterations must stay 100% on the inline 128B stack scratch (0 mallocs!)"
    );

    // > 128B (`buf_sz = 256`): 20 iterations -> ONLY 1 heap allocation (hoisted & reused)!
    let opt_large = eval_function(
        &f_ok,
        &[EvalValue::Scalar(20), EvalValue::Scalar(256)],
        &HashMap::default(),
    )
    .unwrap();
    assert_eq!(opt_large.value, baseline_small.value);
    assert_eq!(
        opt_large.stats.heap_allocs_executed, 1,
        "> 128B iterations must allocate once on iter 0 and reuse across all 20 iterations!"
    );
}

#[test]
fn test_v3_m4_owned_move_params_pea_forward_and_dse() {
    let (types, u64_ty, ptr_u64, _, _, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("owned_move_param_box_opt", abi, u64_ty, types);
    // Param 0: owned `Box<(u64, u64)>` (`owned_move_params = 1 << 0`), initially `SHARED_UNKNOWN`.
    // Param 1: arbitrary external `*mut u64` (`SHARED_UNKNOWN`).
    let p_box = f.add_param(ptr_u64, ValueFact::NonNull, 0);
    let p_ext = f.add_param(ptr_u64, ValueFact::Unknown, 1);
    f.inst_mut(p_box).alias = AliasDomain::SHARED_UNKNOWN;
    f.inst_mut(p_ext).alias = AliasDomain::SHARED_UNKNOWN;
    f.owned_move_params = 1u64 << 0;
    f.is_nounwind = true;

    let bb0 = f.new_block();
    let v42 = f.emit_scalar(bb0, 42, u64_ty);
    let v99 = f.emit_scalar(bb0, 99, u64_ty);
    let v777 = f.emit_scalar(bb0, 777, u64_ty);
    let sz16 = f.emit_scalar(bb0, 16, u64_ty);
    let al8 = f.emit_scalar(bb0, 8, u64_ty);

    // 1. Write `p_box.0 = 42`
    f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, p_box, 0, v42, unit_ty);
    // 2. Intervening `SHARED_UNKNOWN` write `*p_ext = 99` — must NOT block owned_move_params!
    f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, p_ext, 0, v99, unit_ty);
    // 3. Read `p_box.0` -> forwarded directly to `42`!
    let loaded = f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, p_box, 0, u64_ty);
    // 4. Write `p_box.1 = 777` right before `HeapFree(p_box)` -> dead store!
    let p_box_8 = f.append_inst(
        bb0,
        InstRec::field_addr(AliasDomain::SHARED_UNKNOWN, p_box, 8),
        ptr_u64,
        ValueFact::NonNull,
    );
    f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, p_box_8, 0, v777, unit_ty);
    let (fs, fl) = f.push_extra(&[p_box.0, sz16.0, al8.0]);
    f.emit(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, fs, fl), unit_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    // First verify `propagate_param_alias_domains` upgrades `p_box` and its memory ops to `Unique`.
    f.propagate_param_alias_domains();
    assert!(
        f.inst(p_box).alias.unique_index().is_some(),
        "owned_move_params pointer param must acquire Unique AliasDomain"
    );

    let pea_stats = run_partial_escape_analysis(&mut f, &NoCallees);
    assert_eq!(
        pea_stats.owned_param_loads_forwarded, 1,
        "load from owned_move_params must forward across SHARED_UNKNOWN store"
    );
    assert_eq!(
        pea_stats.owned_param_dead_stores, 2,
        "both unobserved stores to owned_move_params before HeapFree must be eliminated"
    );
    verify_function(&f).expect("owned_move_params PEA IR valid");
    // Only the external `*p_ext = 99` store should remain alive!
    let live_stores = f
        .insts()
        .iter()
        .filter(|r| !r.is_dead() && r.op == Opcode::Store)
        .count();
    assert_eq!(live_stores, 1, "only external store to p_ext must survive");
}

#[test]
fn owned_fields_use_both_the_pointer_offset_and_the_instruction_displacement() {
    use kfrc_cfg::eval::{Memory, eval_function_with_memory};

    for (base_off, store_off, load_off) in [(0, 8, 0), (0, 8, 8), (8, 0, 8), (8, 8, 16), (8, 8, 0)] {
        let (types, word, ptr, _, _, unit) = make_m4_types();
        let mut f = Function::new("owned_offsets", FunctionAbi::direct(1), word, types);
        let base = f.add_param(ptr, ValueFact::NonNull, 0);
        f.owned_move_params = 1;
        let bb = f.new_block();
        let alias = AliasDomain::unique(0);
        let a = f.emit_scalar(bb, 51, word);
        let b = f.emit_scalar(bb, 93, word);
        let address = f.emit(bb, InstRec::field_addr(alias, base, base_off), ptr);
        f.emit_store(bb, alias, base, 0, a, unit);
        f.emit_store(bb, alias, address, store_off, b, unit);
        let read = f.emit_load(bb, alias, base, load_off, word);
        f.set_term(bb, Terminator::Return(Some(read)));
        let run = |f: &Function| {
            let mut mem = Memory::new();
            let addr = mem.alloc(24, 8);
            mem.write_bytes(addr, &[0; 24]).unwrap();
            let args = [EvalValue::Scalar(addr)];
            let r = eval_function_with_memory(f, &args, &HashMap::default(), &mut mem).unwrap();
            (r.value, mem.read_bytes(addr, 24).unwrap().to_vec())
        };
        let expected = run(&f);
        run_partial_escape_analysis(&mut f, &NoCallees);
        verify_function(&f).unwrap();
        assert_eq!(run(&f), expected, "base={base_off} store={store_off} load={load_off}");
    }
}

#[test]
fn sink_replays_the_dynamic_address_only_on_the_escaping_path() {
    let (types, word, ptr, _, flag, _) = make_m4_types();
    let mut f = Function::new("indexed_escape", FunctionAbi::direct(2), ptr, types);
    let cond = f.add_param(flag, ValueFact::Unknown, 0);
    let index = f.add_param(word, ValueFact::Unknown, 1);
    let [entry, hot, cold] = std::array::from_fn(|_| f.new_block());
    let size = f.emit_scalar(entry, 16, word);
    let align = f.emit_scalar(entry, 8, word);
    let id = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: None,
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let alias = AliasDomain::unique(0);
    let base = f.emit(entry, InstRec::new(Opcode::HeapAlloc, alias, id, size.0, align.0), ptr);
    let element = f.emit(entry, InstRec::index_addr(alias, base, index, 8), ptr);
    f.set_term(entry, Terminator::branch(cond, JumpTarget::empty(hot), JumpTarget::empty(cold)));
    let null = f.emit_scalar(hot, 0, ptr);
    f.set_term(hot, Terminator::Return(Some(null)));
    f.set_term(cold, Terminator::Return(Some(element)));
    f.blocks[cold.index()].is_cold = true;
    f.analyze_cfg_and_escapes();
    let old = f.clone();
    let stats = run_partial_escape_analysis(&mut f, &NoCallees);
    verify_function(&f).unwrap();
    assert_eq!(stats.sunk_allocs, 1);
    let hot = eval_function(&f, &[EvalValue::Scalar(1), EvalValue::Scalar(0)], &HashMap::default()).unwrap();
    assert_eq!(hot.stats.heap_allocs_executed, 0);
    for i in [0, 1] {
        let args = [EvalValue::Scalar(0), EvalValue::Scalar(i)];
        let run = |f: &Function| eval_function(f, &args, &HashMap::default()).unwrap().value;
        assert_eq!(run(&f), run(&old));
    }
}


#[test]
fn partial_store_keeps_the_other_half_on_both_read_and_escape() {
    use kfrc_cfg::eval::{Memory, eval_function_with_memory};

    for (offset, escape) in [(0, false), (0, true), (4, false), (4, true)] {
        let (mut types, word, ptr, _, flag, unit) = make_m4_types();
        let half = types.intern_int(IntegerWidth::W32, false);
        let ret = if escape { ptr } else { half };
        let mut f = Function::new("heap_partial", FunctionAbi::direct(1), ret, types);
        let cond = f.add_param(flag, ValueFact::Unknown, 0);
        let entry = f.new_block();
        let size = f.emit_scalar(entry, 8, word);
        let id = f.add_heap_alloc(HeapAllocDecl {
            kind: HeapAllocKind::BoxedObject,
            elem_ty: None,
            zeroed: true,
            elem_needs_drop: false,
            elidable_std_alloc: true,
            alloc_sym: None,
        });
        let alias = AliasDomain::unique(0);
        let base = f.emit(entry, InstRec::new(Opcode::HeapAlloc, alias, id, size.0, size.0), ptr);
        let a = f.emit_scalar(entry, 0x1122_3344_5566_7788, word);
        let b = f.emit_scalar(entry, 0xdead_beef, half);
        f.emit_store(entry, alias, base, 0, a, unit);
        f.emit_store(entry, alias, base, offset, b, unit);
        if escape {
            let [hot, cold] = std::array::from_fn(|_| f.new_block());
            f.set_term(entry, Terminator::branch(cond, JumpTarget::empty(hot), JumpTarget::empty(cold)));
            let null = f.emit_scalar(hot, 0, ptr);
            f.set_term(hot, Terminator::Return(Some(null)));
            f.set_term(cold, Terminator::Return(Some(base)));
            f.blocks[cold.index()].is_cold = true;
        } else {
            let other = f.emit_load(entry, alias, base, 4 - offset, half);
            f.set_term(entry, Terminator::Return(Some(other)));
        }
        f.analyze_cfg_and_escapes();
        let eval = |f: &Function| {
            let mut mem = Memory::new();
            let args = [EvalValue::Scalar(0)];
            let r = eval_function_with_memory(f, &args, &HashMap::default(), &mut mem).unwrap();
            let v = r.value.as_u64().unwrap();
            if escape { mem.read_u64(v).unwrap() } else { v }
        };
        let expected = eval(&f);
        let stats = run_partial_escape_analysis(&mut f, &NoCallees);
        verify_function(&f).unwrap();
        if escape {
            assert_eq!(stats.sunk_allocs, 1);
            let hot = eval_function(&f, &[EvalValue::Scalar(1)], &HashMap::default()).unwrap();
            assert_eq!(hot.stats.heap_allocs_executed, 0);
        } else {
            assert_eq!(stats.scalarized, 1);
        }
        assert_eq!(eval(&f), expected, "offset={offset} escape={escape}");
    }
}


#[test]
fn test_v3_m4_owned_move_params_loop_carried_perceus_preheader_seed() {
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("owned_seed_loop_perceus", abi, u64_ty, types);
    f.compile_tier = CompileTier::Tier2Hot;
    f.is_nounwind = true;
    // Param 0: owned incoming 256B heap buffer; Param 1: loop trip count `n`.
    let p_owned = f.add_param(ptr_u64, ValueFact::NonNull, 0);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 1);
    f.owned_move_params = 1u64 << 0;

    let bb_pre = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_exit = f.new_block();

    let zero = f.emit_scalar(bb_pre, 0, u64_ty);
    let one = f.emit_scalar(bb_pre, 1, u64_ty);
    let sz256 = f.emit_scalar(bb_pre, 256, u64_ty);
    let al8 = f.emit_scalar(bb_pre, 8, u64_ty);
    // Preheader frees the incoming owned 256B buffer right before entering the loop!
    let (pfs, pfl) = f.push_extra(&[p_owned.0, sz256.0, al8.0]);
    let pre_free = f.emit(
        bb_pre,
        InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, pfs, pfl),
        unit_ty,
    );
    let pre_args = f.push_edge_args(&[zero, zero]);
    f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, pre_args));

    let i_bp = f.add_block_param(bb_hdr, u64_ty);
    let acc_bp = f.add_block_param(bb_hdr, u64_ty);
    let cmp = f.emit_binop(bb_hdr, BinaryOp::Lt, i_bp, n, bool_ty);
    let exit_args = f.push_edge_args(&[acc_bp]);
    f.blocks[bb_hdr.index()].term =
        Terminator::branch(cmp, JumpTarget::empty(bb_body), JumpTarget::new(bb_exit, exit_args));

    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::GrowableBuf,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let buf = f.emit(
        bb_body,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(1), hid, sz256.0, al8.0),
        ptr_u64,
    );
    f.emit_store(bb_body, AliasDomain::unique(1), buf, 0, i_bp, unit_ty);
    let v = f.emit_load(bb_body, AliasDomain::unique(1), buf, 0, u64_ty);
    let (fs, fl) = f.push_extra(&[buf.0, sz256.0, al8.0]);
    f.emit(bb_body, InstRec::new(Opcode::HeapFree, AliasDomain::unique(1), 0, fs, fl), unit_ty);
    let next_acc = f.emit_binop(bb_body, BinaryOp::Add, acc_bp, v, u64_ty);
    let next_i = f.emit_binop(bb_body, BinaryOp::Add, i_bp, one, u64_ty);
    let back_args = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, back_args));

    let res_bp = f.add_block_param(bb_exit, u64_ty);
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(res_bp));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let hoisted = run_loop_carried_perceus(&mut f, &NoCallees);
    assert_eq!(hoisted, 1, "loop must recycle preheader-freed owned buffer");
    assert!(
        f.inst(pre_free).is_dead(),
        "preheader HeapFree of owned_move_param must be eliminated when recycled as loop seed"
    );
    assert_eq!(
        f.live_slot_count(),
        0,
        "recycled owned_move_param seed must not allocate a 128B stack scratch slot"
    );
    verify_function(&f).expect("owned-seed Loop-Carried Perceus IR valid");
}

#[test]
fn test_v3_m4_frozen_ref_params_alias_propagation_and_heapfwd() {
    let (mut types, u64_ty, ptr_u64, _, _, unit_ty) = make_m4_types();
    let opaque_adt = types.intern_adt("OpaqueFreezeStruct", 16, 8);
    let ref_opaque = types.intern_thin_ref(opaque_adt, Mutability::Not);
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("frozen_ref_heapfwd", abi, u64_ty, types);
    // Param 0: `&OpaqueFreezeStruct` (builder gave `SHARED_UNKNOWN`, frontend proves `Freeze`!).
    let p_frozen = f.add_param(ref_opaque, ValueFact::NonNull, 0);
    let p_ext = f.add_param(ptr_u64, ValueFact::Unknown, 1);
    f.inst_mut(p_frozen).alias = AliasDomain::SHARED_UNKNOWN;
    f.inst_mut(p_ext).alias = AliasDomain::SHARED_UNKNOWN;
    f.frozen_ref_params = 1u64 << 0;

    let bb0 = f.new_block();
    let sz8 = f.emit_scalar(bb0, 8, u64_ty);
    let v7 = f.emit_scalar(bb0, 7, u64_ty);
    // Derived field address and load from `p_frozen` (initially `SHARED_UNKNOWN`).
    let f_addr = f.append_inst(
        bb0,
        InstRec::field_addr(AliasDomain::SHARED_UNKNOWN, p_frozen, 8),
        ptr_u64,
        ValueFact::NonNull,
    );
    let direct_ld = f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, f_addr, 0, u64_ty);
    // Temporary heap clone of `f_addr` with an intervening `SHARED_UNKNOWN` store `*p_ext = 7`!
    let tmp =
        f.emit(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), 0, sz8.0, sz8.0), ptr_u64);
    let (cs, cl) = f.push_extra(&[tmp.0, f_addr.0, sz8.0]);
    f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, cs, cl), unit_ty);
    f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, p_ext, 0, v7, unit_ty);
    let clone_ld = f.emit_load(bb0, AliasDomain::unique(0), tmp, 0, u64_ty);
    let (fs, fl) = f.push_extra(&[tmp.0, sz8.0, sz8.0]);
    f.emit(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl), unit_ty);
    let sum = f.emit_binop(bb0, BinaryOp::Add, direct_ld, clone_ld, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(sum));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    f.propagate_param_alias_domains();
    assert!(f.inst(p_frozen).alias.is_frozen_or_const());
    assert!(f.inst(f_addr).alias.is_frozen_or_const());
    assert!(f.inst(direct_ld).alias.is_frozen_or_const());

    let fwd = kfrc_cfg::opt::loops::heap_opt::run_heapfwd(&mut f);
    assert_eq!(
        fwd, 1,
        "heapfwd must forward frozen_ref_params clone even across intervening SHARED_UNKNOWN store"
    );
    verify_function(&f).expect("frozen_ref_params heapfwd IR valid");
}

#[test]
fn test_v3_m4_frontend_call_heap_allocs_growable_buf_and_needs_drop() {
    use kfrc_body::{
        BodyBuilder, LocalId, Operand, Place,
        Terminator as BodyTerm,
    };

    let (mut types, u64_ty, _, ptr_u8, _, _) = make_m4_types();
    let drop_elem_ty = types.intern_adt("alloc::string::String", 24, 8);
    let fn_ty = types.intern(
        TypeShape::FunctionItem {
            name: "__rust_alloc".to_owned(),
        },
        Some(SizeAlign { size: 0, align: 1 }),
    );
    let abi = FunctionAbi::direct(2);
    let mut b = BodyBuilder::new("raw_vec_string_alloc", abi.clone(), types);
    let ret_local = b.add_unnamed(ptr_u8, Mutability::Mut);
    let sz_local = b.add_unnamed(u64_ty, Mutability::Not);
    let al_local = b.add_unnamed(u64_ty, Mutability::Not);
    b.set_arg_count(2);

    let alloc_callee = b.add_function(fn_ty, "__rust_alloc".to_owned(), abi);
    // Inject authoritative frontend `HeapAllocDecl` for `RawVec<String>` (`GrowableBuf`,
    // `elem_ty: Some(String)`, `elem_needs_drop: true`) on block 0.
    let expected_decl = HeapAllocDecl {
        kind: HeapAllocKind::GrowableBuf,
        elem_ty: Some(drop_elem_ty),
        zeroed: false,
        elem_needs_drop: true,
        elidable_std_alloc: true,
        alloc_sym: None,
    };
    b.record_call_heap_alloc(kfrc_body::BlockId(0), expected_decl);
    b.finish_block(
        BodyTerm::Call {
            callee: Operand::Constant(alloc_callee),
            args: vec![
                Operand::Copy(Place::local(sz_local)),
                Operand::Copy(Place::local(al_local)),
            ],
            destination: Place::local(ret_local),
            target: Some(kfrc_body::BlockId(1)),
            unwind: kfrc_body::UnwindAction::Unreachable,
        },
        false,
    );
    b.finish_block(BodyTerm::Return, false);
    assert_eq!(ret_local, LocalId(0));

    let body = b.finish();
    let func = kfrc_cfg::build::build_function(&body).expect("build_function");
    verify_function(&func).expect("built IR valid");

    let alloc_rec = func
        .insts()
        .iter()
        .find(|r| !r.is_dead() && r.op == Opcode::HeapAlloc)
        .expect("must emit Opcode::HeapAlloc");
    let got_decl = func.heap_alloc_decl(alloc_rec.aux);
    assert_eq!(got_decl.kind, HeapAllocKind::GrowableBuf);
    assert_eq!(got_decl.elem_ty, Some(drop_elem_ty));
    assert!(
        got_decl.elem_needs_drop,
        "frontend Ty::needs_drop=true must survive build_function into HeapAllocDecl"
    );
    assert!(got_decl.elidable_std_alloc);
}

#[test]
fn test_v3_m4_heap_free_and_owned_move_params_disable_nocapture() {
    let (types, u64_ty, ptr_u64, _, _, unit_ty) = make_m4_types();
    let abi = FunctionAbi::direct(1);
    let mut callee = Function::new("consume_and_free_box", abi, u64_ty, types);
    let p = callee.add_param(ptr_u64, ValueFact::NonNull, 0);
    let bb0 = callee.new_block();
    let sz16 = callee.emit_scalar(bb0, 16, u64_ty);
    let al8 = callee.emit_scalar(bb0, 8, u64_ty);
    let v = callee.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, p, 0, u64_ty);
    let (fs, fl) = callee.push_extra(&[p.0, sz16.0, al8.0]);
    callee.emit(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, fs, fl), unit_ty);
    callee.blocks[bb0.index()].term = Terminator::Return(Some(v));
    callee.analyze_cfg_and_escapes();
    callee.recompute_uses();

    let sum = FunctionSummary::compute(&callee);
    assert_eq!(
        sum.nocapture_mask & (1u64 << 0),
        0,
        "callee calling HeapFree(param0) MUST NOT mark param0 as nocapture (prevents free(stack_slot)!)"
    );
}
