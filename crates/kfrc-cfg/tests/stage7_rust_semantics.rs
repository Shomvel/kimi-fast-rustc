//! Stage 7 Rust High-Level Semantics & Miri/SB-TB Soundness Regression Suite (`rust-semantics.md`):
//! - A1: `RecordedTypes::is_freeze` (`&FreezeStruct` vs `!Freeze` `UnsafeCell` negative)
//! - A2: `inhabited_variants`, `scalar_validity` (L19 signed `NonZeroI32` negative), alignment `KnownBits` (raw ptr negative)
//! - A3: `SliceLen` non-ZST upper bound vs ZST `&[()]` negative
//! - A4: `Offset` & `Unchecked` arithmetic + ZST `Offset` eq negative + 0-trip loop speculation negative
//! - A5: `StorageLive`/`StorageDead` DSE & intra-block slot coloring + escaped-slot negative
//! - B1: `FieldPerm`, inline `Unique` preservation, `ReadOnlyEscaped` + post-inline `&mut` write negative
//! - B2: `Callee::Function` `GlobalAlloc` lowering + L46 nullable / zeroed / `> 256B` cap negatives

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    AggregateLayout, BinaryOp, BlockId as BodyBlockId, BodyBuilder, Callee, CastKind, ConstantKind,
    EnumLayout, FieldIndex, FieldLayout, FunctionAbi, IntegerWidth, LocalDecl, Mutability, Operand,
    PassMode, Place, RecordedTypes, ScalarValidRange, ScalarValidity, SizeAlign, StatementKind,
    TagEncoding, Terminator as BodyTerm, TypeShape, UnwindAction,
};
use kfrc_cfg::alias::{AliasDomain, EscapeState, write_may_clobber_read};
use kfrc_cfg::build::build_function;
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode,
    StackSlotDecl, Terminator, ValueFact, ValueId, decode_binop,
};
use kfrc_cfg::opt::forward::{MapCalleeProvider, NoCallees};
use kfrc_cfg::opt::lattice::solve_combined_lattice;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::memcpyopt::run_straight_line_overwrite_dse;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::SirFunction;
use kfrc_cfg::codegen::lower_to_x86_64;

fn base_types() -> (
    RecordedTypes,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
    kfrc_body::TyId,
) {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let bool_ty = types.intern_bool();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let usize_ty = types.intern_int(IntegerWidth::Pointer, false);
    (types, unit_ty, bool_ty, u8_ty, u64_ty, usize_ty)
}

