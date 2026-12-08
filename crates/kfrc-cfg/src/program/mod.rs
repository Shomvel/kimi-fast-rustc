//! Whole-program `ProgramGraph` (`kfrc-cfg::program`), 3-point `verify_program_graph`,
//! and unified post-sharding cross-object local symbol promotion (`program-graph.md`).

pub mod graph;
pub mod shard;
pub mod verify;

pub use self::graph::{
    AsmRefCoverage, FuncNode, FuncStage, GlobalSymId, ProgramDataView, ProgramGraph, RefBinding,
    RefEdge, RefEdgeKind, SymbolFlags, SymbolKind, SymbolLinkage, SymbolNode, SymbolOrigin,
    alpha_rename_unit_locals, has_pending_raw_asm_template,
};
pub use self::shard::{ObjectShard, promote_cross_shard_locals};
pub use self::verify::{ProgramVerifyError, ProgramVerifyPhase, verify_program_graph};
