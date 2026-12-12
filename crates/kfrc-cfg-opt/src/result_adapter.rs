//! Prove which bytes of a by-address branch adapter agree with its input.
use super::*;

// An aggregate success value can be assembled in a second local, then
// copied out at the join. Both arms must define that very same local.
fn staged_payload(
    f: &Function,
    bytes: u32,
    tmp: ValueId,
    out: ValueId,
    key: u64,
    [short, full, join]: [&BlockData; 3],
) -> Option<Payload> {
    let &[src, load, stage, dst, write, k, tag] = short.insts.as_slice() else {
        return None;
    };
    let &[err, save] = full.insts.as_slice() else {
        return None;
    };
    let &[result, send] = join.insts.as_slice() else {
        return None;
    };
    // MIR's return local can be the staging slot. Unlike the caller's
    // temporaries it is never retired: we only prove the final copy out.
    let slot = slot_addr(f, stage, bytes)?;
    let TypeShape::PlaceAddress { pointee } = *f.types.shape(f.ty(out)) else {
        return None;
    };
    if slot == local(f, tmp, bytes)?
        || f.slots[slot.index()].ty != pointee
        || slot_addr(f, err, bytes)? != slot
        || slot_addr(f, result, bytes)? != slot
        || literal(f, k)? != key
        || !stores(f, tag, stage, 0, k)
        || copy(f, save, bytes)? != (err, tmp)
        || copy(f, send, bytes)? != (out, result)
    {
        return None;
    }
    if f.inst(write).op == Opcode::CopyBytes {
        let size = u32::try_from(literal(f, load)?).ok()?;
        if size == 0
            || size > bytes - 8
            || !aggregate_field(f, tmp, src, size)
            || !aggregate_field(f, stage, dst, size)
            || f.ty(src) != f.ty(dst)
            || copy(f, write, size)? != (dst, src)
        {
            return None;
        }
        return Some(Payload::Bytes { field: src, size });
    }
    let layout = f.types.size_align(f.ty(load))?;
    if !matches!(f.types.shape(f.ty(load)), TypeShape::Adt { .. })
        || layout.size == 0
        || layout.size > u64::from(bytes - 8)
        || layout.align > 8
        || !payload_load(f, tmp, src, load)
        || !typed_field(f, stage, dst, 8, load)
        || !stores(f, write, dst, 0, load)
    {
        return None;
    }
    Some(Payload::Field(load))
}

fn whole_payload(
    f: &Function,
    bytes: u32,
    tmp: ValueId,
    out: ValueId,
    key: ValueId,
    offset: u32,
    [success, error, join]: [&BlockData; 3],
) -> Option<Payload> {
    let &[stage, save] = success.insts.as_slice() else {
        return None;
    };
    let &[len, err, partial, field, tag] = error.insts.as_slice() else {
        return None;
    };
    let &[result, send] = join.insts.as_slice() else {
        return None;
    };
    let prefix = u32::try_from(literal(f, len)?).ok()?;
    let slot = slot_addr(f, stage, bytes)?;
    let TypeShape::PlaceAddress { pointee } = *f.types.shape(f.ty(out)) else {
        return None;
    };
    if prefix == 0
        || prefix > offset
        || offset > bytes - 4
        || offset % 4 != 0
        || slot == local(f, tmp, bytes)?
        || f.slots[slot.index()].ty != pointee
        || slot_addr(f, err, bytes)? != slot
        || slot_addr(f, result, bytes)? != slot
        || copy(f, save, bytes)? != (stage, tmp)
        || copy(f, partial, prefix)? != (err, tmp)
        || !typed_field(f, err, field, offset, key)
        || !stores(f, tag, field, 0, key)
        || copy(f, send, bytes)? != (out, result)
    {
        return None;
    }
    Some(Payload::Whole { offset, prefix })
}

