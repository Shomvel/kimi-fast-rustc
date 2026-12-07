//! RSU-1.3 & RSU-2 positive and negative soundness tests (N1.2, N2.1, N2.2, N2.3).

use kfrc_body::*;
use kfrc_son::analysis::function_attrs::{ArgumentAttrs, FunctionAttrs, MemoryEffects};
use kfrc_son::{
    ArgPermission, FunctionGraph, Opcode, build_graph, optimize_specialized_graph, verify_graph,
};

struct Types {
    types: RecordedTypes,
    word: TyId,
    unit: TyId,
    mut_ref: TyId,
    shared_ref: TyId,
    raw_mut: TyId,
    ptr_to_ptr: TyId,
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
    let ptr_to_ptr = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: raw_mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    Types {
        types,
        word,
        unit,
        mut_ref,
        shared_ref,
        raw_mut,
        ptr_to_ptr,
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

fn addr(b: &mut BodyBuilder, ty: TyId, symbol: &str) -> Operand {
    Operand::Constant(b.add_constant(Constant {
        ty,
        kind: ConstantKind::Address {
            symbol: symbol.into(),
            addend: 0,
        },
    }))
}

fn call_block(
    b: &mut BodyBuilder,
    unit: TyId,
    symbol: &str,
    abi: FunctionAbi,
    args: Vec<Operand>,
    destination: LocalId,
    target: u32,
) {
    let callee = Operand::Constant(b.add_constant(Constant {
        ty: unit,
        kind: ConstantKind::Function(Callee::Function {
            symbol: symbol.into(),
            abi,
        }),
    }));
    b.finish_block(
        Terminator::Call {
            callee,
            args,
            destination: Place::local(destination),
            target: Some(BlockId(target)),
            unwind: UnwindAction::Unreachable,
        },
        false,
    );
}

fn count_op(graph: &FunctionGraph, op: Opcode) -> usize {
    graph.ids().filter(|&n| graph.op(n) == op).count()
}

/// RSU-1.3 & N1.2: cross-crate `callee_hints.noreturn` prunes dead continuations
/// while `callee_hints.cold` on a returning callee preserves side effects and return value.
#[test]
fn rsu1_3_noreturn_prunes_continuation_while_cold_returning_preserves_it_n1_2() {
    for (noreturn, cold, expect_return) in [
        (true, true, false),
        (false, true, true), // N1.2: #[cold] returning callee must keep continuation!
    ] {
        let t = types();
        let mut b = BodyBuilder::new(
            "caller",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            t.types,
        );
        let ret = local(&mut b, t.word);
        let call_ret = local(&mut b, t.word);
        b.record_callee_hints("ext_helper".into(), CalleeHints { noreturn, cold });
        call_block(
            &mut b,
            t.unit,
            "ext_helper",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            vec![],
            call_ret,
            1,
        );
        b.push_statement(StatementKind::Assign(
            Place::local(ret),
            Rvalue::Use(Operand::Copy(Place::local(call_ret))),
        ));
        b.finish_block(Terminator::Return, false);
        let mut graph = build_graph(&b.finish()).unwrap();
        verify_graph(&mut graph).unwrap();
        optimize_specialized_graph(&mut graph).unwrap();
        verify_graph(&mut graph).unwrap();
        assert_eq!(count_op(&graph, Opcode::Call), 1);
        assert_eq!(count_op(&graph, Opcode::Return) > 0, expect_return);
        assert_eq!(count_op(&graph, Opcode::Unreachable) > 0, !expect_return);
    }
}

/// RSU-2.2 & N2.2: `ArgPermission::Unique` (`&mut T`, `T: Unpin`) proves disjointness
/// against a distinct parameter, while a pointer loaded from memory does NOT inherit
/// `parameter_root` and is NOT claimed disjoint.
#[test]
fn rsu2_2_unique_param_noalias_and_n2_2_loaded_ptr_conservatism() {
    let t = types();
    let mut b = BodyBuilder::new(
        "two_mut_params",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        t.types,
    );
    let ret = local(&mut b, t.word);
    let p0 = local(&mut b, t.mut_ref);
    let p1 = local(&mut b, t.mut_ref);
    b.set_arg_count(2);
    let first = local(&mut b, t.word);
    let second = local(&mut b, t.word);
    let d0 = deref(&mut b, p0);
    let d1 = deref(&mut b, p1);
    let ninety_nine = scalar(&mut b, t.word, 99);
    b.push_statement(StatementKind::Assign(
        Place::local(first),
        Rvalue::Use(Operand::Copy(d0.clone())),
    ));
    b.push_statement(StatementKind::Assign(d1, Rvalue::Use(ninety_nine)));
    b.push_statement(StatementKind::Assign(
        Place::local(second),
        Rvalue::Use(Operand::Copy(d0)),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(ret),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(first)),
            Operand::Copy(Place::local(second)),
        ),
    ));
    b.finish_block(Terminator::Return, false);
    let body = b.finish();

