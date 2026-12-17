//! Flat, cache-friendly RPO CFG-SSA Semantic IR (`kfrc-cfg`).
//!
//! Design choices from first principles:
//! 1. **No Sea of Nodes**: Explicit basic blocks stored in Reverse Post-Order (RPO)
//!    with MLIR/Turboshaft-style **block arguments** instead of Phi nodes.
//! 2. **16-byte fixed `InstRec`**: Contiguous `Vec<InstRec>` arena with zero per-node
//!    heap allocation and no bidirectional use-lists (1-byte saturating use count).
//! 3. **Value-first Rust semantics**: Aggregates, enums, and slices are first-class
//!    SSA values until layout lowering. Only address-taken or dynamically-indexed
//!    locals materialize a `StackSlot`.
//! 4. **Side-column semantic facts**: Value ranges, active enum variants, non-null,
//!    and slice lengths live in a compact `Vec<ValueFact>` side column instead of
//!    inflating the IR with explicit `Observe`/`Require` node trees.

use std::fmt;

mod builder;
mod function;
mod inst_table;
mod opcode;
mod wire;

pub use function::*;
pub use inst_table::*;
pub use opcode::*;

macro_rules! id_type {
    ($($name:ident),* $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub u32);

        impl $name {
            pub const NONE: Self = Self(u32::MAX);

            #[inline]
            pub const fn index(self) -> usize {
                self.0 as usize
            }

            #[inline]
            pub const fn is_valid(self) -> bool {
                self.0 != u32::MAX
            }
        }
    )*};
}

id_type!(ValueId, BlockId, SlotId, CalleeId, SymbolId, ConstId);


impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bb{}", self.0)
    }
}