#[test]
fn test_stage7_a1_is_freeze_positive_and_unsafecell_negative() {
    // Build two identical functions via BodyBuilder:
    //   fn read_twice(s: &MyStruct) -> u64 { let a = s.x; ext(); let b = s.x; a + b }
    // Case 1: `MyStruct` has `record_freeze` -> `&MyStruct` gets `AliasDomain::Frozen`,
    //         so the second load across `ext()` is eliminated (only 1 Load remains)!
    // Case 2: `CellStruct` does NOT have `record_freeze` (models `UnsafeCell`) ->
    //         `&CellStruct` stays `SHARED_UNKNOWN`, so BOTH loads MUST remain!
    for (is_freeze, name) in [(true, "FreezeStruct"), (false, "CellStruct")] {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let unit_ty = types.intern_unit();
        let adt_ty = types.intern(
            TypeShape::Adt {
                name: name.to_owned(),
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        types.record_aggregate(
            adt_ty,
            AggregateLayout {
                fields: vec![FieldLayout {
                    ty: u64_ty,
                    offset: 0,
                }],
                variants: vec![],
            },
        );
        if is_freeze {
            types.record_freeze(adt_ty);
        }
        let ref_adt_ty = types.intern_thin_ref(adt_ty, Mutability::Not);
        let mut bb = BodyBuilder::new(
            name,
            FunctionAbi::direct(1),
            types,
        );

        let ret_l = bb.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let param_l = bb.add_local(LocalDecl {
            ty: ref_adt_ty,
            mutability: Mutability::Not,
            name: None,
        });
        let a_l = bb.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let b_l = bb.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let tmp_u = bb.add_local(LocalDecl {
            ty: unit_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        bb.set_arg_count(1);

        let proj_deref_f0 = bb.add_projection(vec![
            kfrc_body::ProjectionElem::Deref,
            kfrc_body::ProjectionElem::Field(FieldIndex(0), u64_ty),
        ]);
        let ext_fn = bb.add_constant(kfrc_body::Constant {
            ty: unit_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: "ext_side_effect".to_owned(),
                abi: FunctionAbi::fixed(vec![], PassMode::Ignore),
            }),
        });

        bb.push_statement(StatementKind::Assign(
            Place::local(a_l),
            kfrc_body::Rvalue::Use(Operand::Copy(Place {
                local: param_l,
                projection: proj_deref_f0,
            })),
        ));
        bb.finish_block(
            BodyTerm::Call {
                callee: Operand::Constant(ext_fn),
                args: vec![],
                destination: Place::local(tmp_u),
                target: Some(BodyBlockId(1)),
                unwind: UnwindAction::Unreachable,
            },
            false,
        );
        bb.push_statement(StatementKind::Assign(
            Place::local(b_l),
            kfrc_body::Rvalue::Use(Operand::Copy(Place {
                local: param_l,
                projection: proj_deref_f0,
            })),
        ));
        bb.push_statement(StatementKind::Assign(
            Place::local(ret_l),
            kfrc_body::Rvalue::BinaryOp(
                BinaryOp::Add,
                Operand::Copy(Place::local(a_l)),
                Operand::Copy(Place::local(b_l)),
            ),
        ));
        bb.finish_block(BodyTerm::Return, false);
        let body = bb.finish();
        let func = build_function(&body).expect("build must succeed");

        // Param 0 alias check:
        if is_freeze {
            assert!(
                func.inst(func.param_values[0]).alias.is_frozen_or_const(),
                "A1: &FreezeStruct must receive AliasDomain::Frozen"
            );
        } else {
            assert!(
                func.inst(func.param_values[0]).alias.is_shared_unknown(),
                "A1 negative: &CellStruct (!Freeze / UnsafeCell) must stay SHARED_UNKNOWN"
            );
        }

        let (opt_f, _) = optimize_function(func, &NoCallees, OptConfig::default());
        let load_cnt = opt_f
            .insts()
            .iter()
            .filter(|r| !r.is_dead() && r.op == Opcode::Load)
            .count();
        if is_freeze {
            assert_eq!(
                load_cnt, 1,
                "A1: Frozen &FreezeStruct load must be reused across external call"
            );
        } else {
            assert_eq!(
                load_cnt, 2,
                "A1 negative: !Freeze &CellStruct must reload after external call"
            );
        }
    }
}

#[test]
fn test_stage7_a2_inhabited_variants_scalar_validity_and_align_known_bits() {
    let (mut types, _unit, bool_ty, u8_ty, u64_ty, usize_ty) = base_types();

    // 1. `inhabited_variants`: `Result<u64, Infallible>` has only variant 0 inhabited!
    let res_ty = types.intern_adt("Result<u64, Infallible>", 8, 8);
    types.record_semantic_enum(res_ty, vec![0, 1]);
    types.record_semantic_inhabited_variants(res_ty, vec![0]);
    types.enums.insert(
        res_ty,
        EnumLayout {
            tag: None,
            encoding: TagEncoding::Single {
                variant: 0,
                discriminant: 0,
            },
        },
    );

    // 2. Signed `NonZeroI32` (L19 negative: MUST NOT produce UnsignedRange { max: u32::MAX }!)
    let i32_ty = types.intern_int(IntegerWidth::W32, true);
    let nzi32_ty = types.intern_adt("core::num::NonZero<i32>", 4, 4);
    types.record_aggregate(
        nzi32_ty,
        AggregateLayout {
            fields: vec![FieldLayout {
                ty: i32_ty,
                offset: 0,
            }],
            variants: vec![],
        },
    );
    types.record_scalar_validity(
        nzi32_ty,
        ScalarValidity::Scalar(ScalarValidRange::new(32, 1, u128::from(u32::MAX)).unwrap()),
    );

    // 3. `&u64` (align 8 -> known_zero |= 7) vs `*const u64` (raw pointer -> known_zero == 0!)
    let ref_u64_ty = types.intern_thin_ref(u64_ty, Mutability::Not);
    let raw_u64_ty = types.intern_thin_ptr(u64_ty, Mutability::Not);

    let abi = FunctionAbi::direct(4);
    let mut f = Function::new("test_a2", abi, u64_ty, types);
    let p_res = f.add_param(res_ty, ValueFact::Unknown, 0);
    let p_nzi = f.add_param(nzi32_ty, ValueFact::Unknown, 0);
    let p_ref = f.add_param(ref_u64_ty, ValueFact::NonNull, 8);
    let p_raw = f.add_param(raw_u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    // Discriminant(p_res) -> must fold to constant 0!
    let disc = f.emit(bb0, InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, p_res.0, 0), u8_ty);
    // (p_ref as *const u64 as usize) & 7 == 0 -> must fold to constant 1!
    let ref_raw = f.emit_cast(bb0, CastKind::PtrToPtr, p_ref, raw_u64_ty);
    let ref_int = f.emit_cast(bb0, CastKind::IntToInt, ref_raw, usize_ty);
    let v7 = f.emit_scalar(bb0, 7, usize_ty);
    let v0 = f.emit_scalar(bb0, 0, usize_ty);
    let ref_rem = f.emit_binop(bb0, BinaryOp::BitAnd, ref_int, v7, usize_ty);
    let ref_aligned = f.emit_binop(bb0, BinaryOp::Eq, ref_rem, v0, bool_ty);
    // Raw pointer `(p_raw as usize) & 7 == 0` -> MUST NOT fold to 1!
    let raw_int = f.emit_cast(bb0, CastKind::IntToInt, p_raw, usize_ty);
    let raw_rem = f.emit_binop(bb0, BinaryOp::BitAnd, raw_int, v7, usize_ty);
    let raw_aligned = f.emit_binop(bb0, BinaryOp::Eq, raw_rem, v0, bool_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(v0));

    let lat = solve_combined_lattice(&mut f);
    assert_eq!(
        lat.values[disc.index()].as_const(),
        Some(0),
        "A2: single inhabited variant enum Discriminant must fold to 0"
    );
    assert_eq!(
        lat.values[ref_aligned.index()].as_const(),
        Some(1),
        "A2: (&u64 as usize) & 7 == 0 must fold to 1 via alignment KnownBits"
    );
    assert_eq!(
        lat.values[raw_aligned.index()].as_const(),
        None,
        "A2 negative: raw pointer (*const u64) must NOT assume alignment KnownBits"
    );
    // L19: Signed NonZeroI32 must be NonNull with umax == u64::MAX (NOT u32::MAX)!
    assert_eq!(
        f.fact(p_nzi),
        ValueFact::NonNull,
        "A2/L19 negative: signed NonZeroI32 must emit NonNull, NEVER UnsignedRange(u32::MAX)"
    );
}

#[test]
fn test_stage7_a3_slice_len_non_zst_upper_bound_vs_zst_negative() {
    let (mut types, unit_ty, _bool, _u8, u64_ty, usize_ty) = base_types();
    let slice_u64 = types.intern(TypeShape::Slice { element: u64_ty }, None);
    let ref_slice_u64 = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: slice_u64,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let slice_zst = types.intern(TypeShape::Slice { element: unit_ty }, None);
    let ref_slice_zst = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: slice_zst,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );

    let abi = FunctionAbi::fixed(vec![PassMode::Pair, PassMode::Pair], PassMode::Direct);
    let mut f = Function::new("test_a3", abi, usize_ty, types);
    let p_u64 = f.add_param(ref_slice_u64, ValueFact::Unknown, 0);
    let p_zst = f.add_param(ref_slice_zst, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let len_u64 =
        f.emit(bb0, InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, p_u64.0, 0), usize_ty);
    let len_zst =
        f.emit(bb0, InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, p_zst.0, 0), usize_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(len_u64));

    let _ = solve_combined_lattice(&mut f);
    assert_eq!(
        f.fact(len_u64),
        ValueFact::UnsignedRange {
            min: 0,
            max: (i64::MAX as u64) / 8,
        },
        "A3: SliceLen(&[u64]) must get 0..=isize::MAX / 8"
    );
    assert_eq!(
        f.fact(len_zst),
        ValueFact::Unknown,
        "A3 negative: ZST SliceLen(&[()]) must stay Unknown/Bottom (may be up to usize::MAX)"
    );
}

