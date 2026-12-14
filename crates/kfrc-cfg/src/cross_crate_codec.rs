//! Compact binary codec for persisting [`InMemCrateUnit`] into `.rlib` `.kfrc.ir` ELF sections
//! so standalone multi-process `rustc` / `cargo` builds run cross-crate Thin-Import and Fat LTO.

use std::path::PathBuf;
use std::sync::Arc;

use kfrc_body::codec::{
    BinReader, BinWriter, decode_asm_options, decode_asm_reg_spec, decode_asm_template_piece,
    decode_data_object, decode_function_abi, decode_heap_alloc_decl, decode_integer_intrinsic,
    decode_recorded_types_layer, decode_semantic_loop_hint, decode_ty_id, encode_asm_options,
    encode_asm_reg_spec, encode_asm_template_piece, encode_data_object, encode_function_abi,
    encode_heap_alloc_decl, encode_integer_intrinsic, encode_recorded_types_layer,
    encode_semantic_loop_hint, encode_ty_id,
};
use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{DataObject, RecordedTypes};

use crate::TargetFeatureSet;
use crate::alias::{AliasDomain, EscapeState};
use crate::cross_crate::{CrossCrateBinding, InMemCrateUnit, RuntimeRoutineSpec};
use crate::ir::{
    AtomicCallKind, BlockData, BlockId, CalleeDecl, CallingConv, CompileTier, ConstData, Function,
    InlineAsmDecl, InstRec, InstTable, IrAsmOperand, JumpTarget, Opcode, RangeU32, StackSlotDecl,
    SymbolId, Terminator, TrapKind, ValueFact, ValueId, next_graph_id,
};
use crate::runtime::{AtomicOperation, VolatileOperation};
use crate::summary::{FunctionSummary, compute_module_fnattrs};

/// Encode an [`InMemCrateUnit`] into a framed, checksummed `.kfrc.ir` binary payload.
pub fn encode_crate_unit(unit: &InMemCrateUnit) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(unit.s_irs.len() * 256 + unit.all_data.len() * 64 + 4096);

    w.write_str(&unit.crate_name);
    w.write_u64_fixed(unit.crate_id);
    w.write_bool(unit.is_deferred_stub);

    // 1. Crate-level DataObjects (encoded once; per-function duplicates reference these by symbol).
    w.write_usize(unit.data_order.len());
    for sym in &unit.data_order {
        w.write_str(sym);
    }
    let mut data_keys: Vec<&String> = unit.all_data.keys().collect();
    data_keys.sort();
    w.write_usize(data_keys.len());
    for sym in data_keys {
        encode_data_object(&mut w, &unit.all_data[sym]);
    }

    // 2. Function bindings & symbol attribute sets (sorted for deterministic `.rlib` hashes).
    w.write_usize(unit.fn_bindings.len());
    for (sym, bind) in &unit.fn_bindings {
        w.write_str(sym);
        encode_cross_binding(&mut w, *bind);
    }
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

    let n_data_order = r.read_usize()?;
    let mut data_order = Vec::with_capacity(n_data_order);
    for _ in 0..n_data_order {
        data_order.push(r.read_str()?);
    }
    let n_data = r.read_usize()?;
    let mut all_data: HashMap<String, DataObject> =
        HashMap::with_capacity_and_hasher(n_data, Default::default());
    for _ in 0..n_data {
        let obj = decode_data_object(&mut r)?;
        all_data.insert(obj.symbol.clone(), obj);
    }

    let n_binds = r.read_usize()?;
    let mut fn_bindings = Vec::with_capacity(n_binds);
    for _ in 0..n_binds {
        let sym = r.read_str()?;
        let bind = decode_cross_binding(&mut r)?;
        fn_bindings.push((sym, bind));
    }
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

