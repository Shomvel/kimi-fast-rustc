//! RSU-3 (ScalarValidity, RangeFacts, KnownBits seeds) and RSU-6.3 (constant
//! vtable devirtualization) positive and negative soundness tests (N3.1-N3.3, N6.2).

use kfrc_body::*;
use kfrc_son::analysis::ranges::RangeFacts;
use kfrc_son::{
    FunctionGraph, GraphLevel, LayoutOptions, NodeId, Opcode, ValueType, build_graph,
    lower_layout_with_options, optimize_specialized_graph, verify_graph,
};

fn count_op(graph: &FunctionGraph, op: Opcode) -> usize {
    graph.ids().filter(|&n| graph.op(n) == op).count()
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

/// RSU-3.4 & RSU-6.2:
/// - In S, boundary-validated `char` excludes UTF-16 surrogates `[0xd800, 0xdfff]`
///   so `c as u32 == 0xd800` folds statically to `false`.
/// - Across S->L lowering, a typed `LoadValue<char>` bridges its `[0, 0x10ffff]`
///   validity to L-level `KnownBits` so `(c as u32) > 0x1f_ffff` folds statically.
#[test]
fn rsu3_4_char_surrogate_gap_and_rsu6_2_typed_load_bridge() {
    // Part A: S-level char surrogate gap folding (RSU-3.4).
    let mut types = RecordedTypes::new();
    let ch = types.intern(TypeShape::Char, Some(SizeAlign { size: 4, align: 4 }));
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut b = BodyBuilder::new(
        "char_surrogate",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        types,
    );
    let ret = local(&mut b, bool_ty);
    let c = local(&mut b, ch);
    b.set_arg_count(1);
    let c_u32 = local(&mut b, u32_ty);
    b.push_statement(StatementKind::Assign(
        Place::local(c_u32),
        Rvalue::Cast(CastKind::IntToInt, Operand::Copy(Place::local(c)), u32_ty),
    ));
    let surrogate = scalar(&mut b, u32_ty, 0xd800);
    b.push_statement(StatementKind::Assign(
        Place::local(ret),
        Rvalue::BinaryOp(
            BinaryOp::Eq,
            Operand::Copy(Place::local(c_u32)),
            surrogate,
        ),
    ));
    b.finish_block(Terminator::Return, false);
    let mut graph = build_graph(&b.finish()).unwrap();
    verify_graph(&mut graph).unwrap();
    optimize_specialized_graph(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    assert_eq!(count_op(&graph, Opcode::Compare), 0);

    // Part B: S->L typed LoadValue<char> validity bridge (RSU-6.2).
    let mut types2 = RecordedTypes::new();
    let ch2 = types2.intern(TypeShape::Char, Some(SizeAlign { size: 4, align: 4 }));
    let u32_2 = types2.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let bool_2 = types2.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr_ch2 = types2.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: ch2,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut b2 = BodyBuilder::new(
        "loaded_char_bridge",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        types2,
    );
    let ret2 = local(&mut b2, u32_2);
    let p2 = local(&mut b2, ptr_ch2);
    b2.set_arg_count(1);
    let loaded_c = local(&mut b2, ch2);
    let loaded_u32 = local(&mut b2, u32_2);
    let cond = local(&mut b2, bool_2);
    let dp2 = deref(&mut b2, p2);
    b2.push_statement(StatementKind::Assign(
        Place::local(loaded_c),
        Rvalue::Use(Operand::Copy(dp2)),
    ));
    b2.push_statement(StatementKind::Assign(
        Place::local(loaded_u32),
        Rvalue::Cast(
            CastKind::IntToInt,
            Operand::Copy(Place::local(loaded_c)),
            u32_2,
        ),
    ));
    let above_21bits = scalar(&mut b2, u32_2, 0x0020_0000);
    b2.push_statement(StatementKind::Assign(
        Place::local(cond),
        Rvalue::BinaryOp(
            BinaryOp::Ge,
            Operand::Copy(Place::local(loaded_u32)),
            above_21bits,
        ),
    ));
    b2.finish_block(
        Terminator::SwitchInt {
            discriminant: Operand::Copy(Place::local(cond)),
            targets: SwitchTargets {
                cases: vec![(0, BlockId(1))],
                otherwise: BlockId(2),
            },
        },
        false,
    );
    let one = scalar(&mut b2, u32_2, 1);
    b2.push_statement(StatementKind::Assign(Place::local(ret2), Rvalue::Use(one)));
    b2.finish_block(Terminator::Return, false);
    let two = scalar(&mut b2, u32_2, 2);
    b2.push_statement(StatementKind::Assign(Place::local(ret2), Rvalue::Use(two)));
    b2.finish_block(Terminator::Return, false);
    let mut g2 = build_graph(&b2.finish()).unwrap();
    verify_graph(&mut g2).unwrap();
    optimize_specialized_graph(&mut g2).unwrap();
    lower_layout_with_options(&mut g2, LayoutOptions::default()).unwrap();
    assert_eq!(count_op(&g2, Opcode::If), 0);
}

/// RSU-3.3 & N3.2: `&u64` alignment trailing zeros fold `(r as usize) & 7 == 0`,
/// whereas `#[repr(packed)]` (`align == 1`) and raw `*const u64` do NOT fold!
#[test]
fn rsu3_3_reference_alignment_known_bits_and_n3_2_packed_or_raw_conservatism() {
    for (is_ref, align, expect_folded) in [
        (true, 8u64, true),
        (true, 1u64, false),  // N3.2: #[repr(packed)] has align == 1
        (false, 8u64, false), // N3.2: raw pointer *const u64 is not guaranteed aligned
    ] {
        let mut types = RecordedTypes::new();
        let pointee = if align == 1 {
            let adt = types.intern(
                TypeShape::Adt {
                    name: "Packed".into(),
                },
                Some(SizeAlign { size: 8, align: 1 }),
            );
            adt
        } else {
            types.intern(
                TypeShape::Int {
                    width: IntegerWidth::W64,
                    signed: false,
                },
                Some(SizeAlign { size: 8, align: 8 }),
            )
        };
        let ptr_ty = types.intern(
            if is_ref {
                TypeShape::Reference {
                    mutability: Mutability::Not,
                    pointee,
                }
            } else {
                TypeShape::RawPointer {
                    mutability: Mutability::Not,
                    pointee,
                }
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
        let mut graph = FunctionGraph::new(
            "align_mask",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        graph.level = GraphLevel::Specialized;
        graph.start = graph.add_node(
            Opcode::Start,
            NodeId::NONE,
            &[],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(ptr_ty),
            ]),
        );
        let ctrl = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            0,
            ValueType::Control,
        );
        let eff = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            1,
            ValueType::Effect,
        );
        let p = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            2,
            ValueType::Rust(ptr_ty),
        );
        let addr_int = graph.add_node(
            Opcode::IntCast,
            NodeId::NONE,
            &[p],
            0,
            ValueType::Rust(usize_ty),
        );
        // Clearing the low 3 alignment bits (`& !7`) is redundant for `&u64`
        // (RSU-3.3), but must NOT fold for `#[repr(packed)]` or raw `*const u64` (N3.2).
        let mask_align = graph.add_constant(!7u64 as u128, usize_ty);
        let masked = graph.add_node(
            Opcode::BitAnd,
            NodeId::NONE,
            &[addr_int, mask_align],
            0,
            ValueType::Rust(usize_ty),
        );
        graph.add_node(
            Opcode::Return,
            ctrl,
            &[eff, masked],
            0,
            ValueType::Control,
        );
        verify_graph(&mut graph).unwrap();
        optimize_specialized_graph(&mut graph).unwrap();
        verify_graph(&mut graph).unwrap();
        assert_eq!(
            count_op(&graph, Opcode::BitAnd) == 0,
            expect_folded,
            "is_ref={is_ref} align={align}"
        );
    }
}

