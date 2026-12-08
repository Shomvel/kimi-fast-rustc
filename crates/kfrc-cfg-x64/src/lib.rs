//! Direct native x86-64 code generation backend (zero Cranelift/LLVM middle layer).

#![forbid(unsafe_code)]

pub mod asm;
pub mod encode;
pub mod eval;
pub mod inline_asm_encode;
pub mod isel;
pub mod mir;
pub mod regalloc;
pub mod runtime;
mod shrink_wrap;
pub mod wimmer;

use kfrc_body::EncodedFunction;

use crate::encode::encode_x86_64;
use crate::isel::{MFunc, select_instructions};
use crate::regalloc::{RegAllocStats, allocate_registers};
use kfrc_cfg_ir::ir::Function;

#[derive(Clone, Debug)]
pub struct LoweredMachine {
    pub mfunc: MFunc,
    pub encoded: EncodedFunction,
    pub regalloc: RegAllocStats,
}

/// Directly lower a verified Layout-stage `Function` to native x86-64 machine code.
pub fn lower_to_x86_64(func: &Function) -> LoweredMachine {
    let mut mfunc = select_instructions(func);
    let regalloc = allocate_registers(&mut mfunc);
    let encoded = encode_x86_64(&mfunc);
    LoweredMachine {
        mfunc,
        encoded,
        regalloc,
    }
}