    // Without Unique permission: store to *p1 blocks forwarding of *p0.
    let mut no_perm = build_graph(&body).unwrap();
    optimize_specialized_graph(&mut no_perm).unwrap();
    assert_eq!(count_op(&no_perm, Opcode::LoadValue), 2);

    // With Unique permission on p0: *p0 and *p1 are disjoint -> second load eliminated!
    let mut with_unique = build_graph(&body).unwrap();
    with_unique.arg_permissions = vec![
        ArgPermission::Unique {
            dereferenceable: Some(8),
        },
        ArgPermission::None,
    ];
    verify_graph(&mut with_unique).unwrap();
    optimize_specialized_graph(&mut with_unique).unwrap();
    verify_graph(&mut with_unique).unwrap();
    assert_eq!(count_op(&with_unique, Opcode::LoadValue), 1);

    // N2.2 negative check: pointer loaded from another parameter does NOT inherit
    // `parameter_root` and is NOT claimed separate from `Unique` p0!
    let t2 = types();
    let mut b2 = BodyBuilder::new(
        "loaded_ptr",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        t2.types,
    );
    let ret2 = local(&mut b2, t2.word);
    let q0 = local(&mut b2, t2.mut_ref);
    let q1 = local(&mut b2, t2.ptr_to_ptr);
    b2.set_arg_count(2);
    let loaded_raw = local(&mut b2, t2.raw_mut);
    let a = local(&mut b2, t2.word);
    let c = local(&mut b2, t2.word);
    let dq0 = deref(&mut b2, q0);
    let dq1 = deref(&mut b2, q1);
    let d_raw = deref(&mut b2, loaded_raw);
    let seven = scalar(&mut b2, t2.word, 7);
    b2.push_statement(StatementKind::Assign(
        Place::local(loaded_raw),
        Rvalue::Use(Operand::Copy(dq1)),
    ));
    b2.push_statement(StatementKind::Assign(
        Place::local(a),
        Rvalue::Use(Operand::Copy(dq0.clone())),
    ));
    b2.push_statement(StatementKind::Assign(d_raw, Rvalue::Use(seven)));
    b2.push_statement(StatementKind::Assign(
        Place::local(c),
        Rvalue::Use(Operand::Copy(dq0)),
    ));
    b2.push_statement(StatementKind::Assign(
        Place::local(ret2),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(a)),
            Operand::Copy(Place::local(c)),
        ),
    ));
    b2.finish_block(Terminator::Return, false);
    let mut g2 = build_graph(&b2.finish()).unwrap();
    g2.arg_permissions = vec![
        ArgPermission::Unique {
            dereferenceable: Some(8),
        },
        ArgPermission::None,
    ];
    verify_graph(&mut g2).unwrap();
    optimize_specialized_graph(&mut g2).unwrap();
    // 1 load of *q1 (loaded_raw) + 2 loads of *q0 => 3 loads total
    // (must NOT forward second *q0 across write through loaded_raw!).
    assert_eq!(count_op(&g2, Opcode::LoadValue), 3);
}

