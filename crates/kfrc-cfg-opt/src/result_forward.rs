//! Forward a wide Result through a representation-preserving branch adapter.
//!
//! A by-address `?` can copy Result into an argument, call Try::branch, then
//! immediately inspect ControlFlow. Prove the adapter's effects from its S-IR:
//! on one edge it preserves the tag and at most one field; on the other
//! it preserves all bytes. Only redirect reads proved defined on their edge.
//! This needs neither a Rust enum layout assumption nor an inlining budget.

use crate::forward::{CalleeProvider, compact_live_slots};
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::BlockId;
use kfrc_cfg_ir::ir::{
    BlockData, Function, Opcode, SlotId, Terminator, ValueId, decode_binop, inst_flags,
};
use kfrc_cfg_ir::pointer::scalar_const_u64;

#[path = "checked_result.rs"]
mod checked;

struct Adapter {
    bytes: u32,
    tag: u64,
    payload: Option<Payload>,
}

enum Payload {
    // Load in the adapter. Its type must agree with the caller's read.
    Field(ValueId),
    // A scalarized aggregate copied as consecutive unsigned words.
    Words(u8),
}

fn word(f: &Function, v: ValueId) -> bool {
    matches!(f.types.shape(f.ty(v)), TypeShape::Int { width, signed: false } if width.bits(64) == 64)
}

fn literal(f: &Function, v: ValueId) -> Option<u64> {
    (f.inst(v).op == Opcode::Const && word(f, v)).then_some(())?;
    scalar_const_u64(f, v)
}

fn loads(f: &Function, v: ValueId, base: ValueId, offset: u32) -> bool {
    let r = f.inst(v);
    r.op == Opcode::Load && !r.is_pinned() && r.a == base.0 && r.aux == offset && word(f, v)
}

fn stores(f: &Function, v: ValueId, base: ValueId, offset: u32, data: ValueId) -> bool {
    let r = f.inst(v);
    r.op == Opcode::Store && r.a == base.0 && r.aux == offset && r.b == data.0
}

fn field_at_eight(f: &Function, base: ValueId, field: ValueId, data: ValueId) -> bool {
    let r = f.inst(field);
    r.op == Opcode::FieldAddr
        && !r.is_pinned()
        && r.a == base.0
        && r.aux == 8
        && matches!(*f.types.shape(f.ty(field)), TypeShape::PlaceAddress { pointee } if pointee == f.ty(data))
}

fn payload_load(f: &Function, base: ValueId, field: ValueId, load: ValueId) -> bool {
    let r = f.inst(load);
    field_at_eight(f, base, field, load)
        && r.op == Opcode::Load
        && !r.is_pinned()
        && r.a == field.0
        && r.aux == 0
}

fn copy(f: &Function, v: ValueId, bytes: u32) -> Option<(ValueId, ValueId)> {
    let r = f.inst(v);
    if r.op != Opcode::CopyBytes || r.aux != 1 || r.uses != 0 {
        return None;
    }
    let &[dst, src, len] = f.extra_slice(r.a, r.b) else {
        return None;
    };
    (literal(f, ValueId(len))? == u64::from(bytes)).then_some((ValueId(dst), ValueId(src)))
}

// `load tag != K ? full : short`, with no edge arguments.
fn split<'a>(
    f: &'a Function,
    b: &BlockData,
    tag: ValueId,
    cmp: ValueId,
) -> Option<(u64, &'a BlockData, &'a BlockData)> {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = b.term
    else {
        return None;
    };
    let r = f.inst(cmp);
    if cond != cmp
        || r.op != Opcode::BinOp
        || decode_binop(r.aux) != BinaryOp::Ne
        || r.a != tag.0
        || !then_target.args.is_empty()
        || !else_target.args.is_empty()
        || then_target.block == else_target.block
    {
        return None;
    }
    Some((
        literal(f, ValueId(r.b))?,
        &f.blocks[then_target.block.index()],
        &f.blocks[else_target.block.index()],
    ))
}

