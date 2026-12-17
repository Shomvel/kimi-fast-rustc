//! Compact binary codec for persisting [`InMemCrateUnit`] into `.rlib` `.kfrc.ir` ELF sections
//! so standalone multi-process `rustc` / `cargo` builds run cross-crate Thin-Import and Fat LTO.

use std::path::PathBuf;
use std::sync::Arc;

use kfrc_body::codec::{
    BinReader, BinWriter, Wire, decode_data_object, decode_recorded_types_layer,
    encode_data_object, encode_recorded_types_layer,
};
use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{DataObject, RecordedTypes};

use crate::TargetFeatureSet;
use crate::cross_crate::{CrossCrateBinding, InMemCrateUnit, RuntimeRoutineSpec};
use crate::ir::{Function, InstTable, next_graph_id};
use crate::runtime::{AtomicOperation, VolatileOperation};
use crate::summary::{FunctionSummary, compute_module_fnattrs};

/// Encode an [`InMemCrateUnit`] into a framed, checksummed `.kfrc.ir` binary payload.
pub fn encode_crate_unit(unit: &InMemCrateUnit) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(unit.s_irs.len() * 256 + unit.all_data.len() * 64 + 4096);

    w.write_str(&unit.crate_name);
    w.write_u64_fixed(unit.crate_id);
    w.write_bool(unit.is_deferred_stub);

    // 1. Crate-level DataObjects (encoded once; per-function duplicates reference these by symbol).
    unit.data_order.encode(&mut w);
    let mut data_keys: Vec<&String> = unit.all_data.keys().collect();
    data_keys.sort();
    w.write_usize(data_keys.len());
    for sym in data_keys {
        encode_data_object(&mut w, &unit.all_data[sym]);
    }

    // 2. Function bindings & symbol attribute sets (sorted for deterministic `.rlib` hashes).
    unit.fn_bindings.encode(&mut w);
    encode_str_set(&mut w, &unit.internal_symbols);
    encode_str_set(&mut w, &unit.rust_private_symbols);
    encode_str_set(&mut w, &unit.discardable_symbols);
    encode_str_set(&mut w, &unit.address_taken);
    encode_str_set(&mut w, &unit.asm_symbols);
    encode_str_set(&mut w, &unit.no_inline_symbols);
    encode_str_set(&mut w, &unit.always_inline_symbols);
    encode_str_set(&mut w, &unit.hint_inline_symbols);

    let mut tf_keys: Vec<&String> = unit.target_feature_masks.keys().collect();
    tf_keys.sort();
    w.write_usize(tf_keys.len());
    for sym in tf_keys {
        w.write_str(sym);
        encode_target_features(&mut w, &unit.target_feature_masks[sym]);
    }

    w.write_usize(unit.runtime_specs.len());
    for (sym, spec) in &unit.runtime_specs {
        w.write_str(sym);
        encode_runtime_spec(&mut w, *spec);
    }

    // 3. Shared `Arc<RecordedTypes>` base (encoded ONCE per crate instead of per function!).
    let mut fn_keys: Vec<&String> = unit.s_irs.keys().collect();
    fn_keys.sort();
    let shared_base: Option<Arc<RecordedTypes>> = fn_keys
        .iter()
        .find_map(|k| unit.s_irs[*k].types.base_arc().cloned());
    match &shared_base {
        None => w.write_u8(0),
        Some(base) => {
            w.write_u8(1);
            encode_recorded_types_layer(&mut w, base);
        }
    }

    // 4. All S-IR function bodies in deterministic sorted order.
    w.write_usize(fn_keys.len());
    for sym in fn_keys {
        let func = &unit.s_irs[sym];
        w.write_str(sym);
        encode_function(&mut w, func, shared_base.as_ref(), &unit.all_data);
    }

    w.finish_framed()
}