/// RSU-3.3 & N3.3: non-ZST `&[u64]` length has high bits known zero (`len < 2^60`),
/// while ZST `&[()]` length is unconstrained (`N3.3`).
#[test]
fn rsu3_3_slice_len_known_bits_and_n3_3_zst_slice_conservatism() {
    for (zst, expect_folded) in [(false, true), (true, false)] {
        let mut types = RecordedTypes::new();
        let elem = if zst {
            types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }))
        } else {
            types.intern(
                TypeShape::Int {
                    width: IntegerWidth::W64,
                    signed: false,
                },
                Some(SizeAlign { size: 8, align: 8 }),
            )
        };
        let slice = types.intern(TypeShape::Slice { element: elem }, None);
        let usize_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::Pointer,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let data_ptr = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: elem,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let slice_ref = types.intern(
            TypeShape::Reference {
                mutability: Mutability::Not,
                pointee: slice,
            },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        types.record_aggregate(
            slice_ref,
            AggregateLayout {
                fields: vec![
                    FieldLayout {
                        ty: data_ptr,
                        offset: 0,
                    },
                    FieldLayout {
                        ty: usize_ty,
                        offset: 8,
                    },
                ],
                variants: vec![],
            },
        );

        let mut graph = FunctionGraph::new(
            "slice_len",
            FunctionAbi {
                args: vec![PassMode::Pair],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        graph.level = GraphLevel::Specialized;
        graph.start = graph.add_node(
            Opcode::Start,
            NodeId::NONE,
            &[],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(slice_ref),
            ]),
        );
        let ctrl = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            0,
            ValueType::Control,
        );
        let eff = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            1,
            ValueType::Effect,
        );
        let arg = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            2,
            ValueType::Rust(slice_ref),
        );
        let len = graph.add_node(
            Opcode::Field,
            NodeId::NONE,
            &[arg],
            1,
            ValueType::Rust(usize_ty),
        );
        // For `&[u64]`, `len <= i64::MAX / 8 == 0x0fff_ffff_ffff_ffff`, so
        // masking with `0x0fff_ffff_ffff_ffff` is redundant (RSU-3.3); for ZST
        // `&[()]` all 64 bits are live and the mask must stay (N3.3).
        let keep_mask = graph.add_constant(0x0fff_ffff_ffff_ffffu128, usize_ty);
        let masked = graph.add_node(
            Opcode::BitAnd,
            NodeId::NONE,
            &[len, keep_mask],
            0,
            ValueType::Rust(usize_ty),
        );
        graph.add_node(
            Opcode::Return,
            ctrl,
            &[eff, masked],
            0,
            ValueType::Control,
        );
        verify_graph(&mut graph).unwrap();
        let mut ranges = RangeFacts::new(&graph);
        let r = ranges.range_of(len).unwrap();
        if zst {
            assert_eq!(r.max, u64::MAX);
        } else {
            assert_eq!(r.max, (i64::MAX as u64) / 8);
        }
        optimize_specialized_graph(&mut graph).unwrap();
        verify_graph(&mut graph).unwrap();
        assert_eq!(count_op(&graph, Opcode::BitAnd) == 0, expect_folded, "zst={zst}");
    }
}

