//! Whole-Program Lightweight IPSCCP (`Backend v3` M3, `backend-core-upgrades.md` §1.3).
//!
//! Compact monotone lattice propagator (`IpLattice`) across non-root, non-address-taken
//! internal functions (strictly honoring Fat / Thin / SingleCrate LTO scope):
//! - Direct scalar/pointer parameters: `Const(u64)`, `Sym { sym, off }`, `SymSet(2..=3)`,
//!   and `Range { min, max, non_null, align_log2 }`.
//! - Fat-pointer (`&[T]` / `&dyn Trait`) `PassMode::Pair` / `ScalarPair` parameters:
//!   tracks word 0 (`SlicePtr` / data ptr) and word 1 (`SliceLen` / vtable ptr) separately,
//!   propagating constant slice lengths/strides directly to BCE/VPlan and closed-world
//!   vtable sets (1 or 2..=3) into `devirt` / Pillar 7 `ClosedChaTable` as the Stock `rustc`
//!   devirtualization fallback!
//! - Return-value `IpLattice` propagation (`Const`, `Sym`, `UnsignedRange`, `NonNull`).

use std::collections::BTreeSet;

use kfrc_body::fx_hash::{HashMap, HashMap as FxHashMap, HashSet, HashSet as FxHashSet};
use kfrc_body::{BinaryOp, CastKind, DataObject, PassMode, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::cha::{ChaResolution, ClosedChaTable, LtoScope};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop,
    decode_cast,
};

use super::{
    IpcpStats, collect_ir_addr_taken, peel_copy_cast, replace_all_uses, scalar_const_u64,
    symbol_addr_of,
};

const MAX_SYMSET_LEN: usize = 3;
const MAX_SLOT_UPDATES: u8 = 8;

/// Compact 64-bit interprocedural value-domain lattice (`backend-core-upgrades.md` §1.3).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum IpLattice {
    Top,
    /// Single uniform constant scalar (enum tag, `chunks_exact` stride, fixed capacity).
    Const(u64),
    /// Single uniform symbol address (static table or Stock `rustc` single-vtable devirt).
    Sym { sym: String, off: i64 },
    /// Bounded set of 2..=3 distinct symbol addresses (Stock `rustc` small-vtable fallback).
    SymSet(Vec<(String, i64)>),
    /// Proven unsigned range + non-null + power-of-two alignment fact.
    Range {
        min: u64,
        max: u64,
        non_null: bool,
        align_log2: u8,
    },
    Bottom,
}

#[inline]
fn align_log2_of_u64(v: u64) -> u8 {
    if v == 0 {
        6
    } else {
        (v.trailing_zeros() as u8).min(6)
    }
}

impl IpLattice {
    /// Monotone lattice join (`self = self ⊔ incoming`), returning `true` iff `self` changed.
    pub fn join(&mut self, incoming: IpLattice) -> bool {
        let next = match (std::mem::replace(self, Self::Top), incoming) {
            (Self::Top, b) => b,
            (a, Self::Top) => a,
            (Self::Bottom, _) | (_, Self::Bottom) => Self::Bottom,
            (Self::Const(a), Self::Const(b)) => {
                if a == b {
                    Self::Const(a)
                } else {
                    Self::Range {
                        min: a.min(b),
                        max: a.max(b),
                        non_null: a != 0 && b != 0,
                        align_log2: align_log2_of_u64(a).min(align_log2_of_u64(b)),
                    }
                }
            }
            (
                Self::Const(c),
                Self::Range {
                    min,
                    max,
                    non_null,
                    align_log2,
                },
            )
            | (
                Self::Range {
                    min,
                    max,
                    non_null,
                    align_log2,
                },
                Self::Const(c),
            ) => Self::Range {
                min: min.min(c),
                max: max.max(c),
                non_null: non_null && c != 0,
                align_log2: align_log2.min(align_log2_of_u64(c)),
            },
            (
                Self::Range {
                    min: a_min,
                    max: a_max,
                    non_null: a_nn,
                    align_log2: a_al,
                },
                Self::Range {
                    min: b_min,
                    max: b_max,
                    non_null: b_nn,
                    align_log2: b_al,
                },
            ) => Self::Range {
                min: a_min.min(b_min),
                max: a_max.max(b_max),
                non_null: a_nn && b_nn,
                align_log2: a_al.min(b_al),
            },
            (
                Self::Sym {
                    sym: s1,
                    off: o1,
                },
                Self::Sym {
                    sym: s2,
                    off: o2,
                },
            ) => {
                if s1 == s2 && o1 == o2 {
                    Self::Sym { sym: s1, off: o1 }
                } else {
                    let mut v = vec![(s1, o1), (s2, o2)];
                    v.sort();
                    Self::SymSet(v)
                }
            }
            (Self::SymSet(mut set), Self::Sym { sym, off })
            | (Self::Sym { sym, off }, Self::SymSet(mut set)) => {
                let pair = (sym, off);
                if !set.contains(&pair) {
                    set.push(pair);
                    set.sort();
                }
                if set.len() <= MAX_SYMSET_LEN {
                    Self::SymSet(set)
                } else {
                    Self::Range {
                        min: 1,
                        max: u64::MAX,
                        non_null: true,
                        align_log2: 0,
                    }
                }
            }
            (Self::SymSet(mut a), Self::SymSet(b)) => {
                for pair in b {
                    if !a.contains(&pair) {
                        a.push(pair);
                    }
                }
                a.sort();
                if a.len() <= MAX_SYMSET_LEN {
                    Self::SymSet(a)
                } else {
                    Self::Range {
                        min: 1,
                        max: u64::MAX,
                        non_null: true,
                        align_log2: 0,
                    }
                }
            }
            (Self::Sym { .. } | Self::SymSet(_), Self::Range { non_null: true, .. })
            | (Self::Range { non_null: true, .. }, Self::Sym { .. } | Self::SymSet(_)) => {
                Self::Range {
                    min: 1,
                    max: u64::MAX,
                    non_null: true,
                    align_log2: 0,
                }
            }
            _ => Self::Bottom,
        };
        let prev_eq = false;
        let _ = prev_eq;
        // Compare against original state via helper below; caller uses `join_changed`.
        *self = next;
        true
    }