#[test]
fn test_stage7_a4_offset_unchecked_and_zst_offset_and_zero_trip_licm_negatives() {
    let (mut types, unit_ty, bool_ty, _u8, u64_ty, usize_ty) = base_types();
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Not);
    let ptr_zst = types.intern_thin_ptr(unit_ty, Mutability::Not);

    let abi = FunctionAbi::direct(4);
    let mut f = Function::new("test_a4", abi, bool_ty, types);
    let p_u64 = f.add_param(ptr_u64, ValueFact::NonNull, 0);
    let p_zst = f.add_param(ptr_zst, ValueFact::NonNull, 0);
    let a = f.add_param(usize_ty, ValueFact::Unknown, 0);
    let b = f.add_param(usize_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    // 1. Offset(non_null, a) preserves NonNull!
    let off_a = f.emit_binop(bb0, BinaryOp::Offset, p_u64, a, ptr_u64);
    let off_b = f.emit_binop(bb0, BinaryOp::Offset, p_u64, b, ptr_u64);
    // 2. Non-ZST `Offset(p_u64, a) == Offset(p_u64, b)` -> folds to `a == b`!
    let eq_u64 = f.emit_binop(bb0, BinaryOp::Eq, off_a, off_b, bool_ty);
    // 3. ZST `Offset(p_zst, a) == Offset(p_zst, b)` -> MUST NOT fold to `a == b`!
    let zoff_a = f.emit_binop(bb0, BinaryOp::Offset, p_zst, a, ptr_zst);
    let zoff_b = f.emit_binop(bb0, BinaryOp::Offset, p_zst, b, ptr_zst);
    let eq_zst = f.emit_binop(bb0, BinaryOp::Eq, zoff_a, zoff_b, bool_ty);
    // 4. `AddUnchecked(a, 1)` proves result >= 1!
    let c1 = f.add_const(ConstData::Scalar(1));
    let v1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        usize_ty,
        ValueFact::Const(1),
    );
    let add_u = f.emit_binop(bb0, BinaryOp::AddUnchecked, a, v1, usize_ty);
    // Combine eq_u64 and eq_zst so neither is DCE'd.
    let res = f.emit_binop(bb0, BinaryOp::BitXor, eq_u64, eq_zst, bool_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(res));

    let lat = solve_combined_lattice(&mut f);
    assert_eq!(f.fact(off_a), ValueFact::UnsignedRange { min: 1, max: u64::MAX });
    assert_eq!(
        f.fact(add_u),
        ValueFact::UnsignedRange {
            min: 1,
            max: u64::MAX,
        },
        "A4: AddUnchecked(a, 1) must prove result >= 1"
    );
    let _ = lat;

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    // In `opt_f`, `eq_u64` simplified to comparing `a` and `b` directly (no `Offset` on `p_u64`),
    // while ZST `Offset` on `p_zst` MUST still be present!
    let mut saw_u64_offset = false;
    let mut saw_zst_offset = false;
    for blk in &opt_f.blocks {
        for &v in &blk.insts {
            let r = opt_f.inst(v);
            if !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Offset {
                if opt_f.ty(v) == ptr_u64 {
                    saw_u64_offset = true;
                } else if opt_f.ty(v) == ptr_zst {
                    saw_zst_offset = true;
                }
            }
        }
    }
    assert!(
        !saw_u64_offset,
        "A4: Non-ZST Offset(p_u64, a) == Offset(p_u64, b) must fold to a == b"
    );
    assert!(
        saw_zst_offset,
        "A4 negative: ZST Offset(p_zst, a) == Offset(p_zst, b) must NOT fold to a == b"
    );

    // 5. Negative (0-trip speculation): `AddUnchecked` inside a guarded loop body MUST NOT hoist
    //    into the preheader!
    let (types2, _u, bool2, _u8, u64_2, _) = base_types();
    let abi2 = FunctionAbi::direct(2);
    let mut lf = Function::new("test_a4_no_spec_hoist", abi2, u64_2, types2);
    let n = lf.add_param(u64_2, ValueFact::Unknown, 0);
    let x = lf.add_param(u64_2, ValueFact::Unknown, 0);
    let pre = lf.new_block();
    let hdr = lf.new_block();
    let body = lf.new_block();
    let exit = lf.new_block();
    let v0 = lf.emit_scalar(pre, 0, u64_2);
    let v1 = lf.emit_scalar(pre, 1, u64_2);
    let pre_args = lf.push_edge_args(&[v0, v0]);
    lf.blocks[pre.index()].term = Terminator::Goto(JumpTarget::new(hdr, pre_args));
    let iv = lf.add_block_param(hdr, u64_2);
    let acc = lf.add_block_param(hdr, u64_2);
    let cond = lf.emit_binop(hdr, BinaryOp::Lt, iv, n, bool2);
    lf.blocks[hdr.index()].term =
        Terminator::branch(cond, JumpTarget::empty(body), JumpTarget::empty(exit));
    // Loop-invariant `AddUnchecked(x, 1)` inside conditional `body` (may execute 0 times when n == 0!)
    let inv_unchecked = lf.emit_binop(body, BinaryOp::AddUnchecked, x, v1, u64_2);
    let acc2 = lf.emit_binop(body, BinaryOp::Add, acc, inv_unchecked, u64_2);
    let iv2 = lf.emit_binop(body, BinaryOp::Add, iv, v1, u64_2);
    let back_args = lf.push_edge_args(&[iv2, acc2]);
    lf.blocks[body.index()].term = Terminator::Goto(JumpTarget::new(hdr, back_args));
    lf.blocks[exit.index()].term = Terminator::Return(Some(acc));
    lf.analyze_cfg_and_escapes();

    let (opt_lf, _) = optimize_function(lf, &NoCallees, OptConfig::default());
    // Entry block (preheader before the `n == 0` guard) must NOT contain `AddUnchecked`!
    let pre_has_unchecked = opt_lf.blocks[0].insts.iter().any(|&v| {
        let r = opt_lf.inst(v);
        !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::AddUnchecked
    });
    assert!(
        !pre_has_unchecked,
        "A4 negative: AddUnchecked in 0-trip loop body must NOT be speculatively hoisted above guard"
    );
}

