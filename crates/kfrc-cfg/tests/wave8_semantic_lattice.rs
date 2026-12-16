//! Adversarial Rust Semantics Test Suite (`rust_semantic_lattice_plan.md` §6.3).
//!
//! Covers all 7 soundness & optimization pillars of Wave 8:
//! 1. Field-level `Freeze` on `!Freeze` structs containing `UnsafeCell`/`Cell` (caches Freeze
//!    fields across interior-mutable writes, NEVER caches `UnsafeCell` fields).
//! 2. Entry Protector downgrade on inline & local `&x` re-mutation (7 vs 41 regression guard).
//! 3. Five-dimensional `SemanticFacts` reduced product + wrap-around `Ordering` (`255..=1`)
//!    `BlockParam` join & `Option<Ordering>` niche exclusion.
//! 4. `ScalarValidity::Pair` (`&str` / `Option<&T>`) + redundant `BitAnd` mask elimination.
//! 5. `MaybeUninit` / `union` safety (never injects `field_freeze_mask` or invalid `ScalarValidity`).
//! 6. `Assume(cond)` + `BoundsCheck` dominance (`DomRelationTable` / `assume_dom_bce`) & `eqprop`
//!    variable equality propagation.
//! 7. `extern "C"` FFI dirty `bool` protection + `StorageDead` cross-block DSE + `verify.rs`
//!    hard assertion rejecting `Store` on `AliasDomain::Frozen`.

use kfrc_body::{
    AggregateLayout, BinaryOp, CastKind, FieldLayout, FunctionAbi, IntegerWidth, Mutability,
    PassMode, RecordedTypes, ScalarValidRange, ScalarValidity, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, encode_binop, encode_cast,
};
use kfrc_cfg_opt::forward::{CalleeProvider, NoCallees};
use kfrc_cfg_opt::semantic::{DomRelationTable, SemanticFacts, SemanticQuery, seed_value_facts};
use kfrc_cfg_opt::{OptConfig, optimize_function};

#[test]
fn adv1_field_level_freeze_caches_freeze_field_never_unsafe_cell() {
    // Models a `!Freeze` struct like `regex_syntax::ast::Parser`:
    //   struct Mixed { config: u64 (Freeze, Frozen(0)), cell: UnsafeCell<u64> (SHARED_UNKNOWN) }
    // Verify:
    //   - `config` load (`AliasDomain::frozen(0)`) IS forwarded across a write to `cell` AND across
    //     a loop backedge (`merge_load_pre` + `field_level_freeze`)!
    //   - `cell` load (`AliasDomain::SHARED_UNKNOWN`) is NEVER cached across the write to `cell`!
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u64_ty = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ucell_ty = types.intern(
        TypeShape::Adt {
            name: "core::cell::UnsafeCell<u64>".to_string(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_unsafe_cell(ucell_ty);
    types.record_aggregate(
        ucell_ty,
        AggregateLayout {
            fields: vec![FieldLayout { ty: u64_ty, offset: 0 }],
            variants: vec![],
        },
    );
    // Soundness check on RecordedTypes API: UnsafeCell MUST refuse field_freeze_mask!
    types.record_field_freeze_mask(ucell_ty, 1);
    assert!(!types.is_field_freeze(ucell_ty, 0));

    let mixed_ty = types.intern(
        TypeShape::Adt {
            name: "MixedCell".to_string(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_aggregate(
        mixed_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout { ty: u64_ty, offset: 0 },
                FieldLayout { ty: ucell_ty, offset: 8 },
            ],
            variants: vec![],
        },
    );
    types.record_field_freeze_mask(mixed_ty, 0b01); // field 0 Freeze, field 1 !Freeze
    assert!(types.is_field_freeze(mixed_ty, 0));
    assert!(!types.is_field_freeze(mixed_ty, 1));

    let ref_mixed_ty = types.intern(
        TypeShape::Reference {
            pointee: mixed_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("adv1_mixed_cell", abi, u64_ty, types);
    f.protected_frozen_mask = 1u64 << 0;
    let bb0 = f.new_block();
    let p_self = f.add_param(ref_mixed_ty, ValueFact::NonNull, 16);
    f.insts_mut()[p_self.index()].alias = AliasDomain::SHARED_UNKNOWN;

    let c99 = f.add_const(ConstData::Scalar(99));
    let v99 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c99.0, 0, 0),
        u64_ty,
        ValueFact::Const(99),
    );
    // Field 0 (`config`): upgraded to `AliasDomain::frozen(0)` by field-level Freeze.
    let v_cfg1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, p_self.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    // Field 1 (`cell` at +8): stays `SHARED_UNKNOWN`, read -> write 99 -> read again.
    let v_cell_ptr = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 8, p_self.0, 0),
        ptr_u64_ty,
        ValueFact::NonNull,
    );
    let v_cell1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, v_cell_ptr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, v_cell_ptr.0, v99.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let v_cfg2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, p_self.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let v_cell2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, v_cell_ptr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let s1 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            v_cfg1.0,
            v_cfg2.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let s2 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            v_cell1.0,
            v_cell2.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let total = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            s1.0,
            s2.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(total)));

    let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function_strict(&opt).expect("must pass strict verifier");

    // Second Frozen load of `config` MUST be forwarded (only 1 Frozen load remains).
    let frozen_loads = opt
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|&&v| {
            let r = opt.inst(v);
            !r.is_dead() && r.op == Opcode::Load && r.alias.is_frozen_or_const()
        })
        .count();
    assert_eq!(frozen_loads, 1, "second Freeze field load must be forwarded across Cell store");

    // Evaluate: config=10, initial cell=5 -> 10 + 10 + 5 + 99 = 124 (NOT 10+10+5+5 = 30!).
    let mut mem = Memory::new();
    let addr = mem.alloc(16, 8);
    mem.write_u64(addr, 10).unwrap();
    mem.write_u64(addr + 8, 5).unwrap();
    let out = eval_function_with_memory(
        &opt,
        &[EvalValue::Scalar(addr)],
        &kfrc_body::fx_hash::HashMap::default(),
        &mut mem,
    )
    .unwrap();
    assert_eq!(out.value.as_u64().unwrap(), 124);
}

#[test]
fn adv2_inline_downgrades_callee_protector_preserving_7_vs_41() {
    // Regression guard (`rust_semantic_lattice_plan.md` §6.1 & §6.3 #2):
    //   fn read_ref(r: &u64 /* Frozen(0), protected */) -> u64 { *r }
    //   fn caller() -> u64 {
    //       let mut x = 7;
    //       let a = read_ref(&x);  // inlined! `Frozen(0)` MUST remap to `Local(0)`, NOT stay Frozen!
    //       x = 41;
    //       let b = read_ref(&x);
    //       a * 100 + b            // MUST be 741, NEVER 707!
    //   }
    let mut c_types = RecordedTypes::new();
    let u64_ty_c = c_types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ref_u64_c = c_types.intern(
        TypeShape::Reference {
            pointee: u64_ty_c,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    c_types.record_freeze(u64_ty_c);
    let mut callee = Function::new(
        "read_ref",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty_c,
        c_types,
    );
    callee.protected_frozen_mask = 1u64 << 0;
    let cbb0 = callee.new_block();
    let cp0 = callee.add_param(ref_u64_c, ValueFact::NonNull, 8);
    callee.insts_mut()[cp0.index()].alias = AliasDomain::frozen(0);
    let cload = callee.append_inst(
        cbb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, cp0.0, 0),
        u64_ty_c,
        ValueFact::Unknown,
    );
    callee.set_term(cbb0, Terminator::Return(Some(cload)));
    callee.analyze_cfg_and_escapes();
    callee.recompute_uses();

    struct OneCallee(Function);
    impl CalleeProvider for OneCallee {
        fn get_body(&self, symbol: &str) -> Option<&Function> {
            (symbol == "read_ref").then_some(&self.0)
        }
        fn get_summary(&self, _symbol: &str) -> Option<&kfrc_cfg_ir::summary::FunctionSummary> {
            None
        }
    }

    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ref_u64 = types.intern(
        TypeShape::Reference {
            pointee: u64_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_freeze(u64_ty);
    let mut caller = Function::new(
        "caller_7_vs_41",
        FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let slot_x = caller.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let cid = caller.add_callee(CalleeDecl {
        symbol: "read_ref".to_string(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let bb0 = caller.new_block();
    let c7 = caller.add_const(ConstData::Scalar(7));
    let c41 = caller.add_const(ConstData::Scalar(41));
    let c100 = caller.add_const(ConstData::Scalar(100));
    let v7 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0),
        u64_ty,
        ValueFact::Const(7),
    );
    let v41 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c41.0, 0, 0),
        u64_ty,
        ValueFact::Const(41),
    );
    let v100 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c100.0, 0, 0),
        u64_ty,
        ValueFact::Const(100),
    );
    let sx = caller.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot_x.0, 0, 0),
        ref_u64,
        ValueFact::NonNull,
    );
    caller.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sx.0, v7.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (ea1, eb1) = caller.push_extra(&[sx.0]);
    let a = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, ea1, eb1),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sx.0, v41.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (ea2, eb2) = caller.push_extra(&[sx.0]);
    let b = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, ea2, eb2),
        u64_ty,
        ValueFact::Unknown,
    );
    let a100 = caller.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Mul),
            a.0,
            v100.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let res = caller.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            a100.0,
            b.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.set_term(bb0, Terminator::Return(Some(res)));

    let provider = OneCallee(callee);
    let (opt, _) = optimize_function(caller, &provider, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function_strict(&opt).expect("inlined caller must pass strict verify");
    // Caller has no entry params -> callee's `protected_frozen_mask` MUST NOT leak!
    assert_eq!(opt.protected_frozen_mask, 0);

    let mut mem = Memory::new();
    let out = eval_function_with_memory(
        &opt,
        &[],
        &kfrc_body::fx_hash::HashMap::default(),
        &mut mem,
    )
    .unwrap();
    assert_eq!(out.value.as_u64().unwrap(), 741, "must observe 7 then 41, never stale 7");
}