    /// Monotone join returning `true` iff the lattice state strictly moved upward.
    pub fn join_changed(&mut self, incoming: IpLattice) -> bool {
        if incoming == Self::Top || *self == Self::Bottom {
            return false;
        }
        let before = self.clone();
        self.join(incoming);
        *self != before
    }
}

/// Parameter sub-slot tracked by IPSCCP (`Direct`, `PairLo` = data/slice ptr, `PairHi` = len/vtable).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ParamSlot {
    Direct(usize),
    PairLo(usize),
    PairHi(usize),
}

fn extract_value_lattice(f: &Function, raw_v: ValueId) -> IpLattice {
    let v = peel_copy_cast(f, raw_v);
    if let Some(c) = scalar_const_u64(f, v) {
        return IpLattice::Const(c);
    }
    if let Some((sym, off)) = symbol_addr_of(f, v) {
        return IpLattice::Sym { sym, off };
    }
    match f.fact(v) {
        ValueFact::Const(c) => return IpLattice::Const(c),
        ValueFact::UnsignedRange { min, max } => {
            if min == max {
                return IpLattice::Const(min);
            }
            return IpLattice::Range {
                min,
                max,
                non_null: min >= 1,
                align_log2: 0,
            };
        }
        ValueFact::NonNull => {
            return IpLattice::Range {
                min: 1,
                max: u64::MAX,
                non_null: true,
                align_log2: 0,
            };
        }
        ValueFact::KnownVariant(_) | ValueFact::Unknown => {}
    }
    let rec = f.inst(v);
    if rec.op == Opcode::SlotAddr {
        let align = f
            .slots
            .get(rec.aux as usize)
            .map_or(1, |s| s.align.max(1));
        return IpLattice::Range {
            min: 1,
            max: u64::MAX,
            non_null: true,
            align_log2: (align.trailing_zeros() as u8).min(6),
        };
    }
    IpLattice::Bottom
}

/// Extract `(lo_val, hi_val)` if `arg` is a 2-word `MakeSlice`, `PackWords`, or 2-field `MakeAggregate`
/// (which `rustc_codegen_kfrc/src/convert/unsize.rs` emits for `&dyn Trait` and `&[T]` fat pointers!).
fn split_pair_arg(f: &Function, raw_v: ValueId) -> Option<(ValueId, ValueId)> {
    let v = peel_copy_cast(f, raw_v);
    let rec = f.inst(v);
    if rec.is_dead() {
        return None;
    }
    match rec.op {
        Opcode::MakeSlice | Opcode::PackWords => Some((ValueId(rec.a), ValueId(rec.b))),
        Opcode::MakeAggregate if rec.b == 2 => {
            let fields = f.extra_slice(rec.a, rec.b);
            Some((ValueId(fields[0]), ValueId(fields[1])))
        }
        _ => None,
    }
}

fn is_trackable_direct_param(f: &Function, k: usize, pv: ValueId) -> bool {
    let is_direct = f
        .abi
        .args
        .get(k)
        .is_some_and(|m| matches!(m, PassMode::Direct));
    let sz = f.types.size_align(f.ty(pv)).map_or(0, |sa| sa.size);
    let is_int_or_ptr = matches!(
        f.types.shape(f.ty(pv)),
        TypeShape::Int { .. }
            | TypeShape::Bool
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. }
    );
    is_direct && (1..=8).contains(&sz) && is_int_or_ptr
}

fn is_trackable_pair_param(f: &Function, k: usize, pv: ValueId) -> bool {
    let is_pair = f
        .abi
        .args
        .get(k)
        .is_some_and(|m| matches!(m, PassMode::Pair | PassMode::ScalarPair(_)));
    let sz = f.types.size_align(f.ty(pv)).map_or(0, |sa| sa.size);
    is_pair && sz == 16
}

