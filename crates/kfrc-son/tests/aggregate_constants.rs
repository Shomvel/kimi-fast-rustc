//! Semantic decoding of scalar- and address-encoded aggregate constants.
//!
//! Verifies that Body → S construction decodes nested structs, tuples, arrays,
//! ZST wrappers, direct/niche enums, `MaybeUninit`, and pointer-provenance
//! constants into pure value constructors (`Aggregate`, `MakeVariant`, `Repeat`,
//! `SymbolAddress`, `TransmuteValue`, scalar `Const`) while preserving
//! `ConstRepr` fallback for invalid/opaque bit patterns and cleanly rejecting
//! unsupported shapes.

use kfrc_body::*;
use kfrc_son::{
    BuildError, FunctionGraph, InterpretError, Interpreter, Opcode, Outcome, SemanticOutcome,
    Value, build_graph, lower_layout, optimize_specialized_graph, verify_graph,
};

fn local(builder: &mut BodyBuilder, ty: TyId) -> LocalId {
    builder.add_local(LocalDecl {
        ty,
        mutability: Mutability::Mut,
        name: None,
    })
}

fn copy(local: LocalId) -> Operand {
    Operand::Copy(Place::local(local))
}

fn assign(builder: &mut BodyBuilder, target: LocalId, value: Rvalue) {
    builder.push_statement(StatementKind::Assign(Place::local(target), value));
}

fn field_place(builder: &mut BodyBuilder, base: LocalId, path: &[(u32, TyId)]) -> Place {
    let elems = path
        .iter()
        .map(|&(index, ty)| ProjectionElem::Field(FieldIndex(index), ty))
        .collect();
    Place {
        local: base,
        projection: builder.add_projection(elems),
    }
}

fn variant_field_place(
    builder: &mut BodyBuilder,
    base: LocalId,
    variant: u32,
    field: u32,
    ty: TyId,
) -> Place {
    let elems = vec![
        ProjectionElem::Downcast(VariantIndex(variant)),
        ProjectionElem::Field(FieldIndex(field), ty),
    ];
    Place {
        local: base,
        projection: builder.add_projection(elems),
    }
}

fn deref_place(builder: &mut BodyBuilder, base: LocalId) -> Place {
    Place {
        local: base,
        projection: builder.add_projection(vec![ProjectionElem::Deref]),
    }
}

fn compile_and_check_equivalence(body: &Body) -> (FunctionGraph, FunctionGraph) {
    let mut s_graph = build_graph(body).expect("build S graph");
    verify_graph(&mut s_graph).expect("verify S graph");
    let mut opt_graph = s_graph.clone();
    optimize_specialized_graph(&mut opt_graph).expect("optimize S graph");
    verify_graph(&mut opt_graph).expect("verify optimized S graph");
    let mut l_graph = opt_graph.clone();
    lower_layout(&mut l_graph).expect("lower to L graph");
    verify_graph(&mut l_graph).expect("verify L graph");
    (s_graph, l_graph)
}

fn run_both_and_expect_scalar(body: &Body, expected: u64) -> FunctionGraph {
    let (s_graph, l_graph) = compile_and_check_equivalence(body);
    let mut no_calls = |symbol: &str, _: &[u64]| Err(InterpretError::Malformed(format!("unexpected call {symbol}")));
    let mut no_sem_calls = |symbol: &str, _: &[Value]| Err(InterpretError::Malformed(format!("unexpected call {symbol}")));
    assert_eq!(
        Interpreter::new(&s_graph)
            .run_values(&[], &mut no_sem_calls)
            .expect("semantic interpret"),
        SemanticOutcome::Return(Value::Scalar(expected)),
        "semantic interpreter mismatch"
    );
    assert_eq!(
        Interpreter::new(&l_graph)
            .run(&[], &mut no_calls)
            .expect("layout interpret"),
        Outcome::Return(expected),
        "layout interpreter mismatch"
    );
    s_graph
}

fn record_struct(
    types: &mut RecordedTypes,
    name: &str,
    size_align: SizeAlign,
    fields: Vec<FieldLayout>,
) -> TyId {
    let ty = types.intern(TypeShape::Adt { name: name.into() }, Some(size_align));
    types.record_aggregate(
        ty,
        AggregateLayout {
            fields: fields.clone(),
            variants: vec![fields],
        },
    );
    ty
}

