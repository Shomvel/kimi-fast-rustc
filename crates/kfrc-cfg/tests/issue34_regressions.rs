//! Regression tests for GitHub Issue #34 (tracking PR #33 `feat/cfg-v2`):
//! - C2: `run_semantic_bce` must reject signed `<` and float `<` guards for unsigned `BoundsCheck`
//! - C3: `slot_single_block_lifetime` extracted on exact post-lowering/post-`fsched` coordinates
//! - C5: `StorageLive`/`StorageDead` cleanup across `copy_fwd` and `run_sret_nrvo`
//! - C6 + P1: `post_lir::lir_cleanup` constant folding (`Const op Const`, `Cast`, `Select`, `Branch`)
//!   + strict `same_bank_and_scalar_width` + `is_pinned` guard
//! - C7: Field-level partial SROA rejects `Cast(Transmute)` field pointer provenance
//! - P3: `slice_cmp` `len == 1` fast path returns 0 directly without calling `memcmp`
//! - P4: 4x contiguous `Store(u64)` byte-splat promoted to AVX2 `VecUnary(Splat8)` / `Const(VecZero)`
//! - P6: Redundant `BitAnd(Cast(u8 -> u64), 0xff)` folded away in `forward/reduce.rs`

use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign,
    TypeShape,
};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, ValueId, encode_binop, encode_cast, inst_flags,
};
use kfrc_cfg_ir::target_features::TargetFeatureSet;
use kfrc_cfg_ir::verify::verify_function;
use kfrc_cfg_opt::forward::{NoCallees, fused_forward_reduce};
use kfrc_cfg_opt::loops::optimize_loops_and_heap_with_callees;
use kfrc_cfg_opt::lowering::{lower_sir_to_lir, post_lir::lir_cleanup};
use kfrc_cfg_opt::memcpyopt::{run_memcpyopt, run_store_merge, run_straight_line_overwrite_dse};
use kfrc_cfg_opt::reducers::run_slice_cmp;

#[path = "issue34_regressions/splats.rs"]
mod splats;

fn std_types() -> (
    RecordedTypes,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
) {
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let i64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let f64_ty = types.intern(
        TypeShape::Float { bits: 64 },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    (types, u8_ty, i32_ty, i64_ty, u64_ty, f64_ty, bool_ty, unit_ty, ptr_u8)
}

#[test]
fn test_c2_bce_rejects_signed_and_float_lt() {
    let (types, _u8, _i32, i64_ty, u64_ty, f64_ty, bool_ty, unit_ty, _ptr) = std_types();
    let abi_int = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let build_and_run = |signed_cmp: bool, use_float: bool| -> u32 {
        let cmp_ty = if use_float {
            f64_ty
        } else if signed_cmp {
            i64_ty
        } else {
            u64_ty
        };
        let mut f = Function::new("test_c2", abi_int.clone(), u64_ty, types.clone());
        let idx = f.add_param(cmp_ty, ValueFact::Unknown, 0);
        let len = f.add_param(cmp_ty, ValueFact::Unknown, 1);
        let bb0 = f.new_block();
        let bb_hdr = f.new_block();
        let bb_then = f.new_block();
        let bb_else = f.new_block();
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: RangeU32::EMPTY,
        });
        let mut cmp_rec = InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            idx.0,
            len.0,
        );
        if signed_cmp {
            cmp_rec.flags |= inst_flags::SIGNED;
        }
        let cond = f.append_inst(bb_hdr, cmp_rec, bool_ty, ValueFact::Unknown);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_then,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_else,
                args: RangeU32::EMPTY,
            },
        };
        f.append_inst(
            bb_then,
            InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, idx.0, len.0),
            unit_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_then.index()].term = Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: RangeU32::EMPTY,
        });
        let z0 = f.add_const(ConstData::Scalar(0));
        let zero = f.append_inst(
            bb_else,
            InstRec::new(Opcode::Const, AliasDomain::NONE, z0.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        f.blocks[bb_else.index()].term = Terminator::Return(Some(zero));
        f.analyze_cfg_and_escapes();
        let st = optimize_loops_and_heap_with_callees(&mut f, &NoCallees);
        st.bounds_checks_eliminated
    };

    assert_eq!(
        build_and_run(true, false),
        0,
        "C2: signed `<` must NEVER eliminate unsigned BoundsCheck"
    );
    assert_eq!(
        build_and_run(false, true),
        0,
        "C2: float `<` must NEVER eliminate unsigned BoundsCheck"
    );
    assert_eq!(
        build_and_run(false, false),
        1,
        "C2 positive: unsigned integer `<` must still eliminate dominated BoundsCheck"
    );
}