#[test]
fn adv3_semantic_facts_reduced_product_wraparound_ordering_and_widening() {
    // Wrap-around Ordering range `255..=1` in 8-bit scalar -> signed `[-1, 1]`, excludes `2..7`!
    let ord_vr = ScalarValidRange::new(8, 255, 1).unwrap();
    let ord_f = SemanticFacts::from_valid_range(ord_vr);
    assert!(ord_f.is_consistent());
    assert_eq!(ord_f.smin, -1);
    assert_eq!(ord_f.smax, 1);
    assert!(ord_f.is_ordering_non_none());
    assert!(ord_f.excludes_const(2));
    assert!(ord_f.excludes_const(7));
    assert!(!ord_f.excludes_const(0));
    assert!(!ord_f.excludes_const(1));
    assert!(!ord_f.excludes_const(255));

    // Alignment -> KnownBits low zeros & redundant mask detection.
    let ref_f = SemanticFacts::non_null_ref(8, 24);
    assert!(ref_f.non_null);
    assert_eq!(ref_f.align_log2, 3);
    assert_eq!(ref_f.known_zero & 7, 7);
    assert!(ref_f.is_mask_redundant(!7u64));
    assert!(!ref_f.is_mask_redundant(!15u64));

    // Validity-bounded widening never drops below Rust type validity!
    let widened = SemanticFacts::constant(0).widen(SemanticFacts::constant(1), ord_f);
    assert!(widened.is_ordering_non_none());
    assert!(widened.excludes_const(2));
}

#[test]
fn adv4_scalar_validity_pair_and_redundant_mask_fold() {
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
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr_u64_ty = types.intern(
        TypeShape::Reference {
            pointee: u64_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let pair_ty = types.intern(
        TypeShape::Adt {
            name: "PairValid".to_string(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_aggregate(
        pair_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: u64_ty,
                    offset: 8,
                },
                FieldLayout {
                    ty: u64_ty,
                    offset: 0,
                },
            ],
            variants: vec![],
        },
    );
    types.record_scalar_validity(
        pair_ty,
        ScalarValidity::Pair {
            first: Some(ScalarValidRange::new(64, 1, u128::from(u64::MAX)).unwrap()),
            second: Some(ScalarValidRange::new(64, 0, u128::from(i64::MAX as u64)).unwrap()),
            second_offset: 8,
        },
    );
    let mut f = Function::new(
        "adv4_pair_mask",
        FunctionAbi {
            args: vec![PassMode::Pair, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let bb0 = f.new_block();
    let p_pair = f.add_param(pair_ty, ValueFact::Unknown, 0);
    let p_ref = f.add_param(ptr_u64_ty, ValueFact::NonNull, 8);
    let v_ptr = f.append_inst(
        bb0,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, p_pair.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let v_ref_int = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::Transmute),
            p_ref.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let c_mask = f.add_const(ConstData::Scalar(u128::from(!7u64)));
    let v_mask = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_mask.0, 0, 0),
        u64_ty,
        ValueFact::Const(!7u64),
    );
    let _ = (u8_ty, bool_ty, v_ref_int, v_mask);
    // Verify `seed_value_facts` recovers NonNull from `ScalarValidity::Pair`!
    let sf = seed_value_facts(&f, v_ptr).expect("pair lane 0 must seed NonNull");
    assert!(sf.non_null);
    let sf_ref = seed_value_facts(&f, p_ref).expect("&u64 param must seed 8B align");
    assert!(sf_ref.is_mask_redundant(!7u64));
    assert_eq!(sf_ref.deref_bytes, 8);
    let field = f.append_inst(
        bb0,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 0, p_pair.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(field)));
    let local = seed_value_facts(&f, field).unwrap();
    assert!(
        !local.non_null,
        "logical field zero is the second physical scalar"
    );
    assert_eq!(local.umax, i64::MAX as u64);
    let lat = kfrc_cfg_opt::lattice::solve_combined_lattice(&mut f);
    assert_eq!(lat.values[field.index()].facts().umax, local.umax);
    assert!(!lat.values[field.index()].facts().non_null);
}

#[test]
fn slice_length_bounds_require_a_valid_non_zst_reference() {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let zst = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let unknown = types.intern(
        TypeShape::Param {
            index: 0,
            name: "T".into(),
        },
        None,
    );
    let string = types.intern(TypeShape::Str, None);
    let [slice, empty, generic] =
        [word, zst, unknown].map(|element| types.intern(TypeShape::Slice { element }, None));
    let max = i64::MAX as u64;
    let reference = |pointee| TypeShape::Reference {
        pointee,
        mutability: Mutability::Not,
    };
    for (shape, bound) in [
        (reference(slice), max / 8),
        (reference(string), max),
        (reference(empty), u64::MAX),
        (reference(generic), u64::MAX),
        (
            TypeShape::RawPointer {
                pointee: slice,
                mutability: Mutability::Not,
            },
            u64::MAX,
        ),
        (
            TypeShape::RawPointer {
                pointee: slice,
                mutability: Mutability::Mut,
            },
            u64::MAX,
        ),
    ] {
        let ptr = types.intern(shape.clone(), Some(SizeAlign { size: 16, align: 8 }));
        let abi = FunctionAbi {
            args: vec![PassMode::Pair],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("slice_len", abi, word, types.clone());
        let bb = f.new_block();
        let p = f.add_param(ptr, ValueFact::Unknown, 0);
        let len = f.append_inst(
            bb,
            InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, p.0, 0),
            word,
            ValueFact::Unknown,
        );
        f.set_term(bb, Terminator::Return(Some(len)));
        let local = kfrc_cfg_opt::semantic::value_facts(&f, &[], len);
        let lat = kfrc_cfg_opt::lattice::solve_combined_lattice(&mut f);
        assert_eq!(local.umax, bound, "local: {shape:?}");
        assert_eq!(
            lat.values[len.index()].facts().umax,
            bound,
            "solved: {shape:?}"
        );
    }
}

#[test]
fn adv5_union_and_maybe_uninit_never_fabricate_field_freeze() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let union_ty = types.intern(
        TypeShape::Adt {
            name: "MyUnion".to_string(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_union(union_ty, vec![FieldLayout { ty: u64_ty, offset: 0 }]);
    types.record_field_freeze_mask(union_ty, 1);
    assert!(!types.is_field_freeze(union_ty, 0));
    assert_eq!(types.field_freeze_mask(union_ty), 0);
}

#[test]
fn adv6_assume_dom_bce_and_eqprop_eliminate_redundant_checks() {
    // Models:
    //   fn check(idx: usize, len: usize, n: usize) -> usize {
    //       assume(idx < len);
    //       bounds_check(idx, len);     // MUST be eliminated by `assume_dom_bce`!
    //       if n == len {
    //           bounds_check(idx, n);   // MUST be eliminated by `eqprop` + `assume_dom_bce`!
    //           return n;
    //       }
    //       return len;
    //   }
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "adv6_assume_eqprop",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let bb0 = f.new_block();
    let bb_eq = f.new_block();
    let bb_ne = f.new_block();

    let p_idx = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_len = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let v_lt = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            p_idx.0,
            p_len.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, v_lt.0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, p_idx.0, p_len.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let v_eq = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Eq),
            p_n.0,
            p_len.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.set_term(
        bb0,
        Terminator::Branch {
            cond: v_eq,
            then_target: JumpTarget {
                block: bb_eq,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_ne,
                args: RangeU32::EMPTY,
            },
        },
    );
    f.append_inst(
        bb_eq,
        InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, p_idx.0, p_n.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb_eq, Terminator::Return(Some(p_n)));
    f.set_term(bb_ne, Terminator::Return(Some(p_len)));

    // Also verify DomRelationTable directly.
    let dom = kfrc_cfg_ir::ir::DomTree::build(&f);
    let dr = DomRelationTable::build(&f, &dom);
    let q = SemanticQuery::new(&f, &[], Some(&dr));
    assert!(q.provably_lt_u(p_idx, p_len, bb_eq));

    let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function_strict(&opt).expect("must pass strict verify");
    let remaining_bc = opt
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|&&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::BoundsCheck)
        .count();
    assert_eq!(remaining_bc, 0, "both BoundsChecks must be eliminated by Assume + eqprop");
}

#[test]
fn adv7_c_ffi_dirty_bool_storage_dead_dse_and_verify_frozen_write() {
    // Part A: `extern "C"` unmangled symbol returning `bool` must NOT be narrowed by `seed_value_facts`.
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f_ffi = Function::new(
        "adv7_c_ffi",
        FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        bool_ty,
        types.clone(),
    );
    let c_sym = f_ffi.add_callee(CalleeDecl {
        symbol: "c_dirty_bool".to_string(),
        abi: FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let bb0 = f_ffi.new_block();
    let v_call = f_ffi.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, c_sym.0, 0, 0),
        bool_ty,
        ValueFact::Unknown,
    );
    f_ffi.set_term(bb0, Terminator::Return(Some(v_call)));
    assert!(
        seed_value_facts(&f_ffi, v_call).is_none(),
        "extern C call must not seed Rust bool narrowing"
    );

    // Part B: `verify.rs` hard assertion rejects any Store targeting `AliasDomain::Frozen`!
    let ref_u64 = types.intern(
        TypeShape::Reference {
            pointee: u64_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut bad = Function::new(
        "adv7_bad_frozen_store",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        unit_ty,
        types.clone(),
    );
    let b0 = bad.new_block();
    let p0 = bad.add_param(ref_u64, ValueFact::NonNull, 8);
    let p1 = bad.add_param(u64_ty, ValueFact::Unknown, 0);
    bad.append_inst(
        b0,
        InstRec::new(Opcode::Store, AliasDomain::frozen(0), 0, p0.0, p1.0),
        unit_ty,
        ValueFact::Unknown,
    );
    bad.set_term(b0, Terminator::Return(None));
    assert!(
        kfrc_cfg_ir::verify::verify_function(&bad).is_err(),
        "verify.rs MUST reject Store targeting AliasDomain::Frozen"
    );

    // Part C: Cross-block `StorageDead` DSE removes dead write on one branch while keeping live
    // write on the other branch!
    let mut dse_f = Function::new(
        "adv7_storage_dead_dse",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let s0 = dse_f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let d0 = dse_f.new_block();
    let d_live = dse_f.new_block();
    let d_dead = dse_f.new_block();
    let p_cond = dse_f.add_param(bool_ty, ValueFact::Unknown, 0);
    let c11 = dse_f.add_const(ConstData::Scalar(11));
    let c22 = dse_f.add_const(ConstData::Scalar(22));
    let c0 = dse_f.add_const(ConstData::Scalar(0));
    let v11 = dse_f.append_inst(
        d0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c11.0, 0, 0),
        u64_ty,
        ValueFact::Const(11),
    );
    let v22 = dse_f.append_inst(
        d0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c22.0, 0, 0),
        u64_ty,
        ValueFact::Const(22),
    );
    let v0 = dse_f.append_inst(
        d0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let sp = dse_f.append_inst(
        d0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ref_u64,
        ValueFact::NonNull,
    );
    dse_f.set_term(
        d0,
        Terminator::Branch {
            cond: p_cond,
            then_target: JumpTarget {
                block: d_live,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: d_dead,
                args: RangeU32::EMPTY,
            },
        },
    );
    // Live branch: Store 11, Load, StorageDead, Return loaded value.
    dse_f.append_inst(
        d_live,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, v11.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let ld = dse_f.append_inst(
        d_live,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    dse_f.append_inst(
        d_live,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    dse_f.set_term(d_live, Terminator::Return(Some(ld)));

    // Dead branch: Store 22, StorageDead (no read!), Return 0.
    dse_f.append_inst(
        d_dead,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, v22.0),
        unit_ty,
        ValueFact::Unknown,
    );
    dse_f.append_inst(
        d_dead,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    dse_f.set_term(d_dead, Terminator::Return(Some(v0)));

    dse_f.analyze_cfg_and_escapes();
    dse_f.recompute_uses();
    let mc = kfrc_cfg_opt::memcpyopt::run_memcpyopt(&mut dse_f);
    assert!(
        mc.dead_slot_writes_removed >= 1,
        "StorageDead cross-block DSE must remove the dead Store(22) on d_dead; mc={mc:?}\n{}",
        kfrc_cfg_ir::dump::dump_function(&dse_f)
    );
    kfrc_cfg_ir::verify::verify_function_strict(&dse_f).expect("must verify after StorageDead DSE");
    let dead_stores_left = dse_f.blocks[d_dead.index()]
        .insts
        .iter()
        .filter(|&&v| !dse_f.inst(v).is_dead() && dse_f.inst(v).op == Opcode::Store)
        .count();
    assert_eq!(dead_stores_left, 0, "dead store on d_dead must be dead");
}

#[test]
fn phase_u1_single_fixpoint_ordering_signed_nonzero_and_sext() {
    // 1. Live fixpoint proves `BinaryOp::Cmp` -> Ordering [-1, 1], `sext(cmp) < 2 == true`,
    //    `cmp == 2 == false`, and prunes `Switch` arm `2` (Option<Ordering>::None niche).
    // 2. Signed `NonZeroI8` (ScalarValidRange 1..=255 straddling the sign bit) MUST prove
    //    `x != 0`, and MUST NOT falsely prove `x > 0` (since negative i8 values are valid!).
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let i8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let i64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let nz_i8_ty = types.intern(
        TypeShape::Adt {
            name: "core::num::nonzero::NonZero<i8>".to_owned(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.record_scalar_validity(
        nz_i8_ty,
        ScalarValidity::Scalar(ScalarValidRange::new(8, 1, 255).unwrap()),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

    let mut f = Function::new(
        "phase_u1_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        bool_ty,
        types,
    );
    let bb0 = f.new_block();
    let bb_none = f.new_block();
    let bb_some = f.new_block();
    let a = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let nz = f.add_param(nz_i8_ty, ValueFact::Unknown, 0);

    let ord = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Cmp),
            a.0,
            b.0,
        ),
        i8_ty,
        ValueFact::Unknown,
    );
    let ord64 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::IntToInt),
            ord.0,
            0,
        ),
        i64_ty,
        ValueFact::Unknown,
    );
    let c2_i64 = f.add_const(ConstData::Scalar(2));
    let v2_i64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c2_i64.0, 0, 0),
        i64_ty,
        ValueFact::Const(2),
    );
    let lt2 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            ord64.0,
            v2_i64.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let nz_i8 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
            nz.0,
            0,
        ),
        i8_ty,
        ValueFact::Unknown,
    );
    let c0_i8 = f.add_const(ConstData::Scalar(0));
    let v0_i8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_i8.0, 0, 0),
        i8_ty,
        ValueFact::Const(0),
    );
    let nz_ne0 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ne),
            nz_i8.0,
            v0_i8.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let nz_gt0 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Gt),
            nz_i8.0,
            v0_i8.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.set_term(
        bb0,
        Terminator::Switch {
            discriminant: ord,
            cases: vec![(
                2,
                JumpTarget {
                    block: bb_none,
                    args: RangeU32::EMPTY,
                },
            )],
            otherwise: JumpTarget {
                block: bb_some,
                args: RangeU32::EMPTY,
            },
        },
    );
    f.set_term(bb_none, Terminator::Return(Some(nz_gt0)));
    f.set_term(bb_some, Terminator::Return(Some(lt2)));

    let res = kfrc_cfg_opt::lattice::solve_combined_lattice(&mut f);
    assert_eq!(
        res.values[lt2.index()].as_const(),
        Some(1),
        "sext(BinaryOp::Cmp) < 2 must fold to true inside single fixpoint"
    );
    assert_eq!(
        res.values[nz_ne0.index()].as_const(),
        Some(1),
        "NonZero<i8> != 0 must fold to true via excluded_small/NonNull"
    );
    assert_eq!(
        res.values[nz_gt0.index()].as_const(),
        None,
        "SOUNDNESS: NonZero<i8> > 0 MUST NOT fold to true (negative i8 values are valid!)"
    );
    assert!(
        !res.reachable_blocks[bb_none.index()],
        "Switch arm 2 on Ordering must be pruned as unreachable"
    );
    assert!(res.reachable_blocks[bb_some.index()]);
}

