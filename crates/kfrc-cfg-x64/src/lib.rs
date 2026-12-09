//! Direct native x86-64 code generation backend (zero Cranelift/LLVM middle layer).
//!
//! Compile-time stage boundary (Stage 3): all public lowering entrypoints accept
//! [`kfrc_cfg_ir::LirFunction`] exclusively, guaranteeing that every function entering
//! instruction selection has passed `LirFunction::try_seal` (`verify_lir_data`).

#![forbid(unsafe_code)]

pub mod codegen;
pub mod eval;
pub mod isel;
pub mod mir;
pub mod post_ra;
pub mod ra_bridge;
pub mod regalloc;
pub mod wimmer;

pub use codegen::{asm, encode, inline_asm_encode, runtime};
pub use isel::{SYSV_ARG_REGS, SYSV_RET_REGS};

use kfrc_body::EncodedFunction;
use kfrc_cfg_ir::LirFunction;

use crate::codegen::encode::encode_x86_64;
use crate::isel::{MFunc, select_instructions};
use crate::regalloc::{RegAllocStats, allocate_registers};

#[derive(Clone, Debug)]
pub struct LoweredMachine {
    pub mfunc: MFunc,
    pub encoded: EncodedFunction,
    pub regalloc: RegAllocStats,
}

/// Directly lower a verified, sealed L2 [`LirFunction`] to native x86-64 machine code.
///
/// Passing an unlowered [`kfrc_cfg_ir::SirFunction`] is a compile-time type error:
///
/// ```compile_fail
/// use kfrc_body::{FunctionAbi, PassMode, RecordedTypes, SizeAlign, TypeShape};
/// use kfrc_cfg_ir::ir::Function;
/// use kfrc_cfg_ir::SirFunction;
///
/// let mut types = RecordedTypes::default();
/// let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
/// let sir = SirFunction::new(Function::new(
///     "reject_sir",
///     FunctionAbi { args: vec![], ret: PassMode::Ignore, c_variadic: false },
///     unit,
///     types,
/// ));
/// let _ = kfrc_cfg_x64::lower_to_x86_64(&sir);
/// ```
pub fn lower_to_x86_64(func: &LirFunction) -> LoweredMachine {
    let mut mfunc = select_instructions(func);
    let regalloc = allocate_registers(&mut mfunc);
    let encoded = encode_x86_64(&mfunc);
    LoweredMachine {
        mfunc,
        encoded,
        regalloc,
    }
}