/// RSU-6.3 & N6.2: `CallIndirect` loading from an immutable local vtable `DataObject`
/// with a zero-addend function relocation devirtualizes to direct `Call` in L,
/// while writable or preemptible or non-zero-addend tables stay `CallIndirect`.
#[test]
fn rsu6_3_constant_vtable_devirtualization_and_n6_2_guards() {
    for (writable, binding, addend, expect_direct) in [
        (false, DataBinding::Local, 0i64, true),
        (true, DataBinding::Local, 0i64, false),               // N6.2: writable table
        (false, DataBinding::Global { hidden: false }, 0i64, false), // N6.2: preemptible global
        (false, DataBinding::Local, 4i64, false),              // N6.2: non-zero addend
    ] {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let fn_ptr = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: word,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let vtable_ptr = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: fn_ptr,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut b = BodyBuilder::new(
            "vtable_call",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        let ret = local(&mut b, word);
        let vt = local(&mut b, vtable_ptr);
        let fp = local(&mut b, fn_ptr);
        let vt_addr = Operand::Constant(b.add_constant(Constant {
            ty: vtable_ptr,
            kind: ConstantKind::Address {
                symbol: "MY_VTABLE".into(),
                addend: 0,
            },
        }));
        b.push_statement(StatementKind::Assign(Place::local(vt), Rvalue::Use(vt_addr)));
        let d_vt = deref(&mut b, vt);
        b.push_statement(StatementKind::Assign(
            Place::local(fp),
            Rvalue::Use(Operand::Copy(d_vt)),
        ));
        b.finish_block(
            Terminator::CallIndirect {
                function: Operand::Copy(Place::local(fp)),
                abi: FunctionAbi {
                    args: vec![],
                    ret: PassMode::Direct,
                    c_variadic: false,
                },
                args: vec![],
                destination: Place::local(ret),
                target: Some(BlockId(1)),
                unwind: UnwindAction::Unreachable,
            },
            false,
        );
        b.finish_block(Terminator::Return, false);
        let mut graph = build_graph(&b.finish()).unwrap();
        graph.data_objects.push(DataObject {
            symbol: "MY_VTABLE".into(),
            binding,
            bytes: vec![0; 8],
            align: 8,
            writable,
            thread_local: false,
            unnamed_address: true,
            relocations: vec![DataRelocation {
                offset: 0,
                target: "impl_method_fn".into(),
                addend,
            }],
        });
        verify_graph(&mut graph).unwrap();
        lower_layout_with_options(&mut graph, LayoutOptions::default()).unwrap();
        assert_eq!(
            count_op(&graph, Opcode::Call) == 1 && count_op(&graph, Opcode::CallIndirect) == 0,
            expect_direct,
            "writable={writable} binding={binding:?} addend={addend}"
        );
    }
}