#[test]
fn scalar_nested_cell_zst_and_array_decode_to_value_constructors() {
    let mut types = RecordedTypes::new();
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u16_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W16,
            signed: false,
        },
        Some(SizeAlign { size: 2, align: 2 }),
    );
    let isize_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::Pointer,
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
    let phantom = record_struct(&mut types, "Phantom", SizeAlign { size: 0, align: 1 }, vec![]);
    let unsafe_cell = record_struct(
        &mut types,
        "UnsafeCell<isize>",
        SizeAlign { size: 8, align: 8 },
        vec![FieldLayout {
            ty: isize_ty,
            offset: 0,
        }],
    );
    let cell = record_struct(
        &mut types,
        "Cell<isize>",
        SizeAlign { size: 8, align: 8 },
        vec![FieldLayout {
            ty: unsafe_cell,
            offset: 0,
        }],
    );
    let packed = record_struct(
        &mut types,
        "Packed",
        SizeAlign { size: 4, align: 2 },
        vec![
            FieldLayout {
                ty: u8_ty,
                offset: 0,
            },
            FieldLayout {
                ty: phantom,
                offset: 0,
            },
            FieldLayout {
                ty: u16_ty,
                offset: 2,
            },
            FieldLayout {
                ty: unit,
                offset: 0,
            },
        ],
    );
    let bytes4 = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 4,
        },
        Some(SizeAlign { size: 4, align: 1 }),
    );

    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut builder = BodyBuilder::new("scalar_nested", abi, types);
    let ret = local(&mut builder, u64_ty);
    let cell_local = local(&mut builder, cell);
    let packed_local = local(&mut builder, packed);
    let arr_local = local(&mut builder, bytes4);
    let a = local(&mut builder, isize_ty);
    let b = local(&mut builder, u8_ty);
    let c = local(&mut builder, u16_ty);
    let d = local(&mut builder, u8_ty);
    let a64 = local(&mut builder, u64_ty);
    let b64 = local(&mut builder, u64_ty);
    let c64 = local(&mut builder, u64_ty);
    let d64 = local(&mut builder, u64_ty);
    let s1 = local(&mut builder, u64_ty);
    let s2 = local(&mut builder, u64_ty);

    let cell_const = Operand::Constant(builder.add_constant(Constant {
        ty: cell,
        kind: ConstantKind::Scalar(17),
    }));
    let packed_const = Operand::Constant(builder.add_constant(Constant {
        ty: packed,
        kind: ConstantKind::Scalar((0x0123u128 << 16) | 0x45),
    }));
    let arr_const = Operand::Constant(builder.add_constant(Constant {
        ty: bytes4,
        kind: ConstantKind::Scalar(0x04_03_02_01),
    }));

    assign(&mut builder, cell_local, Rvalue::Use(cell_const));
    assign(&mut builder, packed_local, Rvalue::Use(packed_const));
    assign(&mut builder, arr_local, Rvalue::Use(arr_const));

    let cell_inner = field_place(&mut builder, cell_local, &[(0, unsafe_cell), (0, isize_ty)]);
    let packed_a = field_place(&mut builder, packed_local, &[(0, u8_ty)]);
    let packed_c = field_place(&mut builder, packed_local, &[(2, u16_ty)]);
    let arr_elem = Place {
        local: arr_local,
        projection: builder.add_projection(vec![ProjectionElem::ConstantIndex {
            offset: 2,
            min_length: 4,
            from_end: false,
        }]),
    };

    assign(&mut builder, a, Rvalue::Use(Operand::Copy(cell_inner)));
    assign(&mut builder, b, Rvalue::Use(Operand::Copy(packed_a)));
    assign(&mut builder, c, Rvalue::Use(Operand::Copy(packed_c)));
    assign(&mut builder, d, Rvalue::Use(Operand::Copy(arr_elem)));
    assign(&mut builder, a64, Rvalue::Cast(CastKind::IntToInt, copy(a), u64_ty));
    assign(&mut builder, b64, Rvalue::Cast(CastKind::IntToInt, copy(b), u64_ty));
    assign(&mut builder, c64, Rvalue::Cast(CastKind::IntToInt, copy(c), u64_ty));
    assign(&mut builder, d64, Rvalue::Cast(CastKind::IntToInt, copy(d), u64_ty));
    assign(
        &mut builder,
        s1,
        Rvalue::BinaryOp(BinaryOp::Add, copy(a64), copy(b64)),
    );
    assign(
        &mut builder,
        s2,
        Rvalue::BinaryOp(BinaryOp::Add, copy(s1), copy(c64)),
    );
    assign(
        &mut builder,
        ret,
        Rvalue::BinaryOp(BinaryOp::Add, copy(s2), copy(d64)),
    );
    builder.finish_block(Terminator::Return, false);

    let s_graph = run_both_and_expect_scalar(&builder.finish(), 17 + 0x45 + 0x0123 + 3);
    assert!(
        !s_graph.ids().any(|id| s_graph.op(id) == Opcode::ConstRepr),
        "valid scalar aggregates must decode without ConstRepr"
    );
}