/// Decode a `.kfrc.ir` binary payload into an [`InMemCrateUnit`], verifying integrity checksum
/// and recomputing `summaries` + crate-level `fnattrs`.
pub fn decode_crate_unit(
    bytes: &[u8],
    rlib_path: Option<PathBuf>,
) -> Result<InMemCrateUnit, String> {
    let mut r = BinReader::open_framed(bytes)?;

    let crate_name = r.read_str()?;
    let crate_id = r.read_u64_fixed()?;
    let is_deferred_stub = r.read_bool()?;

    let data_order = Vec::decode(&mut r)?;
    let n_data = r.read_usize()?;
    let mut all_data: HashMap<String, DataObject> =
        HashMap::with_capacity_and_hasher(n_data, Default::default());
    for _ in 0..n_data {
        let obj = decode_data_object(&mut r)?;
        all_data.insert(obj.symbol.clone(), obj);
    }

    let fn_bindings = Vec::decode(&mut r)?;
    let internal_symbols = decode_str_set(&mut r)?;
    let rust_private_symbols = decode_str_set(&mut r)?;
    let discardable_symbols = decode_str_set(&mut r)?;
    let address_taken = decode_str_set(&mut r)?;
    let asm_symbols = decode_str_set(&mut r)?;
    let no_inline_symbols = decode_str_set(&mut r)?;
    let always_inline_symbols = decode_str_set(&mut r)?;
    let hint_inline_symbols = decode_str_set(&mut r)?;

    let n_tf = r.read_usize()?;
    let mut target_feature_masks: HashMap<String, TargetFeatureSet> =
        HashMap::with_capacity_and_hasher(n_tf, Default::default());
    for _ in 0..n_tf {
        let sym = r.read_str()?;
        let tf = decode_target_features(&mut r)?;
        target_feature_masks.insert(sym, tf);
    }

    let n_rt = r.read_usize()?;
    let mut runtime_specs = Vec::with_capacity(n_rt);
    for _ in 0..n_rt {
        let sym = r.read_str()?;
        let spec = decode_runtime_spec(&mut r)?;
        runtime_specs.push((sym, spec));
    }

    let shared_base: Option<Arc<RecordedTypes>> = match r.read_u8()? {
        0 => None,
        1 => Some(Arc::new(decode_recorded_types_layer(&mut r, None)?)),
        t => return Err(format!("kfrc-ir codec: bad shared_base tag {t}")),
    };

    let n_fns = r.read_usize()?;
    let mut s_irs: HashMap<String, Function> =
        HashMap::with_capacity_and_hasher(n_fns, Default::default());
    let mut summaries: HashMap<String, FunctionSummary> =
        HashMap::with_capacity_and_hasher(n_fns, Default::default());
    for _ in 0..n_fns {
        let sym = r.read_str()?;
        let func = decode_function(&mut r, shared_base.as_ref(), &all_data)?;
        let sum = FunctionSummary::compute(&func);
        summaries.insert(sym.clone(), sum);
        s_irs.insert(sym, func);
    }

    if r.remaining() != 0 {
        return Err(format!(
            "kfrc-ir codec: {} trailing unread bytes",
            r.remaining()
        ));
    }

    compute_module_fnattrs(&s_irs, &mut summaries);

    Ok(InMemCrateUnit {
        crate_name,
        crate_id,
        rlib_path,
        s_irs,
        summaries,
        all_data,
        data_order,
        fn_bindings,
        internal_symbols,
        rust_private_symbols,
        discardable_symbols,
        address_taken,
        asm_symbols,
        no_inline_symbols,
        always_inline_symbols,
        hint_inline_symbols,
        target_feature_masks,
        runtime_specs,
        is_deferred_stub,
    })
}

fn encode_str_set(w: &mut BinWriter, set: &HashSet<String>) {
    let mut items: Vec<&String> = set.iter().collect();
    items.sort();
    w.write_usize(items.len());
    for s in items {
        w.write_str(s);
    }
}

fn decode_str_set(r: &mut BinReader<'_>) -> Result<HashSet<String>, String> {
    let n = r.read_usize()?;
    let mut set = HashSet::with_capacity_and_hasher(n, Default::default());
    for _ in 0..n {
        set.insert(r.read_str()?);
    }
    Ok(set)
}

// Binding tags differ from the DataBinding tags in kfrc-body.
kfrc_body::wire_enum!(CrossCrateBinding, "CrossCrateBinding" {
    0 => Local, 1 => Weak { hidden }, 2 => Global { hidden },
});

fn encode_target_features(w: &mut BinWriter, tf: &TargetFeatureSet) {
    w.write_u64(tf.known_bits());
    let unk = tf.unknown_features();
    w.write_usize(unk.len());
    for name in unk {
        w.write_str(name);
    }
}

fn decode_target_features(r: &mut BinReader<'_>) -> Result<TargetFeatureSet, String> {
    let known = r.read_u64()?;
    let unknown = Vec::decode(r)?;
    Ok(TargetFeatureSet::from_raw_parts(known, unknown))
}

fn encode_runtime_spec(w: &mut BinWriter, spec: RuntimeRoutineSpec) {
    match spec {
        RuntimeRoutineSpec::Atomic(op, bits, signed) => {
            w.write_u8(0);
            let op_idx = AtomicOperation::ALL
                .iter()
                .position(|&x| x == op)
                .unwrap_or(0) as u8;
            w.write_u8(op_idx);
            w.write_u8(bits);
            w.write_bool(signed);
        }
        RuntimeRoutineSpec::Volatile(op, bits, signed) => {
            w.write_u8(1);
            let op_idx = VolatileOperation::ALL
                .iter()
                .position(|&x| x == op)
                .unwrap_or(0) as u8;
            w.write_u8(op_idx);
            w.write_u8(bits);
            w.write_bool(signed);
        }
        RuntimeRoutineSpec::VolatileCopy => w.write_u8(2),
        RuntimeRoutineSpec::Clmul => w.write_u8(3),
    }
}