fn encode_cross_binding(w: &mut BinWriter, b: CrossCrateBinding) {
    match b {
        CrossCrateBinding::Local => w.write_u8(0),
        CrossCrateBinding::Weak { hidden } => {
            w.write_u8(1);
            w.write_bool(hidden);
        }
        CrossCrateBinding::Global { hidden } => {
            w.write_u8(2);
            w.write_bool(hidden);
        }
    }
}

fn decode_cross_binding(r: &mut BinReader<'_>) -> Result<CrossCrateBinding, String> {
    match r.read_u8()? {
        0 => Ok(CrossCrateBinding::Local),
        1 => Ok(CrossCrateBinding::Weak {
            hidden: r.read_bool()?,
        }),
        2 => Ok(CrossCrateBinding::Global {
            hidden: r.read_bool()?,
        }),
        t => Err(format!("kfrc-ir codec: bad CrossCrateBinding {t}")),
    }
}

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
    let n = r.read_usize()?;
    let mut unknown = Vec::with_capacity(n);
    for _ in 0..n {
        unknown.push(r.read_str()?);
    }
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
            Ok(RuntimeRoutineSpec::Volatile(op, r.read_u8()?, r.read_bool()?))
        }
        2 => Ok(RuntimeRoutineSpec::VolatileCopy),
        3 => Ok(RuntimeRoutineSpec::Clmul),
        t => Err(format!("kfrc-ir codec: bad RuntimeRoutineSpec {t}")),
    }
}

fn encode_calling_conv(w: &mut BinWriter, cc: CallingConv) {
    match cc {
        CallingConv::SysV => w.write_u8(0),
        CallingConv::DualChannelResult {
            ok_variant,
            err_variant,
        } => {
            w.write_u8(1);
            w.write_u32(ok_variant);
            w.write_u32(err_variant);
        }
        CallingConv::ColdPreserveMost => w.write_u8(2),
        CallingConv::WideMultiRegReturn { gprs, xmms } => {
            w.write_u8(3);
            w.write_u8(gprs);
            w.write_u8(xmms);
        }
    }
}

fn decode_calling_conv(r: &mut BinReader<'_>) -> Result<CallingConv, String> {
    match r.read_u8()? {
        0 => Ok(CallingConv::SysV),
        1 => Ok(CallingConv::DualChannelResult {
            ok_variant: r.read_u32()?,
            err_variant: r.read_u32()?,
        }),
        2 => Ok(CallingConv::ColdPreserveMost),
        3 => Ok(CallingConv::WideMultiRegReturn {
            gprs: r.read_u8()?,
            xmms: r.read_u8()?,
        }),
        t => Err(format!("kfrc-ir codec: bad CallingConv {t}")),
    }
}

fn encode_value_fact(w: &mut BinWriter, f: ValueFact) {
    match f {
        ValueFact::Unknown => w.write_u8(0),
        ValueFact::Const(c) => {
            w.write_u8(1);
            w.write_u64(c);
        }
        ValueFact::UnsignedRange { min, max } => {
            w.write_u8(2);
            w.write_u64(min);
            w.write_u64(max);
        }
        ValueFact::KnownVariant(v) => {
            w.write_u8(3);
            w.write_u32(v);
        }
        ValueFact::NonNull => w.write_u8(4),
    }
}

fn decode_value_fact(r: &mut BinReader<'_>) -> Result<ValueFact, String> {
    match r.read_u8()? {
        0 => Ok(ValueFact::Unknown),
        1 => Ok(ValueFact::Const(r.read_u64()?)),
        2 => Ok(ValueFact::UnsignedRange {
            min: r.read_u64()?,
            max: r.read_u64()?,
        }),
        3 => Ok(ValueFact::KnownVariant(r.read_u32()?)),
        4 => Ok(ValueFact::NonNull),
        t => Err(format!("kfrc-ir codec: bad ValueFact {t}")),
    }
}

fn encode_jump_target(w: &mut BinWriter, t: JumpTarget) {
    w.write_u32(t.block.0);
    w.write_u32(t.args.start);
    w.write_u32(t.args.len);
}