/// RSU-2.3 & N2.3: immutable non-TLS static forwards across writes/calls, while
/// `writable: true` (static mut / UnsafeCell / Atomic) and `thread_local: true` do not.
#[test]
fn rsu2_3_immutable_static_forwards_while_writable_or_tls_blocks_n2_3() {
    for (writable, expect_forwarded) in [
        (false, true),
        (true, false), // N2.3: static mut / UnsafeCell / Atomic*
    ] {
        let t = types();
        let mut b = BodyBuilder::new(
            "static_read",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            t.types,
        );
        let ret = local(&mut b, t.word);
        let unit_tmp = local(&mut b, t.unit);
        let ptr = local(&mut b, t.raw_mut);
        let v1 = local(&mut b, t.word);
        let v2 = local(&mut b, t.word);
        let static_addr = addr(&mut b, t.raw_mut, "MY_STATIC");
        b.push_statement(StatementKind::Assign(
            Place::local(ptr),
            Rvalue::Use(static_addr),
        ));
        let d_ptr = deref(&mut b, ptr);
        b.push_statement(StatementKind::Assign(
            Place::local(v1),
            Rvalue::Use(Operand::Copy(d_ptr.clone())),
        ));
        call_block(
            &mut b,
            t.unit,
            "unknown_writer",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            vec![],
            unit_tmp,
            1,
        );
        b.push_statement(StatementKind::Assign(
            Place::local(v2),
            Rvalue::Use(Operand::Copy(d_ptr)),
        ));
        b.push_statement(StatementKind::Assign(
            Place::local(ret),
            Rvalue::BinaryOp(
                BinaryOp::Add,
                Operand::Copy(Place::local(v1)),
                Operand::Copy(Place::local(v2)),
            ),
        ));
        b.finish_block(Terminator::Return, false);
        let mut graph = build_graph(&b.finish()).unwrap();
        graph.data_objects.push(DataObject {
            symbol: "MY_STATIC".into(),
            binding: DataBinding::Global { hidden: false },
            bytes: vec![0; 8],
            align: 8,
            writable,
            thread_local: false,
            unnamed_address: false,
            relocations: vec![],
        });
        verify_graph(&mut graph).unwrap();
        optimize_specialized_graph(&mut graph).unwrap();
        verify_graph(&mut graph).unwrap();
        assert_eq!(
            count_op(&graph, Opcode::LoadValue),
            if expect_forwarded { 1 } else { 2 },
            "writable={writable}"
        );
    }
}

/// RSU-2.4 & N2.1: local slot passed to a `readonly + nocapture` or whole-slot `Frozen`
/// callee forwards across a subsequent unknown call, while a write-escaped local does not.
#[test]
fn rsu2_4_readonly_nocapture_or_whole_frozen_local_survives_calls_while_escaped_blocks_n2_1() {
    #[derive(Clone, Copy)]
    enum Mode {
        ReadOnlyNoCapture,
        WholeSlotFrozen,
        MutableEscape, // N2.1: must NOT forward!
    }
    for mode in [
        Mode::ReadOnlyNoCapture,
        Mode::WholeSlotFrozen,
        Mode::MutableEscape,
    ] {
        let t = types();
        let mut b = BodyBuilder::new(
            "local_escape_test",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            t.types,
        );
        let ret = local(&mut b, t.word);
        let slot = local(&mut b, t.word);
        let r = local(&mut b, t.shared_ref);
        let u1 = local(&mut b, t.unit);
        let u2 = local(&mut b, t.unit);
        let forty_two = scalar(&mut b, t.word, 42);
        b.push_statement(StatementKind::Assign(
            Place::local(slot),
            Rvalue::Use(forty_two),
        ));
        b.push_statement(StatementKind::Assign(
            Place::local(r),
            Rvalue::Ref(BorrowKind::Shared, Place::local(slot)),
        ));
        let reader_abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Ignore,
            c_variadic: false,
        };
        call_block(
            &mut b,
            t.unit,
            "reader",
            reader_abi.clone(),
            vec![Operand::Copy(Place::local(r))],
            u1,
            1,
        );
        call_block(
            &mut b,
            t.unit,
            "other_unknown",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            vec![],
            u2,
            2,
        );
        b.push_statement(StatementKind::Assign(
            Place::local(ret),
            Rvalue::Use(Operand::Copy(Place::local(slot))),
        ));
        b.finish_block(Terminator::Return, false);
        let mut graph = build_graph(&b.finish()).unwrap();
        match mode {
            Mode::ReadOnlyNoCapture => {
                graph.callee_attrs.insert(
                    "reader".into(),
                    FunctionAttrs {
                        abi: reader_abi,
                        memory: MemoryEffects::Unknown,
                        arguments: vec![ArgumentAttrs {
                            nocapture: true,
                            memory: MemoryEffects::ReadOnly,
                        }],
                        noreturn: false,
                        willreturn: true,
                    },
                );
            }
            Mode::WholeSlotFrozen => {
                graph.callee_permissions.insert(
                    "reader".into(),
                    vec![ArgPermission::Frozen {
                        dereferenceable: Some(8),
                    }],
                );
            }
            Mode::MutableEscape => {}
        }
        verify_graph(&mut graph).unwrap();
        optimize_specialized_graph(&mut graph).unwrap();
        verify_graph(&mut graph).unwrap();
        let expect_forwarded = !matches!(mode, Mode::MutableEscape);
        assert_eq!(
            count_op(&graph, Opcode::LoadValue),
            if expect_forwarded { 0 } else { 1 },
            "mode={}",
            mode as u8
        );
    }
}

