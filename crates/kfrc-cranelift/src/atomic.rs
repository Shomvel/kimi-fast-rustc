//! Small target runtime routines for atomic operations. Keeping the call opaque
//! in the semantic IR gives every operation a conservative read/write effect.
//! Cranelift atomics are sequentially consistent; weaker Rust orderings may
//! safely use that stronger ordering. No ordinary load/store substitutes here.

use cranelift_codegen::Context;
use cranelift_codegen::ir::{AbiParam, AtomicRmwOp, InstBuilder, MemFlagsData, Signature, types};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use kfrc_body::EncodedFunction;

use crate::{LowerError, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicOperation {
    Load,
    Store,
    Sub,
    Add,
    And,
    Nand,
    Or,
    Xor,
    Smax,
    Smin,
    Umax,
    Umin,
    Exchange,
    CompareExchange,
    Fence,
}

impl AtomicOperation {
    pub const ALL: &'static [Self] = &[
        Self::Load,
        Self::Store,
        Self::Sub,
        Self::Add,
        Self::And,
        Self::Nand,
        Self::Or,
        Self::Xor,
        Self::Smax,
        Self::Smin,
        Self::Umax,
        Self::Umin,
        Self::Exchange,
        Self::CompareExchange,
        Self::Fence,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Store => "store",
            Self::Sub => "sub",
            Self::Add => "add",
            Self::And => "and",
            Self::Nand => "nand",
            Self::Or => "or",
            Self::Xor => "xor",
            Self::Smax => "smax",
            Self::Smin => "smin",
            Self::Umax => "umax",
            Self::Umin => "umin",
            Self::Exchange => "exchange",
            Self::CompareExchange => "compare_exchange",
            Self::Fence => "fence",
        }
    }
}

fn build_atomic_context(
    operation: AtomicOperation,
    bits: u8,
    signed: bool,
    machine: &Machine,
) -> Result<Context, LowerError> {
    let ty = match bits {
        8 => types::I8,
        16 => types::I16,
        32 => types::I32,
        64 => types::I64,
        _ => {
            return Err(LowerError::Unsupported(format!(
                "{bits}-bit atomic runtime"
            )));
        }
    };
    let lane = || {
        let parameter = AbiParam::new(ty);
        if bits >= 32 {
            parameter
        } else if signed {
            parameter.sext()
        } else {
            parameter.uext()
        }
    };
    let mut context = Context::new();
    context.func.signature = Signature::new(CallConv::SystemV);
    if operation != AtomicOperation::Fence {
        context
            .func
            .signature
            .params
            .push(AbiParam::new(types::I64));
        if operation != AtomicOperation::Load {
            context.func.signature.params.push(lane());
        }
        if operation == AtomicOperation::CompareExchange {
            context.func.signature.params.push(lane());
        }
        if operation != AtomicOperation::Store {
            context.func.signature.returns.push(lane());
        }
        if operation == AtomicOperation::CompareExchange {
            context
                .func
                .signature
                .returns
                .push(AbiParam::new(types::I8).uext());
        }
    }
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let block = builder.create_block();
    builder.append_block_params_for_function_params(block);
    builder.switch_to_block(block);
    let parameters = builder.block_params(block).to_vec();
    let mut success = None;
    let result = match operation {
        AtomicOperation::Load => Some(builder.ins().atomic_load(
            ty,
            MemFlagsData::trusted(),
            parameters[0],
        )),
        AtomicOperation::Store => {
            builder
                .ins()
                .atomic_store(MemFlagsData::trusted(), parameters[1], parameters[0]);
            None
        }
        AtomicOperation::Sub
        | AtomicOperation::Add
        | AtomicOperation::And
        | AtomicOperation::Nand
        | AtomicOperation::Or
        | AtomicOperation::Xor
        | AtomicOperation::Smax
        | AtomicOperation::Smin
        | AtomicOperation::Umax
        | AtomicOperation::Umin
        | AtomicOperation::Exchange => Some(builder.ins().atomic_rmw(
            ty,
            MemFlagsData::trusted(),
            match operation {
                AtomicOperation::Sub => AtomicRmwOp::Sub,
                AtomicOperation::Add => AtomicRmwOp::Add,
                AtomicOperation::And => AtomicRmwOp::And,
                AtomicOperation::Nand => AtomicRmwOp::Nand,
                AtomicOperation::Or => AtomicRmwOp::Or,
                AtomicOperation::Xor => AtomicRmwOp::Xor,
                AtomicOperation::Smax => AtomicRmwOp::Smax,
                AtomicOperation::Smin => AtomicRmwOp::Smin,
                AtomicOperation::Umax => AtomicRmwOp::Umax,
                AtomicOperation::Umin => AtomicRmwOp::Umin,
                AtomicOperation::Exchange => AtomicRmwOp::Xchg,
                _ => unreachable!(),
            },
            parameters[0],
            parameters[1],
        )),
        AtomicOperation::CompareExchange => {
            let old = builder.ins().atomic_cas(
                MemFlagsData::trusted(),
                parameters[0],
                parameters[1],
                parameters[2],
            );
            success = Some(builder.ins().icmp(
                cranelift_codegen::ir::condcodes::IntCC::Equal,
                old,
                parameters[1],
            ));
            Some(old)
        }
        AtomicOperation::Fence => {
            builder.ins().fence();
            None
        }
    };
    builder
        .ins()
        .return_(&result.into_iter().chain(success).collect::<Vec<_>>());
    builder.seal_all_blocks();
    builder.finalize(machine.isa.frontend_config());
    cranelift_codegen::verify_function(&context.func, &*machine.isa)
        .map_err(|errors| LowerError::Malformed(format!("atomic runtime: {errors}")))?;
    Ok(context)
}

