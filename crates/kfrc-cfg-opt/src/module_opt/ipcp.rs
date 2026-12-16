//! Whole-Program Lightweight IPSCCP (`Backend v3` M3, `backend-core-upgrades.md` §1.3).
//!
//! Compact monotone lattice propagator (`IpLattice`) across non-root, non-address-taken
//! internal functions (strictly honoring Fat / Thin / SingleCrate LTO scope):
//! - Direct scalar/pointer parameters: `Const(u64)`, `Sym { sym, off }`, `SymSet(2..=3)`,
//!   and `Range { min, max, non_null }`.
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

mod narrow;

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
    /// Proven unsigned range and non-null fact.
    Range {
        min: u64,
        max: u64,
        non_null: bool,
    },
    Bottom,
}

impl IpLattice {
    const NON_NULL: Self = Self::Range {
        min: 1,
        max: u64::MAX,
        non_null: true,
    };

    /// Monotone join. Only enqueue dependents when information was lost.
    pub fn join(&mut self, incoming: Self) -> bool {
        if matches!(incoming, Self::Top) || matches!(self, Self::Bottom) || *self == incoming {
            return false;
        }
        let next = match (&mut *self, incoming) {
            (Self::Top, b) => b,
            (Self::Const(a), Self::Const(b)) => Self::Range {
                min: (*a).min(b),
                max: (*a).max(b),
                non_null: *a != 0 && b != 0,
            },
            (Self::Const(c), Self::Range { min, max, non_null }) => Self::Range {
                min: min.min(*c),
                max: max.max(*c),
                non_null: non_null && *c != 0,
            },
            (Self::Range { min, max, non_null }, Self::Const(c)) => Self::Range {
                min: (*min).min(c),
                max: (*max).max(c),
                non_null: *non_null && c != 0,
            },
            (
                Self::Range { min, max, non_null },
                Self::Range {
                    min: lo,
                    max: hi,
                    non_null: nn,
                },
            ) => Self::Range {
                min: (*min).min(lo),
                max: (*max).max(hi),
                non_null: *non_null && nn,
            },
            (Self::Sym { sym, off }, Self::Sym { sym: b, off: bo }) => {
                let mut set = vec![(std::mem::take(sym), *off), (b, bo)];
                set.sort_unstable();
                Self::SymSet(set)
            }
            (Self::Sym { sym, off }, Self::SymSet(mut set)) => {
                let pair = (std::mem::take(sym), *off);
                if !set.contains(&pair) {
                    set.push(pair);
                    set.sort_unstable();
                }
                if set.len() <= MAX_SYMSET_LEN {
                    Self::SymSet(set)
                } else {
                    Self::NON_NULL
                }
            }
            (Self::SymSet(set), item @ (Self::Sym { .. } | Self::SymSet(_))) => {
                let before = set.len();
                match item {
                    Self::Sym { sym, off } => set.push((sym, off)),
                    Self::SymSet(more) => set.extend(more),
                    _ => unreachable!(),
                }
                set.sort_unstable();
                set.dedup();
                if set.len() <= MAX_SYMSET_LEN {
                    return set.len() != before;
                }
                Self::NON_NULL
            }
            (Self::Sym { .. } | Self::SymSet(_), Self::Range { non_null: true, .. })
            | (Self::Range { non_null: true, .. }, Self::Sym { .. } | Self::SymSet(_)) => Self::NON_NULL,
            _ => Self::Bottom,
        };
        if *self == next {
            return false;
        }
        *self = next;
        true
    }
}

/// Parameter sub-slot tracked by IPSCCP (`Direct`, `PairLo` = data/slice ptr, `PairHi` = len/vtable).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ParamSlot {
    Direct(usize),
    Narrow(usize),
    PairLo(usize),
    PairHi(usize),
}

