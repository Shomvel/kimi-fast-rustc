// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-codegen.
// Licensed under MIT OR Apache-2.0.

//! Wimmer-style SSA linear-scan register allocator with live-range splitting.
//!
//! Ported from `0xtlt/forge` (`crates/forge-codegen`) for `kfrc-cfg-x64` (Issue #29 Part 1.1).

pub mod bridge;
#[allow(dead_code)]
pub mod moves;
#[allow(dead_code)]
pub mod reg;
pub mod regalloc;

pub use moves::Loc;
pub use reg::{Operand, OperandKind, PReg, PRegSet, Reg, RegClass, VReg};
pub use regalloc::{
    Edit, INST_IS_MOVE, INST_REUSE_COMMUTES, INST_REUSE_HINT, NO_CLOBBER, RaBlock, RaFunc, RaInst,
    RaOutput, RegAllocator, RegEnv,
};
