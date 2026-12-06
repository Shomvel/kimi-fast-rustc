//! Tests for U5 (remaining atomic bitwise/minmax RMW + volatile runtime
//! helpers) and U2 (C-variadic call sites vs definition rejection).

use kfrc_body::{
    CodeRelocationKind, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cranelift::{
    AtomicOperation, LowerError, Machine, MachineOptions, Optimization, VolatileOperation,
    lower_atomic_runtime, lower_function, lower_volatile_copy, lower_volatile_runtime,
};
use kfrc_son::{CallTarget, FunctionGraph, GraphLevel, NodeId, Opcode, ValueType, verify_graph};

fn machine(optimization: Optimization) -> Machine {
    Machine::new(MachineOptions {
        optimization,
        verify: true,
        ..MachineOptions::default()
    })
    .unwrap()
}

fn projection(graph: &mut FunctionGraph, source: NodeId, index: u32, ty: ValueType) -> NodeId {
    graph.add_node(Opcode::Projection, NodeId::NONE, &[source], index, ty)
}

#[test]
fn all_atomic_operations_lower_and_verify_across_widths_and_signs() {
    for opt in [Optimization::None, Optimization::Speed] {
        let m = machine(opt);
        for &op in AtomicOperation::ALL {
            for bits in [8u8, 16, 32, 64] {
                for signed in [false, true] {
                    if op == AtomicOperation::Fence && (bits != 64 || signed) {
                        continue;
                    }
                    let symbol = format!(
                        "__kfrc_atomic_{}_{}{bits}",
                        op.name(),
                        if signed { "i" } else { "u" }
                    );
                    let encoded = lower_atomic_runtime(&symbol, op, bits, signed, &m)
                        .unwrap_or_else(|err| panic!("{symbol} ({opt:?}): {err}"));
                    assert_eq!(encoded.symbol, symbol);
                    assert!(!encoded.bytes.is_empty(), "{symbol}");
                    assert!(encoded.relocations.is_empty(), "{symbol}");
                }
            }
        }
    }
}

#[test]
fn atomic_runtime_rejects_unsupported_widths() {
    let m = machine(Optimization::Speed);
    let err = lower_atomic_runtime("bad", AtomicOperation::And, 128, false, &m).unwrap_err();
    assert!(matches!(err, LowerError::Unsupported(_)), "{err:?}");
}

#[test]
fn volatile_load_store_and_copy_helpers_lower_and_verify() {
    for opt in [Optimization::None, Optimization::Speed] {
        let m = machine(opt);
        for &op in VolatileOperation::ALL {
            for bits in [8u8, 16, 32, 64] {
                for signed in [false, true] {
                    let symbol = format!(
                        "__kfrc_volatile_{}_{}{bits}",
                        op.name(),
                        if signed { "i" } else { "u" }
                    );
                    let encoded = lower_volatile_runtime(&symbol, op, bits, signed, &m)
                        .unwrap_or_else(|err| panic!("{symbol} ({opt:?}): {err}"));
                    assert_eq!(encoded.symbol, symbol);
                    assert!(!encoded.bytes.is_empty(), "{symbol}");
                    assert!(encoded.relocations.is_empty(), "{symbol}");
                }
            }
        }
        let copy = lower_volatile_copy("__kfrc_volatile_copy", &m).unwrap();
        assert_eq!(copy.symbol, "__kfrc_volatile_copy");
        assert!(!copy.bytes.is_empty());
        assert!(copy.relocations.is_empty());
    }
}

#[test]
fn volatile_runtime_rejects_unsupported_widths() {
    let m = machine(Optimization::Speed);
    let err = lower_volatile_runtime("bad", VolatileOperation::Load, 128, false, &m).unwrap_err();
    assert!(matches!(err, LowerError::Unsupported(_)), "{err:?}");
}

#[test]
fn variadic_definition_is_rejected_cleanly() {
    let mut types = RecordedTypes::new();
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let mut graph = FunctionGraph::new(
        "variadic_def",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: true,
        },
        types,
    );
    graph.level = GraphLevel::Layout;
    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(i32_ty),
        ]),
    );
    graph.start = start;
    let control = projection(&mut graph, start, 0, ValueType::Control);
    let effect = projection(&mut graph, start, 1, ValueType::Effect);
    let arg = projection(&mut graph, start, 2, ValueType::Rust(i32_ty));
    graph.add_node(
        Opcode::Return,
        control,
        &[effect, arg],
        0,
        ValueType::Control,
    );
    verify_graph(&mut graph).unwrap();
    let err = lower_function(&graph, &machine(Optimization::Speed)).unwrap_err();
    assert!(
        matches!(err, LowerError::Unsupported(ref msg) if msg.contains("C-variadic function definitions")),
        "{err:?}"
    );
}

