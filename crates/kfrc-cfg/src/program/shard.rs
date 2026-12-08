//! Unified post-sharding cross-object local symbol promotion protocol (`program-graph.md` §4.1).
//!
//! Runs identically for `off`, `thin`, `fat`, and `fat_lazy` AFTER Safe ICF & runtime stub
//! materialization and final object sharding:
//! - Any `SymbolLinkage::Local` symbol referenced from a different shard is either co-located
//!   into its sole referencing shard or promoted to `SymbolLinkage::Global { hidden: true }`
//!   with a `crate_id`-qualified globally unique name, atomically rewriting ALL code & data
//!   relocations across all shards, then verified by `verify_program_graph(..., PreEmit)`.

use kfrc_body::fx_hash::{HashMap, HashSet};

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

    let mut owner_shard: HashMap<GlobalSymId, usize> = HashMap::default();
    for (si, shard) in shards.iter().enumerate() {
        for &id in &shard.symbols {
            owner_shard.insert(id, si);
        }
    }

    // Collect which shards reference each `Local` symbol.
    let mut ref_shards: HashMap<GlobalSymId, HashSet<usize>> = HashMap::default();
    for (si, shard) in shards.iter().enumerate() {
        for &id in &shard.symbols {
            for edge in graph.outgoing_refs(id) {
                if let Some(tid) = graph.lookup(&edge.target)
                    && graph.node(tid).linkage() == SymbolLinkage::Local
                {
                    ref_shards.entry(tid).or_default().insert(si);
                }
            }
        }
    }

    let mut promoted_renames: HashMap<String, String> = HashMap::default();
    let mut promoted_count = 0usize;

    // Deterministic order by GlobalSymId!
    let mut cross_locals: Vec<GlobalSymId> = ref_shards
        .iter()
        .filter_map(|(&tid, users)| {
            let def_shard = owner_shard.get(&tid).copied()?;
            users.iter().any(|&u| u != def_shard).then_some(tid)
        })
        .collect();
    cross_locals.sort_unstable();

    for tid in cross_locals {
        let def_shard = owner_shard[&tid];
        let users = &ref_shards[&tid];
        // If only ONE shard references this local symbol (and it's not a root), co-locate it!
        if users.len() == 1 && !graph.roots.contains(&tid) {
            let target_shard = *users.iter().next().unwrap();
            if target_shard != def_shard {
                shards[def_shard].symbols.retain(|&s| s != tid);
                shards[target_shard].symbols.push(tid);
                owner_shard.insert(tid, target_shard);
                continue;
            }
        }
        // Otherwise promote to `Global { hidden: true }` with `crate_id`-qualified unique name!
        let old_name = graph.node(tid).name.clone();
        let new_name = if old_name.contains(&format!("{crate_id:016x}")) {
            old_name.clone()
        } else {
            format!("__kfrc_xsh_{crate_id:016x}_{old_name}")
        };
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