#[test]
fn test_c3_post_fsched_slot_lifetime_erases_markers_and_tracks_transmute() {
    let (mut types, _u8, _i32, _i64, u64_ty, _f64, _bool, unit_ty, ptr_u8) = std_types();
    let arr64_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 8,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("test_c3", abi, u64_ty, types);
    let p = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let s0 = f.add_slot(StackSlotDecl {
        ty: arr64_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::local(0), s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    // Transmute pointer and access AFTER StorageDead -> must invalidate single-block lifetime!
    let t0 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::local(0),
            encode_cast(CastKind::Transmute),
            a0.0,
            0,
        ),
        ptr_u8,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, t0.0, p.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageDead, AliasDomain::local(0), s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let ld = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, t0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(ld));
    f.analyze_cfg_and_escapes();

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("L-IR seal must succeed");
    assert!(
        lir.slot_single_block_lifetime[0].is_none(),
        "C3: access through Cast(Transmute) after StorageDead must invalidate single-block lifetime"
    );
    assert!(
        lir.insts()
            .iter()
            .all(|r| r.is_dead() || !matches!(r.op, Opcode::StorageLive | Opcode::StorageDead)),
        "C3: all StorageLive/StorageDead markers must be erased before sealing L-IR"
    );
}

#[test]
fn test_c5_copy_fwd_erases_stale_storage_dead() {
    let (mut types, _u8, _i32, _i64, u64_ty, _f64, _bool, unit_ty, ptr_u8) = std_types();
    // Use a 128-byte slot (> narrow-copy threshold) so `CopyBytes(dst_p, src_s, 128)` stays a
    // `CopyBytes` reading `src_s` after `copy_fwd` bypasses `mid_s`, directly testing C1/C5!
    let arr128_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 16,
        },
        Some(SizeAlign {
            size: 128,
            align: 8,
        }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("test_c5", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let dst_p = f.add_param(ptr_u8, ValueFact::NonNull, 1);
    let src_s = f.add_slot(StackSlotDecl {
        ty: arr128_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let mid_s = f.add_slot(StackSlotDecl {
        ty: arr128_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::local(0), src_s.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a_src = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), src_s.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    // Write 16 words so narrow-copy doesn't scalarize `src_s` (mirrors `Split<char>` 72B copy).
    let mut st_src = ValueId::NONE;
    for i in 0..16u32 {
        let st = f.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::local(0), i * 8, a_src.0, x.0),
            unit_ty,
            ValueFact::Unknown,
        );
        if i == 15 {
            st_src = st;
        }
    }
    let a_mid = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), mid_s.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let c128 = f.add_const(ConstData::Scalar(128));
    let n128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c128.0, 0, 0),
        u64_ty,
        ValueFact::Const(128),
    );
    let (e1, l1) = f.push_extra(&[a_mid.0, a_src.0, n128.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, e1, l1),
        unit_ty,
        ValueFact::Unknown,
    );
    let sd_src = f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageDead, AliasDomain::local(0), src_s.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (e2, l2) = f.push_extra(&[dst_p.0, a_mid.0, n128.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, e2, l2),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(x));
    f.analyze_cfg_and_escapes();

    let mc = run_memcpyopt(&mut f);
    assert!(mc.copies_forwarded >= 1, "copy_fwd should forward mid -> src");
    assert!(
        f.inst(sd_src).is_dead(),
        "C5: stale StorageDead(src) must be erased when copy_fwd extends src lifetime"
    );
    let dse_removed = run_straight_line_overwrite_dse(&mut f);
    assert_eq!(dse_removed, 0);
    assert!(
        !f.inst(st_src).is_dead(),
        "C1/C5: live store to src must survive DSE after copy_fwd"
    );
}

