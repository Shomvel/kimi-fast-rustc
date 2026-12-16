//! Final ELF emission for ordinary CGUs and deferred LTO materialization.
use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{DataBinding, DataObject};
use kfrc_cfg::program::{
    FuncNode, FuncStage, ObjectShard, ProgramGraph, SymbolFlags, SymbolKind, SymbolLinkage,
    SymbolOrigin, promote_cross_shard_locals,
};
use kfrc_object::{ObjectFunction, SymbolBinding};

pub(crate) fn weak_imports(funcs: &HashMap<String, kfrc_cfg::ir::Function>) -> HashSet<String> {
    funcs
        .values()
        .flat_map(|f| f.weak_extern_symbols.iter().cloned())
        .collect()
}

pub(crate) fn write_cgu_object(
    mut functions: Vec<ObjectFunction>,
    mut data_objects: Vec<kfrc_body::DataObject>,
    weak: &HashSet<String>,
    kfrc_ir_payload: Option<&[u8]>,
) -> Result<Vec<u8>, kfrc_object::ObjectError> {
    let needs_cpu_caps = functions.iter().any(|f| {
        f.function
            .relocations
            .iter()
            .any(|r| r.target == kfrc_cfg::codegen::runtime::CPU_CAPS_SYMBOL)
    });
    let weak = weak.iter().map(String::as_str).collect();
    if needs_cpu_caps
        && !data_objects
            .iter()
            .any(|d| d.symbol == kfrc_cfg::codegen::runtime::CPU_CAPS_SYMBOL)
    {
        let (init_fn, caps_data) = kfrc_cfg::codegen::runtime::emit_cpu_caps_runtime_shim();
        functions.push(ObjectFunction {
            function: init_fn,
            binding: SymbolBinding::Weak { hidden: true },
        });
        data_objects.push(caps_data);
        kfrc_object::write_object_with_options(
            &functions,
            &data_objects,
            &weak,
            &[kfrc_cfg::codegen::runtime::CPU_CAPS_INIT_SYMBOL],
            kfrc_ir_payload,
        )
    } else {
        kfrc_object::write_object_with_options(
            &functions,
            &data_objects,
            &weak,
            &[],
            kfrc_ir_payload,
        )
    }
}

type ObjectTask = (
    String,
    std::path::PathBuf,
    Vec<ObjectFunction>,
    Vec<DataObject>,
);

/// Move (rather than clone) the encoded payloads through the same promotion
/// and PreEmit verification used by the whole-program graph. A single object
/// has no shard boundary and needs no extra graph.
pub(crate) fn resolve_shards(tasks: &mut [ObjectTask], crate_id: u64) -> Result<(), String> {
    let mut graph = ProgramGraph::new();
    let mut shards = Vec::with_capacity(tasks.len());
    for (name, _, functions, data) in tasks.iter_mut() {
        let mut shard = ObjectShard {
            name: name.clone(),
            symbols: Vec::with_capacity(functions.len() + data.len()),
        };
        for f in functions.drain(..) {
            let linkage = match f.binding {
                SymbolBinding::Local => SymbolLinkage::Local,
                SymbolBinding::Global { hidden } => SymbolLinkage::Global { hidden },
                SymbolBinding::Weak { hidden } => SymbolLinkage::Weak {
                    hidden,
                    discardable: false,
                },
            };
            let id = graph.define_func(
                f.function.symbol.clone(),
                linkage,
                SymbolOrigin::Defined,
                SymbolFlags::EMPTY,
                FuncNode {
                    summary: None,
                    target_features: Default::default(),
                    stage: FuncStage::Encoded(f.function),
                },
            )?;
            shard.symbols.push(id);
        }
        for obj in data.drain(..) {
            let linkage = match obj.binding {
                DataBinding::Local => SymbolLinkage::Local,
                DataBinding::Global { hidden } => SymbolLinkage::Global { hidden },
                DataBinding::Weak { hidden } => SymbolLinkage::Weak {
                    hidden,
                    discardable: false,
                },
            };
            shard.symbols.push(graph.define_data(
                obj,
                linkage,
                SymbolOrigin::Defined,
                SymbolFlags::EMPTY,
            )?);
        }
        shards.push(shard);
    }
    promote_cross_shard_locals(&mut graph, &mut shards, crate_id).map_err(|e| e.to_string())?;
    for (shard, (_, _, functions, data)) in shards.into_iter().zip(tasks) {
        for id in shard.symbols {
            let node = graph.node_mut(id);
            let binding = match node.linkage() {
                SymbolLinkage::Local => SymbolBinding::Local,
                SymbolLinkage::Global { hidden } => SymbolBinding::Global { hidden },
                SymbolLinkage::Weak { hidden, .. } => SymbolBinding::Weak { hidden },
                SymbolLinkage::External { .. } => {
                    return Err(format!("undefined shard member {}", node.name));
                }
            };
            match node.kind_mut() {
                SymbolKind::Func(FuncNode {
                    stage: FuncStage::Encoded(code),
                    ..
                }) => {
                    functions.push(ObjectFunction {
                        function: std::mem::take(code),
                        binding,
                    });
                }
                SymbolKind::Data(obj) => data.push(std::mem::take(obj)),
                _ => return Err(format!("invalid shard member {}", node.name)),
            }
        }
    }
    Ok(())
}
