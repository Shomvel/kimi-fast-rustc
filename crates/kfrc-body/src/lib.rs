//! The Typed Body contract (`docs/design/frontend/body.md`) and the
//! `TypeOracle` seam (`docs/plan/poc/architecture.md`).
//!
//! Producers: the PoC's MIR → Body converter (in `rustc_codegen_kfrc`) and,
//! later, kfrc's own front end. Consumers: the CFG-SSA builder in `kfrc-cfg`.
//! Nothing here depends on rustc; types are `TyId`s answered by a
//! `TypeOracle`.

#![forbid(unsafe_code)]

pub mod body;
pub mod code;
pub mod codec;
pub mod fx_hash;
pub mod oracle;
pub mod scalar_range;
pub mod types;

pub use body::*;
pub use code::*;
pub use oracle::*;
pub use scalar_range::*;
pub use types::*;