#[test]
fn scalar_direct_and_niche_enums_decode_to_make_variant() {
    let mut types = RecordedTypes::new();
    let i8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // Ordering-like direct enum with negative discriminant (-1, 0, 1)
    let ordering = types.intern(
        TypeShape::Adt {
            name: "Ordering".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.record_aggregate(
        ordering,
        AggregateLayout {
            fields: vec![],
            variants: vec![vec![], vec![], vec![]],
        },
    );
    types.record_semantic_enum(ordering, vec![u128::MAX, 0, 1]);
    types.record_semantic_inhabited_variants(ordering, vec![0, 1, 2]);
    types.enums.insert(
        ordering,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: i8_ty,
                offset: 0,
            }),
            encoding: TagEncoding::Direct {
                discriminants: vec![u128::MAX, 0, 1],
            },
        },
    );

    // Niche enum: Option<NonZeroU32>
    let nz = record_struct(
        &mut types,
        "NonZeroU32",
        SizeAlign { size: 4, align: 4 },
        vec![FieldLayout {
            ty: u32_ty,
            offset: 0,
        }],
    );
    types.record_scalar_validity(
        nz,
        ScalarValidity::Scalar(ScalarValidRange::new(32, 1, u128::from(u32::MAX)).unwrap()),
    );
    let opt_nz = types.intern(
        TypeShape::Adt {
            name: "Option<NonZeroU32>".into(),
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    types.record_aggregate(
        opt_nz,
        AggregateLayout {
            fields: vec![],
            variants: vec![
                vec![],
                vec![FieldLayout { ty: nz, offset: 0 }],
            ],
        },
    );
    types.record_semantic_enum(opt_nz, vec![0, 1]);
    types.record_semantic_inhabited_variants(opt_nz, vec![0, 1]);
    types.enums.insert(
        opt_nz,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: u32_ty,
                offset: 0,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start: 0,
            },
        },
    );

    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut builder = BodyBuilder::new("enum_scalars", abi, types);
    let ret = local(&mut builder, u64_ty);
    let ord_local = local(&mut builder, ordering);
    let some_local = local(&mut builder, opt_nz);
    let none_local = local(&mut builder, opt_nz);
    let ord_discr = local(&mut builder, i8_ty);
    let none_discr = local(&mut builder, u32_ty);
    let some_nz = local(&mut builder, nz);
    let some_val = local(&mut builder, u32_ty);
    let ord_u64 = local(&mut builder, u64_ty);
    let none_u64 = local(&mut builder, u64_ty);
    let some_u64 = local(&mut builder, u64_ty);
    let tmp = local(&mut builder, u64_ty);

    let ord_less = Operand::Constant(builder.add_constant(Constant {
        ty: ordering,
        kind: ConstantKind::Scalar(0xff),
    }));
    let some_42 = Operand::Constant(builder.add_constant(Constant {
        ty: opt_nz,
        kind: ConstantKind::Scalar(42),
    }));
    let none_const = Operand::Constant(builder.add_constant(Constant {
        ty: opt_nz,
        kind: ConstantKind::Scalar(0),
    }));

    assign(&mut builder, ord_local, Rvalue::Use(ord_less));
    assign(&mut builder, some_local, Rvalue::Use(some_42));
    assign(&mut builder, none_local, Rvalue::Use(none_const));
    assign(&mut builder, ord_discr, Rvalue::Discriminant(Place::local(ord_local)));
    assign(&mut builder, none_discr, Rvalue::Discriminant(Place::local(none_local)));
    let some_field = variant_field_place(&mut builder, some_local, 1, 0, nz);
    assign(&mut builder, some_nz, Rvalue::Use(Operand::Copy(some_field)));
    let nz_inner = field_place(&mut builder, some_nz, &[(0, u32_ty)]);
    assign(&mut builder, some_val, Rvalue::Use(Operand::Copy(nz_inner)));

    assign(&mut builder, ord_u64, Rvalue::Cast(CastKind::IntToInt, copy(ord_discr), u64_ty));
    assign(&mut builder, none_u64, Rvalue::Cast(CastKind::IntToInt, copy(none_discr), u64_ty));
    assign(&mut builder, some_u64, Rvalue::Cast(CastKind::IntToInt, copy(some_val), u64_ty));
    assign(
        &mut builder,
        tmp,
        Rvalue::BinaryOp(BinaryOp::Add, copy(ord_u64), copy(none_u64)),
    );
    assign(
        &mut builder,
        ret,
        Rvalue::BinaryOp(BinaryOp::Add, copy(tmp), copy(some_u64)),
    );
    builder.finish_block(Terminator::Return, false);

    // (-1i8 as u64) + 0 + 42 = 41
    let s_graph = run_both_and_expect_scalar(&builder.finish(), 41);
    assert!(s_graph.ids().any(|id| s_graph.op(id) == Opcode::MakeVariant));
    assert!(!s_graph.ids().any(|id| s_graph.op(id) == Opcode::ConstRepr));
}

