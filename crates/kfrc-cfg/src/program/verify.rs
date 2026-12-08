//! 3-point closed-loop `verify_program_graph` gate (`program-graph.md` §5):
//! Wave 0 (post-assemble), PostLir (post L-IR module opts), and PreEmit (post-sharding ELF closure).

use std::fmt;

use kfrc_body::fx_hash::{HashMap, HashSet};

use super::graph::{
    FuncStage, GlobalSymId, ProgramGraph, SymbolKind, SymbolLinkage, SymbolOrigin,
};
use super::shard::ObjectShard;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ProgramVerifyPhase {
    Wave0,
    PostLir,
    PreEmit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramVerifyError {
    pub phase: ProgramVerifyPhase,
    pub symbol: Option<String>,
    pub message: String,
}

impl fmt::Display for ProgramVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.symbol {
            Some(s) => write!(f, "[{:?}] `{s}`: {}", self.phase, self.message),
            None => write!(f, "[{:?}]: {}", self.phase, self.message),
        }
    }
}

impl std::error::Error for ProgramVerifyError {}

fn err(
    phase: ProgramVerifyPhase,
    symbol: Option<&str>,
    msg: impl Into<String>,
) -> ProgramVerifyError {
    ProgramVerifyError {
        phase,
        symbol: symbol.map(str::to_owned),
        message: msg.into(),
    }
}

/// Verify all whole-program invariants at `phase` in O(V + E).
pub fn verify_program_graph(
    graph: &ProgramGraph,
    phase: ProgramVerifyPhase,
    shards: Option<&[ObjectShard]>,
) -> Result<(), ProgramVerifyError> {
    // 1. Table consistency, `Extern` <-> `External` strict pairing, L50 Pending protection,
    //    and stage monotonicity.
    for (idx, node) in graph.nodes.iter().enumerate() {
        let expected_id = GlobalSymId(idx as u32);
        if node.id != expected_id {
            return Err(err(
                phase,
                Some(&node.name),
                format!("node.id ({:?}) != dense index ({idx})", node.id),
            ));
        }
        if graph.by_name.get(&node.name).copied() != Some(expected_id) {
            return Err(err(
                phase,
                Some(&node.name),
                "by_name map out of sync with dense nodes table",
            ));
        }
        let is_extern_kind = matches!(node.kind(), SymbolKind::Extern);
        let is_extern_link = matches!(node.linkage(), SymbolLinkage::External { .. });
        if is_extern_kind != is_extern_link {
            return Err(err(
                phase,
                Some(&node.name),
                format!(
                    "Extern/External mismatch: kind={:?}, linkage={:?}",
                    is_extern_kind,
                    node.linkage()
                ),
            ));
        }
        // L50: Protected symbols under Pending raw asm must never be Dropped.
        if graph.is_protected_by_pending_asm(expected_id)
            && matches!(
                node.kind(),
                SymbolKind::Func(f) if matches!(f.stage, FuncStage::Dropped)
            )
        {
            return Err(err(
                phase,
                Some(&node.name),
                "L50 violation: symbol protected by Pending inline asm was Dropped",
            ));
        }
        // Stage invariant: no `FuncStage::Sir` allowed after PostLir / PreEmit.
        if matches!(phase, ProgramVerifyPhase::PostLir | ProgramVerifyPhase::PreEmit)
            && node.origin != SymbolOrigin::ImportedReadOnly
            && let SymbolKind::Func(f) = node.kind()
            && matches!(f.stage, FuncStage::Sir(_))
        {
            return Err(err(
                phase,
                Some(&node.name),
                "FuncStage::Sir still present after L-IR lowering phase",
            ));
        }
        // Thin-copied ImportedReadOnly local data must satisfy `unnamed_address && !writable && !thread_local`.
        if node.origin == SymbolOrigin::ImportedReadOnly
            && let SymbolKind::Data(obj) = node.kind()
            && node.linkage() == SymbolLinkage::Local
            && (!obj.unnamed_address || obj.writable || obj.thread_local)
        {
            return Err(err(
                phase,
                Some(&node.name),
                "ImportedReadOnly local data violates unnamed_address && !writable && !thread_local",
            ));
        }
    }

    // Check roots & opaque_pins have no dangling GlobalSymId.
    for &rid in graph.roots.iter().chain(graph.opaque_pins.iter()) {
        if rid.index() >= graph.nodes.len() {
            return Err(err(
                phase,
                None,
                format!("dangling root/opaque_pin GlobalSymId({})", rid.0),
            ));
        }
    }

    // 2. Closure check: every live node's `outgoing_refs` pointing to a locally defined
    //    node in `graph` must NOT point to a Dropped function!
    for (idx, node) in graph.nodes.iter().enumerate() {
        if !node.is_live() || node.origin == SymbolOrigin::ImportedReadOnly {
            continue;
        }
        let id = GlobalSymId(idx as u32);
        for edge in graph.outgoing_refs(id) {
            if let Some(tid) = graph.lookup(&edge.target) {
                let target_node = graph.node(tid);
                if matches!(
                    target_node.kind(),
                    SymbolKind::Func(f) if matches!(f.stage, FuncStage::Dropped)
                ) {
                    return Err(err(
                        phase,
                        Some(&node.name),
                        format!(
                            "live symbol references Dropped local definition `{}` ({:?})",
                            target_node.name, edge.kind
                        ),
                    ));
                }
            }
        }
    }

    // 3. Per-shard ELF closure check (PreEmit):
    //    - Zero duplicate symbol definitions within any shard
    //    - Zero cross-shard relocations targeting a `SymbolLinkage::Local` symbol in another shard!
    if phase == ProgramVerifyPhase::PreEmit
        && let Some(shards) = shards
    {
        let mut sym_shard: HashMap<&str, (usize, SymbolLinkage)> = HashMap::default();
        for (si, shard) in shards.iter().enumerate() {
            let mut local_seen: HashSet<&str> = HashSet::default();
            for &id in &shard.symbols {
                if id.index() >= graph.nodes.len() {
                    return Err(err(
                        phase,
                        None,
                        format!("shard {si} contains out-of-bounds GlobalSymId({})", id.0),
                    ));
                }
                let node = graph.node(id);
                if !local_seen.insert(node.name.as_str()) {
                    return Err(err(
                        phase,
                        Some(&node.name),
                        format!("duplicate symbol definition in shard {si}"),
                    ));
                }
                sym_shard.insert(node.name.as_str(), (si, node.linkage()));
            }
        }
        for (si, shard) in shards.iter().enumerate() {
            for &id in &shard.symbols {
                let node = graph.node(id);
                for edge in graph.outgoing_refs(id) {
                    if let Some(&(target_shard, target_linkage)) =
                        sym_shard.get(edge.target.as_str())
                        && target_shard != si
                        && target_linkage == SymbolLinkage::Local
                    {
                        return Err(err(
                            phase,
                            Some(&node.name),
                            format!(
                                "shard {si} has cross-shard relocation to STB_LOCAL `{}` in shard {target_shard}",
                                edge.target
                            ),
                        ));
                    }
                }
            }
        }
    }

    Ok(())
}