#[test]
fn test_c6_and_p1_post_lir_const_fold_and_l41_guards() {
    let (mut types, u8_ty, _i32, i64_ty, u64_ty, _f64, bool_ty, _unit, _ptr) = std_types();
    let tup16_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, u64_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("test_c6_p1", abi, u64_ty, types);
    let _p = f.add_param(u64_ty, ValueFact::Unknown, 0);
    // C6: u8 vs 16B tuple must NOT pass same_bank_and_scalar_width!
    assert!(
        !f.same_bank_and_scalar_width(u8_ty, tup16_ty),
        "C6: 1B u8 and 16B Tuple must not be width-compatible"
    );

    let bb0 = f.new_block();
    let bb_t = f.new_block();
    let bb_e = f.new_block();
    let c0 = f.add_const(ConstData::Scalar(0));
    let c1 = f.add_const(ConstData::Scalar(1));
    let cmax = f.add_const(ConstData::Scalar(u128::from(u64::MAX)));
    let v0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let v1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        i64_ty,
        ValueFact::Const(1),
    );
    let v0_i64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        i64_ty,
        ValueFact::Const(0),
    );
    let vmax = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cmax.0, 0, 0),
        u64_ty,
        ValueFact::Const(u64::MAX),
    );
    // `0 | u64::MAX` -> `u64::MAX`, then `0 > u64::MAX` -> `false` (P1 fastrand pattern)
    let or_v = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::BitOr, false, v0.0, vmax.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cmp_u = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::Gt, false, v0.0, or_v.0),
        bool_ty,
        ValueFact::Unknown,
    );
    // `1i64 < 0i64` -> `false`
    let cmp_s = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::Lt, true, v1.0, v0_i64.0),
        bool_ty,
        ValueFact::Unknown,
    );
    let combined = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::BitOr, false, cmp_u.0, cmp_s.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: combined,
        then_target: JumpTarget {
            block: bb_t,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_e,
            args: RangeU32::EMPTY,
        },
    };
    // Verify `bb_t` (dead branch) using `or_v` / `v0` does not cause DCE to kill live `v0`
    // that is still returned on the surviving `bb_e` branch!
    let dead_use = f.append_inst(
        bb_t,
        InstRec::binop(BinaryOp::Add, false, v0.0, v0.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_t.index()].term = Terminator::Return(Some(dead_use));
    f.blocks[bb_e.index()].term = Terminator::Return(Some(v0));
    f.analyze_cfg_and_escapes();

    let cfg_changed = lir_cleanup(&mut f);
    assert!(cfg_changed, "P1: Branch(Const) must fold to Goto");
    assert!(
        matches!(f.blocks[bb0.index()].term, Terminator::Goto(t) if t.block == bb_e),
        "P1: `0 > (0 | u64::MAX) || 1i64 < 0i64` must fold to false -> Goto(bb_e)"
    );
    verify_function(&f).expect("P1: DCE after Branch(Const) -> Goto must not kill live values");
}

