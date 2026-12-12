//! A tag check can precede a copy of the remaining aggregate. If one edge
//! immediately ends the destination's lifetime, only the other edge needs
//! the snapshot. Match before cross-block lifetime markers are erased.
use super::*;

struct Sink {
    bb: BlockId,
    use_block: BlockId,
    copy: ValueId,
    tag: ValueId,
    src: ValueId,
}

enum Plan {
    Sink(Sink),
    Forward { bb: BlockId, copy: ValueId },
}

fn candidate(f: &Function, bb: BlockId) -> Option<Plan> {
    let block = &f.blocks[bb.index()];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = block.term
    else {
        return None;
    };
    let mut tail = block
        .insts
        .iter()
        .rev()
        .copied()
        .filter(|&v| !f.inst(v).is_dead());
    if tail.next()? != cond {
        return None;
    }
    let cmp = f.inst(cond);
    if cmp.op != Opcode::BinOp || !matches!(decode_binop(cmp.aux), BinaryOp::Eq | BinaryOp::Ne) {
        return None;
    }
    let tag = tail.next()?;
    let load = f.inst(tag);
    // The condition may already be available from an earlier block.
    // Only the comparison intervenes between the snapshot and the fork.
    if load.op == Opcode::CopyBytes && !cmp.is_pinned() {
        return Some(Plan::Forward { bb, copy: tag });
    }
    if load.op != Opcode::Load
        || load.is_pinned()
        || ![cmp.a, cmp.b].contains(&tag.0)
        || f.scalar_int_info(f.ty(tag)).is_none()
    {
        return None;
    }
    let copy = tail.next()?;
    let r = f.inst(copy);
    if r.op != Opcode::CopyBytes {
        return None;
    }
    let [dst, src, _] = *f.extra_slice(r.a, r.b) else {
        return None;
    };
    if load.a != dst && load.a != src {
        return None;
    }
    let (to, from) = (f.inst(ValueId(dst)), f.inst(ValueId(src)));
    if to.op != Opcode::SlotAddr || from.op != Opcode::SlotAddr || to.aux == from.aux {
        return None;
    }
    let dst_slot = &f.slots[to.aux as usize];
    let src_slot = &f.slots[from.aux as usize];
    let bytes = const_copy_bytes(f, r)?;
    let width = f.types.size_align(f.ty(tag))?.size;
    if width == 0
        || bytes <= width
        || u64::from(load.aux) + width > bytes
        || bytes > u64::from(dst_slot.size.min(src_slot.size))
        || src_slot.align < dst_slot.align
    {
        return None;
    }
    if load.a == src {
        return Some(Plan::Forward { bb, copy });
    }
    // Before the lifetime ends, neither the copy-to-tag suffix nor the chosen
    // successor can observe, change, or publish a payload byte.
    let dead_first = |target: BlockId| {
        f.blocks[target.index()]
            .insts
            .iter()
            .map(|&v| f.inst(v))
            .find(|r| !r.is_dead())
            .is_some_and(|r| r.op == Opcode::StorageDead && r.aux == to.aux)
    };
    let use_block = match (dead_first(then_target.block), dead_first(else_target.block)) {
        (true, false) => else_target.block,
        (false, true) => then_target.block,
        _ => return None,
    };
    (use_block != bb && use_block != BlockId(0)).then_some(Plan::Sink(Sink {
        bb,
        use_block,
        copy,
        tag,
        src: ValueId(src),
    }))
}

