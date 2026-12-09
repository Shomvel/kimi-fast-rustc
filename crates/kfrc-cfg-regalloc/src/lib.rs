// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-codegen.
// Licensed under MIT OR Apache-2.0.

//! Target-independent Wimmer-style SSA linear-scan register allocator with
//! live-range splitting and parallel move sequentialization.

#![forbid(unsafe_code)]

pub mod allocator;
pub mod ir;
mod liveness;
pub mod moves;
mod post_edits;
mod recolor;
pub mod reg;
mod scan;
mod spill_color;

#[cfg(test)]
mod tests;

pub use allocator::RegAllocator;
pub use ir::{
    Edit, INST_IS_MOVE, INST_REUSE_COMMUTES, INST_REUSE_HINT, INST_UNWINDS,
    MAX_PGO_BLOCK_WEIGHT, NO_CLOBBER, RaBlock, RaFunc, RaInst, RaOutput, RegEnv,
    scale_pgo_weight,
};
pub use moves::Loc;
pub use reg::{Operand, OperandKind, PReg, PRegSet, Reg, RegClass, VReg};