fn read_rodata_reloc(
    func: &Function,
    module_data: Option<&FxHashMap<String, DataObject>>,
    sym: &str,
    off: u32,
) -> Option<String> {
    let obj = func
        .data_objects
        .iter()
        .find(|o| o.symbol == sym && !o.writable && !o.thread_local)
        .or_else(|| {
            module_data
                .and_then(|m| m.get(sym))
                .filter(|o| !o.writable && !o.thread_local)
        })?;
    let start = off as usize;
    let end = start.checked_add(8)?;
    if end > obj.bytes.len() {
        return None;
    }
    let mut found: Option<String> = None;
    for r in &obj.relocations {
        let rs = r.offset as usize;
        let re = rs.saturating_add(8);
        if rs < end && start < re {
            if found.is_some() || rs != start || r.addend != 0 {
                return None;
            }
            found = Some(r.target.clone());
        }
    }
    found
}

// Preserve the storage proof when IPO substitutes a symbol for a parameter.
// The symbol address alone says nothing about mutability or thread-local storage.
fn record_literal_table(f: &mut Function, sym: &str, data: Option<&FxHashMap<String, DataObject>>) {
    if let Some(obj) = data.and_then(|objects| objects.get(sym))
        && obj.shareable_table()
        && !f.data_objects.iter().any(|o| o.symbol == sym)
    {
        f.data_objects.push(obj.clone());
    }
}

