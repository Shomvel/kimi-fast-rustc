// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-codegen.
// Licensed under MIT OR Apache-2.0.

//! Target-independent Wimmer-style SSA linear-scan register allocator with
//! live-range splitting and parallel move sequentialization.

#![forbid(unsafe_code)]

pub mod moves;
pub mod reg;
pub mod regalloc;

pub use moves::Loc;
pub use reg::{Operand, OperandKind, PReg, PRegSet, Reg, RegClass, VReg};
pub use regalloc::{
    Edit, INST_IS_MOVE, INST_REUSE_COMMUTES, INST_REUSE_HINT, NO_CLOBBER, RaBlock, RaFunc, RaInst,
    RaOutput, RegAllocator, RegEnv,
};