fn decode_jump_target(r: &mut BinReader<'_>) -> Result<JumpTarget, String> {
    Ok(JumpTarget {
        block: BlockId(r.read_u32()?),
        args: RangeU32 {
            start: r.read_u32()?,
            len: r.read_u32()?,
        },
    })
}

fn encode_escape_state(w: &mut BinWriter, e: EscapeState) {
    if e == EscapeState::EMPTY {
        w.write_u8(0);
    } else {
        w.write_u8(1);
        w.write_u64(e.locals);
        w.write_u64(e.ro_locals);
        w.write_u64(e.uniques);
        w.write_bool(e.local_overflow);
    }
}

fn decode_escape_state(r: &mut BinReader<'_>) -> Result<EscapeState, String> {
    match r.read_u8()? {
        0 => Ok(EscapeState::EMPTY),
        1 => Ok(EscapeState {
            locals: r.read_u64()?,
            ro_locals: r.read_u64()?,
            uniques: r.read_u64()?,
            local_overflow: r.read_bool()?,
        }),
        t => Err(format!("kfrc-ir codec: bad EscapeState {t}")),
    }
}

fn encode_terminator(w: &mut BinWriter, term: &Terminator) {
    match term {
        Terminator::Goto(t) => {
            w.write_u8(0);
            encode_jump_target(w, *t);
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            w.write_u8(1);
            w.write_u32(cond.0);
            encode_jump_target(w, *then_target);
            encode_jump_target(w, *else_target);
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            w.write_u8(2);
            w.write_u32(discriminant.0);
            w.write_usize(cases.len());
            for &(k, t) in cases {
                w.write_u64(k);
                encode_jump_target(w, t);
            }
            encode_jump_target(w, *otherwise);
        }
        Terminator::Return(None) => w.write_u8(3),
        Terminator::Return(Some(v)) => {
            w.write_u8(4);
            w.write_u32(v.0);
        }
        Terminator::Trap { reason } => {
            w.write_u8(5);
            w.write_u8(match reason {
                TrapKind::BoundsCheck => 0,
                TrapKind::Overflow => 1,
                TrapKind::DivByZero => 2,
                TrapKind::AssertFailed => 3,
                TrapKind::UnwindAbort => 4,
            });
        }
        Terminator::Unreachable => w.write_u8(6),
    }
}

fn decode_terminator(r: &mut BinReader<'_>) -> Result<Terminator, String> {
    match r.read_u8()? {
        0 => Ok(Terminator::Goto(decode_jump_target(r)?)),
        1 => Ok(Terminator::Branch {
            cond: ValueId(r.read_u32()?),
            then_target: decode_jump_target(r)?,
            else_target: decode_jump_target(r)?,
        }),
        2 => {
            let discriminant = ValueId(r.read_u32()?);
            let n = r.read_usize()?;
            let mut cases = Vec::with_capacity(n);
            for _ in 0..n {
                let k = r.read_u64()?;
                let t = decode_jump_target(r)?;
                cases.push((k, t));
            }
            let otherwise = decode_jump_target(r)?;
            Ok(Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            })
        }
        3 => Ok(Terminator::Return(None)),
        4 => Ok(Terminator::Return(Some(ValueId(r.read_u32()?)))),
        5 => {
            let reason = match r.read_u8()? {
                0 => TrapKind::BoundsCheck,
                1 => TrapKind::Overflow,
                2 => TrapKind::DivByZero,
                3 => TrapKind::AssertFailed,
                4 => TrapKind::UnwindAbort,
                t => return Err(format!("kfrc-ir codec: bad TrapKind {t}")),
            };
            Ok(Terminator::Trap { reason })
        }
        6 => Ok(Terminator::Unreachable),
        t => Err(format!("kfrc-ir codec: bad Terminator {t}")),
    }
}

