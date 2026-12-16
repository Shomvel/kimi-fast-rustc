//! Unified post-sharding cross-object local symbol promotion protocol (`program-graph.md` §4.1).
//!
//! Runs identically for `off`, `thin`, `fat`, and `fat_lazy` AFTER Safe ICF & runtime stub
//! materialization and final object sharding:
//! - Any `SymbolLinkage::Local` symbol referenced from a different shard is either co-located
//!   into its sole referencing shard or promoted to `SymbolLinkage::Global { hidden: true }`
//!   with a `crate_id`-qualified globally unique name, atomically rewriting ALL code & data
//!   relocations across all shards, then verified by `verify_program_graph(..., PreEmit)`.

use kfrc_body::fx_hash::HashMap;

use super::graph::{FuncStage, GlobalSymId, ProgramGraph, SymbolKind, SymbolLinkage};
use super::verify::{ProgramVerifyError, ProgramVerifyPhase, verify_program_graph};

/// One output `.rcgu.o` shard consisting of dense `GlobalSymId`s.
#[derive(Clone, Debug, Default)]
pub struct ObjectShard {
    pub name: String,
    pub symbols: Vec<GlobalSymId>,
}

/// Resolve all cross-shard `STB_LOCAL` references by co-locating or promoting to
/// `Global { hidden: true }` with `crate_id`-qualified unique names and rewriting every
/// `CodeRelocation.target` and `DataRelocation.target`, then verify per-shard ELF closure!
pub fn promote_cross_shard_locals(
    graph: &mut ProgramGraph,
    shards: &mut [ObjectShard],
    crate_id: u64,
) -> Result<usize, ProgramVerifyError> {
    if shards.len() <= 1 {
        verify_program_graph(graph, ProgramVerifyPhase::PreEmit, Some(shards))?;
        return Ok(0);
    }

    // The graph has dense IDs. Track only whether the user set spans
    // multiple shards; a set of all users per symbol is unnecessary.
    #[derive(Default)]
    struct Placement {
        owner: Option<usize>,
        first_user: Option<usize>,
        shared: bool,
        depends_on_local: bool,
    }
    let mut placements: Vec<_> = (0..graph.nodes.len())
        .map(|_| Placement::default())
        .collect();
    for (si, shard) in shards.iter().enumerate() {
        for &id in &shard.symbols {
            placements[id.index()].owner = Some(si);
            for edge in graph.outgoing_refs(id) {
                if let Some(tid) = graph.lookup(&edge.target)
                    && graph.node(tid).linkage() == SymbolLinkage::Local
                {
                    placements[id.index()].depends_on_local = true;
                    let target = &mut placements[tid.index()];
                    target.shared |= *target.first_user.get_or_insert(si) != si;
                }
            }
        }
    }

    let mut promoted_renames: HashMap<String, String> = HashMap::default();
    let mut promoted_count = 0usize;

    let mut moves = Vec::new();
    let prefix = format!("__kfrc_xsh_{crate_id:016x}_");
    for (index, placement) in placements.iter_mut().enumerate() {
        let (Some(owner), Some(user)) = (placement.owner, placement.first_user) else {
            continue;
        };
        if !placement.shared && owner == user {
            continue;
        }
        let tid = GlobalSymId(index as u32);
        // Only move leaves. Moving a source could invalidate the recorded
        // user shard for one of its own local dependencies.
        if !placement.shared && !placement.depends_on_local && !graph.roots.contains(&tid) {
            placement.owner = Some(user);
            moves.push((user, tid));
            continue;
        }
        let old_name = graph.node(tid).name.clone();
        let new_name = if old_name.starts_with(&prefix) {
            old_name.clone()
        } else {
            format!("{prefix}{old_name}")
        };
        if graph.lookup(&new_name).is_some_and(|other| other != tid) {
            return Err(ProgramVerifyError {
                phase: ProgramVerifyPhase::PreEmit,
                symbol: Some(old_name),
                message: format!("cross-shard symbol already exists: {new_name}"),
            });
        }
        graph.by_name.remove(&old_name);
        graph.by_name.insert(new_name.clone(), tid);
        {
            let node = graph.node_mut(tid);
            node.name = new_name.clone();
            node.set_defined_linkage(SymbolLinkage::Global { hidden: true });
            match node.kind_mut() {
                SymbolKind::Func(f) => match &mut f.stage {
                    FuncStage::Encoded(enc) => enc.symbol = new_name.clone(),
                    FuncStage::Adapter { code, .. } => code.symbol = new_name.clone(),
                    _ => {}
                },
                SymbolKind::Data(obj) => {
                    obj.symbol = new_name.clone();
                    obj.binding = kfrc_body::DataBinding::Global { hidden: true };
                }
                _ => {}
            }
        }
        if old_name != new_name {
            promoted_renames.insert(old_name, new_name);
        }
        promoted_count += 1;
    }

    // Compact each shard once, not once per relocated symbol.
    if !moves.is_empty() {
        for (i, shard) in shards.iter_mut().enumerate() {
            shard
                .symbols
                .retain(|s| placements[s.index()].owner == Some(i));
        }
        for (user, id) in moves {
            shards[user].symbols.push(id);
        }
    }

    // Rewrite ALL code and data relocations across ALL shards for any renamed promoted symbol!
    if !promoted_renames.is_empty() {
        for node in &mut graph.nodes {
            match node.kind_mut() {
                SymbolKind::Func(f) => match &mut f.stage {
                    FuncStage::Encoded(enc) => {
                        for r in &mut enc.relocations {
                            if let Some(nn) = promoted_renames.get(&r.target) {
                                r.target = nn.clone();
                            }
                        }
                    }
                    FuncStage::Adapter {
                        code, owned_data, ..
                    } => {
                        for r in &mut code.relocations {
                            if let Some(nn) = promoted_renames.get(&r.target) {
                                r.target = nn.clone();
                            }
                        }
                        for obj in owned_data {
                            for r in &mut obj.relocations {
                                if let Some(nn) = promoted_renames.get(&r.target) {
                                    r.target = nn.clone();
                                }
                            }
                        }
                    }
                    _ => {}
                },
                SymbolKind::Data(obj) => {
                    for r in &mut obj.relocations {
                        if let Some(nn) = promoted_renames.get(&r.target) {
                            r.target = nn.clone();
                        }
                    }
                }
                _ => {}
            }
        }
    }

    verify_program_graph(graph, ProgramVerifyPhase::PreEmit, Some(shards))?;
    Ok(promoted_count)
}
