//! Forward a byte prefix from the scalar register that just initialized the
//! source. Keep the original store: ordinary dead-slot DSE decides whether
//! anything else can observe it. All source bytes are captured before writing.
use super::*;
use kfrc_cfg_ir::pointer::trace_slot_offset;

fn producer(f: &Function, insts: &[ValueId], copy: ValueId) -> Option<(ValueId, ValueId, u64)> {
    let r = f.inst(copy);
    let &[dst, src, _] = f.extra_slice(r.a, r.b) else {
        return None;
    };
    let n = const_copy_bytes(f, r)?;
    if !(1..8).contains(&n) {
        return None;
    }
    let (slot, start) = trace_slot_offset(f, ValueId(src))?;
    // Only address calculations can intervene. A store, including an aliased
    // one, a call or a lifetime marker terminates the search.
    let previous = insts.iter().rev().take(12).map(|&v| f.inst(v)).find(|i| {
        !i.is_dead()
            && (i.is_pinned()
                || !matches!(
                    i.op,
                    Opcode::Copy
                        | Opcode::Cast
                        | Opcode::FieldAddr
                        | Opcode::SlotAddr
                        | Opcode::Const
                ))
    })?;
    if previous.op != Opcode::Store {
        return None;
    }
    let (written, off) = trace_slot_offset(f, ValueId(previous.a))?;
    let value = ValueId(previous.b);
    let ty = f.ty(value);
    if written != slot
        || off.checked_add(previous.aux.into())? != start
        || !matches!(f.types.shape(ty), TypeShape::Int { .. })
    {
        return None;
    }
    let bytes = f.types.size_align(ty)?.size;
    if !matches!(bytes, 2 | 4 | 8)
        || n >= bytes
        || f.scalar_int_info(ty)?.0 as u64 != bytes * 8
        || start.checked_add(bytes)? > f.slots[slot.index()].size.into()
    {
        return None;
    }
    Some((ValueId(dst), value, n))
}

pub(crate) fn forward_word_prefixes(f: &mut Function) {
    if !cfg!(target_endian = "little") || f.slots.is_empty() {
        return;
    }
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi]
            .insts
            .iter()
            .any(|&v| f.inst(v).op == Opcode::CopyBytes && !f.inst(v).is_dead())
        {
            continue;
        }
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let mut out = Vec::with_capacity(old.len());
        for (pos, &v) in old.iter().enumerate() {
            let r = f.inst(v);
            if r.is_dead() || r.op != Opcode::CopyBytes {
                out.push(v);
                continue;
            }
            let Some((dst, value, n)) = producer(f, &old[..pos], v) else {
                out.push(v);
                continue;
            };
            let ty = f.ty(value);
            let unit = f.ty(v);
            let domain = f.memory_access_alias(r);
            let mut off = 0;
            // x86-64 is little endian. Each store covers exactly its share of
            // [0, n), including unaligned destinations and page-end prefixes.
            for (bytes, width) in [
                (4, IntegerWidth::W32),
                (2, IntegerWidth::W16),
                (1, IntegerWidth::W8),
            ] {
                if n - off < bytes {
                    continue;
                }
                let part = if off == 0 {
                    value
                } else {
                    let c = f.add_const(ConstData::Scalar(u128::from(off * 8)));
                    let shift = f.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                        ty,
                        ValueFact::Const(off * 8),
                    );
                    let hi = f.alloc_inst(
                        InstRec::binop(BinaryOp::Shr, false, value.0, shift.0),
                        ty,
                        ValueFact::Unknown,
                    );
                    out.extend([shift, hi]);
                    hi
                };
                let narrow = f.types.intern(
                    TypeShape::Int {
                        width,
                        signed: false,
                    },
                    Some(SizeAlign {
                        size: bytes,
                        align: bytes,
                    }),
                );
                let lane = f.alloc_inst(
                    InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        encode_cast(CastKind::IntToInt),
                        part.0,
                        0,
                    ),
                    narrow,
                    ValueFact::Unknown,
                );
                let st = f.alloc_inst(
                    InstRec::new(Opcode::Store, domain, off as u32, dst.0, lane.0),
                    unit,
                    ValueFact::Unknown,
                );
                out.extend([lane, st]);
                off += bytes;
            }
            f.mark_dead(v);
        }
        f.blocks[bi].insts = out;
    }
}

#[cfg(test)]
mod tests;
