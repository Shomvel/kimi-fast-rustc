//! Verify x86-64 System V C-variadic call lowering sets %eax/%rax = 0 for
//! integer/pointer-only calls (both direct and indirect, including stack args)
//! and never collides with an indirect call target register.
use super::*;
use cranelift_codegen::{Context, control::ControlPlane};
use kfrc_body::{
    FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_son::lower_layout::LayoutOptions;
use kfrc_son::{CallTarget, FunctionGraph, GraphLevel, NodeId, Opcode, ValueType, verify_graph};

fn projection(graph: &mut FunctionGraph, source: NodeId, index: u32, ty: ValueType) -> NodeId {
    graph.add_node(Opcode::Projection, NodeId::NONE, &[source], index, ty)
}

fn compile_graph_vcode(graph: &FunctionGraph, optimization: Optimization) -> (String, String) {
    let machine = Machine::new(MachineOptions {
        optimization,
        verify: true,
        ..MachineOptions::default()
    })
    .unwrap();
    let mut context = Context::new();
    crate::export_function(graph, &machine, LayoutOptions::default(), &mut context.func).unwrap();
    let clif = context.func.display().to_string();
    cranelift_codegen::verify_function(&context.func, &*machine.isa).unwrap();
    context.set_disasm(true);
    context
        .compile(&*machine.isa, &mut ControlPlane::default())
        .unwrap();
    let vcode = context
        .compiled_code()
        .unwrap()
        .vcode
        .clone()
        .unwrap();
    (clif, vcode)
}

/// Caller with `arg_count` i64 parameters invoking a direct C-variadic callee
/// (e.g. `syscall` with 7 args spilling onto the stack, or `fcntl` with 2/3 args).
fn direct_variadic_caller(symbol: &str, arg_count: usize) -> FunctionGraph {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut graph = FunctionGraph::new(
        "variadic_direct_caller",
        FunctionAbi {
            args: vec![PassMode::Direct; arg_count],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        types,
    );
    graph.level = GraphLevel::Layout;
    let mut start_types = vec![ValueType::Control, ValueType::Effect];
    start_types.extend((0..arg_count).map(|_| ValueType::Rust(word)));
    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(start_types),
    );
    graph.start = start;
    let control = projection(&mut graph, start, 0, ValueType::Control);
    let effect = projection(&mut graph, start, 1, ValueType::Effect);
    let mut inputs = vec![effect];
    for idx in 0..arg_count {
        inputs.push(projection(
            &mut graph,
            start,
            2 + idx as u32,
            ValueType::Rust(word),
        ));
    }
    let callee = graph.add_callee(CallTarget {
        symbol: symbol.into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct; arg_count],
            ret: PassMode::Direct,
            c_variadic: true,
        },
    });
    let call = graph.add_node(
        Opcode::Call,
        control,
        &inputs,
        callee,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(word),
        ]),
    );
    let control = projection(&mut graph, call, 0, ValueType::Control);
    let effect = projection(&mut graph, call, 1, ValueType::Effect);
    let result = projection(&mut graph, call, 2, ValueType::Rust(word));
    graph.add_node(
        Opcode::Return,
        control,
        &[effect, result],
        0,
        ValueType::Control,
    );
    verify_graph(&mut graph).unwrap();
    graph
}

/// Indirect call through a C-variadic function pointer `fn(i64, ...) -> i64`
/// where the function pointer itself arrives in a GP register (and under high
/// register pressure must never collide with `%rax` = 0).
fn indirect_variadic_caller(arg_count: usize) -> FunctionGraph {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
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
    let mut graph = FunctionGraph::new(
        "variadic_indirect_caller",
        FunctionAbi {
            args: vec![PassMode::Direct; arg_count + 1],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        types,
    );
    graph.level = GraphLevel::Layout;
    let mut start_types = vec![ValueType::Control, ValueType::Effect, ValueType::Rust(fn_ptr)];
    start_types.extend((0..arg_count).map(|_| ValueType::Rust(word)));
    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(start_types),
    );
    graph.start = start;
    let control = projection(&mut graph, start, 0, ValueType::Control);
    let effect = projection(&mut graph, start, 1, ValueType::Effect);
    let target = projection(&mut graph, start, 2, ValueType::Rust(fn_ptr));
    let mut inputs = vec![effect, target];
    for idx in 0..arg_count {
        inputs.push(projection(
            &mut graph,
            start,
            3 + idx as u32,
            ValueType::Rust(word),
        ));
    }
    let abi_index = graph.call_abis.len() as u32;
    graph.call_abis.push(FunctionAbi {
        args: vec![PassMode::Direct; arg_count],
        ret: PassMode::Direct,
        c_variadic: true,
    });
    let call = graph.add_node(
        Opcode::CallIndirect,
        control,
        &inputs,
        abi_index,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(word),
        ]),
    );
    let control = projection(&mut graph, call, 0, ValueType::Control);
    let effect = projection(&mut graph, call, 1, ValueType::Effect);
    let result = projection(&mut graph, call, 2, ValueType::Rust(word));
    graph.add_node(
        Opcode::Return,
        control,
        &[effect, result],
        0,
        ValueType::Control,
    );
    verify_graph(&mut graph).unwrap();
    graph
}