#[test]
fn test_p3_slice_cmp_len1_returns_zero_without_memcmp() {
    let (types, _u8, i32_ty, _i64, u64_ty, _f64, _bool, _unit, ptr_u8) = std_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("test_p3", abi.clone(), i32_ty, types);
    let a = f.add_param(ptr_u8, ValueFact::NonNull, 0);
    let b = f.add_param(ptr_u8, ValueFact::NonNull, 1);
    let len = f.add_param(u64_ty, ValueFact::Unknown, 2);
    let bb0 = f.new_block();
    let cid = f.add_callee(CalleeDecl {
        symbol: "memcmp".to_owned(),
        abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (es, el) = f.push_extra(&[a.0, b.0, len.0]);
    let call_v = f.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        i32_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(call_v));
    f.analyze_cfg_and_escapes();

    let rewritten = run_slice_cmp(&mut f);
    assert_eq!(rewritten, 1);
    verify_function(&f).expect("P3: rewritten slice_cmp must verify");
    // Verify `bb_first` checks `len == 1` (`BinaryOp::Eq` with constant 1) before falling back.
    let has_len1_eq = f.blocks.iter().any(|blk| {
        blk.insts.iter().any(|&v| {
            let r = f.inst(v);
            !r.is_dead()
                && r.op == Opcode::BinOp
                && kfrc_cfg_ir::ir::decode_binop(r.aux) == BinaryOp::Eq
                && kfrc_cfg_ir::pointer::scalar_const_u64(&f, ValueId(r.b)) == Some(1)
        })
    });
    assert!(has_len1_eq, "P3: slice_cmp must include len == 1 fast path");
}

#[test]
fn test_p4_u64_splat_stores_promoted_to_avx2_vec256() {
    let (mut types, u8_ty, _i32, _i64, u64_ty, _f64, _bool, unit_ty, ptr_u8) = std_types();
    let arr32_ty = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 32,
        },
        Some(SizeAlign { size: 32, align: 32 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Ignore,
        c_variadic: false,
    };
    let mut f = Function::new("test_p4", abi, unit_ty, types);
    f.target_features = TargetFeatureSet::from_cpu_and_features(None, "+avx2");
    let b = f.add_param(u8_ty, ValueFact::Unknown, 0);
    let s0 = f.add_slot(StackSlotDecl {
        ty: arr32_ty,
        size: 32,
        align: 32,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1 = f.add_slot(StackSlotDecl {
        ty: arr32_ty,
        size: 32,
        align: 32,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    // 1. Dynamic byte splat `Mul(Cast(b), 0x0101_0101_0101_0101)` stored 4x 8B into s0
    let a0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let w = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            b.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let cm = f.add_const(ConstData::Scalar(0x0101_0101_0101_0101));
    let mult = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cm.0, 0, 0),
        u64_ty,
        ValueFact::Const(0x0101_0101_0101_0101),
    );
    let word = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::Mul, false, w.0, mult.0),
        u64_ty,
        ValueFact::Unknown,
    );
    for off in [0u32, 8, 16, 24] {
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::local(0), off, a0.0, word.0),
            unit_ty,
            ValueFact::Unknown,
        );
    }
    // 2. Repeated-byte constant `0x0f0f0f0f0f0f0f0f` stored 4x 8B into s1
    let a1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s1.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let c0f = f.add_const(ConstData::Scalar(0x0f0f_0f0f_0f0f_0f0f));
    let w0f = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0f.0, 0, 0),
        u64_ty,
        ValueFact::Const(0x0f0f_0f0f_0f0f_0f0f),
    );
    for off in [0u32, 8, 16, 24] {
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::local(1), off, a1.0, w0f.0),
            unit_ty,
            ValueFact::Unknown,
        );
    }
    f.blocks[bb0.index()].term = Terminator::Return(None);
    f.analyze_cfg_and_escapes();

    let merged = run_store_merge(&mut f);
    assert_eq!(merged, 2, "P4: both 4x 8B splats must promote to single Vec256 stores");
    let vec_splats = f.blocks[bb0.index()]
        .insts
        .iter()
        .filter(|&&v| {
            let r = f.inst(v);
            !r.is_dead() && r.op == Opcode::VecUnary && f.vec_width_bits(f.ty(v)) == Some(256)
        })
        .count();
    assert_eq!(vec_splats, 2, "P4: must emit two 256-bit VecUnary(Splat8) ops");
    verify_function(&f).expect("P4: promoted Vec256 stores must verify");
}

#[test]
fn test_p6_redundant_bitand_mask_folded() {
    let (types, u8_ty, _i32, _i64, u64_ty, _f64, _bool, _unit, _ptr) = std_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("test_p6", abi, u64_ty, types);
    let b = f.add_param(u8_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let w = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            b.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let cff = f.add_const(ConstData::Scalar(0xff));
    let m = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cff.0, 0, 0),
        u64_ty,
        ValueFact::Const(0xff),
    );
    let and1 = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::BitAnd, false, w.0, m.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let and2 = f.append_inst(
        bb0,
        InstRec::binop(BinaryOp::BitAnd, false, and1.0, m.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(and2));
    f.analyze_cfg_and_escapes();

    let (reduced, _st) = fused_forward_reduce(f, None, &NoCallees, false);
    let live_bitands = reduced.blocks[0]
        .insts
        .iter()
        .filter(|&&v| {
            let r = reduced.inst(v);
            !r.is_dead()
                && r.op == Opcode::BinOp
                && kfrc_cfg_ir::ir::decode_binop(r.aux) == BinaryOp::BitAnd
        })
        .count();
    assert_eq!(
        live_bitands, 0,
        "P6: redundant `((b: u8) as u64) & 0xff & 0xff` must fold with 0 BitAnd ops"
    );
}