fn extract_value_lattice(f: &Function, raw_v: ValueId) -> IpLattice {
    let v = peel_copy_cast(f, raw_v);
    let rec = f.inst(v);
    if rec.op == Opcode::SymbolAddr
        || (rec.op == Opcode::Const
            && matches!(
                f.consts.get(rec.aux as usize),
                Some(ConstData::SymbolAddress { .. })
            ))
    {
        return symbol_addr_of(f, v)
            .map_or(IpLattice::Bottom, |(sym, off)| IpLattice::Sym { sym, off });
    }
    if let Some(c) = scalar_const_u64(f, v) {
        return IpLattice::Const(c);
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
            };
        }
        ValueFact::NonNull => {
            return IpLattice::Range {
                min: 1,
                max: u64::MAX,
                non_null: true,
            };
        }
        ValueFact::KnownVariant(_) | ValueFact::Unknown => {}
    }
    if rec.op == Opcode::SlotAddr {
        return IpLattice::NON_NULL;
    }
    IpLattice::Bottom
}

/// A Param's aux index alone is not a proof that this particular slot
/// participates in the fixed point (e.g. a float transmuted to u64).
fn param_index(f: &Function, v: ValueId) -> Option<usize> {
    let rec = f.inst(v);
    let k = rec.aux as usize;
    (rec.op == Opcode::Param && f.param_values.get(k) == Some(&v)).then_some(k)
}