#[test]
fn test_stage7_a5_storage_live_dead_dse_and_slot_coloring_and_escaped_negative() {
    let (mut types, unit_ty, _bool, _u8, u64_ty, _) = base_types();
    let arr64_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 8,
        },
        Some(SizeAlign {
            size: 64,
            align: 8,
        }),
    );
    let ptr_arr_ty = types.intern(
        TypeShape::PlaceAddress { pointee: arr64_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi::direct(1);

    // 1. DSE test: `Store(slot0, x); StorageDead(slot0)` kills the unread tail store on unescaped slot,
    //    while escaped slot1 keeps its store!
    let mut f = Function::new("test_a5_dse", abi.clone(), u64_ty, types.clone());
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let s0 = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1 = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::local(0), s0.0, 0, 0), unit_ty);
    let a0 = f.emit_slot_addr(bb0, s0, AliasDomain::local(0), ptr_arr_ty);
    let st0 = f.emit_store(bb0, AliasDomain::local(0), a0, 0, x, unit_ty);
    f.emit(bb0, InstRec::new(Opcode::StorageDead, AliasDomain::local(0), s0.0, 0, 0), unit_ty);
    // Escaped slot s1:
    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::local(1), s1.0, 0, 0), unit_ty);
    let a1 = f.emit_slot_addr(bb0, s1, AliasDomain::local(1), ptr_arr_ty);
    f.emit(bb0, InstRec::new(Opcode::Escape, AliasDomain::local(1), 0, a1.0, 0), unit_ty);
    let st1 = f.emit_store(bb0, AliasDomain::local(1), a1, 0, x, unit_ty);
    f.emit(bb0, InstRec::new(Opcode::StorageDead, AliasDomain::local(1), s1.0, 0, 0), unit_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(x));
    f.analyze_cfg_and_escapes();

    let removed = run_straight_line_overwrite_dse(&mut f);
    assert_eq!(removed, 1, "A5: StorageDead must kill unread store on unescaped slot0");
    assert!(f.inst(st0).is_dead(), "unescaped slot0 store must be dead");
    assert!(!f.inst(st1).is_dead(), "A5 negative: escaped slot1 store must survive");

    // 2. Intra-block slot coloring: two disjoint 64B slots with paired StorageLive/StorageDead
    //    must share stack space (local_frame_bytes <= 64, vs 128 when overlapping)!
    let build_two_slots = |disjoint: bool| -> u32 {
        let mut g = Function::new("test_a5_color", abi.clone(), u64_ty, types.clone());
        let p = g.add_param(u64_ty, ValueFact::Unknown, 0);
        let sa = g.add_slot(StackSlotDecl {
            ty: arr64_ty,
            size: 64,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let sb = g.add_slot(StackSlotDecl {
            ty: arr64_ty,
            size: 64,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let bb = g.new_block();
        g.emit(bb, InstRec::new(Opcode::StorageLive, AliasDomain::local(0), sa.0, 0, 0), unit_ty);
        let aa = g.emit_slot_addr(bb, sa, AliasDomain::local(0), ptr_arr_ty);
        g.emit_store(bb, AliasDomain::local(0), aa, 0, p, unit_ty);
        let la = g.emit_load(bb, AliasDomain::local(0), aa, 0, u64_ty);
        if disjoint {
            g.emit(bb, InstRec::new(Opcode::StorageDead, AliasDomain::local(0), sa.0, 0, 0), unit_ty);
        }
        g.emit(bb, InstRec::new(Opcode::StorageLive, AliasDomain::local(1), sb.0, 0, 0), unit_ty);
        let ab = g.emit_slot_addr(bb, sb, AliasDomain::local(1), ptr_arr_ty);
        g.emit_store(bb, AliasDomain::local(1), ab, 0, la, unit_ty);
        let lb = g.emit_load(bb, AliasDomain::local(1), ab, 0, u64_ty);
        g.emit(bb, InstRec::new(Opcode::StorageDead, AliasDomain::local(1), sb.0, 0, 0), unit_ty);
        if !disjoint {
            g.emit(bb, InstRec::new(Opcode::StorageDead, AliasDomain::local(0), sa.0, 0, 0), unit_ty);
        }
        g.blocks[bb.index()].term = Terminator::Return(Some(lb));
        g.analyze_cfg_and_escapes();
        let lir = lower_sir_to_lir(SirFunction::new(g)).expect("A5 L-IR seal must succeed");
        // StorageLive/StorageDead must be 100% erased in L-IR!
        assert!(lir.insts().iter().all(|r| r.is_dead() || !matches!(r.op, Opcode::StorageLive | Opcode::StorageDead)));
        let mfunc = lower_to_x86_64(&lir);
        mfunc.mfunc.local_frame_bytes
    };
    let frame_disjoint = build_two_slots(true);
    let frame_overlap = build_two_slots(false);
    assert!(
        frame_disjoint < frame_overlap,
        "A5: disjoint [StorageLive, StorageDead] slots ({frame_disjoint}B) must share stack frame vs overlapping ({frame_overlap}B)"
    );
}

#[test]
fn test_stage7_b1_read_only_escaped_and_inline_unique_and_post_inline_mut_write_negative() {
    // 1. ReadOnlyEscaped alias semantics:
    //    `ro_escaped` local blocks DSE (`is_escaped == true`) while allowing LoadElim across
    //    unrelated writes (`write_may_clobber_read(SHARED_UNKNOWN, Local(0), esc) == false`)!
    let mut esc = EscapeState::EMPTY;
    esc.mark_ro_escaped(AliasDomain::local(0));
    assert!(
        AliasDomain::local(0).is_escaped(esc),
        "B1: ReadOnlyEscaped must still count as escaped for DSE"
    );
    assert!(
        !AliasDomain::local(0).is_mut_escaped(esc),
        "B1: ReadOnlyEscaped must NOT count as mutably escaped"
    );
    assert!(
        !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, AliasDomain::local(0), esc),
        "B1: External SHARED_UNKNOWN write cannot clobber ReadOnlyEscaped Local(0)"
    );
    assert!(
        write_may_clobber_read(AliasDomain::local(0), AliasDomain::local(0), esc),
        "B1: Direct write to Local(0) itself still clobbers Local(0)"
    );

    // 2. Post-inline `&mut` write negative (SB/TB):
    //    Caller has `x: &mut u64` (`Unique(0)`), calls `read_ref(&*x)` (whose param is `Frozen(0)`),
    //    then writes `*x = 99`, then reads `*x` again -> MUST read 99, NEVER stale value from inlined `read_ref`!
    let (mut types, unit_ty, _bool, _u8, u64_ty, _) = base_types();
    let ref_u64 = types.intern_thin_ref(u64_ty, Mutability::Not);
    let mut_u64 = types.intern_thin_ref(u64_ty, Mutability::Mut);

    let abi1 = FunctionAbi::direct(1);
    let mut callee = Function::new("read_ref", abi1.clone(), u64_ty, types.clone());
    let cp = callee.add_param(ref_u64, ValueFact::NonNull, 8);
    callee.inst_mut(cp).alias = AliasDomain::frozen(0);
    let cbb = callee.new_block();
    let cld = callee.emit_load(cbb, AliasDomain::frozen(0), cp, 0, u64_ty);
    callee.blocks[cbb.index()].term = Terminator::Return(Some(cld));
    callee.analyze_cfg_and_escapes();

    let mut caller = Function::new("mut_after_inline_ref", abi1.clone(), u64_ty, types);
    let p = caller.add_param(mut_u64, ValueFact::NonNull, 8);
    caller.inst_mut(p).alias = AliasDomain::unique(0);
    let bb = caller.new_block();
    let cid = caller.add_callee(CalleeDecl {
        symbol: "read_ref".into(),
        abi: abi1,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (s, l) = caller.push_extra(&[p.0]);
    let before_val = caller.emit(bb, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, s, l), u64_ty);
    let v99 = caller.emit_scalar(bb, 99, u64_ty);
    caller.emit_store(bb, AliasDomain::unique(0), p, 0, v99, unit_ty);
    let after_val = caller.emit_load(bb, AliasDomain::unique(0), p, 0, u64_ty);
    let sum = caller.emit_binop(bb, BinaryOp::Add, before_val, after_val, u64_ty);
    caller.blocks[bb.index()].term = Terminator::Return(Some(sum));
    caller.analyze_cfg_and_escapes();

    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    summaries.insert("read_ref".into(), FunctionSummary::compute(&callee));
    bodies.insert("read_ref".into(), callee);
    let provider = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    let (opt_f, stats) = optimize_function(caller, &provider, OptConfig::default());
    assert_eq!(stats.forward.calls_inlined, 1, "read_ref must inline");
    // Evaluate with initial memory `*p = 10`: MUST return `10 + 99 = 109` (NOT `10 + 10 = 20`)!
    let mut mem = kfrc_cfg::eval::Memory::new();
    let addr = mem.alloc(8, 8);
    mem.write_u64(addr, 10).unwrap();
    let empty_callees = HashMap::default();
    let out = kfrc_cfg::eval::eval_function_with_memory(
        &opt_f,
        &[kfrc_cfg::eval::EvalValue::Scalar(addr)],
        &empty_callees,
        &mut mem,
    )
    .expect("eval must succeed");
    assert_eq!(
        out.value,
        kfrc_cfg::eval::EvalValue::Scalar(109),
        "B1 negative: post-inline *p = 99 write must be observed (10 + 99 = 109), never stale Frozen cache!"
    );
}

#[test]
fn test_stage7_b2_real_mir_global_alloc_function_lowering_and_l46_soundness() {
    // 1. Small non-escaping `Callee::Function { symbol: "__rust_alloc" }` (64B, align 8) + `__rust_dealloc`
    //    must lower to HeapAlloc/HeapFree AND promote to StackSlot!
    // 2. Large `512B` (> 256B cap) OR `__rust_alloc_zeroed` (`aux=1`) must NOT wrongly promote;
    //    `__rust_alloc_zeroed` must lower back to `Call(__rust_alloc_zeroed)` with `ValueFact::Unknown`!
    let build_alloc_fn = |alloc_sym: &str, size: u64, with_null_check: bool| -> Function {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let usize_ty = types.intern_int(IntegerWidth::Pointer, false);
        let unit_ty = types.intern_unit();
        let ptr_u8 = types.intern_thin_ptr(u8_ty, Mutability::Mut);
        let mut bb = BodyBuilder::new(
            alloc_sym,
            FunctionAbi::direct(0),
            types,
        );

        let ret_l = bb.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let ptr_l = bb.add_local(LocalDecl {
            ty: ptr_u8,
            mutability: Mutability::Mut,
            name: None,
        });
        let tmp_u = bb.add_local(LocalDecl {
            ty: unit_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        bb.set_arg_count(0);

        let c_alloc = bb.add_constant(kfrc_body::Constant {
            ty: unit_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: alloc_sym.to_owned(),
                abi: FunctionAbi::direct(2),
            }),
        });
        let c_dealloc = bb.add_constant(kfrc_body::Constant {
            ty: unit_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: "__rust_dealloc".to_owned(),
                abi: FunctionAbi::fixed(
            vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            PassMode::Ignore,
        ),
            }),
        });
        let c_sz = bb.add_constant(kfrc_body::Constant {
            ty: usize_ty,
            kind: ConstantKind::Scalar(u128::from(size)),
        });
        let c_al = bb.add_constant(kfrc_body::Constant {
            ty: usize_ty,
            kind: ConstantKind::Scalar(8),
        });
        let c_42 = bb.add_constant(kfrc_body::Constant {
            ty: u8_ty,
            kind: ConstantKind::Scalar(42),
        });
        let c_0 = bb.add_constant(kfrc_body::Constant {
            ty: u64_ty,
            kind: ConstantKind::Scalar(0),
        });
        let proj_deref = bb.add_projection(vec![kfrc_body::ProjectionElem::Deref]);

        bb.finish_block(
            BodyTerm::Call {
                callee: Operand::Constant(c_alloc),
                args: vec![Operand::Constant(c_sz), Operand::Constant(c_al)],
                destination: Place::local(ptr_l),
                target: Some(BodyBlockId(1)),
                unwind: UnwindAction::Unreachable,
            },
            false,
        );
        if with_null_check {
            // Cast ptr to u64 and return it (escapes / observes nullability!).
            bb.push_statement(StatementKind::Assign(
                Place::local(ret_l),
                kfrc_body::Rvalue::Cast(
                    CastKind::IntToInt,
                    Operand::Copy(Place::local(ptr_l)),
                    u64_ty,
                ),
            ));
            bb.finish_block(BodyTerm::Return, false);
        } else {
            bb.push_statement(StatementKind::Assign(
                Place {
                    local: ptr_l,
                    projection: proj_deref,
                },
                kfrc_body::Rvalue::Use(Operand::Constant(c_42)),
            ));
            bb.push_statement(StatementKind::Assign(
                Place::local(ret_l),
                kfrc_body::Rvalue::Use(Operand::Constant(c_0)),
            ));
            bb.finish_block(
                BodyTerm::Call {
                    callee: Operand::Constant(c_dealloc),
                    args: vec![
                        Operand::Copy(Place::local(ptr_l)),
                        Operand::Constant(c_sz),
                        Operand::Constant(c_al),
                    ],
                    destination: Place::local(tmp_u),
                    target: Some(BodyBlockId(2)),
                    unwind: UnwindAction::Unreachable,
                },
                false,
            );
            bb.finish_block(BodyTerm::Return, false);
        }
        build_function(&bb.finish()).expect("build_function must succeed")
    };

    // A matching ABI and a suggestive suffix are not allocator metadata.
    let other = build_alloc_fn("user_exchange_malloc", 64, false);
    assert!(
        other
            .callees
            .iter()
            .any(|c| c.symbol == "user_exchange_malloc")
    );
    assert!(
        !other
            .insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::HeapAlloc)
    );

    // Case 1: Small 64B `__rust_alloc` + `__rust_dealloc` -> recognized as HeapAlloc & promoted to StackSlot!
    let f_small = build_alloc_fn("__rust_alloc", 64, false);
    assert!(
        f_small
            .insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::HeapAlloc && !f_small.heap_alloc_decl(r.aux).zeroed),
        "B2: Callee::Function __rust_alloc must lower to non-zeroed Opcode::HeapAlloc"
    );
    let (opt_small, _stats_small) = optimize_function(f_small, &NoCallees, OptConfig::default());
    assert!(
        opt_small
            .insts()
            .iter()
            .all(|r| r.is_dead() || r.op != Opcode::HeapAlloc),
        "B2: small non-escaping 64B __rust_alloc must promote to stack or elide"
    );

    // Case 2: Large 512B (> 256B cap) must NOT promote to stack!
    let f_large = build_alloc_fn("__rust_alloc", 512, false);
    let (opt_large, _) = optimize_function(f_large, &NoCallees, OptConfig::default());
    let lir_large = lower_sir_to_lir(SirFunction::new(opt_large)).expect("seal large");
    assert!(
        lir_large.callees.iter().any(|c| c.symbol == "__rust_alloc"),
        "B2 negative: > 256B allocation must remain on heap (__rust_alloc)"
    );

    // Case 3: `__rust_alloc_zeroed` (`aux=1`) must preserve `ValueFact::Unknown` and lower back to `__rust_alloc_zeroed`!
    let f_zeroed = build_alloc_fn("__rust_alloc_zeroed", 64, true);
    let alloc_v = f_zeroed
        .insts()
        .iter()
        .enumerate()
        .find(|(_, r)| !r.is_dead() && r.op == Opcode::HeapAlloc && f_zeroed.heap_alloc_decl(r.aux).zeroed)
        .map(|(i, _)| ValueId(i as u32))
        .expect("B2: __rust_alloc_zeroed must lower to zeroed HeapAlloc");
    assert_eq!(
        f_zeroed.fact(alloc_v),
        ValueFact::Unknown,
        "B2/L46 negative: __rust_alloc_zeroed is fallible and must NOT stamp NonNull"
    );
    let (opt_zeroed, _) = optimize_function(f_zeroed, &NoCallees, OptConfig::default());
    let lir_zeroed = lower_sir_to_lir(SirFunction::new(opt_zeroed)).expect("seal zeroed");
    assert!(
        lir_zeroed
            .callees
            .iter()
            .any(|c| c.symbol == "__rust_alloc_zeroed"),
        "B2/L46: retained __rust_alloc_zeroed must lower back to __rust_alloc_zeroed"
    );
}

