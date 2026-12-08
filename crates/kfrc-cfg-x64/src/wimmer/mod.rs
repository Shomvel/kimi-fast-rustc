// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-codegen.
// Licensed under MIT OR Apache-2.0.

//! Wimmer-style SSA linear-scan register allocator bridge for `kfrc-cfg-x64`.

pub mod bridge;

pub use kfrc_cfg_regalloc::{moves, reg, regalloc};
pub use kfrc_cfg_regalloc::{
    Edit, INST_IS_MOVE, INST_REUSE_COMMUTES, INST_REUSE_HINT, Loc, NO_CLOBBER, Operand,
    OperandKind, PReg, PRegSet, RaBlock, RaFunc, RaInst, RaOutput, Reg, RegAllocator, RegClass,
    RegEnv, VReg,
};
