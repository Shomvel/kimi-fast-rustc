pub(crate) mod edge_hoist;
mod layout;
pub(crate) mod peephole;
pub(crate) mod post_cfg;
pub(crate) mod shrink_wrap;

use kfrc_body::fx_hash::HashMap;
use crate::isel::{AluOp, MBlock, MFunc, MInst, MemOp, PReg, Reg};

pub(crate) use peephole::peephole_phys_block;
pub(crate) use post_cfg::{eliminate_dead_spill_stores, post_alloc_cfg_cleanup};

#[cfg(test)]
mod layout_tests;