fn decode_runtime_spec(r: &mut BinReader<'_>) -> Result<RuntimeRoutineSpec, String> {
    match r.read_u8()? {
        0 => {
            let idx = usize::from(r.read_u8()?);
            let op = *AtomicOperation::ALL
                .get(idx)
                .ok_or_else(|| format!("kfrc-ir codec: bad AtomicOperation {idx}"))?;
            Ok(RuntimeRoutineSpec::Atomic(op, r.read_u8()?, r.read_bool()?))
        }
        1 => {
            let idx = usize::from(r.read_u8()?);
            let op = *VolatileOperation::ALL
                .get(idx)
                .ok_or_else(|| format!("kfrc-ir codec: bad VolatileOperation {idx}"))?;
            Ok(RuntimeRoutineSpec::Volatile(
                op,
                r.read_u8()?,
                r.read_bool()?,
            ))
        }
        2 => Ok(RuntimeRoutineSpec::VolatileCopy),
        3 => Ok(RuntimeRoutineSpec::Clmul),
        t => Err(format!("kfrc-ir codec: bad RuntimeRoutineSpec {t}")),
    }
}

fn encode_function(
    w: &mut BinWriter,
    f: &Function,
    shared_base: Option<&Arc<RecordedTypes>>,
    crate_data: &HashMap<String, DataObject>,
) {
    f.symbol.encode(w);
    f.calling_conv.encode(w);
    f.abi.encode(w);
    f.return_ty.encode(w);
    f.param_values.encode(w);
    f.param_tys.encode(w);

    // Type table: reuse crate-wide shared `Arc<RecordedTypes>` base when pointer-equal!
    match f.types.base_arc() {
        None => w.write_u8(0),
        Some(base) if shared_base.is_some_and(|b| Arc::ptr_eq(b, base)) => w.write_u8(1),
        Some(base) => {
            w.write_u8(2);
            encode_recorded_types_layer(w, base);
        }
    }
    encode_recorded_types_layer(w, &f.types);

    // The SoA instruction table is stored as interleaved triples on the wire.
    let table = &f.inst_table;
    w.write_usize(table.len());
    for i in 0..table.len() {
        table.recs()[i].encode(w);
        table.tys()[i].encode(w);
        table.facts()[i].encode(w);
    }
    f.extra.encode(w);
    f.edge_args.encode(w);
    f.blocks.encode(w);
    f.consts.encode(w);
    f.slots.encode(w);
    f.callees.encode(w);
    f.indirect_abis.encode(w);
    f.intrinsics.encode(w);
    f.symbols.encode(w);

    // Deduplicate function-local DataObjects against crate-level `all_data`.
    w.write_usize(f.data_objects.len());
    for obj in &f.data_objects {
        if crate_data.get(&obj.symbol).is_some_and(|c| c == obj) {
            w.write_u8(0);
            w.write_str(&obj.symbol);
        } else {
            w.write_u8(1);
            encode_data_object(w, obj);
        }
    }

    f.inline_asms.encode(w);
    f.heap_allocs.encode(w);
    w.write_u64(f.owned_move_params);
    w.write_u64(f.frozen_ref_params);
    w.write_bytes(&f.local_alias_domains);

    f.semantic_loops.encode(w);
    f.container_elem_info.encode(w);
    let fflags = u8::from(f.has_loops)
        | (u8::from(f.single_natural_loop) << 1)
        | (u8::from(f.is_nounwind) << 2);
    w.write_u8(fflags);
    f.compile_tier.encode(w);
    f.deref_args.encode(w);
    w.write_u64(f.protected_unique_mask);
    w.write_u64(f.protected_frozen_mask);
    encode_target_features(w, &f.target_features);

    f.retired_slots.encode(w);
    encode_str_set(w, &f.weak_extern_symbols);

    w.write_usize(f.slot_single_block_lifetime.len());
    for lt in &f.slot_single_block_lifetime {
        match lt {
            None => w.write_u8(0),
            Some((bb, s, e)) => {
                w.write_u8(1);
                w.write_u32(*bb);
                w.write_u32(*s);
                w.write_u32(*e);
            }
        }
    }
    f.slot_liveness_verified.encode(w);
    f.slot_conflict_bits.encode(w);
}

