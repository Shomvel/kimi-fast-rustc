//! Forward a register pair through an immediately unpacked tagged local.
//! The absent case can skip the join only if its terminal arm is
//! independent of the joined values. Keep all stores for ordinary DSE.
use super::range_table::literal;
use kfrc_body::{TypeOracle, TypeShape};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{BlockId, Function, InstRec, JumpTarget, Opcode, Terminator, ValueId},
};

fn integer(f: &Function, v: ValueId) -> Option<(u8, bool)> {
    match f.types.shape(f.ty(v)) {
        TypeShape::Int { width, signed } if width.bits(64) <= 64 => Some((width.bits(64), *signed)),
        _ => None,
    }
}

fn tag_on_edge(
    f: &Function,
    src: BlockId,
    join: BlockId,
    tag: InstRec,
    ty: kfrc_body::TyId,
) -> Option<u64> {
    let b = &f.blocks[src.index()];
    if !matches!(b.term,Terminator::Goto(t) if t.block==join) {
        return None;
    }
    let r = f.inst(*b.insts.last()?);
    if r.op != Opcode::Store
        || r.is_dead()
        || (r.a, r.aux, r.alias) != (tag.a, tag.aux, tag.alias)
        || f.ty(ValueId(r.b)) != ty
    {
        return None;
    }
    literal(f, ValueId(r.b))
}

// Only the join's parameters and the tag load could cease to dominate
// this exit. A terminal block cannot propagate those values further.
fn independent(f: &Function, exit: BlockId, join: BlockId) -> bool {
    let b = &f.blocks[exit.index()];
    let source = &f.blocks[join.index()];
    let local = |v| source.params.contains(&v) || source.insts.contains(&v);
    match b.term {
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => (),
        Terminator::Return(Some(v)) if !local(v) => (),
        _ => return false,
    }
    !b.insts.iter().any(|&v| {
        let mut uses = false;
        f.for_each_operand(v, |arg| uses |= local(arg));
        uses
    })
}

fn payload(
    f: &Function,
    full: BlockId,
    ok: BlockId,
    tag: InstRec,
) -> Option<[(ValueId, ValueId); 2]> {
    let &[.., value, _] = f.blocks[full.index()].insts.as_slice() else {
        return None;
    };
    let store = f.inst(value);
    if store.op != Opcode::Store || store.is_dead() || store.alias != tag.alias || store.aux != 0 {
        return None;
    }
    let src = ValueId(store.b);
    let pair = f.inst(src);
    if pair.op != Opcode::PackWords
        || pair.is_dead()
        || pair.aux != 0
        || f.types.size_align(f.ty(src))?.size != 16
    {
        return None;
    }
    let &[lo, hi, ..] = f.blocks[ok.index()].insts.as_slice() else {
        return None;
    };
    let lanes = [(lo, ValueId(pair.a)), (hi, ValueId(pair.b))];
    for (i, (dst, v)) in lanes.into_iter().enumerate() {
        let r = f.inst(dst);
        if r.op != Opcode::Load
            || r.is_pinned()
            || r.is_dead()
            || r.aux != 0
            || r.alias != tag.alias
            || (i == 0 && r.a != store.a)
            || integer(f, v)? != integer(f, dst)?
        {
            return None;
        }
        let field = f.inst(ValueId(r.a));
        if field.op != Opcode::FieldAddr || field.a != tag.a || field.aux != 8 + 8 * i as u32 {
            return None;
        }
    }
    Some(lanes)
}

fn rewrite(
    f: &mut Function,
    join: BlockId,
    ok: JumpTarget,
    fail: JumpTarget,
    preds: &[Vec<BlockId>],
    rpo: &[BlockId],
) -> Option<()> {
    let b = &f.blocks[join.index()];
    let &[p, q] = preds[join.index()].as_slice() else {
        return None;
    };
    if [BlockId(0), p, q, join].contains(&ok.block)
        || [BlockId(0), p, q, join].contains(&fail.block)
        || ok.block == fail.block
        || !ok.args.is_empty()
        || !fail.args.is_empty()
        || preds[ok.block.index()] != [join]
        || [join, p, q, ok.block, fail.block].iter().any(|&id| {
            let block = &f.blocks[id.index()];
            block.is_feature_guard || block.required_features != b.required_features
        })
        || !rpo.contains(&p)
        || !rpo.contains(&q)
        || !independent(f, fail.block, join)
    {
        return None;
    }
    let cond = b.insts[0];
    let tag = f.inst(cond);
    let addr = f.inst(ValueId(tag.a));
    if addr.op != Opcode::SlotAddr || tag.aux != 0 || integer(f, cond)?.0 != 64 {
        return None;
    }
    let slot = &f.slots[addr.aux as usize];
    if slot.size < 24 || slot.is_indirect_ret || slot.alias != tag.alias {
        return None;
    }
    let val = |src| tag_on_edge(f, src, join, tag, f.ty(cond));
    let (full, empty) = match (val(p)?, val(q)?) {
        (1, 0) => (p, q),
        (0, 1) => (q, p),
        _ => return None,
    };
    let lanes = payload(f, full, ok.block, tag)?;
    f.recompute_uses_in(rpo);
    if f.inst(cond).uses != 1 {
        return None;
    }
    f.set_term(empty, Terminator::Goto(fail));
    f.set_term(join, Terminator::Goto(ok));
    f.mark_dead(cond);
    for (dst, src) in lanes {
        *f.inst_mut(dst) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, src.0, 0);
    }
    Some(())
}

pub(super) fn fold(f: &mut Function) -> bool {
    if !cfg!(target_endian = "little") || !f.slots.iter().any(|s| s.size >= 24) {
        return false;
    }
    let mut cfg = None;
    for i in 1..f.blocks.len() {
        let b = &f.blocks[i];
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = b.term
        else {
            continue;
        };
        if b.insts.as_slice() != [cond] {
            continue;
        }
        let tag = f.inst(cond);
        if tag.op != Opcode::Load || !tag.alias.is_local() || tag.is_pinned() || tag.is_dead() {
            continue;
        }
        let (preds, rpo) = cfg.get_or_insert_with(|| (f.predecessors(), f.compute_rpo()));
        if rewrite(f, BlockId(i as u32), then_target, else_target, preds, rpo).is_some() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
