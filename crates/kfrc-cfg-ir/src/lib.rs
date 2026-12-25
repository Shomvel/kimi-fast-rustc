//! `kfrc-cfg-ir`: Target-independent semantic CFG-SSA IR core.
//!
//! Owns the flat 16B RPO instruction arena (`ir`), static alias domains (`alias`),
//! `kfrc-body` → S-IR builder (`build`), interprocedural summaries & `CodeCache` (`summary`),
//! layout/ABI lowering (`abi`), verifier (`verify`), reference interpreter (`eval`),
//! text dumper (`dump`), and shared diagnostic switches (`pass_env`).

#![forbid(unsafe_code)]

pub mod abi;
pub mod alias;
pub mod analysis;
pub mod build;
pub mod cha;
pub mod dump;
pub mod eval;
pub mod ir;
pub mod pass_env;
pub mod pgo;
pub mod pointer;
pub mod stage;
pub mod summary;
pub mod target_features;
pub mod verify;

pub use cha::{ChaResolution, ClosedChaTable, LtoScope};
pub use pass_env::PassEnv;
pub use pgo::{PgoHeat, SamplePgoProfile};
pub use stage::{LirFunction, SirFunction};
pub use target_features::TargetFeatureSet;
