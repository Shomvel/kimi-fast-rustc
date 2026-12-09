//! Re-exports for scalar micro-passes split into `reducers/{smallcopy,slice_cmp,switch_lut,tagsplit}` and `loops::heap_opt`.

pub use crate::loops::heap_opt::run_heapfwd;
pub use crate::reducers::{
    ScalarExtStats, run_slice_cmp, run_smallcopy, run_switch_lut, run_tagsplit,
};