#[test]
fn direct_variadic_calls_zero_eax_and_pass_stack_args() {
    for opt in [Optimization::None, Optimization::Speed] {
        for arg_count in [1, 3, 7] {
            let graph = direct_variadic_caller("syscall", arg_count);
            let (clif, vcode) = compile_graph_vcode(&graph, opt);
            assert!(
                clif.contains("i64 vararg_vec_count"),
                "expected vararg_vec_count in CLIF:\n{clif}"
            );
            assert!(
                vcode.contains("xorq %rax, %rax")
                    || vcode.contains("xorl %eax, %eax")
                    || vcode.contains("movl $0, %eax"),
                "expected %rax/%eax zeroing before variadic call (arg_count={arg_count}):\n{vcode}"
            );
            assert!(vcode.contains("call    User("), "{vcode}");
            if arg_count == 7 {
                // 7th integer argument spills to outgoing stack slot 0(%rsp).
                assert!(
                    vcode.contains("(%rsp)"),
                    "expected 7th variadic arg on stack:\n{vcode}"
                );
            }
        }
    }
}

#[test]
fn indirect_variadic_calls_zero_eax_without_clobbering_target() {
    for opt in [Optimization::None, Optimization::Speed] {
        for arg_count in [1, 6, 7] {
            let graph = indirect_variadic_caller(arg_count);
            let (clif, vcode) = compile_graph_vcode(&graph, opt);
            assert!(
                clif.contains("i64 vararg_vec_count"),
                "expected vararg_vec_count in CLIF:\n{clif}"
            );
            assert!(
                vcode.contains("xorq %rax, %rax")
                    || vcode.contains("xorl %eax, %eax")
                    || vcode.contains("movl $0, %eax"),
                "expected %rax/%eax zeroing before indirect variadic call:\n{vcode}"
            );
            assert!(
                !vcode.contains("call    *%rax"),
                "indirect variadic call target must never be allocated to %rax:\n{vcode}"
            );
            assert!(vcode.contains("call    *%"), "{vcode}");
        }
    }
}

#[test]
fn void_returning_variadic_call_passes_regalloc_checker_and_zeroes_rax() {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut graph = FunctionGraph::new(
        "variadic_void_caller",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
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
            ValueType::Rust(word),
            ValueType::Rust(word),
        ]),
    );
    graph.start = start;
    let control = projection(&mut graph, start, 0, ValueType::Control);
    let effect = projection(&mut graph, start, 1, ValueType::Effect);
    let a = projection(&mut graph, start, 2, ValueType::Rust(word));
    let b = projection(&mut graph, start, 3, ValueType::Rust(word));
    let callee = graph.add_callee(CallTarget {
        symbol: "void_vararg".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Ignore,
            c_variadic: true,
        },
    });
    let call = graph.add_node(
        Opcode::Call,
        control,
        &[effect, a, b],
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

    for opt in [Optimization::None, Optimization::Speed] {
        let (clif, vcode) = compile_graph_vcode(&graph, opt);
        assert!(clif.contains("i64 vararg_vec_count"), "{clif}");
        assert!(
            vcode.contains("xorq %rax, %rax")
                || vcode.contains("xorl %eax, %eax")
                || vcode.contains("movl $0, %eax"),
            "{vcode}"
        );
    }
}