pub(super) fn summarize(f: &Function) -> Option<Adapter> {
    let &[out, input] = f.param_values.as_slice() else {
        return None;
    };
    if f.blocks.len() != 4 || f.abi.c_variadic || f.ty(out) != f.return_ty {
        return None;
    }
    let TypeShape::PlaceAddress { pointee: result } = *f.types.shape(f.ty(input)) else {
        return None;
    };
    let TypeShape::PlaceAddress { pointee: flow } = *f.types.shape(f.ty(out)) else {
        return None;
    };
    f.types.semantic().result_err(result)?;
    if f.blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|&v| f.inst(v).is_dead())
    {
        return None;
    }
    let layout = f.types.size_align(result)?;
    let bytes = u32::try_from(layout.size).ok()?;
    if f.types.size_align(flow)? != layout || bytes < 24 || bytes % 8 != 0 {
        return None;
    }

    // Exact instruction lists exclude drops, extra writes and other effects.
    let entry = &f.blocks[0];
    let &[tmp, len, init, tag, k, cmp] = entry.insts.as_slice() else {
        return None;
    };
    local(f, tmp, bytes)?;
    let (key, full, short) = split(f, entry, tag, cmp)?;
    if f.inst(len).op != Opcode::Const
        || f.inst(cmp).b != k.0
        || copy(f, init, bytes)? != (tmp, input)
        || f.inst(tag).op != Opcode::Load
        || f.inst(tag).is_pinned()
        || f.inst(tag).a != input.0
    {
        return None;
    }
    let (Terminator::Goto(a), Terminator::Goto(b)) = (&short.term, &full.term) else {
        return None;
    };
    let join = &f.blocks[a.block.index()];
    if a != b || !a.args.is_empty() || !matches!(join.term, Terminator::Return(Some(v)) if v == out)
    {
        return None;
    }

    if !word(f, tag) {
        let offset = f.inst(tag).aux;
        let payload = whole_payload(f, bytes, tmp, out, k, offset, [short, full, join])?;
        return Some(Adapter {
            bytes,
            tag: key,
            payload: Some(payload),
        });
    }
    if f.inst(tag).aux != 0 {
        return None;
    }
    if !join.insts.is_empty() {
        let payload = staged_payload(f, bytes, tmp, out, key, [short, full, join])?;
        return Some(Adapter {
            bytes,
            tag: key,
            payload: Some(payload),
        });
    }
    let (payload, constant, store) = match *short.insts.as_slice() {
        [c, s] => (None, c, s),
        [field, load, c, write, s]
            if word(f, load)
                && payload_load(f, tmp, field, load)
                && stores(f, write, out, 8, load) =>
        {
            (Some(Payload::Field(load)), c, s)
        }
        [field, ref middle @ .., s] if middle.len() >= 5 && middle.len() % 2 == 1 => {
            let n = middle.len() / 2;
            let count = u8::try_from(n).ok()?;
            if count == u8::MAX || n >= bytes as usize / 8 || !word_field(f, tmp, field, count) {
                return None;
            }
            for (i, &load) in middle[..n].iter().enumerate() {
                let offset = i as u32 * 8;
                if !loads(f, load, field, offset)
                    || !stores(f, middle[n + 1 + i], out, offset + 8, load)
                {
                    return None;
                }
            }
            (Some(Payload::Words(count)), middle[n], s)
        }
        _ => return None,
    };
    if literal(f, constant)? != key || !stores(f, store, out, 0, constant) {
        return None;
    }
    // Above the scalar expansion threshold, the residual is normally a
    // single transfer. Its exact extent is the proof, independent of how
    // many machine words the eventual copy will use.
    if let &[send] = full.insts.as_slice() {
        if copy(f, send, bytes)? != (out, tmp) {
            return None;
        }
        return Some(Adapter {
            bytes,
            tag: key,
            payload,
        });
    }
    let words = bytes as usize / 8;
    if full.insts.len() != 2 * words {
        return None;
    }
    for i in 0..words {
        let offset = i as u32 * 8;
        let data = full.insts[i];
        if !loads(f, data, tmp, offset) || !stores(f, full.insts[words + i], out, offset, data) {
            return None;
        }
    }
    Some(Adapter {
        bytes,
        tag: key,
        payload,
    })
}