fn encode_function(
    w: &mut BinWriter,
    f: &Function,
    shared_base: Option<&Arc<RecordedTypes>>,
    crate_data: &HashMap<String, DataObject>,
) {
    w.write_str(&f.symbol);
    encode_calling_conv(w, f.calling_conv);
    encode_function_abi(w, &f.abi);
    encode_ty_id(w, f.return_ty);

    w.write_usize(f.param_values.len());
    for &pv in &f.param_values {
        w.write_u32(pv.0);
    }
    w.write_usize(f.param_tys.len());
    for &pt in &f.param_tys {
        encode_ty_id(w, pt);
    }

    // Type table: reuse crate-wide shared `Arc<RecordedTypes>` base when pointer-equal!
    let uses_shared = match (shared_base, f.types.base_arc()) {
        (Some(sb), Some(fb)) => Arc::ptr_eq(sb, fb),
        _ => false,
    };
    if uses_shared {
        w.write_u8(1);
        encode_recorded_types_layer(w, &f.types);
    } else if let Some(fb) = f.types.base_arc() {
        w.write_u8(2);
        encode_recorded_types_layer(w, fb);
        encode_recorded_types_layer(w, &f.types);
    } else {
        w.write_u8(0);
        encode_recorded_types_layer(w, &f.types);
    }

    // InstTable SoA
    let n_insts = f.inst_table.len();
    w.write_usize(n_insts);
    let recs = f.inst_table.recs();
    let tys = f.inst_table.tys();
    let facts = f.inst_table.facts();
    for i in 0..n_insts {
        let rec = recs[i];
        w.write_u8(rec.op as u8);
        w.write_u8(rec.flags);
        w.write_u8(rec.uses);
        w.write_u8(rec.alias.0);
        w.write_u32(rec.aux);
        w.write_u32(rec.a);
        w.write_u32(rec.b);
        encode_ty_id(w, tys[i]);
        encode_value_fact(w, facts[i]);
    }

    w.write_usize(f.extra.len());
    for &x in &f.extra {
        w.write_u32(x);
    }
    w.write_usize(f.edge_args.len());
    for &v in &f.edge_args {
        w.write_u32(v.0);
    }

    w.write_usize(f.blocks.len());
    for b in &f.blocks {
        w.write_usize(b.params.len());
        for &p in &b.params {
            w.write_u32(p.0);
        }
        w.write_usize(b.insts.len());
        for &iv in &b.insts {
            w.write_u32(iv.0);
        }
        encode_terminator(w, &b.term);
        w.write_u16(b.loop_depth);
        let bflags = u8::from(b.is_cold)
            | (u8::from(b.returns_err) << 1)
            | (u8::from(b.cold_path_hint) << 2)
            | (u8::from(b.is_feature_guard) << 3);
        w.write_u8(bflags);
        encode_escape_state(w, b.escape_in);
        encode_escape_state(w, b.escape_out);
        w.write_u64(b.required_features);
    }

    // Auxiliary tables
    w.write_usize(f.consts.len());
    for c in &f.consts {
        match c {
            ConstData::Scalar(v) => {
                w.write_u8(0);
                w.write_u128(*v);
            }
            ConstData::VecZero => w.write_u8(1),
            ConstData::ZeroSized => w.write_u8(2),
            ConstData::SymbolAddress { symbol, addend } => {
                w.write_u8(3);
                w.write_u32(symbol.0);
                w.write_i64(*addend);
            }
        }
    }

    w.write_usize(f.slots.len());
    for s in &f.slots {
        encode_ty_id(w, s.ty);
        w.write_u32(s.size);
        w.write_u32(s.align);
        w.write_u8(s.alias.0);
        w.write_bool(s.is_indirect_ret);
    }

    w.write_usize(f.callees.len());
    for c in &f.callees {
        w.write_str(&c.symbol);
        encode_function_abi(w, &c.abi);
        encode_calling_conv(w, c.calling_conv);
        match c.atomic_kind {
            None => w.write_u8(0),
            Some(AtomicCallKind::Fence) => w.write_u8(1),
            Some(AtomicCallKind::Load { bytes, signed }) => {
                w.write_u8(2);
                w.write_u8(bytes);
                w.write_bool(signed);
            }
            Some(AtomicCallKind::Store { bytes, seq_cst }) => {
                w.write_u8(3);
                w.write_u8(bytes);
                w.write_bool(seq_cst);
            }
        }
    }

    w.write_usize(f.indirect_abis.len());
    for abi in &f.indirect_abis {
        encode_function_abi(w, abi);
    }

    w.write_usize(f.intrinsics.len());
    for intr in &f.intrinsics {
        encode_integer_intrinsic(w, intr);
    }

    w.write_usize(f.symbols.len());
    for s in &f.symbols {
        w.write_str(s);
    }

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

    w.write_usize(f.inline_asms.len());
    for asm in &f.inline_asms {
        w.write_usize(asm.template.len());
        for piece in &asm.template {
            encode_asm_template_piece(w, piece);
        }
        w.write_usize(asm.operands.len());
        for op in &asm.operands {
            encode_ir_asm_operand(w, op);
        }
        encode_asm_options(w, asm.options);
    }

    w.write_usize(f.heap_allocs.len());
    for &ha in &f.heap_allocs {
        encode_heap_alloc_decl(w, ha);
    }

    w.write_u64(f.owned_move_params);
    w.write_u64(f.frozen_ref_params);
    w.write_bytes(&f.local_alias_domains);

    w.write_usize(f.semantic_loops.len());
    for &sl in &f.semantic_loops {
        encode_semantic_loop_hint(w, sl);
    }

    match f.container_elem_info {
        None => w.write_u8(0),
        Some((ty, needs_drop)) => {
            w.write_u8(1);
            encode_ty_id(w, ty);
            w.write_bool(needs_drop);
        }
    }

    let fflags = u8::from(f.has_loops)
        | (u8::from(f.single_natural_loop) << 1)
        | (u8::from(f.is_nounwind) << 2);
    w.write_u8(fflags);
    w.write_u8(f.compile_tier as u8);

    w.write_usize(f.deref_args.len());
    for &d in &f.deref_args {
        w.write_u32(d);
    }
    w.write_u64(f.protected_unique_mask);
    w.write_u64(f.protected_frozen_mask);
    encode_target_features(w, &f.target_features);

    w.write_usize(f.retired_slots.len());
    for &rs in &f.retired_slots {
        w.write_bool(rs);
    }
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
    w.write_usize(f.slot_liveness_verified.len());
    for &v in &f.slot_liveness_verified {
        w.write_bool(v);
    }
    w.write_usize(f.slot_conflict_bits.len());
    for row in &f.slot_conflict_bits {
        w.write_usize(row.len());
        for &word in row {
            w.write_u64(word);
        }
    }
}

