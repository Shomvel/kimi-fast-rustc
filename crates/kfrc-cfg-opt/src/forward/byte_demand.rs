//! Every read of a private stack byte is an observer. A raw/unknown consumer
//! observes the entire slot. This proof does not require initialized padding
//! and never infers the wrapped type's validity from MaybeUninit.
use super::*;
use kfrc_body::{IntegerWidth, SizeAlign};
use kfrc_cfg_ir::ir::inst_flags::{MOVED_SOURCE, TYPED_COPY};

fn mask(off: u32, width: u32) -> Option<u64> {
    if width == 0 || off.checked_add(width)? > 64 {
        return None;
    }
    Some((u64::MAX >> (64 - width)) << off)
}

pub(super) fn narrow_private_copies(f: &mut Function, rpo: &[BlockId]) {
    if !f
        .insts()
        .iter()
        .any(|r| !r.is_dead() && r.op == Opcode::CopyBytes && r.flags & TYPED_COPY != 0)
    {
        return;
    }
    let mut roots = vec![None; f.num_insts()];
    let mut demand: Vec<u64> = f
        .slots
        .iter()
        .map(|s| {
            if s.is_indirect_ret || s.size > 64 || !s.alias.is_local() {
                u64::MAX
            } else {
                0
            }
        })
        .collect();
    let mut sites = Vec::new();
    for &bb in rpo {
        for &v in &f.blocks[bb.index()].insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::SlotAddr => {
                    roots[v.index()] = Some((r.aux as usize, 0u32));
                }
                Opcode::FieldAddr | Opcode::Copy => {
                    if let Some((slot, off)) = roots[r.a as usize] {
                        if let Some(offset) =
                            off.checked_add(if r.op == Opcode::FieldAddr { r.aux } else { 0 })
                        {
                            roots[v.index()] = Some((slot, offset));
                        } else {
                            demand[slot] = u64::MAX;
                        }
                    }
                }
                Opcode::Load => {
                    if let Some((slot, off)) = roots[r.a as usize] {
                        let bytes = f
                            .types
                            .size_align(f.ty(v))
                            .and_then(|s| u32::try_from(s.size).ok());
                        demand[slot] |= if r.is_pinned() || f.memory_access_alias(r) != f.slots[slot].alias {
                            u64::MAX
                        } else {
                            off.checked_add(r.aux)
                                .and_then(|off| mask(off, bytes?))
                                .unwrap_or(u64::MAX)
                        };
                    }
                }
                Opcode::Store => {
                    if let Some((slot, _)) = roots[r.b as usize] {
                        demand[slot] = u64::MAX;
                    }
                }
                Opcode::CopyBytes if r.flags & TYPED_COPY != 0 && r.aux == 1 && r.b == 3 => {
                    let args = f.extra_slice(r.a, r.b);
                    let (dst, src, n) = (ValueId(args[0]), ValueId(args[1]), ValueId(args[2]));
                    // An outgoing copy is an observer, including copies to callers or raw memory.
                    if let Some((slot, _)) = roots[src.index()] {
                        demand[slot] = u64::MAX;
                    }
                    if let Some((slot, off)) = roots[dst.index()]
                        && f.slots[slot].size <= u64::BITS
                        && let Some(n) = const_scalar_of(f, n)
                        && (2..=64).contains(&n)
                        && off
                            .checked_add(n as u32)
                            .is_some_and(|e| e <= f.slots[slot].size)
                    {
                        sites.push((
                            bb,
                            v,
                            dst,
                            src,
                            slot,
                            off,
                            n as u32,
                            r.flags & MOVED_SOURCE != 0,
                        ));
                    }
                }
                _ => f.for_each_operand(v, |u| {
                    if let Some((slot, _)) = roots[u.index()] {
                        demand[slot] = u64::MAX;
                    }
                }),
            }
        }
        crate::module_opt::for_each_term_operand(f, &f.blocks[bb.index()].term, |u| {
            if let Some((slot, _)) = roots[u.index()] {
                demand[slot] = u64::MAX;
            }
        });
    }
    let mut move_budget = 4;
    for (bb, v, dst, src, slot, off, n, moved) in sites {
        if moved && off == 0 && n == f.slots[slot].size && move_budget > 0 && f.num_insts() <= 256 {
            move_budget -= 1;
            if forward_last_move(f, &roots, bb, v, src, slot) {
                continue;
            }
        }
        if demand[slot] == u64::MAX {
            continue;
        }
        let all = mask(0, n).unwrap();
        let bits = (demand[slot] >> off) & all;
        if bits == all {
            continue;
        }
        let mut plan = Vec::new();
        let mut left = bits;
        while left != 0 && plan.len() < 5 {
            let start = left.trailing_zeros();
            let len = (left >> start).trailing_ones();
            let w = [8u32, 4, 2, 1].into_iter().find(|w| *w <= len).unwrap();
            plan.push((start, w));
            left &= !mask(start, w).unwrap();
        }
        if left != 0 || plan.len() > 4 {
            continue;
        }
        let mut stores = Vec::new();
        let mut insts = Vec::new();
        let src_alias = roots[src.index()]
            .map_or_else(|| f.ptr_access_alias(src), |(s, _)| f.slots[s].alias);
        let dst_alias = f.memory_access_alias(f.inst(v));
        for (at, w) in plan {
            let width = match w {
                8 => IntegerWidth::W64,
                4 => IntegerWidth::W32,
                2 => IntegerWidth::W16,
                _ => IntegerWidth::W8,
            };
            let ty = f.types.intern(
                TypeShape::Int {
                    width,
                    signed: false,
                },
                Some(SizeAlign {
                    size: w.into(),
                    align: w.into(),
                }),
            );
            let read = f.alloc_inst(
                InstRec::new(Opcode::Load, src_alias, at, src.0, 0),
                ty,
                ValueFact::Unknown,
            );
            insts.push(read);
            stores.push(f.alloc_inst(
                InstRec::new(Opcode::Store, dst_alias, at, dst.0, read.0),
                f.ty(v),
                ValueFact::Unknown,
            ));
        }
        insts.extend(stores);
        let block = &mut f.blocks[bb.index()].insts;
        let i = block.iter().position(|&u| u == v).unwrap();
        block.splice(i..=i, insts);
        f.inst_mut(v).mark_dead();
    }
}