pub fn lower_atomic_runtime(
    symbol: &str,
    operation: AtomicOperation,
    bits: u8,
    signed: bool,
    machine: &Machine,
) -> Result<EncodedFunction, LowerError> {
    let mut context = build_atomic_context(operation, bits, signed, machine)?;
    crate::emit::encode(symbol, &mut context, &[], machine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MachineOptions, Optimization};
    use cranelift_codegen::control::ControlPlane;

    fn compile_vcode(op: AtomicOperation, bits: u8, signed: bool) -> (String, String) {
        let machine = Machine::new(MachineOptions {
            optimization: Optimization::Speed,
            verify: true,
            ..MachineOptions::default()
        })
        .unwrap();
        let mut context = build_atomic_context(op, bits, signed, &machine).unwrap();
        let clif = context.func.display().to_string();
        context.set_disasm(true);
        context
            .compile(&*machine.isa, &mut ControlPlane::default())
            .unwrap();
        let vcode = context.compiled_code().unwrap().vcode.clone().unwrap();
        (clif, vcode)
    }

    #[test]
    fn bitwise_and_minmax_atomics_emit_real_rmw_instructions_and_fence_emits_mfence() {
        for (op, clif_op) in [
            (AtomicOperation::And, "atomic_rmw.i32 and"),
            (AtomicOperation::Nand, "atomic_rmw.i32 nand"),
            (AtomicOperation::Or, "atomic_rmw.i32 or"),
            (AtomicOperation::Xor, "atomic_rmw.i32 xor"),
            (AtomicOperation::Smax, "atomic_rmw.i32 smax"),
            (AtomicOperation::Smin, "atomic_rmw.i32 smin"),
            (AtomicOperation::Umax, "atomic_rmw.i32 umax"),
            (AtomicOperation::Umin, "atomic_rmw.i32 umin"),
        ] {
            let (clif, vcode) = compile_vcode(
                op,
                32,
                matches!(op, AtomicOperation::Smax | AtomicOperation::Smin),
            );
            assert!(clif.contains(clif_op), "expected `{clif_op}` in:\n{clif}");
            assert!(
                vcode.contains("atomically { 32_bits_at_"),
                "expected x64 atomic RMW sequence in:\n{vcode}"
            );
        }
        let (clif, vcode) = compile_vcode(AtomicOperation::Fence, 64, false);
        assert!(clif.contains("fence"), "{clif}");
        assert!(vcode.contains("mfence"), "{vcode}");
    }
}