fn decode_function(
    r: &mut BinReader<'_>,
    shared_base: Option<&Arc<RecordedTypes>>,
    crate_data: &HashMap<String, DataObject>,
) -> Result<Function, String> {
    let symbol = r.read_str()?;
    let calling_conv = decode_calling_conv(r)?;
    let abi = decode_function_abi(r)?;
    let return_ty = decode_ty_id(r)?;

    let n_pv = r.read_usize()?;
    let mut param_values = Vec::with_capacity(n_pv);
    for _ in 0..n_pv {
        param_values.push(ValueId(r.read_u32()?));
    }
    let n_pt = r.read_usize()?;
    let mut param_tys = Vec::with_capacity(n_pt);
    for _ in 0..n_pt {
        param_tys.push(decode_ty_id(r)?);
    }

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
        let op_raw = r.read_u8()?;
        let op = Opcode::from_u8(op_raw)
            .ok_or_else(|| format!("kfrc-ir codec: bad Opcode {op_raw}"))?;
        let flags = r.read_u8()?;
        let uses = r.read_u8()?;
        let alias = AliasDomain(r.read_u8()?);
        let aux = r.read_u32()?;
        let a = r.read_u32()?;
        let b = r.read_u32()?;
        let ty = decode_ty_id(r)?;
        let fact = decode_value_fact(r)?;
        inst_table.push(
            InstRec {
                op,
                flags,
                uses,
                alias,
                aux,
                a,
                b,
            },
            ty,
            fact,
        );
    }

    let n_extra = r.read_usize()?;
    let mut extra = Vec::with_capacity(n_extra);
    for _ in 0..n_extra {
        extra.push(r.read_u32()?);
    }
    let n_ea = r.read_usize()?;
    let mut edge_args = Vec::with_capacity(n_ea);
    for _ in 0..n_ea {
        edge_args.push(ValueId(r.read_u32()?));
    }

    let n_blocks = r.read_usize()?;
    let mut blocks = Vec::with_capacity(n_blocks);
    for _ in 0..n_blocks {
        let np = r.read_usize()?;
        let mut params = Vec::with_capacity(np);
        for _ in 0..np {
            params.push(ValueId(r.read_u32()?));
        }
        let ni = r.read_usize()?;
        let mut insts = Vec::with_capacity(ni);
        for _ in 0..ni {
            insts.push(ValueId(r.read_u32()?));
        }
        let term = decode_terminator(r)?;
        let loop_depth = r.read_u16()?;
        let bflags = r.read_u8()?;
        let escape_in = decode_escape_state(r)?;
        let escape_out = decode_escape_state(r)?;
        let required_features = r.read_u64()?;
        blocks.push(BlockData {
            params,
            insts,
            term,
            loop_depth,
            is_cold: (bflags & 1) != 0,
            returns_err: (bflags & 2) != 0,
            cold_path_hint: (bflags & 4) != 0,
            escape_in,
            escape_out,
            required_features,
            is_feature_guard: (bflags & 8) != 0,
        });
    }

    let n_consts = r.read_usize()?;
    let mut consts = Vec::with_capacity(n_consts);
    for _ in 0..n_consts {
        let c = match r.read_u8()? {
            0 => ConstData::Scalar(r.read_u128()?),
            1 => ConstData::VecZero,
            2 => ConstData::ZeroSized,
            3 => ConstData::SymbolAddress {
                symbol: SymbolId(r.read_u32()?),
                addend: r.read_i64()?,
            },
            t => return Err(format!("kfrc-ir codec: bad ConstData {t}")),
        };
        consts.push(c);
    }

    let n_slots = r.read_usize()?;
    let mut slots = Vec::with_capacity(n_slots);
    for _ in 0..n_slots {
        slots.push(StackSlotDecl {
            ty: decode_ty_id(r)?,
            size: r.read_u32()?,
            align: r.read_u32()?,
            alias: AliasDomain(r.read_u8()?),
            is_indirect_ret: r.read_bool()?,
        });
    }

    let n_callees = r.read_usize()?;
    let mut callees = Vec::with_capacity(n_callees);
    for _ in 0..n_callees {
        let csym = r.read_str()?;
        let cabi = decode_function_abi(r)?;
        let ccc = decode_calling_conv(r)?;
        let atomic_kind = match r.read_u8()? {
            0 => None,
            1 => Some(AtomicCallKind::Fence),
            2 => Some(AtomicCallKind::Load {
                bytes: r.read_u8()?,
                signed: r.read_bool()?,
            }),
            3 => Some(AtomicCallKind::Store {
                bytes: r.read_u8()?,
                seq_cst: r.read_bool()?,
            }),
            t => return Err(format!("kfrc-ir codec: bad AtomicCallKind {t}")),
        };
        callees.push(CalleeDecl {
            symbol: csym,
            abi: cabi,
            calling_conv: ccc,
            atomic_kind,
        });
    }

    let n_iabis = r.read_usize()?;
    let mut indirect_abis = Vec::with_capacity(n_iabis);
    for _ in 0..n_iabis {
        indirect_abis.push(decode_function_abi(r)?);
    }

    let n_intrs = r.read_usize()?;
    let mut intrinsics = Vec::with_capacity(n_intrs);
    for _ in 0..n_intrs {
        intrinsics.push(decode_integer_intrinsic(r)?);
    }

    let n_syms = r.read_usize()?;
    let mut symbols = Vec::with_capacity(n_syms);
    for _ in 0..n_syms {
        symbols.push(r.read_str()?);
    }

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

    let n_asms = r.read_usize()?;
    let mut inline_asms = Vec::with_capacity(n_asms);
    for _ in 0..n_asms {
        let nt = r.read_usize()?;
        let mut template = Vec::with_capacity(nt);
        for _ in 0..nt {
            template.push(decode_asm_template_piece(r)?);
        }
        let no = r.read_usize()?;
        let mut operands = Vec::with_capacity(no);
        for _ in 0..no {
            operands.push(decode_ir_asm_operand(r)?);
        }
        let options = decode_asm_options(r)?;
        inline_asms.push(InlineAsmDecl {
            template,
            operands,
            options,
        });
    }

    let n_ha = r.read_usize()?;
    let mut heap_allocs = Vec::with_capacity(n_ha);
    for _ in 0..n_ha {
        heap_allocs.push(decode_heap_alloc_decl(r)?);
    }

    let owned_move_params = r.read_u64()?;
    let frozen_ref_params = r.read_u64()?;
    let local_alias_domains = r.read_bytes()?;

    let n_sl = r.read_usize()?;
    let mut semantic_loops = Vec::with_capacity(n_sl);
    for _ in 0..n_sl {
        semantic_loops.push(decode_semantic_loop_hint(r)?);
    }

    let container_elem_info = match r.read_u8()? {
        0 => None,
        1 => Some((decode_ty_id(r)?, r.read_bool()?)),
        t => return Err(format!("kfrc-ir codec: bad container_elem_info tag {t}")),
    };

    let fflags = r.read_u8()?;
    let compile_tier = match r.read_u8()? {
        0 => CompileTier::Tier0Cold,
        1 => CompileTier::Tier1Warm,
        2 => CompileTier::Tier2Hot,
        t => return Err(format!("kfrc-ir codec: bad CompileTier {t}")),
    };

    let n_da = r.read_usize()?;
    let mut deref_args = Vec::with_capacity(n_da);
    for _ in 0..n_da {
        deref_args.push(r.read_u32()?);
    }
    let protected_unique_mask = r.read_u64()?;
    let protected_frozen_mask = r.read_u64()?;
    let target_features = decode_target_features(r)?;

    let n_rs = r.read_usize()?;
    let mut retired_slots = Vec::with_capacity(n_rs);
    for _ in 0..n_rs {
        retired_slots.push(r.read_bool()?);
    }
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
    let n_lv = r.read_usize()?;
    let mut slot_liveness_verified = Vec::with_capacity(n_lv);
    for _ in 0..n_lv {
        slot_liveness_verified.push(r.read_bool()?);
    }
    let n_cb = r.read_usize()?;
    let mut slot_conflict_bits = Vec::with_capacity(n_cb);
    for _ in 0..n_cb {
        let len = r.read_usize()?;
        let mut row = Vec::with_capacity(len);
        for _ in 0..len {
            row.push(r.read_u64()?);
        }
        slot_conflict_bits.push(row);
    }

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