#[test]
fn same_variadic_symbol_with_different_arities_lowers_both_calls() {
    let mut types = RecordedTypes::new();
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let mut graph = FunctionGraph::new(
        "fcntl_get_then_set",
        FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        types,
    );
    graph.level = GraphLevel::Layout;
    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(i32_ty),
            ValueType::Rust(i32_ty),
            ValueType::Rust(i32_ty),
        ]),
    );
    graph.start = start;
    let control = projection(&mut graph, start, 0, ValueType::Control);
    let effect = projection(&mut graph, start, 1, ValueType::Effect);
    let fd = projection(&mut graph, start, 2, ValueType::Rust(i32_ty));
    let cmd_get = projection(&mut graph, start, 3, ValueType::Rust(i32_ty));
    let cmd_set = projection(&mut graph, start, 4, ValueType::Rust(i32_ty));

    let callee_get = graph.add_callee(CallTarget {
        symbol: "fcntl".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: true,
        },
    });
    let callee_set = graph.add_callee(CallTarget {
        symbol: "fcntl".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: true,
        },
    });
    assert_ne!(callee_get, callee_set);

    let call1 = graph.add_node(
        Opcode::Call,
        control,
        &[effect, fd, cmd_get],
        callee_get,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(i32_ty),
        ]),
    );
    let control = projection(&mut graph, call1, 0, ValueType::Control);
    let effect = projection(&mut graph, call1, 1, ValueType::Effect);
    let flags = projection(&mut graph, call1, 2, ValueType::Rust(i32_ty));

    let call2 = graph.add_node(
        Opcode::Call,
        control,
        &[effect, fd, cmd_set, flags],
        callee_set,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(i32_ty),
        ]),
    );
    let control = projection(&mut graph, call2, 0, ValueType::Control);
    let effect = projection(&mut graph, call2, 1, ValueType::Effect);
    let result = projection(&mut graph, call2, 2, ValueType::Rust(i32_ty));

    graph.add_node(
        Opcode::Return,
        control,
        &[effect, result],
        0,
        ValueType::Control,
    );
    verify_graph(&mut graph).unwrap();

    let encoded = lower_function(&graph, &machine(Optimization::Speed)).unwrap();
    assert_eq!(encoded.relocations.len(), 2);
    for relocation in &encoded.relocations {
        assert_eq!(relocation.target, "fcntl");
        assert_eq!(relocation.kind, CodeRelocationKind::Call);
    }
}

#[test]
fn variadic_call_rejects_vector_arguments() {
    let mut types = RecordedTypes::new();
    let elem = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let vec_ty = types.intern(
        TypeShape::Array {
            element: elem,
            length: 16,
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut graph = FunctionGraph::new(
        "variadic_vector_call",
        FunctionAbi {
            args: vec![PassMode::Vector { bytes: 16 }],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        types,
    );
    graph.level = GraphLevel::Layout;
    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::LayoutValue(vec_ty),
        ]),
    );
    graph.start = start;
    let control = projection(&mut graph, start, 0, ValueType::Control);
    let effect = projection(&mut graph, start, 1, ValueType::Effect);
    let arg = projection(&mut graph, start, 2, ValueType::LayoutValue(vec_ty));
    let callee = graph.add_callee(CallTarget {
        symbol: "vararg_fn".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Vector { bytes: 16 }],
            ret: PassMode::Ignore,
            c_variadic: true,
        },
    });
    let call = graph.add_node(
        Opcode::Call,
        control,
        &[effect, arg],
        callee,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(unit),
        ]),
    );
    let control = projection(&mut graph, call, 0, ValueType::Control);
    let effect = projection(&mut graph, call, 1, ValueType::Effect);
    graph.add_node(Opcode::Return, control, &[effect], 0, ValueType::Control);
    verify_graph(&mut graph).unwrap();
    let err = lower_function(&graph, &machine(Optimization::Speed)).unwrap_err();
    assert!(
        matches!(err, LowerError::Unsupported(ref msg) if msg.contains("floating-point or vector")),
        "{err:?}"
    );
}