#[test]
fn phase_u1_loop_widen_alignment_and_rotate_cross_typed_copy() {
    // 1. Widening a decrementing loop counter `0x56c0, 0x56bc, ...` must keep its upper bound
    //    `<= 0x56c0` AND preserve low 2-bit alignment (`known_zero & 3 == 3`).
    // 2. A loop header containing a cross-typed loop-invariant `Copy` (e.g. `u64 = Copy(usize)`
    //    left behind by redundant `BlockParam` folding) used after loop exit MUST hoist the Copy
    //    into preheader so `run_loop_rotate` still rotates the loop into a single-block do-while.
    let a = SemanticFacts::unsigned_range(0x56b8, 0x56c0).meet(SemanticFacts {
        known_zero: 0b11,
        ..SemanticFacts::UNCONSTRAINED
    }).unwrap();
    let b = SemanticFacts::unsigned_range(0x56b4, 0x56bc).meet(SemanticFacts {
        known_zero: 0b11,
        ..SemanticFacts::UNCONSTRAINED
    }).unwrap();
    let widened = a.widen(b, SemanticFacts::UNCONSTRAINED);
    assert_eq!(widened.umin, 0);
    assert_eq!(widened.umax, 0x56c0);
    assert_eq!(
        widened.known_zero & 0b11,
        0b11,
        "low stable alignment zeros must survive widening"
    );

    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let usize_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::Pointer,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "rotate_cross_typed_copy",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let pre = f.new_block();
    let hdr = f.new_block();
    let body = f.new_block();
    let exit = f.new_block();
    let p_n = f.add_param(usize_ty, ValueFact::Unknown, 0);
    let p_tag = f.add_param(usize_ty, ValueFact::Unknown, 0);
    let c4 = f.add_const(ConstData::Scalar(4));
    let v4 = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c4.0, 0, 0),
        usize_ty,
        ValueFact::Const(4),
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let v0 = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let v1 = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let pre_args = f.push_edge_args(&[p_n, v0]);
    f.set_term(
        pre,
        Terminator::Goto(JumpTarget {
            block: hdr,
            args: pre_args,
        }),
    );

    let h_rem = f.add_block_param(hdr, usize_ty);
    let h_acc = f.add_block_param(hdr, u64_ty);
    // Cross-typed loop-invariant Copy (`u64 = Copy(usize)`) used only in `exit`!
    let cross_copy = f.append_inst(
        hdr,
        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, p_tag.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cond = f.append_inst(
        hdr,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ge),
            h_rem.0,
            v4.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.set_term(
        hdr,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: body,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: exit,
                args: RangeU32::EMPTY,
            },
        },
    );

    let rem_next = f.append_inst(
        body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            h_rem.0,
            v4.0,
        ),
        usize_ty,
        ValueFact::Unknown,
    );
    let acc_next = f.append_inst(
        body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            h_acc.0,
            v1.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[rem_next, acc_next]);
    f.set_term(
        body,
        Terminator::Goto(JumpTarget {
            block: hdr,
            args: back_args,
        }),
    );

    let out = f.append_inst(
        exit,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            h_acc.0,
            cross_copy.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(exit, Terminator::Return(Some(out)));

    let (opt, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    assert!(
        stats.loops.loops_rotated >= 1,
        "loop with cross-typed invariant Copy in header must rotate; stats={:?}\n{}",
        stats.loops,
        kfrc_cfg_ir::dump::dump_function(&opt)
    );
    kfrc_cfg_ir::verify::verify_function_strict(&opt).expect("must pass strict verify after rotate");
}

#[test]
fn phase_u2_u3_dom_rel_switch_spec_load_and_opt_cache() {
    // 1. Switch multi-case arm merges [2, 5]; otherwise excludes small cases {0, 1, 2, 5} via
    //    `excluded_small` + `not_eq_consts`, allowing `SemanticQuery::eval_cmp` to fold `d != 1`.
    // 2. Multi-hop `eq_vars` + `AddUnchecked` proves `idx < len` in `provably_lt_u`.
    // 3. `is_race_free_speculatable_load` accepts Frozen/protected-Unique/local-slot/rodata
    //    and rejects SHARED_UNKNOWN (`!Freeze`), cold blocks, and `live_slots_in_arm`.
    // 4. `OptCache::semantic` hits cache on unchanged epochs and invalidates on `bump_cfg_epoch`.
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ref_u64 = types.intern(
        TypeShape::Reference {
            pointee: u64_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        "phase_u2_u3_test",
        FunctionAbi {
            args: vec![
                PassMode::Direct,
                PassMode::Direct,
                PassMode::Direct,
                PassMode::Direct,
            ],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let s0 = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let bb_mid = f.new_block();
    let bb_other = f.new_block();
    let bb_cold = f.new_block();
    f.blocks[bb_cold.index()].is_cold = true;

    let p_disc = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_frozen = f.add_param(ref_u64, ValueFact::NonNull, 8);
    let p_shared = f.add_param(ref_u64, ValueFact::NonNull, 8);
    let p_len = f.add_param(u64_ty, ValueFact::Unknown, 0);
    f.deref_args = vec![0, 8, 8, 0];
    f.protected_frozen_mask = 1u64 << 1;

    let c1 = f.add_const(ConstData::Scalar(1));
    let v1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let sp0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ref_u64,
        ValueFact::NonNull,
    );
    let ld_frozen = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(1), 0, p_frozen.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ld_shared = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p_shared.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ld_slot = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ld_cold = f.append_inst(
        bb_cold,
        InstRec::new(Opcode::Load, AliasDomain::frozen(1), 0, p_frozen.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb_cold, Terminator::Return(Some(ld_cold)));

    f.set_term(
        bb0,
        Terminator::Switch {
            discriminant: p_disc,
            cases: vec![
                (
                    2,
                    JumpTarget {
                        block: bb_mid,
                        args: RangeU32::EMPTY,
                    },
                ),
                (
                    5,
                    JumpTarget {
                        block: bb_mid,
                        args: RangeU32::EMPTY,
                    },
                ),
                (
                    1,
                    JumpTarget {
                        block: bb_cold,
                        args: RangeU32::EMPTY,
                    },
                ),
            ],
            otherwise: JumpTarget {
                block: bb_other,
                args: RangeU32::EMPTY,
            },
        },
    );

    // Inside bb_mid: AddUnchecked(p_disc, 1) < p_len assumed -> proves `p_disc < p_len`!
    let disc_plus_1 = f.append_inst(
        bb_mid,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::AddUnchecked),
            p_disc.0,
            v1.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let lt_cond = f.append_inst(
        bb_mid,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            disc_plus_1.0,
            p_len.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let assume_v = f.append_inst(
        bb_mid,
        InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, lt_cond.0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb_mid, Terminator::Return(Some(ld_frozen)));
    f.set_term(bb_other, Terminator::Return(Some(ld_shared)));
    f.analyze_cfg_and_escapes();
    f.blocks[bb_cold.index()].is_cold = true;
    f.recompute_uses();

    // Test OptCache epoch reuse & invalidation.
    let mut opt_cache = kfrc_cfg_opt::OptCache::new(&f);
    let _sem1 = opt_cache.semantic(&mut f, true);
    assert_eq!(opt_cache.semantic_hits, 0);
    let sem2 = opt_cache.semantic(&mut f, true).clone();
    assert_eq!(
        opt_cache.semantic_hits, 1,
        "unchanged epochs must hit OptCache"
    );
    let q = sem2.query(&f);

    // Switch multi-case range [2, 5] on bb_mid.
    let mid_f = q.val_facts(p_disc, Some(bb_mid));
    assert_eq!(mid_f.umin, 2);
    assert_eq!(mid_f.umax, 5);
    assert_eq!(
        q.eval_cmp(BinaryOp::Ge, false, p_disc, v1, Some(bb_mid)),
        Some(true)
    );

    // Switch otherwise exclusions on bb_other (excludes 1, 2, 5).
    assert!(!q.may_equal_const(p_disc, 1, Some(bb_other)));
    assert!(!q.may_equal_const(p_disc, 2, Some(bb_other)));
    assert!(!q.may_equal_const(p_disc, 5, Some(bb_other)));
    assert!(q.may_equal_const(p_disc, 3, Some(bb_other)));
    assert_eq!(
        q.eval_cmp(BinaryOp::Ne, false, p_disc, v1, Some(bb_other)),
        Some(true)
    );

    // Block-local streaming `step_inst` + reverse `AddUnchecked` `provably_lt_u`.
    let mut local_rel = sem2.dom_rel.as_ref().unwrap().entry[bb_mid.index()].clone();
    local_rel.step_inst(&f, &sem2.vals, assume_v);
    let q_mid = SemanticQuery::with_block_rel(&f, &sem2.vals, Some(&local_rel));
    assert!(
        q_mid.provably_lt_u(p_disc, p_len, bb_mid),
        "AddUnchecked(p_disc, 1) < p_len must prove p_disc < p_len"
    );

    // Unified speculative load safety gate.
    assert!(q.is_speculatable_load(
        bb0,
        ld_frozen,
        kfrc_cfg_opt::semantic::SpecLoadMode::BranchSelect {
            live_slots_in_arm: &[],
        },
    ));
    assert!(q.is_speculatable_load(
        bb0,
        ld_slot,
        kfrc_cfg_opt::semantic::SpecLoadMode::BranchSelect {
            live_slots_in_arm: &[],
        },
    ));
    assert!(
        !q.is_speculatable_load(
            bb0,
            ld_slot,
            kfrc_cfg_opt::semantic::SpecLoadMode::BranchSelect {
                live_slots_in_arm: &[s0],
            },
        ),
        "slot with StorageLive in arm must NOT be speculated"
    );
    assert!(
        !q.is_speculatable_load(
            bb0,
            ld_shared,
            kfrc_cfg_opt::semantic::SpecLoadMode::BranchSelect {
                live_slots_in_arm: &[],
            },
        ),
        "SHARED_UNKNOWN (!Freeze) load must NOT be speculated"
    );
    assert!(
        !q.is_speculatable_load(
            bb_cold,
            ld_cold,
            kfrc_cfg_opt::semantic::SpecLoadMode::BranchSelect {
                live_slots_in_arm: &[],
            },
        ),
        "cold/infrequent block load must NOT be speculated"
    );

    // Epoch bump invalidates OptCache cleanly.
    f.bump_cfg_epoch();
    assert!(opt_cache.semantic_if_fresh(&f).is_none());
    let _sem3 = opt_cache.semantic(&mut f, true);
    assert_eq!(opt_cache.semantic_hits, 1, "cfg_epoch bump must miss cache");
    assert_eq!(opt_cache.semantic_solves, 2);
    assert_eq!(opt_cache.graph_invalidations, 0);

    // 5. Soundness regression: comparing an `i8` Ordering value (`0..=255`, signed `[-1, 1]`)
    //    against sign-extended `Const(u64::MAX)` (`-1i8`) MUST NOT fold to `false`!
    let mut t2 = RecordedTypes::new();
    let i8_ty = t2.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_t2 = t2.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let cell_ty = t2.intern(
        TypeShape::Adt {
            name: "core::cell::UnsafeCell<u64>".to_owned(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    t2.record_unsafe_cell(cell_ty);
    let ref_cell = t2.intern(
        TypeShape::Reference {
            pointee: cell_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f2 = Function::new(
        "eval_cmp_signext_neg1_and_licm_freeze",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        i8_ty,
        t2,
    );
    let s_cell = f2.add_slot(StackSlotDecl {
        ty: cell_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let b0 = f2.new_block();
    let p_ord = f2.add_param(i8_ty, ValueFact::Unknown, 0);
    let _p_unused = f2.add_param(u64_t2, ValueFact::Unknown, 0);
    let c_neg1 = f2.add_const(ConstData::Scalar(u64::MAX as u128));
    let v_neg1 = f2.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_neg1.0, 0, 0),
        i8_ty,
        ValueFact::Const(u64::MAX),
    );
    let sp_cell = f2.append_inst(
        b0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_cell.0, 0, 0),
        ref_cell,
        ValueFact::NonNull,
    );
    f2.append_inst(
        b0,
        InstRec::new(Opcode::Escape, AliasDomain::local(0), 0, sp_cell.0, 0),
        u64_t2,
        ValueFact::Unknown,
    );
    let ld_cell = f2.append_inst(
        b0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, sp_cell.0, 0),
        u64_t2,
        ValueFact::Unknown,
    );
    f2.set_term(b0, Terminator::Return(Some(p_ord)));
    f2.analyze_cfg_and_escapes();
    let q2 = SemanticQuery::new(&f2, &[], None);
    assert_eq!(
        q2.eval_cmp(BinaryOp::Eq, false, p_ord, v_neg1, Some(b0)),
        None,
        "SOUNDNESS: Eq(i8, Const(u64::MAX as -1i8)) must NOT falsely fold to false"
    );
    assert!(
        !q2.is_speculatable_load(
            b0,
            ld_cell,
            kfrc_cfg_opt::semantic::SpecLoadMode::ReadOnlyLoop {
                loop_is_read_only: true,
            },
        ),
        "SOUNDNESS: escaped UnsafeCell slot must NEVER be speculatively hoisted even in read-only loop"
    );
}

#[test]
fn phase_u4_variant_copy_trim_split_retest_branch_nonneg_proj_and_scev() {
    // 1. `variant_copy_trim`: 64-byte local enum slot (`v0: Empty`, `v1: Small(u64)`, `v2: Big([u8; 56])`)
    //    copied inside `Switch(tag) == 1` arm trims `CopyBytes(dst, src, 64)` -> `CopyBytes(dst, src, 16)`.
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let i8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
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
    let usize_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::Pointer,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let big_arr_ty = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 56,
        },
        Some(SizeAlign { size: 56, align: 1 }),
    );
    let enum_ty = types.intern(
        TypeShape::Adt {
            name: "test::BigEnum".to_owned(),
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );
    types.enums.insert(
        enum_ty,
        kfrc_body::EnumLayout {
            tag: Some(kfrc_body::FieldLayout {
                offset: 0,
                ty: u8_ty,
            }),
            encoding: kfrc_body::TagEncoding::Direct {
                discriminants: vec![0, 1, 2],
            },
        },
    );
    types.record_aggregate(
        enum_ty,
        kfrc_body::AggregateLayout {
            fields: vec![],
            variants: vec![
                vec![],
                vec![kfrc_body::FieldLayout {
                    offset: 8,
                    ty: u64_ty,
                }],
                vec![kfrc_body::FieldLayout {
                    offset: 8,
                    ty: big_arr_ty,
                }],
            ],
        },
    );
    let ptr_enum = types.intern(
        TypeShape::RawPointer {
            pointee: enum_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        "phase_u4_variant_trim",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        unit_ty,
        types.clone(),
    );
    let s_enum = f.add_slot(StackSlotDecl {
        ty: enum_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let bb_small = f.new_block();
    let bb_other = f.new_block();
    let p_dst = f.add_param(ptr_enum, ValueFact::NonNull, 8);
    let p_tag = f.add_param(u8_ty, ValueFact::Unknown, 0);
    let p_val = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let sp = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_enum.0, 0, 0),
        ptr_enum,
        ValueFact::NonNull,
    );
    let p_f1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 8, sp.0, 0),
        ptr_enum,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, p_tag.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_f1.0, p_val.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let tag_ld = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    f.set_term(
        bb0,
        Terminator::Switch {
            discriminant: tag_ld,
            cases: vec![(
                1,
                JumpTarget {
                    block: bb_small,
                    args: RangeU32::EMPTY,
                },
            )],
            otherwise: JumpTarget {
                block: bb_other,
                args: RangeU32::EMPTY,
            },
        },
    );
    let c64 = f.add_const(ConstData::Scalar(64));
    let v64 = f.append_inst(
        bb_small,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        usize_ty,
        ValueFact::Const(64),
    );
    let cb_args = f.push_extra(&[p_dst.0, sp.0, v64.0]);
    let cb_v = f.append_inst(
        bb_small,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 8, cb_args.0, cb_args.1),
        unit_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb_small, Terminator::Return(None));
    f.set_term(bb_other, Terminator::Return(None));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let mc = kfrc_cfg_opt::memcpyopt::run_memcpyopt(&mut f);
    assert!(
        mc.narrow_or_inplace_copies >= 1,
        "variant_copy_trim must trim 64B Small-variant CopyBytes to 16B; mc={mc:?}"
    );
    let rec = f.inst(cb_v);
    let len_v = kfrc_cfg_ir::ir::ValueId(f.extra_slice(rec.a, rec.b)[2]);
    assert_eq!(
        f.fact(len_v),
        ValueFact::Const(16),
        "trimmed CopyBytes length must equal 16B (tag 0..1 + u64 8..16)"
    );
    kfrc_cfg_ir::verify::verify_function_strict(&f).expect("must verify after variant_copy_trim");

    // 2. `split_retest_branch`: when `signed_nonneg_fact_proj` canonicalizes `Option<u8>`'s
    //    `Switch(isize [0..=1])` into `Branch(tag)`, `tag_path::split_retest` must still split
    //    `join(tag, byte) -> check(byte) -> exit(retest tag)` so `thread_variant_branch_blocks`
    //    eliminates the redundant tag branch completely (serde_json `parse_whitespace` pattern).
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut fs = Function::new(
        "split_retest_branch_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u8_ty,
        types.clone(),
    );
    let b_entry = fs.new_block();
    let b_some_in = fs.new_block();
    let b_join = fs.new_block();
    let b_check = fs.new_block();
    let b_exit = fs.new_block();
    let b_some_out = fs.new_block();
    let b_none_out = fs.new_block();
    let p_cond = fs.add_param(bool_ty, ValueFact::Unknown, 0);
    let p_byte = fs.add_param(u8_ty, ValueFact::Unknown, 0);
    let c0_u8 = fs.add_const(ConstData::Scalar(0));
    let c1_u8 = fs.add_const(ConstData::Scalar(1));
    let c99_u8 = fs.add_const(ConstData::Scalar(99));
    let v0_u8 = fs.append_inst(
        b_entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_u8.0, 0, 0),
        u8_ty,
        ValueFact::Const(0),
    );
    let v1_u8 = fs.append_inst(
        b_some_in,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_u8.0, 0, 0),
        u8_ty,
        ValueFact::Const(1),
    );
    let none_args = fs.push_edge_args(&[v0_u8, v0_u8]);
    let some_args = fs.push_edge_args(&[v1_u8, p_byte]);
    fs.set_term(
        b_entry,
        Terminator::Branch {
            cond: p_cond,
            then_target: JumpTarget {
                block: b_some_in,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b_join,
                args: none_args,
            },
        },
    );
    fs.set_term(
        b_some_in,
        Terminator::Goto(JumpTarget {
            block: b_join,
            args: some_args,
        }),
    );
    let jp_tag = fs.add_block_param(b_join, u8_ty);
    let jp_byte = fs.add_block_param(b_join, u8_ty);
    fs.set_term(
        b_join,
        Terminator::Branch {
            cond: jp_tag,
            then_target: JumpTarget {
                block: b_check,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b_exit,
                args: RangeU32::EMPTY,
            },
        },
    );
    fs.set_term(
        b_check,
        Terminator::Switch {
            discriminant: jp_byte,
            cases: vec![(
                32,
                JumpTarget {
                    block: b_entry,
                    args: RangeU32::EMPTY,
                },
            )],
            otherwise: JumpTarget {
                block: b_exit,
                args: RangeU32::EMPTY,
            },
        },
    );
    let v99_u8 = fs.append_inst(
        b_exit,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c99_u8.0, 0, 0),
        u8_ty,
        ValueFact::Const(99),
    );
    fs.set_term(
        b_exit,
        Terminator::Branch {
            cond: jp_tag,
            then_target: JumpTarget {
                block: b_some_out,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b_none_out,
                args: RangeU32::EMPTY,
            },
        },
    );
    fs.set_term(b_some_out, Terminator::Return(Some(jp_byte)));
    fs.set_term(b_none_out, Terminator::Return(Some(v99_u8)));
    fs.analyze_cfg_and_escapes();
    let (fs_opt1, fstats1) =
        kfrc_cfg_opt::forward::fused_forward_reduce(fs, None, &kfrc_cfg_opt::forward::NoCallees, false);
    let (fs_opt, fstats2) = kfrc_cfg_opt::forward::fused_forward_reduce(
        fs_opt1,
        None,
        &kfrc_cfg_opt::forward::NoCallees,
        false,
    );
    assert!(
        fstats1.branches_folded + fstats2.branches_folded >= 2,
        "split_retest_branch must split & thread Branch-based tag retest; s1={fstats1:?} s2={fstats2:?}"
    );
    assert!(
        fs_opt.blocks.iter().filter(|b| matches!(b.term, Terminator::Branch { .. })).count() <= 1,
        "after splitting and threading Option<u8> tag, only the entry cond Branch should remain"
    );
    kfrc_cfg_ir::verify::verify_function_strict(&fs_opt)
        .expect("must verify after split_retest_branch");

    // 3. `signed_nonneg_fact_proj`: strictly non-negative `i8` (`zext(u8 & 7)` -> `0..=7`)
    //    projects `ValueFact::UnsignedRange { min: 0, max: 7 }` for x64 `typed_switch_guard`,
    //    while `BinaryOp::Cmp` (`Ordering [-1, 1]`) stays `ValueFact::Unknown`.
    let mut fp = Function::new(
        "signed_nonneg_proj_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        i8_ty,
        types,
    );
    let pb0 = fp.new_block();
    let pa = fp.add_param(u8_ty, ValueFact::Unknown, 0);
    let pb = fp.add_param(u8_ty, ValueFact::Unknown, 0);
    let c7 = fp.add_const(ConstData::Scalar(7));
    let v7 = fp.append_inst(
        pb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0),
        u8_ty,
        ValueFact::Const(7),
    );
    let masked = fp.append_inst(
        pb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitAnd),
            pa.0,
            v7.0,
        ),
        u8_ty,
        ValueFact::Unknown,
    );
    let nonneg_i8 = fp.append_inst(
        pb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
            masked.0,
            0,
        ),
        i8_ty,
        ValueFact::Unknown,
    );
    let ord_i8 = fp.append_inst(
        pb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Cmp),
            pa.0,
            pb.0,
        ),
        i8_ty,
        ValueFact::Unknown,
    );
    fp.set_term(pb0, Terminator::Return(Some(nonneg_i8)));
    let _ = kfrc_cfg_opt::lattice::solve_combined_lattice(&mut fp);
    assert_eq!(
        fp.fact(nonneg_i8),
        ValueFact::UnsignedRange { min: 0, max: 7 },
        "strictly non-negative i8 (0..=7) must project UnsignedRange for typed_switch_guard"
    );
    assert_eq!(
        fp.fact(ord_i8),
        ValueFact::Unknown,
        "Ordering [-1, 1] has negative value -1 and MUST NOT project UnsignedRange"
    );

    // 4. `scev_semantic_bounds`: `Assume(len >= 2)` gives `len.umin >= 2` in `SemanticAnalysis`,
    //    proving `len - 2` cannot underflow so `run_scev_bce` folds the in-loop
    //    MIR `Branch(iv + 2 < len)` to an unconditional `Goto` to the in-bounds block.
    let mut ts2 = RecordedTypes::new();
    let u64_2 = ts2.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_2 = ts2.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut fbce = Function::new(
        "scev_semantic_bounds_test",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_2,
        ts2,
    );
    let b0 = fbce.new_block();
    let b_hdr = fbce.new_block();
    let b_body = fbce.new_block();
    let b_ok = fbce.new_block();
    let b_trap = fbce.new_block();
    let b_done = fbce.new_block();
    let p_len = fbce.add_param(u64_2, ValueFact::Unknown, 0);
    let c0_b = fbce.add_const(ConstData::Scalar(0));
    let c1_b = fbce.add_const(ConstData::Scalar(1));
    let c2_b = fbce.add_const(ConstData::Scalar(2));
    let v0_b = fbce.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_b.0, 0, 0),
        u64_2,
        ValueFact::Const(0),
    );
    let v1_b = fbce.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_b.0, 0, 0),
        u64_2,
        ValueFact::Const(1),
    );
    let v2_b = fbce.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c2_b.0, 0, 0),
        u64_2,
        ValueFact::Const(2),
    );
    let ge2 = fbce.append_inst(
        b0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ge),
            p_len.0,
            v2_b.0,
        ),
        bool_2,
        ValueFact::Unknown,
    );
    fbce.append_inst(
        b0,
        InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, ge2.0, 0),
        u64_2,
        ValueFact::Unknown,
    );
    let limit = fbce.append_inst(
        b0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            p_len.0,
            v2_b.0,
        ),
        u64_2,
        ValueFact::Unknown,
    );
    let init_args = fbce.push_edge_args(&[v0_b]);
    fbce.set_term(
        b0,
        Terminator::Goto(JumpTarget {
            block: b_hdr,
            args: init_args,
        }),
    );
    let iv = fbce.add_block_param(b_hdr, u64_2);
    let loop_cond = fbce.append_inst(
        b_hdr,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            iv.0,
            limit.0,
        ),
        bool_2,
        ValueFact::Unknown,
    );
    fbce.set_term(
        b_hdr,
        Terminator::Branch {
            cond: loop_cond,
            then_target: JumpTarget {
                block: b_body,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b_done,
                args: RangeU32::EMPTY,
            },
        },
    );
    let iv_plus_2 = fbce.append_inst(
        b_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            iv.0,
            v2_b.0,
        ),
        u64_2,
        ValueFact::Unknown,
    );
    let bce_cond = fbce.append_inst(
        b_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            iv_plus_2.0,
            p_len.0,
        ),
        bool_2,
        ValueFact::Unknown,
    );
    fbce.set_term(
        b_body,
        Terminator::Branch {
            cond: bce_cond,
            then_target: JumpTarget {
                block: b_ok,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b_trap,
                args: RangeU32::EMPTY,
            },
        },
    );
    let iv_next = fbce.append_inst(
        b_ok,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            iv.0,
            v1_b.0,
        ),
        u64_2,
        ValueFact::Unknown,
    );
    let next_args = fbce.push_edge_args(&[iv_next]);
    fbce.set_term(
        b_ok,
        Terminator::Goto(JumpTarget {
            block: b_hdr,
            args: next_args,
        }),
    );
    fbce.set_term(b_trap, Terminator::Unreachable);
    fbce.set_term(b_done, Terminator::Return(Some(iv)));
    fbce.analyze_cfg_and_escapes();
    let mut cache = kfrc_cfg_opt::OptCache::default();
    let bce_stats = kfrc_cfg_opt::loops::optimize_loops_and_heap_with_semantic(
        &mut fbce,
        &kfrc_cfg_opt::forward::NoCallees,
        Some(&mut cache),
    );
    assert!(
        bce_stats.bounds_checks_eliminated >= 1,
        "SCEV BCE with SemanticAnalysis must fold iv+2 < len using Assume(len >= 2); stats={bce_stats:?}"
    );
    assert!(
        matches!(fbce.blocks[b_body.index()].term, Terminator::Goto(t) if t.block == b_ok),
        "b_body must unconditionally jump to b_ok after semantic SCEV BCE"
    );
}

