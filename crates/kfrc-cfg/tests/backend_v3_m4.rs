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
use kfrc_cfg::eval::{EvalValue, eval_function};
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, CompileTier, ConstData, Function, InstRec, JumpTarget, Opcode,
    RangeU32, Terminator, ValueFact, encode_binop, encode_cast,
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
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    (types, u64_ty, ptr_u64, ptr_u8, bool_ty, unit_ty)
}

#[test]
fn test_v3_m4_heap_alloc_decl_side_table_and_s1_elidable_guard() {
    assert_eq!(size_of::<AliasDomain>(), 1);
    assert_eq!(size_of::<InstRec>(), 16);

    let (types, u64_ty, ptr_u64, _, _, unit_ty) = make_m4_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("non_elidable_alloc", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    let c8 = f.add_const(ConstData::Scalar(8));
    let sz = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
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

    let p = f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz.0, sz.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p.0, x.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let loaded = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[p.0, sz.0, sz.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("pea_box_pair_scalarize", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    let c16 = f.add_const(ConstData::Scalar(16));
    let sz16 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0),
        u64_ty,
        ValueFact::Const(16),
    );
    let c8 = f.add_const(ConstData::Scalar(8));
    let al8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let null_ptr = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        ptr_u64,
        ValueFact::Const(0),
    );

    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: None,
        zeroed: true,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p = f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz16.0, al8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    // OOM null-check (`p != 0`) must NOT block PEA scalarization.
    let not_null = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ne),
            p.0,
            null_ptr.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let bb_use = f.new_block();
    let bb_oom = f.new_block();
    f.blocks[bb_oom.index()].is_cold = true;
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: not_null,
        then_target: JumpTarget {
            block: bb_use,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_oom,
            args: RangeU32::EMPTY,
        },
    };
    f.blocks[bb_oom.index()].term = Terminator::Unreachable;

    // Write only field 0 (`x`), leave field 8 unwritten (`zeroed: true` -> reads as 0).
    f.append_inst(
        bb_use,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p.0, x.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let f0 = f.append_inst(
        bb_use,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let p8 = f.append_inst(
        bb_use,
        InstRec::new(Opcode::FieldAddr, AliasDomain::unique(0), 8, p.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let f8 = f.append_inst(
        bb_use,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p8.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb_use,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            f0.0,
            f8.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[p.0, sz16.0, al8.0]);
    f.append_inst(
        bb_use,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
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
    let abi_fn = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Part A: `nocapture_mask = 1` callee -> PEA promotes `HeapAlloc` to a local `StackSlot`.
    let mut f = Function::new("pea_nocapture_stack", abi_fn.clone(), u64_ty, types.clone());
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let c8 = f.add_const(ConstData::Scalar(8));
    let sz8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p = f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz8.0, sz8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p.0, x.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let cid = f.add_callee(CalleeDecl {
        symbol: "read_only_observer".into(),
        abi: abi_fn.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (as0, al0) = f.push_extra(&[p.0]);
    let res = f.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, as0, al0),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[p.0, sz8.0, sz8.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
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
    let dl = dummy_callee.append_inst(
        dbb,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, dp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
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
    let abi2 = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut g = Function::new("pea_ptr_eq_guard", abi2, bool_ty, types);
    let ext_p = g.add_param(ptr_u64, ValueFact::Unknown, 0);
    let gb = g.new_block();
    let gc8 = g.add_const(ConstData::Scalar(8));
    let gsz8 = g.append_inst(
        gb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, gc8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let ghid = g.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let gp = g.append_inst(
        gb,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), ghid, gsz8.0, gsz8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let eq = g.append_inst(
        gb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Eq),
            gp.0,
            ext_p.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let (gfs, gfl) = g.push_extra(&[gp.0, gsz8.0, gsz8.0]);
    g.append_inst(
        gb,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, gfs, gfl),
        unit_ty,
        ValueFact::Unknown,
    );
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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("pea_sink_cold_error", abi, u64_ty, types);
    let ok_flag = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let line = f.add_param(u64_ty, ValueFact::Unknown, 1);
    let col = f.add_param(u64_ty, ValueFact::Unknown, 2);

    let bb0 = f.new_block();
    let bb_hot = f.new_block();
    let bb_cold = f.new_block();
    f.blocks[bb_cold.index()].is_cold = true;

    let c16 = f.add_const(ConstData::Scalar(16));
    let sz16 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0),
        u64_ty,
        ValueFact::Const(16),
    );
    let c8 = f.add_const(ConstData::Scalar(8));
    let al8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let zero = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: None,
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p = f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz16.0, al8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p.0, line.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let p8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::unique(0), 8, p.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p8.0, col.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let is_ok = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ne),
            ok_flag.0,
            zero.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_ok,
        then_target: JumpTarget {
            block: bb_hot,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_cold,
            args: RangeU32::EMPTY,
        },
    };

    // Hot branch: reads both fields, frees box, returns `line + col`.
    let hl = f.append_inst(
        bb_hot,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let hc = f.append_inst(
        bb_hot,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p8.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let hsum = f.append_inst(
        bb_hot,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            hl.0,
            hc.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[p.0, sz16.0, al8.0]);
    f.append_inst(
        bb_hot,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_hot.index()].term = Terminator::Return(Some(hsum));

    // Cold branch: escapes `p` via `PtrToInt` (or returning `Box`), and reads field 8 first to
    // prove materialized writebacks are live in `bb_cold`.
    let cold_c = f.append_inst(
        bb_cold,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p8.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let p_int = f.append_inst(
        bb_cold,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::Transmute),
            p.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let cold_res = f.append_inst(
        bb_cold,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitXor),
            cold_c.0,
            p_int.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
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
fn test_v3_m4_pea_s2_never_sinks_into_deeper_loop() {
    // S2 guard: Allocation in preheader (`loop_depth = 0`) that escapes inside a loop body
    // (`loop_depth = 1`) MUST NOT be sunk into the loop!
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("pea_s2_no_loop_sink", abi, u64_ty, types);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 0);

    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_esc = f.new_block();
    let bb_exit = f.new_block();

    let c8 = f.add_const(ConstData::Scalar(8));
    let sz8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let zero = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let one = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let p = f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz8.0, sz8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p.0, n.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let init_i = f.push_edge_args(&[zero]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: init_i,
    });

    let i_bp = f.add_block_param(bb_hdr, u64_ty);
    let cond = f.append_inst(
        bb_hdr,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            i_bp.0,
            n.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_hdr.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: bb_esc,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_exit,
            args: RangeU32::EMPTY,
        },
    };

    // Inside loop body (`loop_depth = 1`): escapes `p` via opaque `Call`.
    let cid = f.add_callee(CalleeDecl {
        symbol: "external_sink".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (as0, al0) = f.push_extra(&[p.0]);
    f.append_inst(
        bb_esc,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, as0, al0),
        unit_ty,
        ValueFact::Unknown,
    );
    let next_i = f.append_inst(
        bb_esc,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            i_bp.0,
            one.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[next_i]);
    f.blocks[bb_esc.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: back_args,
    });

    let (fs, fl) = f.push_extra(&[p.0, sz8.0, sz8.0]);
    f.append_inst(
        bb_exit,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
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
            types.intern(
                TypeShape::Int {
                    width: IntegerWidth::W8,
                    signed: false,
                },
                Some(SizeAlign { size: 1, align: 1 }),
            )
        };
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("loop_perceus_buf", abi, u64_ty, types);
        let iters = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let buf_sz = f.add_param(u64_ty, ValueFact::Unknown, 1);
        f.compile_tier = CompileTier::Tier2Hot;
        f.is_nounwind = is_nounwind;

        let bb_pre = f.new_block();
        let bb_hdr = f.new_block();
        let bb_body = f.new_block();
        let bb_exit = f.new_block();

        let c0 = f.add_const(ConstData::Scalar(0));
        let zero = f.append_inst(
            bb_pre,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        let c1 = f.add_const(ConstData::Scalar(1));
        let one = f.append_inst(
            bb_pre,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
            u64_ty,
            ValueFact::Const(1),
        );
        let c8 = f.add_const(ConstData::Scalar(8));
        let al8 = f.append_inst(
            bb_pre,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
            u64_ty,
            ValueFact::Const(8),
        );
        let init_args = f.push_edge_args(&[zero, zero]);
        f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: init_args,
        });

        let i_bp = f.add_block_param(bb_hdr, u64_ty);
        let acc_bp = f.add_block_param(bb_hdr, u64_ty);
        let cond = f.append_inst(
            bb_hdr,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Lt),
                i_bp.0,
                iters.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_body,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_exit,
                args: RangeU32::EMPTY,
            },
        };

        // Loop body: allocate `buf_sz` bytes (`GrowableBuf`), store `i + 3`, load back, free.
        let hid = f.add_heap_alloc(HeapAllocDecl {
            kind: HeapAllocKind::GrowableBuf,
            elem_ty: Some(elem_ty),
            zeroed: false,
            elem_needs_drop,
            elidable_std_alloc: true,
            alloc_sym: None,
        });
        let p = f.append_inst(
            bb_body,
            InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, buf_sz.0, al8.0),
            ptr_u64,
            ValueFact::Unknown,
        );
        let c3 = f.add_const(ConstData::Scalar(3));
        let three = f.append_inst(
            bb_body,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c3.0, 0, 0),
            u64_ty,
            ValueFact::Const(3),
        );
        let val = f.append_inst(
            bb_body,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                i_bp.0,
                three.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb_body,
            InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p.0, val.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let got = f.append_inst(
            bb_body,
            InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let (fs, fl) = f.push_extra(&[p.0, buf_sz.0, al8.0]);
        f.append_inst(
            bb_body,
            InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
            unit_ty,
            ValueFact::Unknown,
        );
        let next_acc = f.append_inst(
            bb_body,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                acc_bp.0,
                got.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let next_i = f.append_inst(
            bb_body,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                i_bp.0,
                one.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let back_args = f.push_edge_args(&[next_i, next_acc]);
        f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: back_args,
        });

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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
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
    let c42 = f.add_const(ConstData::Scalar(42));
    let v42 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c42.0, 0, 0),
        u64_ty,
        ValueFact::Const(42),
    );
    let c99 = f.add_const(ConstData::Scalar(99));
    let v99 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c99.0, 0, 0),
        u64_ty,
        ValueFact::Const(99),
    );
    let c777 = f.add_const(ConstData::Scalar(777));
    let v777 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c777.0, 0, 0),
        u64_ty,
        ValueFact::Const(777),
    );
    let c16 = f.add_const(ConstData::Scalar(16));
    let sz16 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0),
        u64_ty,
        ValueFact::Const(16),
    );
    let c8 = f.add_const(ConstData::Scalar(8));
    let al8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );

    // 1. Write `p_box.0 = 42`
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p_box.0, v42.0),
        unit_ty,
        ValueFact::Unknown,
    );
    // 2. Intervening `SHARED_UNKNOWN` write `*p_ext = 99` — must NOT block owned_move_params!
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p_ext.0, v99.0),
        unit_ty,
        ValueFact::Unknown,
    );
    // 3. Read `p_box.0` -> forwarded directly to `42`!
    let loaded = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p_box.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    // 4. Write `p_box.1 = 777` right before `HeapFree(p_box)` -> dead store!
    let p_box_8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 8, p_box.0, 0),
        ptr_u64,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p_box_8.0, v777.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[p_box.0, sz16.0, al8.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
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
fn test_v3_m4_owned_move_params_loop_carried_perceus_preheader_seed() {
    let (types, u64_ty, ptr_u64, _, bool_ty, unit_ty) = make_m4_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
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

    let c0 = f.add_const(ConstData::Scalar(0));
    let zero = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let one = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let c256 = f.add_const(ConstData::Scalar(256));
    let sz256 = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c256.0, 0, 0),
        u64_ty,
        ValueFact::Const(256),
    );
    let c8 = f.add_const(ConstData::Scalar(8));
    let al8 = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    // Preheader frees the incoming owned 256B buffer right before entering the loop!
    let (pfs, pfl) = f.push_extra(&[p_owned.0, sz256.0, al8.0]);
    let pre_free = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, pfs, pfl),
        unit_ty,
        ValueFact::Unknown,
    );
    let pre_args = f.push_edge_args(&[zero, zero]);
    f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: pre_args,
    });

    let i_bp = f.add_block_param(bb_hdr, u64_ty);
    let acc_bp = f.add_block_param(bb_hdr, u64_ty);
    let cmp = f.append_inst(
        bb_hdr,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            i_bp.0,
            n.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let exit_args = f.push_edge_args(&[acc_bp]);
    f.blocks[bb_hdr.index()].term = Terminator::Branch {
        cond: cmp,
        then_target: JumpTarget {
            block: bb_body,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_exit,
            args: exit_args,
        },
    };

    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::GrowableBuf,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let buf = f.append_inst(
        bb_body,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(1), hid, sz256.0, al8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_body,
        InstRec::new(Opcode::Store, AliasDomain::unique(1), 0, buf.0, i_bp.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let v = f.append_inst(
        bb_body,
        InstRec::new(Opcode::Load, AliasDomain::unique(1), 0, buf.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[buf.0, sz256.0, al8.0]);
    f.append_inst(
        bb_body,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(1), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
    let next_acc = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            acc_bp.0,
            v.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let next_i = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            i_bp.0,
            one.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: back_args,
    });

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
    let opaque_adt = types.intern(
        TypeShape::Adt {
            name: "OpaqueFreezeStruct".to_owned(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let ref_opaque = types.intern(
        TypeShape::Reference {
            pointee: opaque_adt,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("frozen_ref_heapfwd", abi, u64_ty, types);
    // Param 0: `&OpaqueFreezeStruct` (builder gave `SHARED_UNKNOWN`, frontend proves `Freeze`!).
    let p_frozen = f.add_param(ref_opaque, ValueFact::NonNull, 0);
    let p_ext = f.add_param(ptr_u64, ValueFact::Unknown, 1);
    f.inst_mut(p_frozen).alias = AliasDomain::SHARED_UNKNOWN;
    f.inst_mut(p_ext).alias = AliasDomain::SHARED_UNKNOWN;
    f.frozen_ref_params = 1u64 << 0;

    let bb0 = f.new_block();
    let c8 = f.add_const(ConstData::Scalar(8));
    let sz8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let c7 = f.add_const(ConstData::Scalar(7));
    let v7 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0),
        u64_ty,
        ValueFact::Const(7),
    );
    // Derived field address and load from `p_frozen` (initially `SHARED_UNKNOWN`).
    let f_addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 8, p_frozen.0, 0),
        ptr_u64,
        ValueFact::NonNull,
    );
    let direct_ld = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, f_addr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    // Temporary heap clone of `f_addr` with an intervening `SHARED_UNKNOWN` store `*p_ext = 7`!
    let tmp = f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), 0, sz8.0, sz8.0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let (cs, cl) = f.push_extra(&[tmp.0, f_addr.0, sz8.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, cs, cl),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p_ext.0, v7.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let clone_ld = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, tmp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = f.push_extra(&[tmp.0, sz8.0, sz8.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            direct_ld.0,
            clone_ld.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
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
        BodyBuilder, Callee, Constant, ConstantKind, LocalDecl, LocalId, Operand, Place,
        Terminator as BodyTerm,
    };

    let (mut types, u64_ty, _, ptr_u8, _, _) = make_m4_types();
    let drop_elem_ty = types.intern(
        TypeShape::Adt {
            name: "alloc::string::String".to_owned(),
        },
        Some(SizeAlign { size: 24, align: 8 }),
    );
    let fn_ty = types.intern(
        TypeShape::FunctionItem {
            name: "__rust_alloc".to_owned(),
        },
        Some(SizeAlign { size: 0, align: 1 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut b = BodyBuilder::new("raw_vec_string_alloc", abi.clone(), types);
    let ret_local = b.add_local(LocalDecl {
        ty: ptr_u8,
        mutability: Mutability::Mut,
        name: None,
    });
    let sz_local = b.add_local(LocalDecl {
        ty: u64_ty,
        mutability: Mutability::Not,
        name: None,
    });
    let al_local = b.add_local(LocalDecl {
        ty: u64_ty,
        mutability: Mutability::Not,
        name: None,
    });
    b.set_arg_count(2);

    let alloc_callee = b.add_constant(Constant {
        ty: fn_ty,
        kind: ConstantKind::Function(Callee::Function {
            symbol: "__rust_alloc".to_owned(),
            abi,
        }),
    });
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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut callee = Function::new("consume_and_free_box", abi, u64_ty, types);
    let p = callee.add_param(ptr_u64, ValueFact::NonNull, 0);
    let bb0 = callee.new_block();
    let c16 = callee.add_const(ConstData::Scalar(16));
    let sz16 = callee.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0),
        u64_ty,
        ValueFact::Const(16),
    );
    let c8 = callee.add_const(ConstData::Scalar(8));
    let al8 = callee.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let v = callee.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let (fs, fl) = callee.push_extra(&[p.0, sz16.0, al8.0]);
    callee.append_inst(
        bb0,
        InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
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