// An inlined producer may copy its entire return place, inspect the
// original tag and read only a few words from the copy on success.
// Forward both single-entry edges before any possible clobber.
fn forward_snapshot(
    f: &mut Function,
    bb: BlockId,
    copy: ValueId,
    preds: &[Vec<BlockId>],
    addresses: &[u8],
) -> Option<()> {
    let b = &f.blocks[bb.index()];
    let Terminator::Branch {
        then_target,
        else_target,
        ..
    } = b.term
    else {
        return None;
    };
    let r = f.inst(copy);
    if r.is_dead() || r.uses != 0 || r.aux != 1 {
        return None;
    }
    let &[dst, src, _] = f.extra_slice(r.a, r.b) else {
        return None;
    };
    let src = ValueId(src);
    let to = f.inst(ValueId(dst));
    let from = f.inst(src);
    if to.op != Opcode::SlotAddr
        || from.op != Opcode::SlotAddr
        || to.aux == from.aux
        || addresses[to.aux as usize] != 1
        || then_target.block == else_target.block
    {
        return None;
    }
    let a = &f.slots[from.aux as usize];
    let d = &f.slots[to.aux as usize];
    let size = const_copy_bytes(f, r)?;
    if d.is_indirect_ret
        || a.align < d.align
        || d.size != a.size
        || size != u64::from(d.size)
        || to.uses == u8::MAX
        || to.uses < 3
    {
        return None;
    }
    for target in [then_target, else_target] {
        if target.block == BlockId(0) || target.block == bb || preds[target.block.index()] != [bb] {
            return None;
        }
    }
    let mut reads = Vec::new();
    let mut sends = Vec::new();
    for target in [then_target, else_target] {
        let mut first = true;
        for &v in &f.blocks[target.block.index()].insts {
            let inst = f.inst(v);
            if inst.is_dead() || matches!(inst.op, Opcode::SlotAddr | Opcode::Const) {
                continue;
            }
            if inst.op == Opcode::CopyBytes && first && inst.aux == 1 {
                // This transfer cannot itself be a planned tag-test snapshot.
                if matches!(
                    f.blocks[target.block.index()].term,
                    Terminator::Branch { .. }
                ) {
                    return None;
                }
                let &[out, src2, len] = f.extra_slice(inst.a, inst.b) else {
                    return None;
                };
                let addr = f.inst(ValueId(out));
                let disjoint = if addr.op == Opcode::SlotAddr {
                    addr.aux != from.aux && addr.aux != to.aux
                } else {
                    !a.is_indirect_ret && f.param_values.contains(&ValueId(out))
                };
                if src2 != dst || !disjoint || const_copy_bytes(f, inst)? > size {
                    return None;
                }
                sends.push((v, out, len));
                break;
            }
            if inst.op != Opcode::Load || inst.a != dst || inst.is_pinned() {
                break;
            }
            if f.types.size_align(f.ty(v))?.size > size.saturating_sub(u64::from(inst.aux)) {
                return None;
            }
            reads.push(v);
            first = false;
        }
    }
    if sends.is_empty()
        || reads.len() + sends.len() + 1 != usize::from(to.uses)
        || (!reads.is_empty() && f.ty(src) != f.ty(ValueId(dst)))
    {
        return None;
    }
    let alias = f.ptr_access_alias(src);
    for v in reads {
        let r = f.inst_mut(v);
        r.a = src.0;
        r.alias = alias;
    }
    for (send, out, len) in sends {
        let (start, _) = f.push_extra(&[out, src.0, len]);
        let r = f.inst_mut(send);
        r.a = start;
        r.flags &=
            !(kfrc_cfg_ir::ir::inst_flags::MOVED_SOURCE | kfrc_cfg_ir::ir::inst_flags::TYPED_COPY);
    }
    f.mark_dead(copy);
    f.recompute_uses();
    Some(())
}

pub(crate) fn sink_discarded_copies(f: &mut Function) {
    if f.slots.len() < 2 {
        return;
    }
    let matches: Vec<_> = (0..f.blocks.len())
        .filter_map(|i| candidate(f, BlockId(i as u32)))
        .collect();
    if matches.is_empty() {
        return;
    }
    let preds = f.predecessors();
    f.recompute_uses();
    let mut addresses = Vec::new();
    for plan in matches {
        let Sink {
            bb,
            use_block,
            copy,
            tag,
            src,
        } = match plan {
            Plan::Sink(sink) => sink,
            Plan::Forward { bb, copy } => {
                if addresses.is_empty() {
                    addresses.resize(f.slots.len(), 0u8);
                    for &v in f.blocks.iter().flat_map(|b| &b.insts) {
                        let r = f.inst(v);
                        if !r.is_dead() && r.op == Opcode::SlotAddr {
                            let n = &mut addresses[r.aux as usize];
                            *n = n.saturating_add(1);
                        }
                    }
                }
                forward_snapshot(f, bb, copy, &preds, &addresses);
                continue;
            }
        };
        if preds[use_block.index()] != [bb] || f.inst(copy).uses != 0 {
            continue;
        }
        let alias = f.ptr_access_alias(src);
        let load = f.inst_mut(tag);
        load.a = src.0;
        load.alias = alias;
        f.blocks[bb.index()].insts.retain(|&v| v != copy);
        f.blocks[use_block.index()].insts.insert(0, copy);
        f.bump_mem_epoch();
        f.bump_def_epoch();
    }
}

#[cfg(test)]
#[path = "discarded_tests.rs"]
mod tests;