fn slot_addr(f: &Function, addr: ValueId, bytes: u32) -> Option<SlotId> {
    let r = f.inst(addr);
    if r.op != Opcode::SlotAddr {
        return None;
    }
    let slot = &f.slots[r.aux as usize];
    (slot.size == bytes && slot.align >= 8).then_some(SlotId(r.aux))
}

fn local(f: &Function, addr: ValueId, bytes: u32) -> Option<SlotId> {
    let slot = slot_addr(f, addr, bytes)?;
    (!f.slots[slot.index()].is_indirect_ret).then_some(slot)
}

// An aggregate success value can be assembled in a second local, then
// copied out at the join. Both arms must define that very same local.
fn staged_payload(
    f: &Function,
    bytes: u32,
    tmp: ValueId,
    out: ValueId,
    key: u64,
    [short, full, join]: [&BlockData; 3],
) -> Option<ValueId> {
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
    let layout = f.types.size_align(f.ty(load))?;
    if slot == local(f, tmp, bytes)?
        || f.slots[slot.index()].ty != pointee
        || slot_addr(f, err, bytes)? != slot
        || slot_addr(f, result, bytes)? != slot
        || !matches!(f.types.shape(f.ty(load)), TypeShape::Adt { .. })
        || layout.size == 0
        || layout.size > u64::from(bytes - 8)
        || layout.align > 8
        || !payload_load(f, tmp, src, load)
        || !field_at_eight(f, stage, dst, load)
        || !stores(f, write, dst, 0, load)
        || literal(f, k)? != key
        || !stores(f, tag, stage, 0, k)
        || copy(f, save, bytes)? != (err, tmp)
        || copy(f, send, bytes)? != (out, result)
    {
        return None;
    }
    Some(load)
}

fn word_field(f: &Function, base: ValueId, field: ValueId, count: u8) -> bool {
    let r = f.inst(field);
    r.op == Opcode::FieldAddr
        && !r.is_pinned()
        && r.a == base.0
        && r.aux == 8
        && matches!(*f.types.shape(f.ty(field)), TypeShape::PlaceAddress { pointee }
            if f.types.size_align(pointee).is_some_and(|l| l.size == u64::from(count) * 8 && l.align <= 8))
}