fn scalar_source(f: &Function, v: ValueId) -> Option<ParamSlot> {
    if let Some(k) = param_index(f, v) {
        return Some(ParamSlot::Direct(k));
    }
    let word = crate::semantic::projection_word(f, v)?;
    let k = param_index(f, peel_copy_cast(f, ValueId(f.inst(v).a)))?;
    Some(if word == 0 {
        ParamSlot::PairLo(k)
    } else {
        ParamSlot::PairHi(k)
    })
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
            if found.is_some()
                || rs != start
                || r.addend != 0
                || func.weak_extern_symbols.contains(&r.target)
            {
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
                    && crate::semantic::projection_word(f, base) == Some(1)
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
    let scalar = (!kfrc_cfg_ir::PassEnv::get().is_disabled("ipa_scalar")
        && funcs.values().all(|f| f.inline_asms.is_empty()))
        .then(|| narrow::relocated(funcs, module_data));

    // 1. Identify eligible internal non-root non-address-taken callees & tracked param slots.
    let mut cand: HashMap<String, HashMap<ParamSlot, usize>> = HashMap::default();
    let mut facts = Vec::new();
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
        let allow_narrow = scalar.as_ref().is_some_and(|set| !set.contains(sym));
        let mut slots = HashMap::default();
        let mut track = |slot| {
            slots.insert(slot, facts.len());
            facts.push(IpLattice::Top);
        };
        for (k, &pv) in f.param_values.iter().enumerate() {
            if is_trackable_direct_param(f, k, pv) {
                track(ParamSlot::Direct(k));
            } else if allow_narrow && narrow::parameter(f, k, pv) {
                track(ParamSlot::Narrow(k));
            } else if is_trackable_pair_param(f, k, pv) {
                track(ParamSlot::PairLo(k));
                track(ParamSlot::PairHi(k));
            }
        }
        if !slots.is_empty() {
            cand.insert(sym.clone(), slots);
        }
    }

    // 2. Scan all call sites to seed incoming lattice facts and param-forwarding edges.
    // Dense slot ids separate immutable edge lookup from mutable lattice state.
    // An untracked source is an unknown input, never an absent call edge.
    let mut forwarded = vec![Vec::new(); facts.len()];
    for (caller_sym, f) in funcs.iter() {
        let caller = cand.get(caller_sym);
        for blk in &f.blocks {
            for &v in &blk.insts {
                let rec = f.inst(v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let callee_sym = &f.callees[rec.aux as usize].symbol;
                let Some(slots) = cand.get(callee_sym) else { continue };
                let args = f.extra_slice(rec.a, rec.b);
                if args.len() != funcs[callee_sym].param_values.len() {
                    for &dst in slots.values() {
                        facts[dst] = IpLattice::Bottom;
                    }
                    continue;
                }
                for (&slot, &dst) in slots {
                    if facts[dst] == IpLattice::Bottom {
                        continue;
                    }
                    let (source, literal) = match slot {
                        ParamSlot::Narrow(k) => {
                            let literal = narrow::literal(f, rec, &funcs[callee_sym], k, ValueId(args[k]));
                            facts[dst].join(literal.map_or(IpLattice::Bottom, IpLattice::Const));
                            continue;
                        }
                        ParamSlot::Direct(k) => {
                            let arg = peel_copy_cast(f, ValueId(args[k]));
                            (scalar_source(f, arg), Some(arg))
                        }
                        ParamSlot::PairLo(k) | ParamSlot::PairHi(k) => {
                            let arg = peel_copy_cast(f, ValueId(args[k]));
                            let hi = matches!(slot, ParamSlot::PairHi(_));
                            if let Some(i) = param_index(f, arg) {
                                let src = if hi {
                                    ParamSlot::PairHi(i)
                                } else {
                                    ParamSlot::PairLo(i)
                                };
                                (Some(src), None)
                            } else if let Some(words) = crate::semantic::pair_words(f, arg) {
                                let word = peel_copy_cast(f, words[hi as usize]);
                                (scalar_source(f, word), Some(word))
                            } else {
                                (None, None)
                            }
                        }
                    };
                    if let Some(&src) = source.and_then(|s| caller?.get(&s)) {
                        forwarded[src].push(dst);
                    } else {
                        facts[dst].join(
                            literal.map_or(IpLattice::Bottom, |x| extract_value_lattice(f, x)),
                        );
                    }
                }
            }
        }
    }

    // 3. Bounded monotone worklist fixpoint over forwarded parameter edges.
    let mut updates = vec![0u8; facts.len()];
    let mut work: Vec<usize> = (0..facts.len())
        .filter(|&i| !forwarded[i].is_empty() && facts[i] != IpLattice::Top)
        .collect();
    while let Some(src) = work.pop() {
        for &dst in &forwarded[src] {
            if dst == src || facts[dst] == IpLattice::Bottom {
                continue;
            }
            let incoming = if updates[dst] >= MAX_SLOT_UPDATES {
                IpLattice::Bottom
            } else {
                facts[src].clone()
            };
            if facts[dst].join(incoming) {
                updates[dst] += 1;
                if !forwarded[dst].is_empty() {
                    work.push(dst);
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
                joined.join(fact);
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
        let uniform = slots.iter().any(|(slot, &id)| {
            matches!(slot, ParamSlot::Narrow(_)) && matches!(facts[id], IpLattice::Const(_))
        });
        let can_specialize = uniform && narrow::acyclic(funcs, &sym);
        let Some(f) = funcs.get_mut(&sym) else {
            continue;
        };
        let mut changed = false;
        for (slot, id) in slots {
            let fact = std::mem::replace(&mut facts[id], IpLattice::Top);
            match slot {
                ParamSlot::Direct(k) | ParamSlot::Narrow(k) => {
                    let narrow = matches!(slot, ParamSlot::Narrow(_));
                    if narrow && !(can_specialize && matches!(fact, IpLattice::Const(_))) {
                        continue;
                    }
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
                            // Narrow literals already have canonical sign/zero extension.
                            let c = if narrow { c } else { c & mask };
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
                            let sv = f.alloc_symbol_address(&target_sym, off, pty);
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
                                    let matches_word = crate::semantic::projection_word(f, u)
                                        == Some(is_hi as usize)
                                        && peel_copy_cast(f, ValueId(rec.a)) == pv;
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
                                    let matches_word = crate::semantic::projection_word(f, u)
                                        == Some(is_hi as usize)
                                        && peel_copy_cast(f, ValueId(rec.a)) == pv
                                        && rec.op != Opcode::SliceLen
                                        && !matches!(
                                            f.types.shape(f.ty(u)),
                                            TypeShape::Float { .. }
                                        );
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
                                let sv = f.alloc_symbol_address(&target_sym, off, ty);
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
                        let sv = f.alloc_symbol_address(&rsym, off, ty);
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
