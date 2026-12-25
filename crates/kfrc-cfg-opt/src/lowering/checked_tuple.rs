//! A checked integer operation produces two logical values. For a small tuple,
//! storing its result register as a word would overwrite the flag with padding
//! or sign-extension bits. Use the normal aggregate layout for physical users.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{Function, InstRec, Opcode, ValueFact, ValueId, decode_binop};

// The unchecked expression is defined only for the non-overflowing
// result. Operand canonicalization may commute one side but not the other.
fn matches_low_word(check: InstRec, r: InstRec) -> bool {
    if r.op != Opcode::BinOp || r.is_dead() || r.is_pinned() { return false; }
    let same = r.a == check.a && r.b == check.b;
    match (decode_binop(check.aux), decode_binop(r.aux)) {
        (BinaryOp::AddWithOverflow, BinaryOp::AddUnchecked) | (BinaryOp::MulWithOverflow, BinaryOp::MulUnchecked) => {
            same || (r.a == check.b && r.b == check.a)
        }
        (BinaryOp::SubWithOverflow, BinaryOp::SubUnchecked) => same,
        _ => false,
    }
}

pub(super) fn materialize_compact_results(f: &mut Function) {
    let mut defs = HashMap::default();
    for i in 0..f.num_insts() {
        let v = ValueId(i as u32);
        let rec = f.inst(v);
        if rec.is_dead() || rec.op != Opcode::CheckedBinOp { continue; }
        let ty = f.ty(v);
        if !f.types.size_of(ty).is_some_and(|size| size <= 8) { continue; }
        let (Some(value), Some(flag)) = (f.types.field(ty, None, 0), f.types.field(ty, None, 1)) else { continue; };
        if value.ty != f.ty(ValueId(rec.a)) || !matches!(f.types.shape(flag.ty), TypeShape::Bool) { continue; }
        let raw = f.alloc_inst(rec, ty, ValueFact::Unknown);
        let [lo, overflow] = [(0, value.ty), (1, flag.ty)]
            .map(|(index, field_ty)| f.alloc_value(InstRec::extract_word(raw, index), field_ty));
        let (start, len) = f.push_extra(&[lo.0, overflow.0]);
        *f.inst_mut(v) = InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len);
        f.set_fact(v, ValueFact::Unknown);
        defs.insert(v, [raw, lo, overflow]);
    }
    if defs.is_empty() { return; }
    for bi in 0..f.blocks.len() {
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let mut insts = Vec::with_capacity(old.len());
        for v in old {
            if let Some(&fields) = defs.get(&v) {
                insts.extend(fields);
            } else {
                let r = f.inst_mut(v);
                if matches!(r.op, Opcode::Field | Opcode::ExtractWord)
                    && r.aux <= 1
                    && let Some(&[raw, ..]) = defs.get(&ValueId(r.a))
                {
                    r.op = Opcode::ExtractWord;
                    r.a = raw.0;
                }
            }
            insts.push(v);
        }
        f.blocks[bi].insts = insts;
    }
    f.recompute_uses();
    if !f.slots.is_empty()
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("checked_slot")
        && forward_private_fields(f, &defs)
    {
        f.recompute_uses();
    }
    // With only logical projections, avoid materializing a temporary in ABI lowering.
    for &v in defs.keys() {
        if f.inst(v).uses == 0 {
            f.inst_mut(v).mark_dead();
        }
    }
}

// A small checked tuple often survives as Store(pair); Load(&pair.1).
// An ABI word cannot represent the two logical outputs before packing.
// Prove that the temporary has no physical users, then project the original
// checked instruction directly instead of packing and unpacking via memory.
fn forward_private_fields(f: &mut Function, defs: &HashMap<ValueId, [ValueId; 3]>) -> bool {
    let mut roots = vec![0u8; f.slots.len()];
    for b in &f.blocks {
        for &v in &b.insts {
            let r = f.inst(v);
            if !r.is_dead() && r.op == Opcode::SlotAddr {
                let n = &mut roots[r.aux as usize];
                *n = n.saturating_add(1);
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for i in 0..f.blocks[bi].insts.len() {
            let v = f.blocks[bi].insts[i];
            let store = f.inst(v);
            if store.is_dead() || store.op != Opcode::Store || store.aux != 0 || !store.alias.is_local() { continue; }
            let pair = ValueId(store.b);
            let Some(&[raw, ..]) = defs.get(&pair) else { continue; };
            let addr = ValueId(store.a);
            let base = f.inst(addr);
            if base.op != Opcode::SlotAddr || base.uses != 2 || roots[base.aux as usize] != 1 { continue; }
            let slot = &f.slots[base.aux as usize];
            if slot.is_indirect_ret
                || slot.ty != f.ty(pair)
                || slot.alias != store.alias
                || f.types.size_align(slot.ty).is_none_or(|s| s.size != u64::from(slot.size))
            {
                continue;
            }
            // Require an immediate projection and ordinary load. In
            // particular, never cross storage markers or a pinned read.
            let [field, load, ..] = f.blocks[bi].insts[i + 1..] else { continue; };
            let ptr = f.inst(field);
            let read = f.inst(load);
            if ptr.op != Opcode::FieldAddr
                || ptr.a != addr.0
                || ptr.uses != 1
                || ptr.is_dead()
                || ptr.is_pinned()
                || read.op != Opcode::Load
                || read.is_dead()
                || read.is_pinned()
                || read.a != field.0
                || read.aux != 0
                || read.alias != store.alias
            {
                continue;
            }
            let Some(index) = (0..=1).find(|&index| {
                f.types
                    .field(slot.ty, None, index)
                    .is_some_and(|layout| layout.offset == u64::from(ptr.aux) && layout.ty == f.ty(load))
            }) else {
                continue;
            };
            *f.inst_mut(load) = InstRec::extract_word(raw, index);
            f.set_fact(load, ValueFact::Unknown);
            // A checked operation may be followed by its unchecked
            // equivalent feeding a select. The low word is identical
            // wherever unchecked arithmetic is defined.
            let check = f.inst(raw);
            let result_ty = f.ty(ValueId(check.a));
            if f.scalar_int_info(result_ty).is_some_and(|(w, _)| w == 32) {
                for j in i + 3..(i + 12).min(f.blocks[bi].insts.len()) {
                    let val = f.blocks[bi].insts[j];
                    let r = f.inst(val);
                    if matches_low_word(check, r) && f.ty(val) == result_ty {
                        *f.inst_mut(val) = InstRec::extract_word(raw, 0);
                        f.set_fact(val, ValueFact::Unknown);
                    }
                }
            }
            for dead in [addr, v, field] {
                f.mark_dead(dead);
            }
            changed = true;
        }
    }
    changed
}