fn summarize(f: &Function) -> Option<Adapter> {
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
        || !loads(f, tag, input, 0)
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

    if !join.insts.is_empty() {
        let load = staged_payload(f, bytes, tmp, out, key, [short, full, join])?;
        return Some(Adapter {
            bytes,
            tag: key,
            payload: Some(Payload::Field(load)),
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

enum Reads {
    Field(ValueId, ValueId),
    Words(ValueId, Vec<ValueId>),
}

struct Site {
    bb: BlockId,
    producer: ValueId,
    src: ValueId,
    arg: ValueId,
    out: ValueId,
    init: ValueId,
    call: ValueId,
    end: ValueId,
    tag: ValueId,
    payload: Option<Reads>,
    residual: ValueId,
}

fn site(
    f: &Function,
    bb: BlockId,
    b: &BlockData,
    callees: &dyn CalleeProvider,
    addresses: &[u8],
    incoming: &[u8],
) -> Option<Site> {
    let Terminator::Branch {
        then_target,
        else_target,
        ..
    } = b.term
    else {
        return None;
    };
    if incoming[then_target.block.index()] != 1 {
        return None;
    }
    // Constants (including size and niche) may already have been commoned.
    let mut tail = b
        .insts
        .iter()
        .rev()
        .copied()
        .filter(|&v| f.inst(v).op != Opcode::Const);
    let cmp = tail.next()?;
    let tag = tail.next()?;
    let end = tail.next()?;
    let call = tail.next()?;
    let r = f.inst(call);
    if r.op != Opcode::Call
        || r.uses != 0
        || f.inst(end).op != Opcode::StorageDead
        || f.inst(end).uses != 0
    {
        return None;
    }
    let &[out, arg] = f.extra_slice(r.a, r.b) else {
        return None;
    };
    let (out, arg) = (ValueId(out), ValueId(arg));
    let init = tail.next()?;
    if tail.next()? != arg || tail.next()? != out || !loads(f, tag, out, 0) {
        return None;
    }
    let producer = tail.next()?;
    let p = f.inst(producer);
    if p.op != Opcode::Call || p.uses != 0 {
        return None;
    }

    let decl = &f.callees[r.aux as usize];
    let sym = &decl.symbol;
    if decl.atomic_kind.is_some()
        || decl.abi.c_variadic
        || sym == &f.symbol
        || callees.is_no_inline(sym)
        || callees.is_cold_preserve_most(sym)
        || callees.protect_exported_sole_wrappers(sym)
        || !callees.are_target_features_compatible(&f.symbol, sym)
    {
        return None;
    }
    let body = callees.get_body(sym)?;
    let adapter = summarize(body)?;
    let bytes = adapter.bytes;
    let (dst, src) = copy(f, init, bytes)?;
    if dst != arg
        || f.extra_slice(p.a, p.b).first() != Some(&src.0)
        || f.ty(producer) != f.ty(src)
        || f.ty(arg) != f.ty(src)
        || f.ty(call) != f.ty(out)
    {
        return None;
    }

    // All three places must be private. Count *every* use, including address
    // escapes, edge arguments and reads of possibly undefined success padding.
    let source = local(f, src, bytes)?;
    let temp = local(f, arg, bytes)?;
    let flow = local(f, out, bytes)?;
    for (slot, param) in [(source, body.param_values[1]), (flow, body.param_values[0])] {
        let TypeShape::PlaceAddress { pointee } = *body.types.shape(body.ty(param)) else {
            return None;
        };
        if f.types.shape(f.slots[slot.index()].ty) != body.types.shape(pointee) {
            return None;
        }
    }
    if f.inst(end).aux != source.0
        || [source, temp, flow]
            .iter()
            .any(|s| addresses[s.index()] != 1)
        || src == arg
        || src == out
        || arg == out
        || f.inst(src).uses != 2
        || f.inst(arg).uses != 2
        || f.inst(out).uses != 3 + u8::from(adapter.payload.is_some())
    {
        return None;
    }
    let (key, full, short) = split(f, b, tag, cmp)?;
    if key != adapter.tag {
        return None;
    }
    // In a cyclic caller require a fresh local immediately before the
    // producer on every visit. The success load and residual copy are
    // first on single-entry edges, before any possible backedge.
    if f.has_loops {
        if tail.next()? != src {
            return None;
        }
        let live = f.inst(tail.next()?);
        if live.op != Opcode::StorageLive || live.aux != source.0 {
            return None;
        }
    }
    let payload = if let Some(read) = adapter.payload {
        // Unit success can join unrelated paths: we don't touch that block.
        if incoming[else_target.block.index()] != 1 {
            return None;
        }
        let (&field, rest) = short.insts.split_first()?;
        let mut reads = rest
            .iter()
            .copied()
            .filter(|&v| f.inst(v).op != Opcode::Const);
        match read {
            Payload::Field(read) => {
                let load = reads.next()?;
                if f.inst(field).uses != 1 || !payload_load(f, out, field, load) {
                    return None;
                }
                if word(body, read) {
                    if !word(f, load) {
                        return None;
                    }
                } else if f.types.shape(f.ty(load)) != body.types.shape(body.ty(read))
                    || f.types.size_align(f.ty(load)) != body.types.size_align(body.ty(read))
                {
                    return None;
                }
                Some(Reads::Field(field, load))
            }
            Payload::Words(count) => {
                if f.inst(field).uses != count || !word_field(f, out, field, count) {
                    return None;
                }
                let mut words = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let v = reads.next()?;
                    if !loads(f, v, field, u32::from(i) * 8) {
                        return None;
                    }
                    words.push(v);
                }
                Some(Reads::Words(field, words))
            }
        }
    } else {
        None
    };

    let residual = full
        .insts
        .iter()
        .copied()
        .find(|&v| !matches!(f.inst(v).op, Opcode::SlotAddr | Opcode::Const))?;
    let (to, from) = copy(f, residual, bytes)?;
    if from != out || local(f, to, bytes)? == source {
        return None;
    }
    Some(Site {
        bb,
        producer,
        src,
        arg,
        out,
        init,
        call,
        end,
        tag,
        payload,
        residual,
    })
}

impl Site {
    fn apply(&self, f: &mut Function) {
        let alias = f.ptr_access_alias(self.src);
        let tag = f.inst_mut(self.tag);
        tag.a = self.src.0;
        tag.alias = alias;
        if let Some(Reads::Words(field, words)) = &self.payload {
            f.inst_mut(*field).mark_dead();
            for &v in words {
                let r = f.inst_mut(v);
                r.a = self.src.0;
                r.aux += 8;
                r.alias = alias;
            }
        } else if let Some(Reads::Field(field, load)) = self.payload {
            if word(f, load) {
                f.inst_mut(field).mark_dead();
                let r = f.inst_mut(load);
                r.a = self.src.0;
                r.aux = 8;
            } else {
                // Keep the aggregate's typed projection for downstream
                // discriminant and variant-payload reads.
                let r = f.inst_mut(field);
                r.a = self.src.0;
                r.alias = alias;
            }
            f.inst_mut(load).alias = alias;
        }
        // Preserve the residual transfer and its destination alias, but the
        // source is now a different type. It is no longer a typed move.
        let r = f.inst(self.residual);
        let args = f.extra_slice(r.a, r.b);
        let (start, _) = f.push_extra(&[args[0], self.src.0, args[2]]);
        let copy = f.inst_mut(self.residual);
        copy.a = start;
        copy.flags &= !(inst_flags::TYPED_COPY | inst_flags::MOVED_SOURCE);

        // Extend the producer slot through the successor reads. Compaction
        // drops storage markers of the two retired places.
        for addr in [self.arg, self.out] {
            f.retire_slot(SlotId(f.inst(addr).aux));
        }
        for v in [self.arg, self.out, self.init, self.call, self.end] {
            f.inst_mut(v).mark_dead();
        }
    }
}

pub(super) fn run(f: &mut Function, callees: &dyn CalleeProvider) -> u32 {
    if f.blocks.len() < 3 || f.slots.len() < 4 {
        return 0;
    }
    if !f
        .slots
        .iter()
        .any(|s| s.size >= 24 && f.types.semantic().result_err(s.ty).is_some())
    {
        return 0;
    }
    let mut incoming = vec![0u8; f.blocks.len()];
    incoming[0] = 1;
    let mut addresses = vec![0u8; f.slots.len()];
    for b in &f.blocks {
        b.term.for_each_target(|t| {
            let n = &mut incoming[t.block.index()];
            *n = n.saturating_add(1);
        });
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() {
                return 0;
            }
            if r.op == Opcode::SlotAddr {
                let n = &mut addresses[r.aux as usize];
                *n = n.saturating_add(1);
            }
        }
    }
    f.recompute_uses();
    let sites: Vec<_> = f
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| site(f, BlockId(i as u32), b, callees, &addresses, &incoming))
        .collect();
    let count = sites.len() as u32;
    if count != 0 {
        for plan in &sites {
            plan.apply(f);
        }
        if !f.has_loops {
            checked::specialize(f, &sites, callees);
        }
        f.slot_single_block_lifetime.clear();
        compact_live_slots(f);
        f.bump_mem_epoch();
        f.bump_def_epoch();
        f.recompute_uses();
        f.analyze_cfg_and_escapes();
    }
    count
}

#[cfg(test)]
#[path = "result_forward_tests.rs"]
mod tests;