#[test]
fn assume_refines_later_uses_without_constraining_the_bypass() {
    let (types, unit, boolean, _, word, _) = base_types();
    let mut f = Function::new("scoped_assume", FunctionAbi::direct(2), word, types);
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let flag = f.add_param(boolean, ValueFact::Unknown, 0);
    let [entry, checked, bypass] = std::array::from_fn(|_| f.new_block());
    let target = |block| JumpTarget::empty(block);
    f.set_term(entry, Terminator::branch(flag, target(checked), target(bypass)));
    let literal = |f: &mut Function, n: u64| {
        let c = f.add_const(ConstData::Scalar(n.into()));
        f.append_inst(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word, ValueFact::Const(n))
    };
    let one = literal(&mut f, 1);
    let limit = literal(&mut f, 200);
    let test = f.emit_binop(checked, BinaryOp::Lt, x, limit, boolean);
    let add = |f: &mut Function, bb| f.emit_binop(bb, BinaryOp::Add, x, one, word);
    let before = add(&mut f, checked);
    f.emit(checked, InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, test.0, 0), unit);
    let after = add(&mut f, checked);
    let other = add(&mut f, bypass);
    f.set_term(checked, Terminator::Return(Some(after)));
    f.set_term(bypass, Terminator::Return(Some(other)));
    solve_combined_lattice(&mut f);
    let bounded = ValueFact::UnsignedRange { min: 1, max: 200 };
    assert_eq!(f.fact(after), bounded);
    for v in [x, before, other] { assert_ne!(f.fact(v), bounded); }
    assert!(!matches!(f.fact(x), ValueFact::UnsignedRange { max: 199, .. }));
}