// Read a final move directly from its source, only if the destination is read
// exclusively in the straight-line suffix and the source stays unchanged up
// to its last reader. Lifetime markers delimit *this* definition.
fn forward_last_move(
    f: &mut Function,
    roots: &[Option<(usize, u32)>],
    bb: BlockId,
    copy: ValueId,
    src: ValueId,
    dst: usize,
) -> bool {
    let Some((source, 0)) = roots[src.index()] else {
        return false;
    };
    let s = &f.slots[source];
    let d = &f.slots[dst];
    if source == dst
        || s.ty != d.ty
        || s.size != d.size
        || s.is_indirect_ret
        || d.is_indirect_ret
        || !s.alias.is_local()
        || !d.alias.is_local()
    {
        return false;
    }
    let alias = s.alias;
    let mut readers = Vec::new();
    for (bi, block) in f.blocks.iter().enumerate() {
        let mut past = false;
        let mut overwritten = false;
        for &v in &block.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if v == copy {
                past = true;
                continue;
            }
            if matches!(r.op, Opcode::StorageLive | Opcode::StorageDead)
                && (r.aux as usize == source || r.aux as usize == dst)
                && past
            {
                overwritten = true
            }
            let mut valid = true;
            f.for_each_operand(v, |u| {
                let Some((id, off)) = roots.get(u.index()).copied().flatten() else {
                    return;
                };
                if id != source && id != dst {
                    return;
                }
                match r.op {
                    Opcode::FieldAddr | Opcode::Copy
                        if roots.get(v.index()).is_some_and(Option::is_some) => {}
                    Opcode::Load if !r.is_pinned() && f.memory_access_alias(r) == f.slots[id].alias => {
                        if id == dst {
                            let Some(offset) = off.checked_add(r.aux) else {
                                valid = false;
                                return;
                            };
                            if bi != bb.index() || !past || overwritten {
                                valid = false;
                                return;
                            }
                            readers.push((v, offset));
                        }
                    }
                    Opcode::Store if id == source && r.a == u.0 && r.b != u.0 => {
                        if past {
                            overwritten = true
                        }
                    }
                    _ => valid = false,
                }
            });
            if !valid {
                return false;
            }
        }
        let mut escaped = false;
        crate::module_opt::for_each_term_operand(f, &block.term, |u| {
            escaped |= roots
                .get(u.index())
                .copied()
                .flatten()
                .is_some_and(|(i, _)| i == dst || i == source);
        });
        if escaped {
            return false;
        }
    }
    if readers.is_empty() {
        return false;
    }
    for (v, offset) in readers {
        let r = f.inst_mut(v);
        r.a = src.0;
        r.aux = offset;
        r.alias = alias;
    }
    f.mark_dead(copy);
    true
}