fn encode_ir_asm_operand(w: &mut BinWriter, op: &IrAsmOperand) {
    match op {
        IrAsmOperand::In {
            reg,
            extra_idx,
            bytes,
            is_float,
            is_slot,
        } => {
            w.write_u8(0);
            encode_asm_reg_spec(w, *reg);
            w.write_u16(*extra_idx);
            w.write_u8(*bytes);
            w.write_bool(*is_float);
            w.write_bool(*is_slot);
        }
        IrAsmOperand::Out {
            reg,
            late,
            extra_idx,
            bytes,
            is_float,
        } => {
            w.write_u8(1);
            encode_asm_reg_spec(w, *reg);
            w.write_bool(*late);
            match extra_idx {
                None => w.write_u8(0),
                Some(idx) => {
                    w.write_u8(1);
                    w.write_u16(*idx);
                }
            }
            w.write_u8(*bytes);
            w.write_bool(*is_float);
        }
        IrAsmOperand::InOut {
            reg,
            late,
            in_extra_idx,
            in_bytes,
            in_is_float,
            in_is_slot,
            out_extra_idx,
            out_bytes,
            out_is_float,
        } => {
            w.write_u8(2);
            encode_asm_reg_spec(w, *reg);
            w.write_bool(*late);
            w.write_u16(*in_extra_idx);
            w.write_u8(*in_bytes);
            w.write_bool(*in_is_float);
            w.write_bool(*in_is_slot);
            match out_extra_idx {
                None => w.write_u8(0),
                Some(idx) => {
                    w.write_u8(1);
                    w.write_u16(*idx);
                }
            }
            w.write_u8(*out_bytes);
            w.write_bool(*out_is_float);
        }
        IrAsmOperand::Const(s) => {
            w.write_u8(3);
            w.write_str(s);
        }
        IrAsmOperand::SymFn(s) => {
            w.write_u8(4);
            w.write_str(s);
        }
        IrAsmOperand::SymStatic(s) => {
            w.write_u8(5);
            w.write_str(s);
        }
    }
}

