//! Small target runtime routines for volatile memory accesses. Keeping each
//! access behind an opaque crate-private call in the semantic IR preserves
//! unknown read/write side effects so the semantic optimizer never drops,
//! forwards, merges or reorders volatile operations. Inside each routine the
//! single memory instruction executes directly without alignment assumptions.

use cranelift_codegen::Context;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, BlockArg, InstBuilder, MemFlagsData, Signature, types};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use kfrc_body::EncodedFunction;

use crate::{LowerError, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolatileOperation {
    Load,
    Store,
}

impl VolatileOperation {
    pub const ALL: &'static [Self] = &[Self::Load, Self::Store];

    pub fn name(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Store => "store",
        }
    }
}

pub fn lower_volatile_runtime(
    symbol: &str,
    operation: VolatileOperation,
    bits: u8,
    signed: bool,
    machine: &Machine,
) -> Result<EncodedFunction, LowerError> {
    let ty = match bits {
        8 => types::I8,
        16 => types::I16,
        32 => types::I32,
        64 => types::I64,
        _ => {
            return Err(LowerError::Unsupported(format!(
                "{bits}-bit volatile runtime"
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
    context
        .func
        .signature
        .params
        .push(AbiParam::new(types::I64));
    match operation {
        VolatileOperation::Load => context.func.signature.returns.push(lane()),
        VolatileOperation::Store => context.func.signature.params.push(lane()),
    }
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let block = builder.create_block();
    builder.append_block_params_for_function_params(block);
    builder.switch_to_block(block);
    let parameters = builder.block_params(block).to_vec();
    let flags = MemFlagsData::new().with_notrap();
    match operation {
        VolatileOperation::Load => {
            let value = builder.ins().load(ty, flags, parameters[0], 0);
            builder.ins().return_(&[value]);
        }
        VolatileOperation::Store => {
            builder.ins().store(flags, parameters[1], parameters[0], 0);
            builder.ins().return_(&[]);
        }
    }
    builder.seal_all_blocks();
    builder.finalize(machine.isa.frontend_config());
    cranelift_codegen::verify_function(&context.func, &*machine.isa)
        .map_err(|errors| LowerError::Malformed(format!("volatile runtime: {errors}")))?;
    crate::emit::encode(symbol, &mut context, &[], machine)
}

/// Byte-by-byte volatile copy `(dst, src, len)` for non-scalar or arbitrary-size
/// volatile loads and stores. Neither side is assumed aligned.
pub fn lower_volatile_copy(symbol: &str, machine: &Machine) -> Result<EncodedFunction, LowerError> {
    let mut context = Context::new();
    context.func.signature = Signature::new(CallConv::SystemV);
    for _ in 0..3 {
        context
            .func
            .signature
            .params
            .push(AbiParam::new(types::I64));
    }
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    let header = builder.create_block();
    let body = builder.create_block();
    let exit = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.append_block_param(header, types::I64);

    builder.switch_to_block(entry);
    let parameters = builder.block_params(entry).to_vec();
    let (dst, src, len) = (parameters[0], parameters[1], parameters[2]);
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().jump(header, &[BlockArg::Value(zero)]);

    builder.switch_to_block(header);
    let index = builder.block_params(header)[0];
    let more = builder.ins().icmp(IntCC::UnsignedLessThan, index, len);
    builder.ins().brif(more, body, &[], exit, &[]);

    builder.switch_to_block(body);
    let flags = MemFlagsData::new().with_notrap();
    let src_addr = builder.ins().iadd(src, index);
    let byte = builder.ins().load(types::I8, flags, src_addr, 0);
    let dst_addr = builder.ins().iadd(dst, index);
    builder.ins().store(flags, byte, dst_addr, 0);
    let next = builder.ins().iadd_imm_u(index, 1);
    builder.ins().jump(header, &[BlockArg::Value(next)]);

    builder.switch_to_block(exit);
    builder.ins().return_(&[]);

    builder.seal_all_blocks();
    builder.finalize(machine.isa.frontend_config());
    cranelift_codegen::verify_function(&context.func, &*machine.isa)
        .map_err(|errors| LowerError::Malformed(format!("volatile copy runtime: {errors}")))?;
    crate::emit::encode(symbol, &mut context, &[], machine)
}

/// Native x86-64 PCLMULQDQ helper: `extern "C" fn(a: u64, b: u64) -> u128`.
/// Emitted only when a `#[target_feature(enable = "pclmulqdq")]` intrinsic
/// (`llvm.x86.pclmulqdq*`) references it.
pub fn lower_clmul_u64(symbol: &str) -> EncodedFunction {
    // movq %rdi, %xmm0          (66 48 0f 6e c7)
    // movq %rsi, %xmm1          (66 48 0f 6e ce)
    // pclmullqlqdq %xmm1, %xmm0 (66 0f 3a 44 c1 00)
    // movq %xmm0, %rax          (66 48 0f 7e c0)
    // psrldq $8, %xmm0          (66 0f 73 d8 08)
    // movq %xmm0, %rdx          (66 48 0f 7e c2)
    // ret                       (c3)
    const CODE: &[u8] = &[
        0x66, 0x48, 0x0f, 0x6e, 0xc7,
        0x66, 0x48, 0x0f, 0x6e, 0xce,
        0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x00,
        0x66, 0x48, 0x0f, 0x7e, 0xc0,
        0x66, 0x0f, 0x73, 0xd8, 0x08,
        0x66, 0x48, 0x0f, 0x7e, 0xc2,
        0xc3,
    ];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: CODE.to_vec(),
        align: 16,
        relocations: Vec::new(),
    }
}

/// Native x86-64 SSSE3 PSHUFB helper (`CallConv::PreserveAll`: xmm0, xmm1 -> xmm0,
/// zero clobbers). Emitted only when a `#[target_feature(enable = "ssse3" | "avx2")]`
/// intrinsic (`llvm.x86.ssse3.pshuf.b.128` / `llvm.x86.avx2.pshuf.b`) references it.
pub fn lower_pshufb_128(symbol: &str) -> EncodedFunction {
    // pshufb %xmm1, %xmm0 (66 0f 38 00 c1)
    // ret                 (c3)
    const CODE: &[u8] = &[0x66, 0x0f, 0x38, 0x00, 0xc1, 0xc3];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: CODE.to_vec(),
        align: 16,
        relocations: Vec::new(),
    }
}

/// Native x86-64 PCLMULQDQ helper (`CallConv::PreserveAll`: xmm0, xmm1 -> xmm0,
/// zero clobbers). Emitted only when a `#[target_feature(enable = "pclmulqdq")]`
/// intrinsic (`llvm.x86.pclmulqdq*`) references it with constant selector `imm`.
pub fn lower_pclmul_128(symbol: &str, imm: u8) -> EncodedFunction {
    // pclmulqdq $imm, %xmm1, %xmm0 (66 0f 3a 44 c1 imm)
    // ret                          (c3)
    let code = vec![0x66, 0x0f, 0x3a, 0x44, 0xc1, imm, 0xc3];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: code,
        align: 16,
        relocations: Vec::new(),
    }
}

/// Native x86-64 SSE2 PSADBW helper (`CallConv::PreserveAll`: xmm0, xmm1 -> xmm0).
pub fn lower_psadbw_128(symbol: &str) -> EncodedFunction {
    // psadbw %xmm1, %xmm0 (66 0f f6 c1)
    // ret                 (c3)
    const CODE: &[u8] = &[0x66, 0x0f, 0xf6, 0xc1, 0xc3];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: CODE.to_vec(),
        align: 16,
        relocations: Vec::new(),
    }
}

/// Native x86-64 SSSE3 PMADDUBSW helper (`CallConv::PreserveAll`: xmm0, xmm1 -> xmm0).
pub fn lower_pmaddubsw_128(symbol: &str) -> EncodedFunction {
    // pmaddubsw %xmm1, %xmm0 (66 0f 38 04 c1)
    // ret                    (c3)
    const CODE: &[u8] = &[0x66, 0x0f, 0x38, 0x04, 0xc1, 0xc3];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: CODE.to_vec(),
        align: 16,
        relocations: Vec::new(),
    }
}

/// Native x86-64 SSE2 PMADDWD helper (`CallConv::PreserveAll`: xmm0, xmm1 -> xmm0).
pub fn lower_pmaddwd_128(symbol: &str) -> EncodedFunction {
    // pmaddwd %xmm1, %xmm0 (66 0f f5 c1)
    // ret                  (c3)
    const CODE: &[u8] = &[0x66, 0x0f, 0xf5, 0xc1, 0xc3];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: CODE.to_vec(),
        align: 16,
        relocations: Vec::new(),
    }
}