#[test]
fn wave16_x64_div32_dead_sext32_and_inline_drop_cap() {
    use kfrc_cfg_x64::mir::MInst;

    // 1. `x64_div32`: 64-bit unsigned division where both operands have `UnsignedRange { max <= u32::MAX }`
    //    must lower to 32-bit `MInst::Div { is_32: true, signed: false }` and evaluate identically.
    let mut ts = RecordedTypes::new();
    let u64_ty = ts.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u32_ty = ts.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let i32_ty = ts.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let bool_ty = ts.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

    let mut fdiv = Function::new(
        "div32_u64_narrow_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        ts.clone(),
    );
    let b0 = fdiv.new_block();
    let pa = fdiv.add_param(
        u64_ty,
        ValueFact::UnsignedRange { min: 0, max: 1_000_000 },
        0,
    );
    let pb = fdiv.add_param(
        u64_ty,
        ValueFact::UnsignedRange { min: 1, max: 50_000 },
        0,
    );
    let mut q_rec = InstRec::new(
        Opcode::BinOp,
        AliasDomain::NONE,
        encode_binop(BinaryOp::Div),
        pa.0,
        pb.0,
    );
    q_rec.flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
    let q = fdiv.append_inst(b0, q_rec, u64_ty, ValueFact::Unknown);
    fdiv.set_term(b0, Terminator::Return(Some(q)));
    fdiv.analyze_cfg_and_escapes();
    fdiv.recompute_uses();
    let lir_div = kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(fdiv))
        .expect("div32 lir");
    let lowered_div = kfrc_cfg_x64::lower_to_x86_64(&lir_div);
    assert!(
        lowered_div.mfunc.blocks.iter().any(|b| {
            b.insts
                .iter()
                .any(|mi| matches!(mi, MInst::Div { is_32: true, signed: false, is_rem: false, .. }))
        }),
        "u64 division bounded <= u32::MAX must emit 32-bit divl"
    );
    let ev = kfrc_cfg_x64::eval::eval_machine(&lowered_div.mfunc, &[123_456, 97]).expect("eval");
    assert_eq!(ev.0, 123_456 / 97);

    // 2. `x64_dead_sext32`: `Cast(IntToInt, u32 -> i32)` whose sole user is `Eq(v, 0)` must NOT emit
    //    `MInst::Movsx { src_bits: 32 }`, letting `or %ecx, %eax; je` run without `movslq`!
    let mut fsext = Function::new(
        "dead_sext32_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        bool_ty,
        ts,
    );
    let sb0 = fsext.new_block();
    let sa = fsext.add_param(u32_ty, ValueFact::Unknown, 0);
    let sb = fsext.add_param(u32_ty, ValueFact::Unknown, 0);
    let or_v = fsext.append_inst(
        sb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitOr),
            sa.0,
            sb.0,
        ),
        u32_ty,
        ValueFact::Unknown,
    );
    let cast_i32 = fsext.append_inst(
        sb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::IntToInt),
            or_v.0,
            0,
        ),
        i32_ty,
        ValueFact::Unknown,
    );
    let c0 = fsext.add_const(ConstData::Scalar(0));
    let v0 = fsext.append_inst(
        sb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        i32_ty,
        ValueFact::Const(0),
    );
    let eq0 = fsext.append_inst(
        sb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Eq),
            cast_i32.0,
            v0.0,
        ),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    fsext.set_term(sb0, Terminator::Return(Some(eq0)));
    fsext.analyze_cfg_and_escapes();
    fsext.recompute_uses();
    let lir_sext = kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(fsext))
        .expect("sext lir");
    let lowered_sext = kfrc_cfg_x64::lower_to_x86_64(&lir_sext);
    assert!(
        !lowered_sext.mfunc.blocks.iter().any(|b| {
            b.insts
                .iter()
                .any(|mi| matches!(mi, MInst::Movsx { src_bits: 32, .. }))
        }),
        "u32->i32 cast solely compared via 32-bit Eq(0) must omit dead movslq"
    );
    assert_eq!(
        kfrc_cfg_x64::eval::eval_machine(&lowered_sext.mfunc, &[0, 0])
            .expect("eval 0")
            .0,
        1
    );
    assert_eq!(
        kfrc_cfg_x64::eval::eval_machine(&lowered_sext.mfunc, &[0x8000_0000, 0])
            .expect("eval high bit")
            .0,
        0
    );

    // 3. `drop_glue_loop_cap`: slice drop loop calling a non-trivial element destructor in_loop
    //    must be rejected instead of cloning recursive enum drop trees.
    // 4. `inline_tiny_leaf_sret`: tiny call-free loop-free sret wrapper (`sret_bytes >= 16`)
    //    admitted as a free site even in a large (`projected=650`) caller, while a scalar helper
    //    (`sret_bytes == 0`) with identical size is NOT bypassed.
    {
        use kfrc_cfg::opt::forward::NoCallees;
        use kfrc_cfg::opt::policy::inline::{
            InlineDecision, InlinePolicy, InlineRejectReason, InlineSiteContext,
        };
        use kfrc_cfg::opt::PassEnv;
        use kfrc_cfg::summary::FunctionSummary;

        let mut ts2 = RecordedTypes::new();
        let u64_t = ts2.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_t = ts2.intern(
            TypeShape::RawPointer {
                pointee: u64_t,
                mutability: Mutability::Mut,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let make_fn = |name: &str, ret_indirect: bool, n_ops: usize| -> Function {
            let mut f = Function::new(
                name,
                FunctionAbi {
                    args: vec![PassMode::Direct],
                    ret: if ret_indirect {
                        PassMode::Indirect
                    } else {
                        PassMode::Direct
                    },
                    c_variadic: false,
                },
                u64_t,
                ts2.clone(),
            );
            let p = f.add_param(ptr_t, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let c1 = f.add_const(ConstData::Scalar(1));
            let v1 = f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
                u64_t,
                ValueFact::Const(1),
            );
            let mut acc = v1;
            for _ in 0..n_ops {
                acc = f.append_inst(
                    bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Add),
                        acc.0,
                        v1.0,
                    ),
                    u64_t,
                    ValueFact::Unknown,
                );
            }
            f.set_term(bb, Terminator::Return(Some(if n_ops > 0 { acc } else { p })));
            f.analyze_cfg_and_escapes();
            f
        };

        let drop_caller = make_fn("core::ptr::drop_in_place::<[Ast]>", false, 2);
        let drop_callee = make_fn("core::ptr::drop_in_place::<Ast>", false, 20);
        let mut drop_sum = FunctionSummary::compute(&drop_callee);
        drop_sum.live_insts = 60;
        let provider = NoCallees;
        let drop_ctx = InlineSiteContext {
            caller: &drop_caller,
            callee_sym: "core::ptr::drop_in_place::<Ast>",
            callee_fn: &drop_callee,
            summary: &drop_sum,
            args: &[drop_caller.param_values[0]],
            arg_const_mask: 0,
            arg_slot_mask: 0,
            arg_fn_mask: 0,
            in_loop: true,
            in_cold: false,
            in_rare_arm: false,
            caller_has_wide_switch: false,
            inline_depth: 0,
            repeat_count: 0,
            projected_insts: 60,
            hot_growth_used: 0,
            ord_growth_used: 0,
            reserved_growth: 0,
            pruned_residual_preview: None,
        };
        assert_eq!(
            InlinePolicy::evaluate(&drop_ctx, &provider, PassEnv::get()),
            InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit),
            "drop_glue_loop_cap must reject non-trivial nested drop_in_place inside slice drop loop"
        );

        let parser_caller = make_fn("humantime::Parser::parse_unit", false, 4);
        let sret_callee = make_fn("humantime::OverflowOp::mul", true, 8);
        let mut sret_sum = FunctionSummary::compute(&sret_callee);
        sret_sum.sret_bytes = 48;
        sret_sum.live_insts = 8;
        sret_sum.emitted_hot = 9;
        sret_sum.residual_cold_cost = 0;
        sret_sum.slot_count = 2;
        let sret_ctx = InlineSiteContext {
            caller: &parser_caller,
            callee_sym: "humantime::OverflowOp::mul",
            callee_fn: &sret_callee,
            summary: &sret_sum,
            args: &[parser_caller.param_values[0]],
            arg_const_mask: 0,
            arg_slot_mask: 1,
            arg_fn_mask: 0,
            in_loop: false,
            in_cold: false,
            in_rare_arm: false,
            caller_has_wide_switch: true,
            inline_depth: 0,
            repeat_count: 10,
            projected_insts: 650,
            hot_growth_used: 0,
            ord_growth_used: 0,
            reserved_growth: 0,
            pruned_residual_preview: None,
        };
        assert!(
            matches!(
                InlinePolicy::evaluate(&sret_ctx, &provider, PassEnv::get()),
                InlineDecision::Inline { is_free: true, .. }
            ),
            "inline_tiny_leaf_sret must admit tiny 48B sret leaf wrapper in large caller"
        );

        // 5. `summary_sret_size`: normalized `PlaceAddress { pointee }` sret function whose
        //    `is_indirect_ret` slot was eliminated by NRVO still reports `sret_bytes == 48`.
        let mut ts3 = RecordedTypes::new();
        let u8_3 = ts3.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let big48 = ts3.intern(
            TypeShape::Array {
                element: u8_3,
                length: 48,
            },
            Some(SizeAlign { size: 48, align: 8 }),
        );
        let sret_addr = ts3.intern(
            TypeShape::PlaceAddress { pointee: big48 },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut nrvo_sret = Function::new(
            "nrvo_sret_48_test",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            sret_addr,
            ts3,
        );
        let p0 = nrvo_sret.add_param(sret_addr, ValueFact::NonNull, 48);
        let bb = nrvo_sret.new_block();
        nrvo_sret.set_term(bb, Terminator::Return(Some(p0)));
        nrvo_sret.analyze_cfg_and_escapes();
        let nrvo_sum = FunctionSummary::compute(&nrvo_sret);
        assert_eq!(
            nrvo_sum.sret_bytes, 48,
            "summary_sret_size must preserve sret_bytes after NRVO removes is_indirect_ret slot"
        );
    }
}

