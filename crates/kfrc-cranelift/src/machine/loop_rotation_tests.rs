//! Loop rotation (vendored Cranelift patch 9) changes block layout only.
use super::*;
use cranelift_codegen::ir::{AbiParam, InstBuilder, condcodes::IntCC, types};
use cranelift_codegen::{Context, control::ControlPlane};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

#[derive(Clone, Copy)]
enum LoopShape {
    Counting,
    BodyExit,
    ExitEdge,
}

fn compile_loop(shape: LoopShape) -> String {
    let machine = Machine::new(MachineOptions {
        optimization: Optimization::None,
        verify: true,
        ..MachineOptions::default()
    })
    .unwrap();
    let mut context = Context::new();
    context.func.signature.call_conv = machine.isa.default_call_conv();
    context
        .func
        .signature
        .params
        .push(AbiParam::new(types::I64));
    context
        .func
        .signature
        .params
        .push(AbiParam::new(types::I64));
    context
        .func
        .signature
        .returns
        .push(AbiParam::new(types::I64));
    let mut frontend = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut frontend);
    let entry = builder.create_block();
    let header = builder.create_block();
    let body = builder.create_block();
    let latch = matches!(shape, LoopShape::BodyExit).then(|| builder.create_block());
    let exit_edge = matches!(shape, LoopShape::ExitEdge).then(|| builder.create_block());
    let exit = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.append_block_param(header, types::I64);
    builder.append_block_param(header, types::I64);
    if let Some(block) = exit_edge {
        builder.append_block_param(block, types::I64);
    }
    builder.append_block_param(exit, types::I64);
    builder.switch_to_block(entry);
    let n = builder.block_params(entry)[0];
    let stop = builder.block_params(entry)[1];
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().jump(header, &[zero.into(), zero.into()]);
    builder.switch_to_block(header);
    let (i, s) = (
        builder.block_params(header)[0],
        builder.block_params(header)[1],
    );
    let more = builder.ins().icmp(IntCC::UnsignedLessThan, i, n);
    if let Some(block) = exit_edge {
        builder.ins().brif(more, body, &[], block, &[s.into()]);
    } else {
        builder.ins().brif(more, body, &[], exit, &[s.into()]);
    }
    builder.switch_to_block(body);
    if latch.is_some() {
        let done = builder.ins().icmp(IntCC::Equal, i, stop);
        builder
            .ins()
            .brif(done, exit, &[s.into()], latch.unwrap(), &[]);
    }
    if let Some(block) = latch {
        builder.switch_to_block(block);
    }
    let s2 = builder.ins().iadd(s, i);
    let i2 = builder.ins().iadd_imm_u(i, 1);
    builder.ins().jump(header, &[i2.into(), s2.into()]);
    if let Some(block) = exit_edge {
        builder.switch_to_block(block);
        let result = builder.block_params(block)[0];
        builder.ins().jump(exit, &[result.into()]);
    }
    builder.switch_to_block(exit);
    let result = builder.block_params(exit)[0];
    builder.ins().return_(&[result]);
    builder.seal_all_blocks();
    builder.finalize(machine.isa.frontend_config());
    cranelift_codegen::verify_function(&context.func, &*machine.isa).unwrap();
    context.set_disasm(true);
    context
        .compile(&*machine.isa, &mut ControlPlane::default())
        .unwrap();
    context.compiled_code().unwrap().vcode.clone().unwrap()
}

fn header_compare(disasm: &str) -> usize {
    disasm.find("cmp").expect(disasm)
}

fn latch_add(disasm: &str) -> usize {
    disasm.find("lea").expect(disasm)
}

#[test]
fn counting_loop_header_is_emitted_after_its_latch() {
    let disasm = compile_loop(LoopShape::Counting);
    if std::env::var_os("KFRC_CLIF_LOOP_ROTATION").is_some_and(|value| value == "0") {
        return;
    }
    assert!(
        latch_add(&disasm) < header_compare(&disasm),
        "header not rotated:\n{disasm}"
    );
}

#[test]
fn body_exit_loop_keeps_header_before_its_latch() {
    let disasm = compile_loop(LoopShape::BodyExit);
    assert!(
        header_compare(&disasm) < latch_add(&disasm),
        "body-exit loop was rotated:\n{disasm}"
    );
}

#[test]
fn exit_edge_moves_with_the_loop_header() {
    let disasm = compile_loop(LoopShape::ExitEdge);
    if std::env::var_os("KFRC_CLIF_LOOP_ROTATION").is_some_and(|value| value == "0") {
        return;
    }
    assert!(
        latch_add(&disasm) < header_compare(&disasm),
        "header and exit edge were not rotated together:\n{disasm}"
    );
}
