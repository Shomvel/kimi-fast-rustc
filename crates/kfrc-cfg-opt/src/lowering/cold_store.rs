//! Sink a private scalar initialization into a diverging consumer. Typical
//! example: the address of a cursor is needed only to format a panic.
use kfrc_body::TypeShape;
use kfrc_cfg_ir::ir::{Function, Opcode, SlotId, Terminator, ValueId};

fn destination(f: &Function, store: ValueId) -> Option<(ValueId, usize)> {
    let r = f.inst(store);
    if r.op != Opcode::Store || r.is_dead() || r.aux != 0 || !r.alias.is_local() || r.a == r.b {
        return None;
    }
    let addr = ValueId(r.a);
    let def = f.inst(addr);
    if def.op != Opcode::SlotAddr || def.is_dead() || def.is_pinned() {
        return None;
    }
    let slot = &f.slots[def.aux as usize];
    if slot.is_indirect_ret
        || slot.alias != r.alias
        || f.is_slot_retired(SlotId(def.aux))
        || !matches!(f.types.shape(f.ty(ValueId(r.b))),TypeShape::Int{width,..} if width.bits(64) == 64)
        || slot.size != 8
        || !f.blocks[0].insts.contains(&addr)
    {
        return None;
    }
    let mut dest = None;
    for (i, b) in f.blocks.iter().enumerate() {
        let mut used = false;
        let mut result_used = false;
        let mut check = |x| {
            used |= x == addr;
            result_used |= x == store;
        };
        for &v in &b.insts {
            let inst = f.inst(v);
            if inst.is_dead() || v == store || v == addr {
                continue;
            }
            if matches!(
                inst.op,
                Opcode::SlotAddr | Opcode::StorageLive | Opcode::StorageDead
            ) && inst.aux == def.aux
            {
                return None;
            }
            f.for_each_rec_operand(inst, &mut check);
        }
        crate::module_opt::for_each_term_operand(f, &b.term, &mut check);
        if result_used {
            return None;
        }
        if used {
            if dest.is_some()
                || i == 0
                || !b.is_cold
                || !matches!(b.term, Terminator::Unreachable)
                || b.is_feature_guard
                || b.required_features != f.blocks[0].required_features
            {
                return None;
            }
            dest = Some(i);
        }
    }
    Some((addr, dest?))
}

// Limit the scan to small non-looping functions. Moving an entry value
// past a returning call would extend its live range across the call.
pub(super) fn sink(f: &mut Function) -> bool {
    if f.slots.is_empty()
        || f.slots.len() > 8
        || f.has_loops
        || f.blocks.len() < 2
        || f.num_insts() > 256
        || f.blocks[0].is_feature_guard
        || f.blocks[0].is_cold
        || !f
            .blocks
            .iter()
            .any(|b| b.is_cold && matches!(b.term, Terminator::Unreachable))
    {
        return false;
    }
    let Some((store, addr, dest)) = f.blocks[0].insts.iter().copied().find_map(|v| {
        let (addr, d) = destination(f, v)?;
        Some((v, addr, d))
    }) else {
        return false;
    };
    if f.blocks.iter().any(|b| {
        !matches!(b.term, Terminator::Unreachable)
            && b.insts.iter().any(|&v| {
                let r = f.inst(v);
                !r.is_dead() && matches!(r.op, Opcode::Call | Opcode::CallIndirect)
            })
    }) {
        return false;
    }
    f.blocks[0].insts.retain(|&v| v != store && v != addr);
    f.blocks[dest].insts.splice(0..0, [addr, store]);
    f.clear_slot_lifetimes();
    f.bump_def_epoch();
    f.bump_mem_epoch();
    true
}

#[cfg(test)]
mod tests;