#[test]
fn round_down_slice_bound_uses_the_same_dividend() {
    let (types, _, _, _, word, _) = base_types();
    let mut f = Function::new("round_down_bound", FunctionAbi::direct(2), word, types);
    let bb = f.new_block();
    let max = isize::MAX as u64;
    let x = f.add_param(word, ValueFact::UnsignedRange { min: 0, max }, 0);
    let y = f.add_param(word, ValueFact::Unknown, 0);
    let three = f.emit_scalar(bb, 3, word);
    let bin = |f: &mut Function, op, a: ValueId, b: ValueId| f.emit_binop(bb, op, a, b, word);
    let rem = bin(&mut f, BinaryOp::Rem, x, three);
    let rounded = bin(&mut f, BinaryOp::Sub, x, rem);
    let unrelated = bin(&mut f, BinaryOp::Sub, y, rem);
    f.set_term(bb, Terminator::Return(Some(rounded)));
    solve_combined_lattice(&mut f);
    assert_eq!(f.fact(rounded), ValueFact::UnsignedRange { min: 0, max: max - max % 3 });
    assert_eq!(f.fact(unrelated), ValueFact::Unknown);
}

#[test]
fn returning_cold_calls_discount_work_without_changing_control_flow() {
    for (explicit_path, cold_target) in [(false, false), (true, false), (false, true)] {
        let (types, unit, ..) = base_types();
        let abi = FunctionAbi::fixed(vec![], PassMode::Ignore);
        let mut body = BodyBuilder::new("caller", abi.clone(), types);
        let dst = body.add_local(LocalDecl {
            ty: unit,
            mutability: Mutability::Mut,
            name: None,
        });
        let target = body.add_constant(kfrc_body::Constant {
            ty: unit,
            kind: ConstantKind::Function(Callee::Function {
                symbol: "effect".into(),
                abi,
            }),
        });
        if explicit_path {
            body.mark_cold_path();
        }
        body.record_callee_hints(
            "effect".into(),
            kfrc_body::CalleeHints {
                noreturn: false,
                cold: cold_target,
                ..Default::default()
            },
        );
        body.finish_block(
            BodyTerm::Call {
                callee: Operand::Constant(target),
                args: vec![],
                destination: Place::local(dst),
                target: Some(BodyBlockId(1)),
                unwind: UnwindAction::Unreachable,
            },
            false,
        );
        body.finish_block(BodyTerm::Return, false);
        let body = body.finish();
        assert!(!body.blocks[1].cold_path_hint);
        let f = build_function(&body).unwrap();
        let (f, _) = optimize_function(f, &NoCallees, OptConfig::pre_opt_fast());
        assert!(
            f.blocks
                .iter()
                .any(|b| matches!(b.term, Terminator::Return(_)))
        );
        assert!(
            f.blocks
                .iter()
                .filter(|b| b
                    .insts
                    .iter()
                    .any(|&v| f.inst(v).op == Opcode::Call && !f.inst(v).is_dead()))
                .all(|b| !b.is_cold)
        );
        let sum = FunctionSummary::compute(&f);
        assert!(sum.calls_external);
        assert_eq!(sum.residual_cold_cost > 0, explicit_path || cold_target);
    }
}


