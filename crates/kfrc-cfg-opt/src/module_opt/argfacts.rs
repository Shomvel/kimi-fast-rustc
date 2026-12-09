//! `argfacts`: Propagate private non-escaping caller stack-slot facts into
//! non-capturing internal callees (`deref_args` + `AliasDomain::unique`).

use kfrc_body::fx_hash::{HashMap, HashMap as FxHashMap, HashSet, HashSet as FxHashSet};
use kfrc_body::{BinaryOp, CastKind, PassMode, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{Function, Opcode, Terminator, ValueId, decode_binop, decode_cast};

use super::{
    ArgFactsStats, collect_ir_addr_taken, for_each_inst_operand, for_each_term_operand,
    term_targets,
};

// ============================================================================
// 2. `argfacts`: Non-escaping caller stack-slot `deref_args` + `noalias`
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SlotArgState {
    Unseen,
    Slot(u32),
    Varies,
}

/// Check if `func` may capture pointer `p` (store it as a value, pass it to a call, return it).
fn captures_param(func: &Function, p: ValueId) -> bool {
    let mut derived: HashSet<ValueId> = HashSet::default();
    derived.insert(p);
    for _ in 0..16 {
        let mut grew = false;
        for blk in &func.blocks {
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let mut uses = false;
                for_each_inst_operand(func, v, |op| {
                    if derived.contains(&op) {
                        uses = true;
                    }
                });
                if !uses {
                    continue;
                }
                match rec.op {
                    Opcode::Load => {}
                    Opcode::Store => {
                        if derived.contains(&ValueId(rec.b)) {
                            return true;
                        }
                    }
                    Opcode::Copy
                    | Opcode::Cast
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Select => {
                        grew |= derived.insert(v);
                    }
                    Opcode::BinOp => {
                        let bop = decode_binop(rec.aux);
                        match bop {
                            BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge => {}
                            BinaryOp::Add
                            | BinaryOp::AddUnchecked
                            | BinaryOp::Sub
                            | BinaryOp::SubUnchecked
                            | BinaryOp::Offset => {
                                grew |= derived.insert(v);
                            }
                            _ => return true,
                        }
                    }
                    _ => return true,
                }
            }
            // Propagate through block-argument edges; returning `derived` escapes!
            match &blk.term {
                Terminator::Return(Some(rv)) if derived.contains(rv) => return true,
                _ => {
                    for jt in term_targets(&blk.term) {
                        for (&arg, &bp) in func
                            .edge_arg_slice(jt.args)
                            .iter()
                            .zip(func.blocks[jt.block.index()].params.iter())
                        {
                            if derived.contains(&arg) {
                                grew |= derived.insert(bp);
                            }
                        }
                    }
                }
            }
        }
        if !grew {
            return false;
        }
    }
    true
}

/// Decompose a value into `(slot_index, non_negative_byte_offset)` if it points directly into a slot.
fn slot_offset_of(func: &Function, mut v: ValueId) -> Option<(usize, u32)> {
    let mut off = 0u64;
    for _ in 0..8 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                off = off.checked_add(u64::from(rec.aux))?;
                v = ValueId(rec.a);
            }
            Opcode::SlotAddr => {
                return Some((rec.aux as usize, u32::try_from(off).ok()?));
            }
            _ => return None,
        }
    }
    None
}