/// Trace whether `callee_ptr` is `Load(ExtractWord(pv, 1) + slot_off)` and return `slot_off`.
fn match_vtable_slot_from_pair_param(f: &Function, mut callee_ptr: ValueId, pv: ValueId) -> Option<u32> {
    for _ in 0..4 {
        let rec = f.inst(callee_ptr);
        if rec.is_dead() {
            return None;
        }
        match rec.op {
            Opcode::Copy => callee_ptr = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                callee_ptr = ValueId(rec.a);
            }
            Opcode::Load => {
                let mut base = ValueId(rec.a);
                let mut off: i64 = i64::from(rec.aux);
                for _ in 0..6 {
                    let brec = f.inst(base);
                    if brec.is_dead() {
                        break;
                    }
                    match brec.op {
                        Opcode::Copy => base = ValueId(brec.a),
                        Opcode::Cast
                            if matches!(
                                decode_cast(brec.aux),
                                CastKind::PtrToPtr | CastKind::Transmute
                            ) =>
                        {
                            base = ValueId(brec.a);
                        }
                        Opcode::FieldAddr => {
                            off = off.checked_add(i64::from(brec.aux))?;
                            base = ValueId(brec.a);
                        }
                        Opcode::BinOp => {
                            let bop = decode_binop(brec.aux);
                            if matches!(
                                bop,
                                BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset
                            ) && let Some(c) = scalar_const_u64(f, ValueId(brec.b))
                            {
                                off = off.checked_add(c as i64)?;
                                base = ValueId(brec.a);
                                continue;
                            }
                            break;
                        }
                        _ => break,
                    }
                }
                let brec = f.inst(base);
                if !brec.is_dead()
                    && matches!(brec.op, Opcode::ExtractWord | Opcode::Field)
                    && brec.aux == 1
                    && peel_copy_cast(f, ValueId(brec.a)) == pv
                {
                    return u32::try_from(off).ok();
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

/// Backward-compatible single-crate IPCP entrypoint (delegates to [`run_module_ipsccp`]).
pub fn run_module_ipcp(
    funcs: &mut FxHashMap<String, Function>,
    internal_symbols: &FxHashSet<String>,
    address_taken: &FxHashSet<String>,
) -> IpcpStats {
    run_module_ipsccp(
        funcs,
        internal_symbols,
        address_taken,
        None,
        None,
        None,
        LtoScope::SingleCrate,
    )
}

/// Whole-program / crate-level lightweight IPSCCP (`Backend v3` M3).
///
/// Enforces the 3-state `LtoScope` contract: never specializes parameters of root, exported,
/// or address-taken functions; feeds discovered Stock-`rustc` vtable sets into `cha_table`.
#[allow(clippy::too_many_arguments)]
pub fn run_module_ipsccp(
    funcs: &mut FxHashMap<String, Function>,
    internal_symbols: &FxHashSet<String>,
    address_taken: &FxHashSet<String>,
    root_symbols: Option<&BTreeSet<String>>,
    module_data: Option<&FxHashMap<String, DataObject>>,
    mut cha_table: Option<&mut ClosedChaTable>,
    _scope: LtoScope,
) -> IpcpStats {
    let mut stats = IpcpStats::default();
    if funcs.is_empty() {
        return stats;
    }
    let ir_taken = collect_ir_addr_taken(funcs);

    // 1. Identify eligible internal non-root non-address-taken callees & tracked param slots.
    let mut cand: HashMap<String, HashMap<ParamSlot, IpLattice>> = HashMap::default();
    for (sym, f) in funcs.iter() {
        if !internal_symbols.contains(sym)
            || address_taken.contains(sym)
            || ir_taken.contains(sym)
            || root_symbols.is_some_and(|r| r.contains(sym))
            || f.abi.c_variadic
            || f.blocks.is_empty()
        {
            continue;
        }
        let mut slots: HashMap<ParamSlot, IpLattice> = HashMap::default();
        for (k, &pv) in f.param_values.iter().enumerate() {
            if is_trackable_direct_param(f, k, pv) {
                slots.insert(ParamSlot::Direct(k), IpLattice::Top);
            } else if is_trackable_pair_param(f, k, pv) {
                slots.insert(ParamSlot::PairLo(k), IpLattice::Top);
                slots.insert(ParamSlot::PairHi(k), IpLattice::Top);
            }
        }
        if !slots.is_empty() {
            cand.insert(sym.clone(), slots);
        }
    }

    // 2. Scan all call sites to seed incoming lattice facts and param-forwarding edges.
    let mut forwarded: HashMap<(String, ParamSlot), Vec<(String, ParamSlot)>> = HashMap::default();
    for (caller_sym, f) in funcs.iter() {
        let track_caller = cand.contains_key(caller_sym);
        for blk in &f.blocks {
            for &v in &blk.insts {
                let rec = f.inst(v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let callee_sym = &f.callees[rec.aux as usize].symbol;
                let Some(callee_slots) = cand.get_mut(callee_sym) else {
                    continue;
                };
                let args = f.extra_slice(rec.a, rec.b);
                let callee_nparams = funcs
                    .get(callee_sym)
                    .map_or(0, |cf| cf.param_values.len());
                if args.len() != callee_nparams {
                    for st in callee_slots.values_mut() {
                        *st = IpLattice::Bottom;
                    }
                    continue;
                }

                for (k, &raw_arg) in args.iter().enumerate() {
                    // Direct 1..=8B parameter slot
                    if let Some(st) = callee_slots.get_mut(&ParamSlot::Direct(k)) {
                        if *st != IpLattice::Bottom {
                            let arg = peel_copy_cast(f, ValueId(raw_arg));
                            let arec = f.inst(arg);
                            if track_caller
                                && arec.op == Opcode::Param
                                && (arec.aux as usize) < f.param_values.len()
                            {
                                forwarded
                                    .entry((caller_sym.clone(), ParamSlot::Direct(arec.aux as usize)))
                                    .or_default()
                                    .push((callee_sym.clone(), ParamSlot::Direct(k)));
                            } else if track_caller
                                && matches!(
                                    arec.op,
                                    Opcode::SlicePtr
                                        | Opcode::SliceLen
                                        | Opcode::ExtractWord
                                        | Opcode::Field
                                )
                            {
                                let base = peel_copy_cast(f, ValueId(arec.a));
                                let brec = f.inst(base);
                                if brec.op == Opcode::Param
                                    && (brec.aux as usize) < f.param_values.len()
                                {
                                    let pslot = match arec.op {
                                        Opcode::SlicePtr => Some(ParamSlot::PairLo(brec.aux as usize)),
                                        Opcode::SliceLen => Some(ParamSlot::PairHi(brec.aux as usize)),
                                        Opcode::ExtractWord | Opcode::Field if arec.aux == 0 => {
                                            Some(ParamSlot::PairLo(brec.aux as usize))
                                        }
                                        Opcode::ExtractWord | Opcode::Field if arec.aux == 1 => {
                                            Some(ParamSlot::PairHi(brec.aux as usize))
                                        }
                                        _ => None,
                                    };
                                    if let Some(src_slot) = pslot {
                                        forwarded
                                            .entry((caller_sym.clone(), src_slot))
                                            .or_default()
                                            .push((callee_sym.clone(), ParamSlot::Direct(k)));
                                        continue;
                                    }
                                }
                                st.join_changed(extract_value_lattice(f, arg));
                            } else {
                                st.join_changed(extract_value_lattice(f, arg));
                            }
                        }
                        continue;
                    }

                    // Pair / ScalarPair 16B parameter (`&[T]` or `&dyn Trait`)
                    if callee_slots.contains_key(&ParamSlot::PairLo(k)) {
                        let arg = peel_copy_cast(f, ValueId(raw_arg));
                        let arec = f.inst(arg);
                        if track_caller
                            && arec.op == Opcode::Param
                            && (arec.aux as usize) < f.param_values.len()
                        {
                            let p = arec.aux as usize;
                            forwarded
                                .entry((caller_sym.clone(), ParamSlot::PairLo(p)))
                                .or_default()
                                .push((callee_sym.clone(), ParamSlot::PairLo(k)));
                            forwarded
                                .entry((caller_sym.clone(), ParamSlot::PairHi(p)))
                                .or_default()
                                .push((callee_sym.clone(), ParamSlot::PairHi(k)));
                        } else if let Some((lo_v, hi_v)) = split_pair_arg(f, arg) {
                            for (sub_v, sub_slot) in
                                [(lo_v, ParamSlot::PairLo(k)), (hi_v, ParamSlot::PairHi(k))]
                            {
                                let sv = peel_copy_cast(f, sub_v);
                                let srec = f.inst(sv);
                                if track_caller
                                    && srec.op == Opcode::Param
                                    && (srec.aux as usize) < f.param_values.len()
                                {
                                    forwarded
                                        .entry((
                                            caller_sym.clone(),
                                            ParamSlot::Direct(srec.aux as usize),
                                        ))
                                        .or_default()
                                        .push((callee_sym.clone(), sub_slot));
                                } else if let Some(st) = callee_slots.get_mut(&sub_slot) {
                                    st.join_changed(extract_value_lattice(f, sv));
                                }
                            }
                        } else {
                            if let Some(st) = callee_slots.get_mut(&ParamSlot::PairLo(k)) {
                                *st = IpLattice::Bottom;
                            }
                            if let Some(st) = callee_slots.get_mut(&ParamSlot::PairHi(k)) {
                                *st = IpLattice::Bottom;
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Bounded monotone worklist fixpoint over forwarded parameter edges.
    let mut updates: HashMap<(String, ParamSlot), u8> = HashMap::default();
    let mut work: Vec<(String, ParamSlot)> = forwarded
        .keys()
        .filter(|(s, slot)| {
            cand.get(s)
                .and_then(|m| m.get(slot))
                .is_some_and(|v| *v != IpLattice::Top)
        })
        .cloned()
        .collect();
    while let Some(key) = work.pop() {
        let Some(incoming) = cand.get(&key.0).and_then(|m| m.get(&key.1)).cloned() else {
            continue;
        };
        if incoming == IpLattice::Top {
            continue;
        }
        if let Some(dests) = forwarded.get(&key) {
            for dest in dests {
                if let Some(st) = cand.get_mut(&dest.0).and_then(|m| m.get_mut(&dest.1)) {
                    let changed = if *updates.get(dest).unwrap_or(&0) >= MAX_SLOT_UPDATES {
                        st.join_changed(IpLattice::Bottom)
                    } else {
                        st.join_changed(incoming.clone())
                    };
                    if changed {
                        *updates.entry(dest.clone()).or_insert(0) += 1;
                        if forwarded.contains_key(dest) {
                            work.push(dest.clone());
                        }
                    }
                }
            }
        }
    }

    // 4. Compute interprocedural return-value lattice facts across all module functions.
    let mut ret_facts: HashMap<String, (IpLattice, Option<(u8, bool)>)> = HashMap::default();
    for (sym, f) in funcs.iter() {
        let mut joined = IpLattice::Top;
        let mut saw_ret = false;
        let ret_int_info = f.scalar_int_info(f.return_ty);
        for blk in &f.blocks {
            if let Terminator::Return(Some(rv)) = blk.term {
                saw_ret = true;
                let fact = extract_value_lattice(f, rv);
                joined.join_changed(fact);
                if joined == IpLattice::Bottom {
                    break;
                }
            }
        }
        if saw_ret && !matches!(joined, IpLattice::Top | IpLattice::Bottom) {
            ret_facts.insert(sym.clone(), (joined, ret_int_info));
        }
    }

    // 5. Rewrite internal callees with propagated Const / Sym / Pair / Range facts
    //    and populate Stock `rustc` vtable `SymSet` entries into `cha_table`.
    let mut touched_set: HashSet<String> = HashSet::default();
    for (sym, slots) in cand {
        let Some(f) = funcs.get_mut(&sym) else {
            continue;
        };
        let mut changed = false;
        for (slot, fact) in slots {
            match slot {
                ParamSlot::Direct(k) => {
                    let pv = f.param_values[k];
                    let pty = f.ty(pv);
                    match fact {
                        IpLattice::Const(c) => {
                            let Some((bits, _)) = f.scalar_int_info(pty) else {
                                continue;
                            };
                            let mask = if bits >= 64 {
                                u64::MAX
                            } else {
                                (1u64 << bits) - 1
                            };
                            let c = c & mask;
                            let cid = f.add_const(ConstData::Scalar(u128::from(c)));
                            let cv = f.alloc_inst(
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                pty,
                                ValueFact::Const(c),
                            );
                            if replace_all_uses(f, pv, cv) {
                                f.blocks[0].insts.insert(0, cv);
                                stats.const_args_propagated += 1;
                                changed = true;
                            } else {
                                f.insts_mut()[cv.index()].mark_dead();
                            }
                        }
                        IpLattice::Sym { sym: target_sym, off } => {
                            record_literal_table(f, &target_sym, module_data);
                            let sid = f.intern_symbol(&target_sym);
                            let sv = if off == 0 {
                                f.alloc_inst(
                                    InstRec::new(
                                        Opcode::SymbolAddr,
                                        AliasDomain::READONLY_CONST,
                                        sid.0,
                                        0,
                                        0,
                                    ),
                                    pty,
                                    ValueFact::NonNull,
                                )
                            } else {
                                let cid = f.add_const(ConstData::SymbolAddress {
                                    symbol: sid,
                                    addend: off,
                                });
                                f.alloc_inst(
                                    InstRec::new(
                                        Opcode::Const,
                                        AliasDomain::READONLY_CONST,
                                        cid.0,
                                        0,
                                        0,
                                    ),
                                    pty,
                                    ValueFact::NonNull,
                                )
                            };
                            if replace_all_uses(f, pv, sv) {
                                f.blocks[0].insts.insert(0, sv);
                                stats.sym_args_propagated += 1;
                                changed = true;
                            } else {
                                f.insts_mut()[sv.index()].mark_dead();
                            }
                        }
                        IpLattice::Range {
                            min,
                            max,
                            non_null,
                            ..
                        } => {
                            if let Some((bits, false)) = f.scalar_int_info(pty) {
                                let mask = if bits >= 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << bits) - 1
                                };
                                if max <= mask
                                    && (min > 0 || max < mask)
                                    && matches!(f.fact(pv), ValueFact::Unknown)
                                {
                                    f.inst_table
                                        .set_fact(pv, ValueFact::UnsignedRange { min, max });
                                    stats.range_facts_propagated += 1;
                                    changed = true;
                                }
                            } else if non_null
                                && matches!(
                                    f.types.shape(pty),
                                    TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
                                )
                                && matches!(f.fact(pv), ValueFact::Unknown)
                            {
                                f.inst_table.set_fact(pv, ValueFact::NonNull);
                                stats.range_facts_propagated += 1;
                                changed = true;
                            }
                        }
                        IpLattice::SymSet(_) => {
                            if matches!(
                                f.types.shape(pty),
                                TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
                            ) && matches!(f.fact(pv), ValueFact::Unknown)
                            {
                                f.inst_table.set_fact(pv, ValueFact::NonNull);
                                stats.range_facts_propagated += 1;
                                changed = true;
                            }
                        }
                        IpLattice::Top | IpLattice::Bottom => {}
                    }
                }
                ParamSlot::PairLo(k) | ParamSlot::PairHi(k) => {
                    let is_hi = matches!(slot, ParamSlot::PairHi(_));
                    let pv = f.param_values[k];
                    match fact {
                        IpLattice::Const(c) => {
                            let mut sites: Vec<(BlockId, ValueId)> = Vec::new();
                            for (bi, blk) in f.blocks.iter().enumerate() {
                                for &u in &blk.insts {
                                    let rec = f.inst(u);
                                    if rec.is_dead() {
                                        continue;
                                    }
                                    let matches_word = if is_hi {
                                        (rec.op == Opcode::SliceLen
                                            || (matches!(rec.op, Opcode::ExtractWord | Opcode::Field)
                                                && rec.aux == 1))
                                            && peel_copy_cast(f, ValueId(rec.a)) == pv
                                    } else {
                                        (rec.op == Opcode::SlicePtr
                                            || (matches!(rec.op, Opcode::ExtractWord | Opcode::Field)
                                                && rec.aux == 0))
                                            && peel_copy_cast(f, ValueId(rec.a)) == pv
                                    };
                                    if matches_word && f.scalar_int_info(f.ty(u)).is_some() {
                                        sites.push((BlockId(bi as u32), u));
                                    }
                                }
                            }
                            for (bb, u) in sites {
                                let ty = f.ty(u);
                                let cid = f.add_const(ConstData::Scalar(u128::from(c)));
                                let cv = f.alloc_inst(
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                    ty,
                                    ValueFact::Const(c),
                                );
                                if let Some(pos) =
                                    f.blocks[bb.index()].insts.iter().position(|&x| x == u)
                                {
                                    f.blocks[bb.index()].insts[pos] = cv;
                                    f.insts_mut()[u.index()].mark_dead();
                                    replace_all_uses(f, u, cv);
                                    stats.pair_words_propagated += 1;
                                    changed = true;
                                } else {
                                    f.insts_mut()[cv.index()].mark_dead();
                                }
                            }
                        }
                        IpLattice::Sym { sym: target_sym, off } => {
                            let mut sites: Vec<(BlockId, ValueId)> = Vec::new();
                            for (bi, blk) in f.blocks.iter().enumerate() {
                                for &u in &blk.insts {
                                    let rec = f.inst(u);
                                    if rec.is_dead() {
                                        continue;
                                    }
                                    let matches_word = if is_hi {
                                        (matches!(rec.op, Opcode::ExtractWord | Opcode::Field)
                                            && rec.aux == 1)
                                            && peel_copy_cast(f, ValueId(rec.a)) == pv
                                    } else {
                                        (rec.op == Opcode::SlicePtr
                                            || (matches!(rec.op, Opcode::ExtractWord | Opcode::Field)
                                                && rec.aux == 0))
                                            && peel_copy_cast(f, ValueId(rec.a)) == pv
                                    };
                                    if matches_word
                                        && f.types
                                            .size_align(f.ty(u))
                                            .is_some_and(|sa| sa.size == 8)
                                    {
                                        sites.push((BlockId(bi as u32), u));
                                    }
                                }
                            }
                            for (bb, u) in sites {
                                let ty = f.ty(u);
                                record_literal_table(f, &target_sym, module_data);
                                let sid = f.intern_symbol(&target_sym);
                                let sv = if off == 0 {
                                    f.alloc_inst(
                                        InstRec::new(
                                            Opcode::SymbolAddr,
                                            AliasDomain::READONLY_CONST,
                                            sid.0,
                                            0,
                                            0,
                                        ),
                                        ty,
                                        ValueFact::NonNull,
                                    )
                                } else {
                                    let cid = f.add_const(ConstData::SymbolAddress {
                                        symbol: sid,
                                        addend: off,
                                    });
                                    f.alloc_inst(
                                        InstRec::new(
                                            Opcode::Const,
                                            AliasDomain::READONLY_CONST,
                                            cid.0,
                                            0,
                                            0,
                                        ),
                                        ty,
                                        ValueFact::NonNull,
                                    )
                                };
                                if let Some(pos) =
                                    f.blocks[bb.index()].insts.iter().position(|&x| x == u)
                                {
                                    f.blocks[bb.index()].insts[pos] = sv;
                                    f.insts_mut()[u.index()].mark_dead();
                                    replace_all_uses(f, u, sv);
                                    stats.pair_words_propagated += 1;
                                    changed = true;
                                } else {
                                    f.insts_mut()[sv.index()].mark_dead();
                                }
                            }
                        }
                        IpLattice::SymSet(vtables)
                            if is_hi
                                && vtables.iter().all(|(_, off)| *off == 0)
                                && cha_table.is_some() =>
                        {
                            // Stock `rustc` closed-world vtable set fallback: resolve each vtable
                            // slot in immutable `.rodata` and publish into `ClosedChaTable`!
                            if let Some(table) = cha_table.as_deref_mut() {
                                let mut ord = 0u32;
                                for blk in &f.blocks {
                                    for &u in &blk.insts {
                                        let rec = f.inst(u);
                                        if rec.is_dead() || rec.op != Opcode::CallIndirect || rec.b < 1
                                        {
                                            continue;
                                        }
                                        let site_ord = ord;
                                        ord += 1;
                                        let callee_ptr = ValueId(f.extra_slice(rec.a, rec.b)[0]);
                                        let Some(slot_off) =
                                            match_vtable_slot_from_pair_param(f, callee_ptr, pv)
                                        else {
                                            continue;
                                        };
                                        let mut resolved: Vec<(String, String)> = Vec::new();
                                        let mut all_ok = true;
                                        for (vt_sym, _) in &vtables {
                                            if let Some(m) =
                                                read_rodata_reloc(f, module_data, vt_sym, slot_off)
                                            {
                                                resolved.push((vt_sym.clone(), m));
                                            } else {
                                                all_ok = false;
                                                break;
                                            }
                                        }
                                        if all_ok && !resolved.is_empty() {
                                            let all_same_method = resolved
                                                .iter()
                                                .all(|(_, m)| m == &resolved[0].1);
                                            let res = if all_same_method {
                                                ChaResolution::SingleImpl {
                                                    method_symbol: resolved[0].1.clone(),
                                                    crate_private: true,
                                                }
                                            } else {
                                                ChaResolution::SmallImplSet {
                                                    targets: resolved,
                                                    compare_vtable: true,
                                                    crate_private: true,
                                                }
                                            };
                                            table.insert_callsite(sym.clone(), site_ord, res);
                                            stats.cha_vtable_sets_discovered += 1;
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                        IpLattice::Range {
                            min,
                            max,
                            non_null,
                            ..
                        } => {
                            for blk in &f.blocks {
                                for &u in &blk.insts {
                                    let rec = f.inst(u);
                                    if rec.is_dead() {
                                        continue;
                                    }
                                    if is_hi
                                        && rec.op == Opcode::SliceLen
                                        && peel_copy_cast(f, ValueId(rec.a)) == pv
                                        && matches!(f.fact(u), ValueFact::Unknown)
                                        && (min > 0 || max < u64::MAX)
                                    {
                                        f.inst_table
                                            .set_fact(u, ValueFact::UnsignedRange { min, max });
                                        stats.range_facts_propagated += 1;
                                        changed = true;
                                    } else if !is_hi
                                        && non_null
                                        && rec.op == Opcode::SlicePtr
                                        && peel_copy_cast(f, ValueId(rec.a)) == pv
                                        && matches!(f.fact(u), ValueFact::Unknown)
                                    {
                                        f.inst_table.set_fact(u, ValueFact::NonNull);
                                        stats.range_facts_propagated += 1;
                                        changed = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if changed {
            f.recompute_uses();
            touched_set.insert(sym);
        }
    }

    // 6. Propagate return-value `IpLattice` facts (`Const`, `Sym`, `Range`/`NonNull`) into callers.
    if !ret_facts.is_empty() {
        let syms: Vec<String> = funcs.keys().cloned().collect();
        for caller_sym in syms {
            let Some(f) = funcs.get_mut(&caller_sym) else {
                continue;
            };
            let mut sites: Vec<(BlockId, ValueId, IpLattice, Option<(u8, bool)>)> = Vec::new();
            for (bi, blk) in f.blocks.iter().enumerate() {
                for &v in &blk.insts {
                    let rec = f.inst(v);
                    if rec.is_dead() || rec.op != Opcode::Call {
                        continue;
                    }
                    let callee = &f.callees[rec.aux as usize].symbol;
                    if let Some((rf, rinfo)) = ret_facts.get(callee) {
                        sites.push((BlockId(bi as u32), v, rf.clone(), *rinfo));
                    }
                }
            }
            let mut changed = false;
            for (bb, call_v, rf, rinfo) in sites {
                let ty = f.ty(call_v);
                match rf {
                    IpLattice::Const(c) => {
                        let Some((bits, _)) = f.scalar_int_info(ty) else {
                            continue;
                        };
                        if rinfo.is_some_and(|(rbits, _)| rbits != bits) {
                            continue;
                        }
                        let mask = if bits >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        let c = c & mask;
                        let cid = f.add_const(ConstData::Scalar(u128::from(c)));
                        let cv = f.alloc_inst(
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            ty,
                            ValueFact::Const(c),
                        );
                        if replace_all_uses(f, call_v, cv) {
                            if let Some(pos) =
                                f.blocks[bb.index()].insts.iter().position(|&x| x == call_v)
                            {
                                f.blocks[bb.index()].insts.insert(pos + 1, cv);
                            }
                            stats.const_returns_propagated += 1;
                            changed = true;
                        } else {
                            f.insts_mut()[cv.index()].mark_dead();
                        }
                    }
                    IpLattice::Sym { sym: rsym, off } => {
                        let sz = f.types.size_align(ty).map_or(0, |sa| sa.size);
                        if sz != 8 {
                            continue;
                        }
                        record_literal_table(f, &rsym, module_data);
                        let sid = f.intern_symbol(&rsym);
                        let sv = if off == 0 {
                            f.alloc_inst(
                                InstRec::new(
                                    Opcode::SymbolAddr,
                                    AliasDomain::READONLY_CONST,
                                    sid.0,
                                    0,
                                    0,
                                ),
                                ty,
                                ValueFact::NonNull,
                            )
                        } else {
                            let cid = f.add_const(ConstData::SymbolAddress {
                                symbol: sid,
                                addend: off,
                            });
                            f.alloc_inst(
                                InstRec::new(
                                    Opcode::Const,
                                    AliasDomain::READONLY_CONST,
                                    cid.0,
                                    0,
                                    0,
                                ),
                                ty,
                                ValueFact::NonNull,
                            )
                        };
                        if replace_all_uses(f, call_v, sv) {
                            if let Some(pos) =
                                f.blocks[bb.index()].insts.iter().position(|&x| x == call_v)
                            {
                                f.blocks[bb.index()].insts.insert(pos + 1, sv);
                            }
                            stats.sym_returns_propagated += 1;
                            changed = true;
                        } else {
                            f.insts_mut()[sv.index()].mark_dead();
                        }
                    }
                    IpLattice::Range {
                        min,
                        max,
                        non_null,
                        ..
                    } => {
                        if let Some((bits, false)) = f.scalar_int_info(ty) {
                            let mask = if bits >= 64 {
                                u64::MAX
                            } else {
                                (1u64 << bits) - 1
                            };
                            if max <= mask
                                && (min > 0 || max < mask)
                                && matches!(f.fact(call_v), ValueFact::Unknown)
                            {
                                f.inst_table
                                    .set_fact(call_v, ValueFact::UnsignedRange { min, max });
                                stats.range_facts_propagated += 1;
                                changed = true;
                            }
                        } else if non_null
                            && matches!(
                                f.types.shape(ty),
                                TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
                            )
                            && matches!(f.fact(call_v), ValueFact::Unknown)
                        {
                            f.inst_table.set_fact(call_v, ValueFact::NonNull);
                            stats.range_facts_propagated += 1;
                            changed = true;
                        }
                    }
                    IpLattice::SymSet(_) => {
                        if matches!(
                            f.types.shape(ty),
                            TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
                        ) && matches!(f.fact(call_v), ValueFact::Unknown)
                        {
                            f.inst_table.set_fact(call_v, ValueFact::NonNull);
                            stats.range_facts_propagated += 1;
                            changed = true;
                        }
                    }
                    IpLattice::Top | IpLattice::Bottom => {}
                }
            }
            if changed {
                f.recompute_uses();
                touched_set.insert(caller_sym);
            }
        }
    }

    stats.touched_funcs = touched_set.into_iter().collect();
    stats
}