#[test]
fn wide_switch_preserves_high_bits_even_for_the_zero_fast_path() {
    use kfrc_body::{Constant, Rvalue, SwitchTargets};
    use kfrc_cfg::eval::{EvalValue, eval_function};
    let high = 1u128 << 100;
    for signed in [false, true] {
        for keys in [&[0][..], &[high | 7], &[0, 7, high | 7, u128::MAX, 1 << 127]] {
            let mut types = RecordedTypes::new();
            let wide = types.intern_shape(TypeShape::Int { width: IntegerWidth::W128, signed });
            let byte = types.intern_shape(TypeShape::Int { width: IntegerWidth::W8, signed: false });
            let mut body = BodyBuilder::new("wide_switch", FunctionAbi::direct(1), types);
            let [out, arg] = [byte, wide].map(|ty| body.add_local(LocalDecl {
                ty, mutability: Mutability::Mut, name: None,
            }));
            body.set_arg_count(1);
            let cases = keys.iter().enumerate().map(|(i, &k)| (k, BodyBlockId(i as u32 + 1))).collect();
            body.finish_block(BodyTerm::SwitchInt {
                discriminant: Operand::Copy(Place::local(arg)),
                targets: SwitchTargets { cases, otherwise: BodyBlockId(keys.len() as u32 + 1) },
            }, false);
            for i in 0..=keys.len() {
                let c = body.add_constant(Constant { ty: byte, kind: ConstantKind::Scalar(i as u128) });
                body.push_statement(StatementKind::Assign(Place::local(out), Rvalue::Use(Operand::Constant(c))));
                body.finish_block(BodyTerm::Return, false);
            }
            let before = build_function(&body.finish()).unwrap();
            let (after, _) = optimize_function(before.clone(), &NoCallees, Default::default());
            for f in [&before, &after] {
                for x in [0, 7, high, high | 7, 1 << 64, 1 << 127, u128::MAX, u64::MAX as u128] {
                    let expected = keys.iter().position(|&k| k == x).unwrap_or(keys.len());
                    let got = eval_function(f, &[EvalValue::Scalar128(x)], &Default::default()).unwrap();
                    assert_eq!(got.value, EvalValue::Scalar(expected as u64), "{x:x} {keys:?}");
                }
            }
        }
    }
}

