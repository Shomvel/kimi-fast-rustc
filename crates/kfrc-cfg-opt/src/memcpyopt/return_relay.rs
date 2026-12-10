//! Bypass the private staging slot on an individual full-copy return path.
//! Other predecessors (including those that construct the result a field at a
//! time) still use the common epilogue.
use super::*;

fn last_effects(f: &Function, block: BlockId) -> impl Iterator<Item = ValueId> + '_ {
    f.blocks[block.index()]
        .insts
        .iter()
        .rev()
        .copied()
        .filter(|&v| {
            let r = f.inst(v);
            !r.is_dead() && !matches!(r.op, Opcode::Const | Opcode::SlotAddr)
        })
}

/// Other return paths may read the slot. Its *address* must never escape,
/// otherwise a write omitted on the chosen path could still be observable.
fn private_slot(f: &Function, slot: SlotId) -> bool {
    let derived = |v| trace_slot_offset(f, v).is_some_and(|(s, _)| s == slot);
    for b in &f.blocks {
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() || derived(v) {
                continue;
            }
            match r.op {
                Opcode::Load => continue,
                Opcode::Store if !derived(ValueId(r.b)) => continue,
                Opcode::CopyBytes if matches!(f.extra_slice(r.a, r.b), [_, _, n] if !derived(ValueId(*n))) => {
                    continue;
                }
                _ => {}
            }
            let mut exposed = false;
            f.for_each_operand(v, |op| exposed |= derived(op));
            if exposed {
                return false;
            }
        }
        let mut exposed = match b.term {
            Terminator::Branch { cond, .. } => derived(cond),
            Terminator::Switch { discriminant, .. } => derived(discriminant),
            Terminator::Return(Some(rv)) => derived(rv),
            _ => false,
        };
        b.term
            .for_each_target(|t| exposed |= f.edge_arg_slice(t.args).iter().copied().any(derived));
        if exposed {
            return false;
        }
    }
    true
}

pub(super) fn fold(f: &mut Function, slot: SlotId, dst: ValueId) -> bool {
    let size = u64::from(f.slots[slot.index()].size);
    let operands = |v| {
        let r = f.inst(v);
        if r.op != Opcode::CopyBytes || const_copy_bytes(f, r) != Some(size) {
            return None;
        }
        let [to, from, _] = *f.extra_slice(r.a, r.b) else {
            return None;
        };
        Some((ValueId(to), ValueId(from)))
    };
    let mut changes = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        let exit = match b.term {
            Terminator::Return(Some(v)) if v == dst => bb,
            Terminator::Goto(t) if matches!(f.blocks[t.block.index()].term, Terminator::Return(Some(v)) if v == dst) => {
                t.block
            }
            _ => continue,
        };
        // A new return can put a jump on other paths through the shared
        // epilogue. Split it only when this edge saves an out-of-line copy.
        // Adjacent copies in the same block need no control-flow change.
        if exit != bb
            && kfrc_cfg_ir::target_features::inline_fixed_copy(size, f.blocks[exit.index()].is_cold)
        {
            continue;
        }
        let mut tail = last_effects(f, exit);
        let Some(last) = tail.next() else { continue };
        let Some((out, mid)) = operands(last) else {
            continue;
        };
        if out != dst || trace_slot_offset(f, mid) != Some((slot, 0)) {
            continue;
        }
        let prior = if bb == exit {
            tail.next()
        } else if tail.next().is_none() {
            // The input is still read at the original first copy. Preserve
            // StorageDead instructions after it, including the source's end;
            // only a lifetime transition of the staging slot invalidates it.
            last_effects(f, bb).find(|&v| {
                let r = f.inst(v);
                r.op != Opcode::StorageDead || r.aux == slot.0
            })
        } else {
            None
        };
        let Some(prior) = prior else { continue };
        let Some((mid, src)) = operands(prior) else {
            continue;
        };
        if trace_slot_offset(f, mid) != Some((slot, 0)) {
            continue;
        }
        // An arbitrary source could overlap the final destination. A distinct
        // live stack allocation in this invocation cannot overlap caller memory.
        if trace_slot_offset(f, src).is_some_and(|(s, offset)| {
            s != slot
                && offset
                    .checked_add(size)
                    .is_some_and(|end| end <= u64::from(f.slots[s.index()].size))
        }) {
            changes.push((bb, prior, (exit == bb).then_some(last)));
        }
    }
    if changes.is_empty() || !private_slot(f, slot) {
        return false;
    }
    for (bb, prior, last) in changes {
        let r = f.inst(prior);
        let args = f.extra_slice(r.a, r.b);
        let (a, b) = f.push_extra(&[dst.0, args[1], args[2]]);
        let alias = f.ptr_access_alias(dst);
        let r = f.inst_mut(prior);
        (r.a, r.b, r.alias) = (a, b, alias);
        if let Some(last) = last {
            f.mark_dead(last);
        } else {
            f.set_term(bb, Terminator::Return(Some(dst)));
        }
    }
    true
}
