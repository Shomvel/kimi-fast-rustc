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

fn candidate(f: &Function, bb: BlockId) -> Option<Sink> {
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
    if load.a != dst {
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
    (use_block != bb && use_block != BlockId(0)).then_some(Sink {
        bb,
        use_block,
        copy,
        tag,
        src: ValueId(src),
    })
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
    for Sink {
        bb,
        use_block,
        copy,
        tag,
        src,
    } in matches
    {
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
