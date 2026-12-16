//! Reconstructing the little-endian word that SROA split is a single load
//! on the consuming edge. The tag/short variant can still use its own byte.
use super::*;
use crate::util::const_scalar_of;
use kfrc_body::CastKind;
use kfrc_cfg_ir::ir::{InstRec, ValueFact, decode_cast};

fn unsigned_bits(f: &Function, v: ValueId) -> Option<u8> {
    let ty = f.ty(v);
    let TypeShape::Int {
        width,
        signed: false,
    } = f.types.shape(ty)
    else {
        return None;
    };
    let bits = width.bits(64);
    (matches!(bits, 8 | 16 | 32 | 64) && f.types.size_align(ty)?.size * 8 == u64::from(bits))
        .then_some(bits)
}

// A leaf must be one of the exact loads following this call. Each internal
// node joins zero-extended, adjacent halves, low address first. Recursion
// halves the requested width, so at most eight leaves can be visited.
fn offset(f: &Function, after: &[ValueId], v: ValueId, bits: u8) -> Option<u32> {
    let r = f.inst(v);
    if r.is_dead() || r.is_pinned() || unsigned_bits(f, v)? != bits {
        return None;
    }
    if r.op == Opcode::Load {
        return after.contains(&v).then_some(r.aux);
    }
    if bits < 16 || r.op != Opcode::BinOp || decode_binop(r.aux) != BinaryOp::BitOr {
        return None;
    }
    let shift = ValueId(r.b);
    let sh = f.inst(shift);
    let half = bits / 2;
    if sh.op != Opcode::BinOp
        || decode_binop(sh.aux) != BinaryOp::Shl
        || unsigned_bits(f, shift)? != bits
        || const_scalar_of(f, ValueId(sh.b))? != u64::from(half)
    {
        return None;
    }
    let part = |v| {
        let cast = f.inst(v);
        if cast.op != Opcode::Cast
            || decode_cast(cast.aux) != CastKind::IntToInt
            || unsigned_bits(f, v)? != bits
        {
            return None;
        }
        offset(f, after, ValueId(cast.a), half)
    };
    let lo = part(ValueId(r.a))?;
    let hi = part(ValueId(sh.a))?;
    (lo.checked_add(u32::from(half / 8))? == hi).then_some(lo)
}

pub(super) fn fold(f: &mut Function) {
    if !cfg!(target_endian = "little") {
        return;
    }
    let mut preds = None;
    for bi in 0..f.blocks.len() {
        let head = BlockId(bi as u32);
        let Terminator::Branch {
            then_target,
            else_target,
            ..
        } = f.blocks[bi].term
        else {
            continue;
        };
        if then_target.block == else_target.block || f.blocks[bi].is_feature_guard {
            continue;
        }
        for dst in [then_target.block, else_target.block] {
            let Some((addr, after)) = snapshot(f, head) else {
                break;
            };
            let b = &f.blocks[dst.index()];
            if dst == head
                || dst == BlockId(0)
                || b.is_feature_guard
                || b.required_features != f.blocks[bi].required_features
                || preds.get_or_insert_with(|| f.predecessors())[dst.index()] != [head]
            {
                continue;
            }
            let slot = &f.slots[f.inst(addr).aux as usize];
            let best = b
                .insts
                .iter()
                .enumerate()
                .filter_map(|(pos, &v)| {
                    let r = f.inst(v);
                    if r.op != Opcode::BinOp || decode_binop(r.aux) != BinaryOp::BitOr {
                        return None;
                    }
                    let bits = unsigned_bits(f, v)?;
                    let start = offset(f, after, v, bits)?;
                    let bytes = u32::from(bits / 8);
                    (slot.align >= bytes
                        && start % bytes == 0
                        && start.checked_add(bytes)? <= slot.size)
                        .then_some((bytes, pos, v, start))
                })
                .max_by_key(|&(bytes, ..)| bytes);
            if let Some((_, pos, v, start)) = best {
                // Read at entry, before even a StorageDead or an aliasing store
                // in the successor. No new bytes are accessed on either edge.
                let load = InstRec::new(Opcode::Load, slot.alias, start, addr.0, 0);
                *f.inst_mut(v) = load;
                f.set_fact(v, ValueFact::Unknown);
                f.blocks[dst.index()].insts[..=pos].rotate_right(1);
                f.bump_def_epoch();
                f.bump_mem_epoch();
            }
        }
    }
}