#[test]
fn branch_expectation_marks_only_the_low_probability_returning_edge() {
    for expected in [false, true] {
        let (types, unit, boolean, ..) = base_types();
        let mut body = BodyBuilder::new("hint", FunctionAbi::fixed(
            vec![PassMode::Direct],
            PassMode::Ignore,
        ), types);
        let local = |ty| LocalDecl { ty, mutability: Mutability::Mut, name: None };
        body.add_local(local(unit));
        let arg = body.add_local(local(boolean));
        let result = body.add_local(local(boolean));
        body.set_arg_count(1);
        body.push_statement(StatementKind::Assign(Place::local(result),
            kfrc_body::Rvalue::Expect(Operand::Copy(Place::local(arg)), expected)));
        body.finish_block(BodyTerm::SwitchInt {
            discriminant: Operand::Copy(Place::local(result)),
            targets: kfrc_body::SwitchTargets { cases: vec![(0, BodyBlockId(1))], otherwise: BodyBlockId(2) },
        }, false);
        body.finish_block(BodyTerm::Return, false);
        body.finish_block(BodyTerm::Return, false);
        let f = build_function(&body.finish()).unwrap();
        let Terminator::Branch { then_target, else_target, .. } = f.blocks[0].term else { panic!("branch lost") };
        for (value, edge) in [(true, then_target), (false, else_target)] {
            let b = &f.blocks[edge.block.index()];
            assert_eq!(b.cold_path_hint, value != expected);
            assert!(!b.is_cold);
            assert!(matches!(b.term, Terminator::Return(_)));
        }
    }
}