#[test]
fn address_encoded_io_error_niche_tuple_array_and_maybe_uninit_preserve_provenance() {
    let mut types = RecordedTypes::new();
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let usize_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::Pointer,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Not,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ref_u8 = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let phantom = record_struct(&mut types, "Phantom", SizeAlign { size: 0, align: 1 }, vec![]);

    // NonNull<u8> -> Repr -> Error -> Result<(), Error> (exact std::io::Error shape!)
    let non_null = record_struct(
        &mut types,
        "NonNull<u8>",
        SizeAlign { size: 8, align: 8 },
        vec![FieldLayout {
            ty: ptr_u8,
            offset: 0,
        }],
    );
    types.record_scalar_validity(
        non_null,
        ScalarValidity::Scalar(ScalarValidRange::new(64, 1, u128::from(u64::MAX)).unwrap()),
    );
    let repr = record_struct(
        &mut types,
        "Repr",
        SizeAlign { size: 8, align: 8 },
        vec![
            FieldLayout {
                ty: phantom,
                offset: 0,
            },
            FieldLayout {
                ty: non_null,
                offset: 0,
            },
        ],
    );
    let io_error = record_struct(
        &mut types,
        "IoError",
        SizeAlign { size: 8, align: 8 },
        vec![FieldLayout {
            ty: repr,
            offset: 0,
        }],
    );
    let io_result = types.intern(
        TypeShape::Adt {
            name: "Result<(), IoError>".into(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_aggregate(
        io_result,
        AggregateLayout {
            fields: vec![],
            variants: vec![
                vec![FieldLayout {
                    ty: unit,
                    offset: 0,
                }],
                vec![FieldLayout {
                    ty: io_error,
                    offset: 0,
                }],
            ],
        },
    );
    types.record_semantic_enum(io_result, vec![0, 1]);
    types.record_semantic_inhabited_variants(io_result, vec![0, 1]);
    types.enums.insert(
        io_result,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: usize_ty,
                offset: 0,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start: 0,
            },
        },
    );

    // 1-tuple with ZST: ((), &u8)
    let tuple_ptr = types.intern(
        TypeShape::Tuple(vec![unit, ref_u8]),
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_aggregate(
        tuple_ptr,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: unit,
                    offset: 0,
                },
                FieldLayout {
                    ty: ref_u8,
                    offset: 0,
                },
            ],
            variants: vec![],
        },
    );

    // 1-element array: [&u8; 1]
    let arr_ptr = types.intern(
        TypeShape::Array {
            element: ref_u8,
            length: 1,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // MaybeUninit<&u8>
    let mu_ref = types.intern(
        TypeShape::Adt {
            name: "MaybeUninit<&u8>".into(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_union(
        mu_ref,
        vec![
            FieldLayout {
                ty: unit,
                offset: 0,
            },
            FieldLayout {
                ty: ref_u8,
                offset: 0,
            },
        ],
    );
    types.record_maybe_uninit(mu_ref, ref_u8);

    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut builder = BodyBuilder::new("address_aggregates", abi, types);
    builder.add_data_object(DataObject {
        symbol: "STATIC_BYTES".into(),
        binding: DataBinding::Local,
        bytes: vec![10, 20, 30, 40],
        align: 1,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        relocations: vec![],
    });

    let ret = local(&mut builder, usize_ty);
    let res_local = local(&mut builder, io_result);
    let err_local = local(&mut builder, io_error);
    let err_ptr = local(&mut builder, ptr_u8);
    let tup_local = local(&mut builder, tuple_ptr);
    let tup_ref = local(&mut builder, ref_u8);
    let arr_local = local(&mut builder, arr_ptr);
    let arr_ref = local(&mut builder, ref_u8);
    let mu_local = local(&mut builder, mu_ref);
    let mu_extracted = local(&mut builder, ref_u8);
    let v0 = local(&mut builder, u8_ty);
    let v1 = local(&mut builder, u8_ty);
    let v2 = local(&mut builder, u8_ty);
    let v3 = local(&mut builder, u8_ty);
    let w0 = local(&mut builder, usize_ty);
    let w1 = local(&mut builder, usize_ty);
    let w2 = local(&mut builder, usize_ty);
    let w3 = local(&mut builder, usize_ty);
    let sum1 = local(&mut builder, usize_ty);
    let sum2 = local(&mut builder, usize_ty);

    let err_const = Operand::Constant(builder.add_constant(Constant {
        ty: io_result,
        kind: ConstantKind::Address {
            symbol: "STATIC_BYTES".into(),
            addend: 0,
        },
    }));
    let tup_const = Operand::Constant(builder.add_constant(Constant {
        ty: tuple_ptr,
        kind: ConstantKind::Address {
            symbol: "STATIC_BYTES".into(),
            addend: 1,
        },
    }));
    let arr_const = Operand::Constant(builder.add_constant(Constant {
        ty: arr_ptr,
        kind: ConstantKind::Address {
            symbol: "STATIC_BYTES".into(),
            addend: 2,
        },
    }));
    let mu_const = Operand::Constant(builder.add_constant(Constant {
        ty: mu_ref,
        kind: ConstantKind::Address {
            symbol: "STATIC_BYTES".into(),
            addend: 3,
        },
    }));

    assign(&mut builder, res_local, Rvalue::Use(err_const));
    assign(&mut builder, tup_local, Rvalue::Use(tup_const));
    assign(&mut builder, arr_local, Rvalue::Use(arr_const));
    assign(&mut builder, mu_local, Rvalue::Use(mu_const));

    let err_place = variant_field_place(&mut builder, res_local, 1, 0, io_error);
    assign(&mut builder, err_local, Rvalue::Use(Operand::Copy(err_place)));
    let ptr_place = field_place(
        &mut builder,
        err_local,
        &[(0, repr), (1, non_null), (0, ptr_u8)],
    );
    assign(&mut builder, err_ptr, Rvalue::Use(Operand::Copy(ptr_place)));
    let err_deref = deref_place(&mut builder, err_ptr);
    assign(&mut builder, v0, Rvalue::Use(Operand::Copy(err_deref)));

    let tup_field = field_place(&mut builder, tup_local, &[(1, ref_u8)]);
    assign(&mut builder, tup_ref, Rvalue::Use(Operand::Copy(tup_field)));
    let tup_deref = deref_place(&mut builder, tup_ref);
    assign(&mut builder, v1, Rvalue::Use(Operand::Copy(tup_deref)));

    let arr_elem = Place {
        local: arr_local,
        projection: builder.add_projection(vec![ProjectionElem::ConstantIndex {
            offset: 0,
            min_length: 1,
            from_end: false,
        }]),
    };
    assign(&mut builder, arr_ref, Rvalue::Use(Operand::Copy(arr_elem)));
    let arr_deref = deref_place(&mut builder, arr_ref);
    assign(&mut builder, v2, Rvalue::Use(Operand::Copy(arr_deref)));

    let mu_field = field_place(&mut builder, mu_local, &[(1, ref_u8)]);
    assign(
        &mut builder,
        mu_extracted,
        Rvalue::Use(Operand::Copy(mu_field)),
    );
    let mu_deref = deref_place(&mut builder, mu_extracted);
    assign(&mut builder, v3, Rvalue::Use(Operand::Copy(mu_deref)));

    assign(&mut builder, w0, Rvalue::Cast(CastKind::IntToInt, copy(v0), usize_ty));
    assign(&mut builder, w1, Rvalue::Cast(CastKind::IntToInt, copy(v1), usize_ty));
    assign(&mut builder, w2, Rvalue::Cast(CastKind::IntToInt, copy(v2), usize_ty));
    assign(&mut builder, w3, Rvalue::Cast(CastKind::IntToInt, copy(v3), usize_ty));
    assign(
        &mut builder,
        sum1,
        Rvalue::BinaryOp(BinaryOp::Add, copy(w0), copy(w1)),
    );
    assign(
        &mut builder,
        sum2,
        Rvalue::BinaryOp(BinaryOp::Add, copy(sum1), copy(w2)),
    );
    assign(
        &mut builder,
        ret,
        Rvalue::BinaryOp(BinaryOp::Add, copy(sum2), copy(w3)),
    );
    builder.finish_block(Terminator::Return, false);

    // 10 + 20 + 30 + 40 = 100
    let s_graph = run_both_and_expect_scalar(&builder.finish(), 100);
    assert!(s_graph.ids().any(|id| s_graph.op(id) == Opcode::SymbolAddress));
    assert!(s_graph.ids().any(|id| s_graph.op(id) == Opcode::MakeVariant));
}

#[test]
fn invalid_scalar_aggregate_bits_fall_back_to_const_repr_without_forging_const() {
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let wrapper = record_struct(
        &mut types,
        "BoolWrap",
        SizeAlign { size: 1, align: 1 },
        vec![FieldLayout {
            ty: bool_ty,
            offset: 0,
        }],
    );
    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut builder = BodyBuilder::new("invalid_bool_wrap", abi, types);
    let ret = local(&mut builder, wrapper);
    let bad = Operand::Constant(builder.add_constant(Constant {
        ty: wrapper,
        kind: ConstantKind::Scalar(2),
    }));
    assign(&mut builder, ret, Rvalue::Use(bad));
    builder.finish_block(Terminator::Return, false);

    let mut graph = build_graph(&builder.finish()).expect("build graph");
    verify_graph(&mut graph).expect("verify graph");
    assert!(
        graph.ids().any(|id| graph.op(id) == Opcode::ConstRepr),
        "invalid bool representation inside aggregate must stay ConstRepr"
    );
    assert!(
        !graph
            .ids()
            .any(|id| graph.op(id) == Opcode::Const && graph.rust_type(id) == Some(bool_ty)),
        "must never forge a bool Const(2)"
    );
}

#[test]
fn unsupported_address_encoded_integer_or_wide_struct_returns_unsupported() {
    // 1. Address constant with integer type usize must not strip provenance into an integer Const.
    {
        let mut types = RecordedTypes::new();
        let usize_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::Pointer,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let abi = FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut builder = BodyBuilder::new("addr_as_usize", abi, types);
        let ret = local(&mut builder, usize_ty);
        let c = Operand::Constant(builder.add_constant(Constant {
            ty: usize_ty,
            kind: ConstantKind::Address {
                symbol: "S".into(),
                addend: 0,
            },
        }));
        assign(&mut builder, ret, Rvalue::Use(c));
        builder.finish_block(Terminator::Return, false);
        let err = build_graph(&builder.finish()).unwrap_err();
        assert!(
            matches!(err, BuildError::Unsupported { .. }),
            "expected Unsupported for address-typed integer, got {err:?}"
        );
    }

    // 2. Address constant with a 16-byte struct cannot be decoded from a single 8-byte address.
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let pair = record_struct(
            &mut types,
            "Pair",
            SizeAlign { size: 16, align: 8 },
            vec![
                FieldLayout {
                    ty: ptr_ty,
                    offset: 0,
                },
                FieldLayout {
                    ty: u64_ty,
                    offset: 8,
                },
            ],
        );
        let abi = FunctionAbi {
            args: vec![],
            ret: PassMode::Indirect,
            c_variadic: false,
        };
        let mut builder = BodyBuilder::new("addr_as_pair", abi, types);
        let ret = local(&mut builder, pair);
        let c = Operand::Constant(builder.add_constant(Constant {
            ty: pair,
            kind: ConstantKind::Address {
                symbol: "S".into(),
                addend: 0,
            },
        }));
        assign(&mut builder, ret, Rvalue::Use(c));
        builder.finish_block(Terminator::Return, false);
        let err = build_graph(&builder.finish()).unwrap_err();
        assert!(
            matches!(err, BuildError::Unsupported { .. }),
            "expected Unsupported for 16-byte address aggregate, got {err:?}"
        );
    }
}