/// Check which stack slots in `caller` stay completely private (never stored as values, never
/// returned, never passed to any call other than a nocapture candidate parameter).
fn private_caller_slots(
    caller: &Function,
    nocapture: &HashMap<String, Vec<bool>>,
) -> Vec<bool> {
    let n_slots = caller.slots.len();
    if n_slots == 0 {
        return Vec::new();
    }
    let mut escaped = vec![false; n_slots];
    for (si, s) in caller.slots.iter().enumerate() {
        if s.is_indirect_ret {
            escaped[si] = true;
        }
    }

    let mut val_slot: Vec<Option<usize>> = vec![None; caller.num_insts()];
    for _ in 0..8 {
        let mut changed = false;
        for blk in &caller.blocks {
            for &v in &blk.insts {
                let rec = caller.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let s = match rec.op {
                    Opcode::SlotAddr => Some(rec.aux as usize),
                    Opcode::Copy | Opcode::Cast | Opcode::FieldAddr | Opcode::IndexAddr => {
                        val_slot[rec.a as usize]
                    }
                    Opcode::BinOp
                        if matches!(
                            decode_binop(rec.aux),
                            BinaryOp::Add
                                | BinaryOp::AddUnchecked
                                | BinaryOp::Sub
                                | BinaryOp::SubUnchecked
                                | BinaryOp::Offset
                        ) =>
                    {
                        val_slot[rec.a as usize].or(val_slot[rec.b as usize])
                    }
                    _ => None,
                };
                if s.is_some() && val_slot[v.index()] != s {
                    val_slot[v.index()] = s;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    for blk in &caller.blocks {
        for &v in &blk.insts {
            let rec = caller.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Load => {}
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.b as usize] {
                        escaped[si] = true;
                    }
                }
                Opcode::Call => {
                    let callee = &caller.callees[rec.aux as usize].symbol;
                    let nc = nocapture.get(callee);
                    let args = caller.extra_slice(rec.a, rec.b);
                    // If the same private slot is passed to TWO arguments of the same call,
                    // it aliases within that call -> mark escaped!
                    let mut seen_slots: Vec<usize> = Vec::new();
                    for (k, &raw) in args.iter().enumerate() {
                        if let Some(si) = val_slot[raw as usize] {
                            let ok_nc = nc.and_then(|v| v.get(k).copied()).unwrap_or(false);
                            if !ok_nc || seen_slots.contains(&si) {
                                escaped[si] = true;
                            } else {
                                seen_slots.push(si);
                            }
                        }
                    }
                }
                Opcode::Copy
                | Opcode::Cast
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::BinOp => {}
                _ => {
                    for_each_inst_operand(caller, v, |op| {
                        if let Some(si) = val_slot[op.index()] {
                            escaped[si] = true;
                        }
                    });
                }
            }
        }
        for_each_term_operand(caller, &blk.term, |op| {
            if let Some(si) = val_slot[op.index()] {
                escaped[si] = true;
            }
        });
    }

    escaped.into_iter().map(|e| !e).collect()
}

/// Propagate private caller stack-slot `deref_args` + `noalias` (`AliasDomain::unique`) into
/// non-capturing internal callees.
pub fn run_module_argfacts(
    funcs: &mut FxHashMap<String, Function>,
    internal_symbols: &FxHashSet<String>,
    address_taken: &FxHashSet<String>,
) -> ArgFactsStats {
    let mut stats = ArgFactsStats::default();
    if funcs.is_empty() {
        return stats;
    }
    let ir_taken = collect_ir_addr_taken(funcs);

    let mut cand: HashMap<String, Vec<SlotArgState>> = HashMap::default();
    let mut nocapture: HashMap<String, Vec<bool>> = HashMap::default();

    for (sym, f) in funcs.iter() {
        if !internal_symbols.contains(sym)
            || address_taken.contains(sym)
            || ir_taken.contains(sym)
            || f.abi.c_variadic
            || f.blocks.is_empty()
        {
            continue;
        }
        let mut st = Vec::with_capacity(f.param_values.len());
        let mut nc = Vec::with_capacity(f.param_values.len());
        for (k, &pv) in f.param_values.iter().enumerate() {
            let is_ptr = matches!(
                f.types.shape(f.ty(pv)),
                TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
            );
            let plain = f
                .abi
                .args
                .get(k)
                .is_some_and(|m| matches!(m, PassMode::Direct | PassMode::Indirect { .. }));
            if is_ptr && plain && !captures_param(f, pv) {
                st.push(SlotArgState::Unseen);
                nc.push(true);
            } else {
                st.push(SlotArgState::Varies);
                nc.push(false);
            }
        }
        if st.iter().any(|s| *s == SlotArgState::Unseen) {
            cand.insert(sym.clone(), st);
            nocapture.insert(sym.clone(), nc);
        }
    }
    if cand.is_empty() {
        return stats;
    }

    // Scan every caller in module.
    for caller in funcs.values() {
        let priv_slots = private_caller_slots(caller, &nocapture);
        for blk in &caller.blocks {
            for &v in &blk.insts {
                let rec = caller.inst(v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let callee = &caller.callees[rec.aux as usize].symbol;
                let Some(st) = cand.get_mut(callee) else {
                    continue;
                };
                let args = caller.extra_slice(rec.a, rec.b);
                if args.len() != st.len() {
                    st.fill(SlotArgState::Varies);
                    continue;
                }
                for (&raw, state) in args.iter().zip(st.iter_mut()) {
                    if *state == SlotArgState::Varies {
                        continue;
                    }
                    let next = if let Some((si, off)) = slot_offset_of(caller, ValueId(raw))
                        && priv_slots.get(si).copied().unwrap_or(false)
                        && off <= caller.slots[si].size
                    {
                        SlotArgState::Slot(caller.slots[si].size - off)
                    } else {
                        SlotArgState::Varies
                    };
                    *state = match (*state, next) {
                        (SlotArgState::Unseen, x) => x,
                        (SlotArgState::Slot(a), SlotArgState::Slot(b)) => SlotArgState::Slot(a.min(b)),
                        _ => SlotArgState::Varies,
                    };
                }
            }
        }
    }

    // Apply upgraded `deref_args` + promote derived `SHARED_UNKNOWN` loads/stores to fresh `Unique`!
    let mut touched_set: HashSet<String> = HashSet::default();
    for (sym, st) in cand {
        let Some(f) = funcs.get_mut(&sym) else {
            continue;
        };
        if f.deref_args.len() < f.param_values.len() {
            f.deref_args.resize(f.param_values.len(), 0);
        }
        // Find max existing `unique_index` used anywhere in `f`.
        let mut next_uid = 0u32;
        for rec in f.insts() {
            if !rec.is_dead()
                && let Some(u) = rec.alias.unique_index()
            {
                next_uid = next_uid.max(u32::from(u) + 1);
            }
        }

        let mut changed = false;
        for (k, state) in st.into_iter().enumerate() {
            let SlotArgState::Slot(bytes) = state else {
                continue;
            };
            if bytes > f.deref_args[k] {
                f.deref_args[k] = bytes;
                stats.deref_args_upgraded += 1;
                changed = true;
            }
            if next_uid < AliasDomain::MAX_TRACKED_UNIQUES {
                let dom = AliasDomain::unique(next_uid);
                let mut derived: HashSet<ValueId> = HashSet::default();
                derived.insert(f.param_values[k]);
                for _ in 0..8 {
                    let prev = derived.len();
                    for blk in &f.blocks {
                        for &v in &blk.insts {
                            let r = f.inst(v);
                            if r.is_dead() {
                                continue;
                            }
                            if matches!(
                                r.op,
                                Opcode::Copy
                                    | Opcode::Cast
                                    | Opcode::FieldAddr
                                    | Opcode::IndexAddr
                            ) && derived.contains(&ValueId(r.a))
                            {
                                derived.insert(v);
                            }
                        }
                    }
                    if derived.len() == prev {
                        break;
                    }
                }
                let mut promoted = 0u32;
                for blk in &f.blocks {
                    for &v in &blk.insts {
                        let r = f.inst(v);
                        if !r.is_dead()
                            && matches!(r.op, Opcode::Load | Opcode::Store)
                            && r.alias == AliasDomain::SHARED_UNKNOWN
                            && derived.contains(&ValueId(r.a))
                        {
                            f.inst_table.get_mut(v).alias = dom;
                            promoted += 1;
                        }
                    }
                }
                if promoted > 0 {
                    next_uid += 1;
                    stats.noalias_domains_promoted += promoted;
                    changed = true;
                }
            }
        }
        if changed {
            f.analyze_cfg_and_escapes();
            touched_set.insert(sym);
        }
    }

    stats.touched_funcs = touched_set.into_iter().collect();
    stats
}