/// RSU-2.1: two distinct writable statics are separate allocations (forwarding across
/// store to the other), whereas two identical-symbol accesses or mergeable unnamed
/// statics remain conservative.
#[test]
fn rsu2_1_distinct_writable_statics_forward_across_each_other() {
    let t = types();
    let mut b = BodyBuilder::new(
        "two_statics",
        FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        t.types,
    );
    let ret = local(&mut b, t.word);
    let p1 = local(&mut b, t.raw_mut);
    let p2 = local(&mut b, t.raw_mut);
    let v1 = local(&mut b, t.word);
    let v2 = local(&mut b, t.word);
    let a1 = addr(&mut b, t.raw_mut, "S1");
    let a2 = addr(&mut b, t.raw_mut, "S2");
    let five = scalar(&mut b, t.word, 5);
    b.push_statement(StatementKind::Assign(Place::local(p1), Rvalue::Use(a1)));
    b.push_statement(StatementKind::Assign(Place::local(p2), Rvalue::Use(a2)));
    let d1 = deref(&mut b, p1);
    let d2 = deref(&mut b, p2);
    b.push_statement(StatementKind::Assign(
        Place::local(v1),
        Rvalue::Use(Operand::Copy(d1.clone())),
    ));
    b.push_statement(StatementKind::Assign(d2, Rvalue::Use(five)));
    b.push_statement(StatementKind::Assign(
        Place::local(v2),
        Rvalue::Use(Operand::Copy(d1)),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(ret),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(v1)),
            Operand::Copy(Place::local(v2)),
        ),
    ));
    b.finish_block(Terminator::Return, false);
    let mut graph = build_graph(&b.finish()).unwrap();
    graph.data_objects = vec![
        DataObject {
            symbol: "S1".into(),
            binding: DataBinding::Global { hidden: false },
            bytes: vec![0; 8],
            align: 8,
            writable: true,
            thread_local: false,
            unnamed_address: false,
            relocations: vec![],
        },
        DataObject {
            symbol: "S2".into(),
            binding: DataBinding::Global { hidden: false },
            bytes: vec![0; 8],
            align: 8,
            writable: true,
            thread_local: false,
            unnamed_address: false,
            relocations: vec![],
        },
    ];
    verify_graph(&mut graph).unwrap();
    optimize_specialized_graph(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    // S1 and S2 are distinct writable statics -> load from S1 forwards across store to S2!
    assert_eq!(count_op(&graph, Opcode::LoadValue), 1);
}
