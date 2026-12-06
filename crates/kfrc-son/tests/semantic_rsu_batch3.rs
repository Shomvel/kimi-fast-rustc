//! RSU-3.1, RSU-4 & RSU-5 positive and negative soundness tests (N3.1, N4.1, N5.1, N5.2).

use kfrc_body::*;
use kfrc_son::{
    ArgPermission, FunctionGraph, Opcode, build_graph, optimize_specialized_graph, verify_graph,
};

struct Types {
    types: RecordedTypes,
    word: TyId,
    nonzero_u8: TyId,
    bool_ty: TyId,
    mut_ref: TyId,
    shared_ref: TyId,
    raw_mut: TyId,
    box_word: TyId,
    parser: TyId,
}

fn types() -> Types {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let _u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let nonzero_u8 = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.record_scalar_validity(
        nonzero_u8,
        ScalarValidity::Scalar(ScalarValidRange::new(8, 1, 255).unwrap()),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut_ref = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Mut,
            pointee: word,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let shared_ref = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: word,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let raw_mut = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: word,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    // Single-pointer Box<u64, Global>-like struct wrapper.
    let box_word = types.intern(
        TypeShape::Adt {
            name: "test::BoxWord".into(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_aggregate(
        box_word,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: raw_mut,
                    offset: 0,
                },
                FieldLayout {
                    ty: unit,
                    offset: 8,
                },
            ],
            variants: vec![],
        },
    );
    // Shallow value-passed struct carrying a `&u64` field and a `u64` cursor.
    let parser = types.intern(
        TypeShape::Adt {
            name: "test::Parser".into(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_aggregate(
        parser,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: shared_ref,
                    offset: 0,
                },
                FieldLayout {
                    ty: word,
                    offset: 8,
                },
            ],
            variants: vec![],
        },
    );
    Types {
        types,
        word,
        nonzero_u8,
        bool_ty,
        mut_ref,
        shared_ref,
        raw_mut,
        box_word,
        parser,
    }
}

fn local(b: &mut BodyBuilder, ty: TyId) -> LocalId {
    b.add_local(LocalDecl {
        ty,
        mutability: Mutability::Mut,
        name: None,
    })
}

fn deref(b: &mut BodyBuilder, ptr: LocalId) -> Place {
    Place {
        local: ptr,
        projection: b.add_projection(vec![ProjectionElem::Deref]),
    }
}

fn scalar(b: &mut BodyBuilder, ty: TyId, bits: u128) -> Operand {
    Operand::Constant(b.add_constant(Constant {
        ty,
        kind: ConstantKind::Scalar(bits),
    }))
}

fn count_op(graph: &FunctionGraph, op: Opcode) -> usize {
    graph.ids().filter(|&n| graph.op(n) == op).count()
}

/// Build `fn(p0, p1: &mut u64, n: u64) -> u64` that loops `n` times, loading `*load_ptr`
/// (either `p0` directly or `p0.0` for `Parser`), adding it to `acc`, and storing to `*p1`.
fn build_loop_load_body(
    t: &Types,
    p0_ty: TyId,
    load_from_field0: bool,
    load_ptr_ty: TyId,
) -> Body {
    let mut b = BodyBuilder::new(
        "loop_load",
        FunctionAbi {
            args: vec![
                if load_from_field0 {
                    PassMode::Pair
                } else {
                    PassMode::Direct
                },
                PassMode::Direct,
                PassMode::Direct,
            ],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        t.types.clone(),
    );
    let ret = local(&mut b, t.word);
    let p0 = local(&mut b, p0_ty);
    let p1 = local(&mut b, t.mut_ref);
    let n = local(&mut b, t.word);
    b.set_arg_count(3);
    let i = local(&mut b, t.word);
    let acc = local(&mut b, t.word);
    let cond = local(&mut b, t.bool_ty);
    let ptr_tmp = local(&mut b, load_ptr_ty);
    let val = local(&mut b, t.word);
    let one_i = scalar(&mut b, t.word, 1);
    let zero = scalar(&mut b, t.word, 0);

    // bb0: entry -> init i = 0, acc = 0, jump to header bb1.
    b.push_statement(StatementKind::Assign(Place::local(i), Rvalue::Use(zero)));
    b.push_statement(StatementKind::Assign(Place::local(acc), Rvalue::Use(zero)));
    let bb0 = b.finish_block(Terminator::Goto(BlockId(1)), false);
    assert_eq!(bb0, BlockId(0));

    // bb1: loop header -> if i < n goto bb2 else bb3.
    b.push_statement(StatementKind::Assign(
        Place::local(cond),
        Rvalue::BinaryOp(
            BinaryOp::Lt,
            Operand::Copy(Place::local(i)),
            Operand::Copy(Place::local(n)),
        ),
    ));
    let bb1 = b.finish_block(
        Terminator::SwitchInt {
            discriminant: Operand::Copy(Place::local(cond)),
            targets: SwitchTargets {
                cases: vec![(0, BlockId(3))],
                otherwise: BlockId(2),
            },
        },
        false,
    );
    assert_eq!(bb1, BlockId(1));

    // bb2: body -> load from p0 (or p0.0), acc += val, *p1 = acc, i += 1, goto bb1.
    if load_from_field0 {
        let proj = b.add_projection(vec![ProjectionElem::Field(FieldIndex(0), load_ptr_ty)]);
        b.push_statement(StatementKind::Assign(
            Place::local(ptr_tmp),
            Rvalue::Use(Operand::Copy(Place {
                local: p0,
                projection: proj,
            })),
        ));
    } else {
        b.push_statement(StatementKind::Assign(
            Place::local(ptr_tmp),
            Rvalue::Use(Operand::Copy(Place::local(p0))),
        ));
    }
    let d_load = deref(&mut b, ptr_tmp);
    b.push_statement(StatementKind::Assign(
        Place::local(val),
        Rvalue::Use(Operand::Copy(d_load)),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(acc),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(acc)),
            Operand::Copy(Place::local(val)),
        ),
    ));
    let d_store = deref(&mut b, p1);
    b.push_statement(StatementKind::Assign(
        d_store,
        Rvalue::Use(Operand::Copy(Place::local(acc))),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(i),
        Rvalue::BinaryOp(BinaryOp::Add, Operand::Copy(Place::local(i)), one_i),
    ));
    let bb2 = b.finish_block(Terminator::Goto(BlockId(1)), false);
    assert_eq!(bb2, BlockId(2));

    // bb3: exit -> return acc.
    b.push_statement(StatementKind::Assign(
        Place::local(ret),
        Rvalue::Use(Operand::Copy(Place::local(acc))),
    ));
    let bb3 = b.finish_block(Terminator::Return, false);
    assert_eq!(bb3, BlockId(3));

    b.finish()
}

