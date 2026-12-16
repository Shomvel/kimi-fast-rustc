//! Project a tag-controlled read of a local pair onto the edges that
//! initialized it. The inactive arm need not have stored any payload.
//! The existing dead-store pass separately proves which writes can go.
use super::range_table::literal;
use kfrc_body::{TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{BlockId, Function, InstRec, Opcode, Terminator, ValueFact, ValueId};

fn word(f: &Function, v: ValueId) -> bool {
    matches!(f.types.shape(f.ty(v)), TypeShape::Int { .. })
        && f.types
            .size_align(f.ty(v))
            .is_some_and(|layout| layout.size == 8)
        && f.scalar_int_info(f.ty(v))
            .is_some_and(|(bits, _)| bits == 64)
}

fn field(f: &Function, addr: ValueId, base: ValueId) -> bool {
    let a = f.inst(addr);
    a.op == Opcode::FieldAddr && a.a == base.0 && a.aux == 8 && !a.is_dead()
}

fn incoming(f: &Function, bb: BlockId, base: ValueId, other: ValueId) -> Option<ValueId> {
    let b = &f.blocks[bb.index()];
    if !matches!(b.term,Terminator::Goto(t) if t.args.is_empty()) || b.is_feature_guard {
        return None;
    }
    let local = f.slots[f.inst(base).aux as usize].alias;
    let mut tag_seen = false;
    for &v in b.insts.iter().rev().take(12) {
        let r = f.inst(v);
        if r.is_dead() || !r.is_pinned() && (r.op.is_pure_for_gvn() || r.op == Opcode::Copy) {
            continue;
        }
        if r.op != Opcode::Store || r.alias != local || r.aux != 0 {
            return None;
        }
        let (addr, value) = (ValueId(r.a), ValueId(r.b));
        if !tag_seen {
            if addr != base || !word(f, value) {
                return None;
            }
            match literal(f, value)? {
                0 => return Some(other),
                1 => tag_seen = true,
                _ => return None,
            }
        } else {
            let pair = f.inst(value);
            if !field(f, addr, base)
                || pair.op != Opcode::PackWords
                || pair.aux != 0
                || pair.is_dead()
                || f.types.size_align(f.ty(value))?.size != 16
            {
                return None;
            }
            let low = ValueId(pair.a);
            return (f.ty(low) == f.ty(other) && word(f, ValueId(pair.b))).then_some(low);
        }
    }
    None
}

fn project(f: &mut Function, bb: BlockId) -> Option<()> {
    let b = &f.blocks[bb.index()];
    let &[tag, addr, load, select, ..] = b.insts.as_slice() else {
        return None;
    };
    if f.inst(select).op != Opcode::Select
        || !matches!(b.term, Terminator::Return(_))
        || !b.params.is_empty()
        || b.is_feature_guard
    {
        return None;
    }
    let s = f.inst(select);
    let (a, t) = (f.inst(tag), f.inst(load));
    let other = ValueId(s.b);
    if s.is_pinned()
        || s.is_dead()
        || s.aux != tag.0
        || s.a != load.0
        || b.insts.contains(&other)
        || !word(f, tag)
        || !word(f, load)
        || f.ty(load) != f.ty(select)
        || f.ty(load) != f.ty(other)
        || [a, t].iter().any(|r| {
            r.op != Opcode::Load || r.is_dead() || r.is_pinned() || r.uses != 1 || r.aux != 0
        })
        || !a.alias.is_local()
        || t.alias != a.alias
        || t.a != addr.0
        || f.inst(addr).is_pinned()
    {
        return None;
    }
    let base = ValueId(a.a);
    let root = f.inst(base);
    if root.op != Opcode::SlotAddr || !field(f, addr, base) || b.insts.contains(&base) {
        return None;
    }
    let slot = f.slots.get(root.aux as usize)?;
    if slot.is_indirect_ret || slot.size < 24 || slot.alias != a.alias {
        return None;
    }
    // An external default already dominates the return block and hence
    // both incoming jumps. No backedge can leave a return block.
    let mut arms = Vec::new();
    for (i, pred) in f.blocks.iter().enumerate() {
        let mut targets = false;
        pred.term.for_each_target(|t| targets |= t.block == bb);
        if targets {
            if arms.len() >= 8 || pred.required_features != b.required_features {
                return None;
            }
            let pred = BlockId(i as u32);
            arms.push((pred, incoming(f, pred, base, other)?));
        }
    }
    if arms.len() < 2 {
        return None;
    }
    let param = f.add_block_param(bb, f.ty(select));
    for (pred, v) in arms {
        let args = f.push_edge_args(&[v]);
        f.set_term(
            pred,
            Terminator::Goto(kfrc_cfg_ir::ir::JumpTarget { block: bb, args }),
        );
    }
    *f.inst_mut(select) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, param.0, 0);
    f.set_fact(select, ValueFact::Unknown);
    f.mark_dead(tag);
    f.mark_dead(load);
    Some(())
}

pub(super) fn fold(f: &mut Function) -> bool {
    if !cfg!(target_endian = "little") || f.slots.is_empty() {
        return false;
    }
    let mut changed = false;
    for i in 1..f.blocks.len() {
        if project(f, BlockId(i as u32)).is_some() {
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests;
