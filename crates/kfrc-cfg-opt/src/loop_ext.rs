//! Re-exports for loop passes split into `loops::{bump, peel}`.

pub use crate::loops::bump::{LoopExtStats, run_bump};
pub use crate::loops::peel::run_peel;