fn decode_function(
    r: &mut BinReader<'_>,
    shared_base: Option<&Arc<RecordedTypes>>,
    crate_data: &HashMap<String, DataObject>,
) -> Result<Function, String> {
    let symbol = Wire::decode(r)?;
    let calling_conv = Wire::decode(r)?;
    let abi = Wire::decode(r)?;
    let return_ty = Wire::decode(r)?;
    let param_values = Wire::decode(r)?;
    let param_tys = Wire::decode(r)?;

    let types = match r.read_u8()? {
        0 => decode_recorded_types_layer(r, None)?,
        1 => {
            let base = shared_base
                .cloned()
                .ok_or_else(|| "kfrc-ir codec: missing shared RecordedTypes base".to_owned())?;
            decode_recorded_types_layer(r, Some(base))?
        }
        2 => {
            let base = Arc::new(decode_recorded_types_layer(r, None)?);
            decode_recorded_types_layer(r, Some(base))?
        }
        t => return Err(format!("kfrc-ir codec: bad RecordedTypes base tag {t}")),
    };

    let n_insts = r.read_usize()?;
    let mut inst_table = InstTable::with_capacity(n_insts);
    for _ in 0..n_insts {
        inst_table.push(Wire::decode(r)?, Wire::decode(r)?, Wire::decode(r)?);
    }
    let extra = Wire::decode(r)?;
    let edge_args = Wire::decode(r)?;
    let blocks = Wire::decode(r)?;
    let consts = Wire::decode(r)?;
    let slots = Wire::decode(r)?;
    let callees = Wire::decode(r)?;
    let indirect_abis = Wire::decode(r)?;
    let intrinsics = Wire::decode(r)?;
    let symbols = Wire::decode(r)?;

    let n_dobjs = r.read_usize()?;
    let mut data_objects = Vec::with_capacity(n_dobjs);
    for _ in 0..n_dobjs {
        let obj = match r.read_u8()? {
            0 => {
                let dsym = r.read_str()?;
                crate_data
                    .get(&dsym)
                    .cloned()
                    .ok_or_else(|| format!("kfrc-ir codec: missing crate DataObject `{dsym}`"))?
            }
            1 => decode_data_object(r)?,
            t => return Err(format!("kfrc-ir codec: bad DataObject ref tag {t}")),
        };
        data_objects.push(obj);
    }

    let inline_asms = Wire::decode(r)?;
    let heap_allocs = Wire::decode(r)?;
    let owned_move_params = r.read_u64()?;
    let frozen_ref_params = r.read_u64()?;
    let local_alias_domains = r.read_bytes()?;

    let semantic_loops = Wire::decode(r)?;
    let container_elem_info = r.read_option("container_elem_info tag")?;
    let fflags = r.read_u8()?;
    let compile_tier = Wire::decode(r)?;
    let deref_args = Wire::decode(r)?;
    let protected_unique_mask = r.read_u64()?;
    let protected_frozen_mask = r.read_u64()?;
    let target_features = decode_target_features(r)?;

    let retired_slots = Wire::decode(r)?;
    let weak_extern_symbols = decode_str_set(r)?;

    let n_lt = r.read_usize()?;
    let mut slot_single_block_lifetime = Vec::with_capacity(n_lt);
    for _ in 0..n_lt {
        let lt = match r.read_u8()? {
            0 => None,
            1 => Some((r.read_u32()?, r.read_u32()?, r.read_u32()?)),
            t => return Err(format!("kfrc-ir codec: bad lifetime tag {t}")),
        };
        slot_single_block_lifetime.push(lt);
    }
    let slot_liveness_verified = Wire::decode(r)?;
    let slot_conflict_bits = Wire::decode(r)?;

    Ok(Function {
        symbol,
        calling_conv,
        abi,
        return_ty,
        param_values,
        param_tys,
        types,
        inst_table,
        extra,
        edge_args,
        blocks,
        consts,
        slots,
        callees,
        indirect_abis,
        intrinsics,
        symbols,
        data_objects,
        inline_asms,
        heap_allocs,
        owned_move_params,
        frozen_ref_params,
        local_alias_domains,
        semantic_loops,
        container_elem_info,
        has_loops: (fflags & 1) != 0,
        single_natural_loop: (fflags & 2) != 0,
        compile_tier,
        is_nounwind: (fflags & 4) != 0,
        deref_args,
        protected_unique_mask,
        protected_frozen_mask,
        target_features,
        graph_id: next_graph_id(),
        cfg_epoch: 0,
        def_epoch: 0,
        mem_epoch: 0,
        slot_epoch: 0,
        heap_epoch: 0,
        retired_slots,
        weak_extern_symbols,
        slot_single_block_lifetime,
        slot_liveness_verified,
        slot_conflict_bits,
    })
}