fn decode_ir_asm_operand(r: &mut BinReader<'_>) -> Result<IrAsmOperand, String> {
    match r.read_u8()? {
        0 => Ok(IrAsmOperand::In {
            reg: decode_asm_reg_spec(r)?,
            extra_idx: r.read_u16()?,
            bytes: r.read_u8()?,
            is_float: r.read_bool()?,
            is_slot: r.read_bool()?,
        }),
        1 => {
            let reg = decode_asm_reg_spec(r)?;
            let late = r.read_bool()?;
            let extra_idx = match r.read_u8()? {
                0 => None,
                1 => Some(r.read_u16()?),
                t => return Err(format!("kfrc-ir codec: bad Out extra_idx tag {t}")),
            };
            Ok(IrAsmOperand::Out {
                reg,
                late,
                extra_idx,
                bytes: r.read_u8()?,
                is_float: r.read_bool()?,
            })
        }
        2 => {
            let reg = decode_asm_reg_spec(r)?;
            let late = r.read_bool()?;
            let in_extra_idx = r.read_u16()?;
            let in_bytes = r.read_u8()?;
            let in_is_float = r.read_bool()?;
            let in_is_slot = r.read_bool()?;
            let out_extra_idx = match r.read_u8()? {
                0 => None,
                1 => Some(r.read_u16()?),
                t => return Err(format!("kfrc-ir codec: bad InOut extra_idx tag {t}")),
            };
            Ok(IrAsmOperand::InOut {
                reg,
                late,
                in_extra_idx,
                in_bytes,
                in_is_float,
                in_is_slot,
                out_extra_idx,
                out_bytes: r.read_u8()?,
                out_is_float: r.read_bool()?,
            })
        }
        3 => Ok(IrAsmOperand::Const(r.read_str()?)),
        4 => Ok(IrAsmOperand::SymFn(r.read_str()?)),
        5 => Ok(IrAsmOperand::SymStatic(r.read_str()?)),
        t => Err(format!("kfrc-ir codec: bad IrAsmOperand {t}")),
    }
}