#[test]
fn rsu4_2_and_rsu5_1_field_frozen_load_hoisted_out_of_loop() {
    let t = types();
    let body = build_loop_load_body(&t, t.parser, true, t.shared_ref);
    let mut graph = build_graph(&body).unwrap();
    graph.arg_permissions = vec![
        ArgPermission::None,
        ArgPermission::Unique {
            dereferenceable: Some(8),
        },
        ArgPermission::None,
    ];
    graph.arg_field_permissions.insert(
        (0, 0),
        ArgPermission::Frozen {
            dereferenceable: Some(8),
        },
    );
    verify_graph(&mut graph).unwrap();

    let stats = optimize_specialized_graph(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    assert_eq!(
        stats.loads_hoisted, 1,
        "expected loop-invariant LoadValue from Frozen Parser.0 to be hoisted"
    );
    assert_eq!(count_op(&graph, Opcode::LoadValue), 1);
}

#[test]
fn rsu4_1_box_unique_permission_verifies_and_hoists_across_disjoint_store() {
    let t = types();
    let body = build_loop_load_body(&t, t.box_word, true, t.raw_mut);
    let mut graph = build_graph(&body).unwrap();
    graph.arg_permissions = vec![
        ArgPermission::Unique {
            dereferenceable: Some(8),
        },
        ArgPermission::Unique {
            dereferenceable: Some(8),
        },
        ArgPermission::None,
    ];
    verify_graph(&mut graph).unwrap();

    let stats = optimize_specialized_graph(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    assert_eq!(
        stats.loads_hoisted, 1,
        "expected loop-invariant LoadValue from Unique Box<u64> to hoist across disjoint &mut u64 store"
    );

    // Negative verifier check (N4.1): Frozen is forbidden on a non-reference Box struct.
    let mut bad = build_graph(&body).unwrap();
    bad.arg_permissions = vec![
        ArgPermission::Frozen {
            dereferenceable: Some(8),
        },
        ArgPermission::None,
        ArgPermission::None,
    ];
    assert!(verify_graph(&mut bad).is_err());
}

#[test]
fn rsu5_1_negative_n5_1_unsized_non_dereferenceable_load_not_speculated_on_zero_trip_loop() {
    let t = types();
    let body = build_loop_load_body(&t, t.shared_ref, false, t.shared_ref);
    let mut graph = build_graph(&body).unwrap();
    // Frozen with `dereferenceable: None` (e.g., slice data pointer): cannot
    // speculate to preheader because loop may execute 0 times.
    graph.arg_permissions = vec![
        ArgPermission::Frozen {
            dereferenceable: None,
        },
        ArgPermission::Unique {
            dereferenceable: Some(8),
        },
        ArgPermission::None,
    ];
    verify_graph(&mut graph).unwrap();

    let stats = optimize_specialized_graph(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    assert_eq!(
        stats.loads_hoisted, 0,
        "N5.1: must NOT speculate non-dereferenceable load out of 0-trip-capable loop"
    );
}

#[test]
fn rsu5_1_negative_n5_2_aliasing_store_blocks_load_hoisting() {
    let t = types();
    let body = build_loop_load_body(&t, t.raw_mut, false, t.raw_mut);
    let mut graph = build_graph(&body).unwrap();
    // Raw pointer p0 may alias p1 (no Unique/Frozen on p0 or p1).
    graph.arg_permissions = vec![
        ArgPermission::None,
        ArgPermission::None,
        ArgPermission::None,
    ];
    verify_graph(&mut graph).unwrap();

    let stats = optimize_specialized_graph(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    assert_eq!(
        stats.loads_hoisted, 0,
        "N5.2: potentially aliasing store inside loop must block Load LICM"
    );
}

#[test]
fn rsu3_1_scalar_validity_comparison_narrows_valid_constant_and_rejects_out_of_range() {
    let t = types();

    // Case 1: `x: NonZeroU8` widened to `u64` and compared with `42u64` (valid in 1..=255) -> narrows!
    let make_cmp = |rhs_val: u128| {
        let mut b = BodyBuilder::new(
            "cmp_nz",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            t.types.clone(),
        );
        let ret = local(&mut b, t.bool_ty);
        let x = local(&mut b, t.nonzero_u8);
        b.set_arg_count(1);
        let wide = local(&mut b, t.word);
        let rhs = scalar(&mut b, t.word, rhs_val);
        b.push_statement(StatementKind::Assign(
            Place::local(wide),
            Rvalue::Cast(CastKind::IntToInt, Operand::Copy(Place::local(x)), t.word),
        ));
        b.push_statement(StatementKind::Assign(
            Place::local(ret),
            Rvalue::BinaryOp(BinaryOp::Eq, Operand::Copy(Place::local(wide)), rhs),
        ));
        b.finish_block(Terminator::Return, false);
        let mut g = build_graph(&b.finish()).unwrap();
        optimize_specialized_graph(&mut g).unwrap();
        verify_graph(&mut g).unwrap();
        g
    };

    let narrowed = make_cmp(42);
    assert_eq!(
        count_op(&narrowed, Opcode::IntCast),
        0,
        "valid constant 42 in NonZeroU8 range 1..=255 should narrow Compare and eliminate IntCast"
    );

    // Case 2 (N3.1): `0` is outside NonZeroU8's range 1..=255; must NOT create a `0: NonZeroU8` constant.
    let kept = make_cmp(0);
    for node in kept.ids() {
        if kept.op(node) == Opcode::Const && kept.rust_type(node) == Some(t.nonzero_u8) {
            assert_ne!(
                kept.constant_value(node),
                0,
                "N3.1: must never fabricate an out-of-range NonZeroU8 constant 0"
            );
        }
    }
}