#[test]
fn wave17_sub_const_dom_range_reassoc_and_cold_result_sret() {
    // 1. `sub_const_dom_range` + `add_sub_const_reassoc`:
    //    `if len >= 256`: 4x chained `Sub(len, 64)` with 3x intermediate `len_k < 64` checks and
    //    4x chained `FieldAddr(ptr, 64)` must fold all 3 intermediate checks to `false`, collapse
    //    `Sub(Sub(Sub(Sub(len, 64), 64), 64), 64)` -> `Sub(len, 256)`, and collapse
    //    `FieldAddr^4(ptr, 64)` -> `FieldAddr(ptr, 256)`.
    let mut ts = RecordedTypes::new();
    let u8_ty = ts.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = ts.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = ts.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr_u8 = ts.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "crc_chunk4_sub_dom_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        ts.clone(),
    );
    let p_ptr = f.add_param(ptr_u8, ValueFact::NonNull, 0);
    let p_len = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let b0 = f.new_block();
    let b1 = f.new_block();
    let b2 = f.new_block();
    let b3 = f.new_block();
    let b4 = f.new_block();
    let b_exit = f.new_block();
    let b_trap = f.new_block();

    let c256 = f.add_const(ConstData::Scalar(256));
    let v256 = f.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c256.0, 0, 0),
        u64_ty,
        ValueFact::Const(256),
    );
    let c64 = f.add_const(ConstData::Scalar(64));
    let v64 = f.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let ge256 = f.append_inst(
        b0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ge),
            p_len.0,
            v256.0,
        ),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    f.set_term(
        b0,
        Terminator::Branch {
            cond: ge256,
            then_target: JumpTarget {
                block: b1,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b_exit,
                args: RangeU32::EMPTY,
            },
        },
    );

    let sub1 = f.append_inst(
        b1,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            p_len.0,
            v64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let fa1 = f.append_inst(
        b1,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 64, p_ptr.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let lt1 = f.append_inst(
        b1,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            sub1.0,
            v64.0,
        ),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    f.set_term(
        b1,
        Terminator::Branch {
            cond: lt1,
            then_target: JumpTarget {
                block: b_trap,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b2,
                args: RangeU32::EMPTY,
            },
        },
    );

    let sub2 = f.append_inst(
        b2,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            sub1.0,
            v64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let fa2 = f.append_inst(
        b2,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 64, fa1.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let lt2 = f.append_inst(
        b2,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            sub2.0,
            v64.0,
        ),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    f.set_term(
        b2,
        Terminator::Branch {
            cond: lt2,
            then_target: JumpTarget {
                block: b_trap,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b3,
                args: RangeU32::EMPTY,
            },
        },
    );

    let sub3 = f.append_inst(
        b3,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            sub2.0,
            v64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let fa3 = f.append_inst(
        b3,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 64, fa2.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let lt3 = f.append_inst(
        b3,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            sub3.0,
            v64.0,
        ),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    f.set_term(
        b3,
        Terminator::Branch {
            cond: lt3,
            then_target: JumpTarget {
                block: b_trap,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: b4,
                args: RangeU32::EMPTY,
            },
        },
    );

    let sub4 = f.append_inst(
        b4,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            sub3.0,
            v64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let fa4 = f.append_inst(
        b4,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 64, fa3.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let byte = f.append_inst(
        b4,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, fa4.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let byte64 = f.append_inst(
        b4,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::IntToInt),
            byte.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let res = f.append_inst(
        b4,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            sub4.0,
            byte64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(b4, Terminator::Return(Some(res)));
    f.set_term(b_exit, Terminator::Return(Some(p_len)));
    f.set_term(b_trap, Terminator::Unreachable);
    f.analyze_cfg_and_escapes();

    let (opt, _) = kfrc_cfg::opt::optimize_function(
        f,
        &kfrc_cfg_opt::forward::NoCallees,
        kfrc_cfg::opt::OptConfig::default(),
    );
    assert!(
        !opt.blocks
            .iter()
            .any(|b| matches!(b.term, Terminator::Unreachable)),
        "all 3 intermediate `len_k < 64` trap branches must be eliminated under `len >= 256`"
    );
    let sub_count = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|&&v| {
            let r = opt.inst(v);
            !r.is_dead()
                && r.op == Opcode::BinOp
                && matches!(
                    kfrc_cfg_ir::ir::decode_binop(r.aux),
                    BinaryOp::Sub | BinaryOp::SubUnchecked
                )
        })
        .count();
    assert_eq!(
        sub_count, 1,
        "4x chained `Sub(len, 64)` must collapse into 1 `Sub(len, 256)`"
    );
    assert!(
        opt.blocks.iter().flat_map(|b| &b.insts).any(|&v| {
            let r = opt.inst(v);
            !r.is_dead() && ((r.op == Opcode::FieldAddr && r.aux == 256) || (r.op == Opcode::Load && r.aux == 256))
        }),
        "4x chained `FieldAddr(ptr, 64)` must collapse to offset 256"
    );

    // 2. Soundness: `len >= 128` proves `len - 64 >= 64` (true) but NOT `(len - 64) - 64 >= 64`!
    let mut fs = Function::new(
        "sub_dom_soundness",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        bool_ty,
        ts.clone(),
    );
    let slen = fs.add_param(u64_ty, ValueFact::UnsignedRange { min: 128, max: u64::MAX }, 0);
    let sb0 = fs.new_block();
    let sc64 = fs.add_const(ConstData::Scalar(64));
    let sv64 = fs.append_inst(
        sb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, sc64.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let s1 = fs.append_inst(
        sb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            slen.0,
            sv64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let s2 = fs.append_inst(
        sb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            s1.0,
            sv64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0 = fs.add_const(ConstData::Scalar(0));
    let v0 = fs.append_inst(
        sb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        bool_ty,
        ValueFact::Const(0),
    );
    fs.set_term(sb0, Terminator::Return(Some(v0)));
    fs.analyze_cfg_and_escapes();
    let q = SemanticQuery::new(&fs, &[], None);
    assert_eq!(q.eval_cmp(BinaryOp::Lt, false, s1, sv64, Some(sb0)), Some(false));
    assert_eq!(q.eval_cmp(BinaryOp::Lt, false, s2, sv64, Some(sb0)), None);

    // 3. `cold_result_sret`: NRVO'd normalized `PlaceAddress { pointee: Result }` (0 slots)
    //    writing `Err` tag to `sret` and jumping to a shared `Return(Some(sret))` join must be
    //    marked `is_cold = true` and `returns_err = true` during lowering.
    let mut ts_r = RecordedTypes::new();
    let u8_r = ts_r.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let bool_r = ts_r.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let res_ty = ts_r.intern(
        TypeShape::Adt {
            name: "Result<u64, BigErr>".to_owned(),
        },
        Some(SizeAlign { size: 48, align: 8 }),
    );
    ts_r.enums.insert(
        res_ty,
        kfrc_body::EnumLayout {
            tag: Some(kfrc_body::FieldLayout {
                offset: 0,
                ty: u8_r,
            }),
            encoding: kfrc_body::TagEncoding::Direct {
                discriminants: vec![0, 1],
            },
        },
    );
    ts_r.record_result_err(res_ty, 1);
    let sret_ty = ts_r.intern(
        TypeShape::PlaceAddress { pointee: res_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut fr = Function::new(
        "cold_result_sret_nrvo",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        sret_ty,
        ts_r,
    );
    let rp_sret = fr.add_param(sret_ty, ValueFact::NonNull, 48);
    let rp_cond = fr.add_param(bool_r, ValueFact::Unknown, 0);
    let rb0 = fr.new_block();
    let rb_ok = fr.new_block();
    let rb_err = fr.new_block();
    let rb_ret = fr.new_block();
    fr.set_term(
        rb0,
        Terminator::Branch {
            cond: rp_cond,
            then_target: JumpTarget {
                block: rb_ok,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: rb_err,
                args: RangeU32::EMPTY,
            },
        },
    );
    let c_ok = fr.add_const(ConstData::Scalar(0));
    let v_ok = fr.append_inst(
        rb_ok,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_ok.0, 0, 0),
        u8_r,
        ValueFact::Const(0),
    );
    fr.append_inst(
        rb_ok,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, rp_sret.0, v_ok.0),
        u8_r,
        ValueFact::Unknown,
    );
    fr.set_term(
        rb_ok,
        Terminator::Goto(JumpTarget {
            block: rb_ret,
            args: RangeU32::EMPTY,
        }),
    );
    let c_err = fr.add_const(ConstData::Scalar(1));
    let v_err = fr.append_inst(
        rb_err,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_err.0, 0, 0),
        u8_r,
        ValueFact::Const(1),
    );
    fr.append_inst(
        rb_err,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, rp_sret.0, v_err.0),
        u8_r,
        ValueFact::Unknown,
    );
    fr.set_term(
        rb_err,
        Terminator::Goto(JumpTarget {
            block: rb_ret,
            args: RangeU32::EMPTY,
        }),
    );
    fr.set_term(rb_ret, Terminator::Return(Some(rp_sret)));
    fr.analyze_cfg_and_escapes();
    let lir = kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(fr))
        .expect("cold_result_sret lir");
    assert!(
        lir.blocks.iter().any(|b| b.is_cold && b.returns_err),
        "NRVO'd sret Result::Err block must be marked is_cold && returns_err"
    );

    // 4. Negative-offset `Sub(idx, k)` indexed byte copy merging (prevents `add_sub_const_reassoc`
    //    from breaking `itoa`'s `buf[idx - 4] = tbl[0]; buf[idx - 3] = tbl[1]` 2-byte store merge).
    let mut ts_m = RecordedTypes::new();
    let u8_m = ts_m.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_m = ts_m.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit_m = ts_m.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let ptr_u8_ro = ts_m.intern(
        TypeShape::Reference {
            pointee: u8_m,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8_rw = ts_m.intern(
        TypeShape::Reference {
            pointee: u8_m,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut fm = Function::new(
        "store_merge_sub_idx_test",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        unit_m,
        ts_m,
    );
    let pm_src = fm.add_param(ptr_u8_ro, ValueFact::NonNull, 2);
    let pm_dst = fm.add_param(ptr_u8_rw, ValueFact::NonNull, 4);
    let pm_idx = fm.add_param(u64_m, ValueFact::Unknown, 0);
    let mb0 = fm.new_block();
    let mc4 = fm.add_const(ConstData::Scalar(4));
    let mv4 = fm.append_inst(
        mb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, mc4.0, 0, 0),
        u64_m,
        ValueFact::Const(4),
    );
    let mc3 = fm.add_const(ConstData::Scalar(3));
    let mv3 = fm.append_inst(
        mb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, mc3.0, 0, 0),
        u64_m,
        ValueFact::Const(3),
    );
    let idx4 = fm.append_inst(
        mb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            pm_idx.0,
            mv4.0,
        ),
        u64_m,
        ValueFact::Unknown,
    );
    let idx3 = fm.append_inst(
        mb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            pm_idx.0,
            mv3.0,
        ),
        u64_m,
        ValueFact::Unknown,
    );
    let s0 = fm.append_inst(
        mb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, pm_src.0, 0),
        u8_m,
        ValueFact::Unknown,
    );
    let d0 = fm.append_inst(
        mb0,
        InstRec::new(Opcode::IndexAddr, AliasDomain::unique(0), 1, pm_dst.0, idx4.0),
        ptr_u8_rw,
        ValueFact::NonNull,
    );
    fm.append_inst(
        mb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, d0.0, s0.0),
        unit_m,
        ValueFact::Unknown,
    );
    let s1 = fm.append_inst(
        mb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 1, pm_src.0, 0),
        u8_m,
        ValueFact::Unknown,
    );
    let d1 = fm.append_inst(
        mb0,
        InstRec::new(Opcode::IndexAddr, AliasDomain::unique(0), 1, pm_dst.0, idx3.0),
        ptr_u8_rw,
        ValueFact::NonNull,
    );
    fm.append_inst(
        mb0,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, d1.0, s1.0),
        unit_m,
        ValueFact::Unknown,
    );
    fm.set_term(mb0, Terminator::Return(None));
    fm.analyze_cfg_and_escapes();
    fm.recompute_uses();
    let merged = kfrc_cfg_opt::memcpyopt::run_store_merge(&mut fm);
    assert!(
        merged >= 1,
        "run_store_merge must merge adjacent Sub(idx, 4) and Sub(idx, 3) byte copies into a 2-byte copy"
    );
}
