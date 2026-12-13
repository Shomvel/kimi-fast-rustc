//! Forward a wide Result through a representation-preserving branch adapter.
//!
//! A by-address `?` can copy Result into an argument, call Try::branch, then
//! immediately inspect ControlFlow. Prove the adapter's effects from its S-IR:
//! one edge preserves the whole value; the other preserves a tag and
//! an optional field or prefix. Only redirect reads proved defined on their edge.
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

#[path = "result_adapter.rs"]
mod adapter;
use adapter::summarize;

struct Adapter {
    bytes: u32,
    tag: u64,
    payload: Option<Payload>,
}

enum Payload {
    // Whole success value; on failure only the prefix and trailing tag survive.
    Whole { offset: u32, prefix: u32 },
    // Load in the adapter. Its type must agree with the caller's read.
    Field(ValueId),
    // A scalarized aggregate copied as consecutive unsigned words.
    Words(u8),
    // Typed aggregate copied directly between the two field projections.
    Bytes { field: ValueId, size: u32 },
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

fn payload_load(f: &Function, base: ValueId, field: ValueId, load: ValueId) -> bool {
    let r = f.inst(load);
    typed_field(f, base, field, 8, load)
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

// The error edge is either "not the success tag" (a word at zero)
// or "the error tag" (a narrow tag after the error prefix).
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
        || r.a != tag.0
        || !then_target.args.is_empty()
        || !else_target.args.is_empty()
        || then_target.block == else_target.block
    {
        return None;
    }
    let key = ValueId(r.b);
    let value = match decode_binop(r.aux) {
        BinaryOp::Ne if word(f, tag) => literal(f, key)?,
        BinaryOp::Eq
            if f.ty(tag) == f.ty(key)
                && f.inst(key).op == Opcode::Const
                && matches!(f.types.shape(f.ty(tag)), TypeShape::Int { width, signed: false } if width.bits(64) == 32) =>
        {
            u64::from(u32::try_from(scalar_const_u64(f, key)?).ok()?)
        }
        _ => return None,
    };
    Some((
        value,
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

fn word_field(f: &Function, base: ValueId, field: ValueId, count: u8) -> bool {
    aggregate_field(f, base, field, u32::from(count) * 8)
}

fn aggregate_field(f: &Function, base: ValueId, field: ValueId, size: u32) -> bool {
    let r = f.inst(field);
    r.op == Opcode::FieldAddr
        && !r.is_pinned()
        && r.a == base.0
        && r.aux == 8
        && matches!(*f.types.shape(f.ty(field)), TypeShape::PlaceAddress { pointee }
            if f.types.size_align(pointee).is_some_and(|l| l.size == u64::from(size) && l.align <= 8))
}

fn typed_field(f: &Function, base: ValueId, field: ValueId, offset: u32, data: ValueId) -> bool {
    let r = f.inst(field);
    r.op == Opcode::FieldAddr
        && r.a == base.0
        && r.aux == offset
        && !r.is_pinned()
        && matches!(*f.types.shape(f.ty(field)), TypeShape::PlaceAddress { pointee } if pointee == f.ty(data))
}

enum Reads {
    Whole { field: ValueId, send: ValueId },
    Bytes(ValueId),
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

fn adapter_body<'a>(
    f: &Function,
    call: ValueId,
    callees: &'a dyn CalleeProvider,
) -> Option<&'a Function> {
    let decl = &f.callees[f.inst(call).aux as usize];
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
    callees.get_body(sym)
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
    let next = tail.next()?;
    let projection = (f.inst(next).op == Opcode::FieldAddr).then_some(next);
    let end = if projection.is_some() {
        tail.next()?
    } else {
        next
    };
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
    if tail.next()? != arg || tail.next()? != out {
        return None;
    }
    let producer = tail.next()?;
    let p = f.inst(producer);
    if p.op != Opcode::Call || p.uses != 0 {
        return None;
    }

    let body = adapter_body(f, call, callees)?;
    let adapter = summarize(body)?;
    let bytes = adapter.bytes;
    let residual_bytes = match (&adapter.payload, projection) {
        (Some(Payload::Whole { offset, prefix }), Some(field)) => {
            let r = f.inst(tag);
            if r.op != Opcode::Load
                || r.is_pinned()
                || r.a != field.0
                || r.aux != 0
                || f.inst(field).uses != 1
                || !typed_field(f, out, field, *offset, tag)
                || word(f, tag)
            {
                return None;
            }
            *prefix
        }
        (Some(Payload::Whole { .. }), _) => return None,
        (_, None) if loads(f, tag, out, 0) => bytes,
        _ => return None,
    };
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
        // Other by-value arguments may be staged after taking src's
        // address. Its only two uses are the producer and init above.
        if tail
            .find(|&v| v == src || !matches!(f.inst(v).op, Opcode::SlotAddr | Opcode::CopyBytes))?
            != src
        {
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
            Payload::Whole { .. } => {
                let send = short
                    .insts
                    .iter()
                    .copied()
                    .find(|&v| !matches!(f.inst(v).op, Opcode::SlotAddr | Opcode::Const))?;
                let (to, from) = copy(f, send, bytes)?;
                if from != out || local(f, to, bytes)? == source {
                    return None;
                }
                Some(Reads::Whole {
                    field: projection?,
                    send,
                })
            }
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
            Payload::Bytes {
                field: source_field,
                size,
            } => {
                let (to, from) = copy(f, reads.next()?, size)?;
                let TypeShape::PlaceAddress { pointee: expected } =
                    *body.types.shape(body.ty(source_field))
                else {
                    return None;
                };
                let TypeShape::PlaceAddress { pointee } = *f.types.shape(f.ty(field)) else {
                    return None;
                };
                if from != field
                    || f.inst(field).uses != 1
                    || !aggregate_field(f, out, field, size)
                    || !matches!(f.types.shape(pointee), TypeShape::Adt { .. })
                    || f.types.shape(pointee) != body.types.shape(expected)
                    || local(f, to, size)? == source
                {
                    return None;
                }
                Some(Reads::Bytes(field))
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
    let (to, from) = copy(f, residual, residual_bytes)?;
    if from != out || local(f, to, residual_bytes)? == source {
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
        if let Some(Reads::Whole { field, send }) = self.payload {
            let offset = f.inst(field).aux;
            f.inst_mut(self.tag).aux = offset;
            f.inst_mut(field).mark_dead();
            self.redirect_copy(f, send);
        } else if let Some(Reads::Bytes(field)) = self.payload {
            let r = f.inst_mut(field);
            r.a = self.src.0;
            r.alias = alias;
        } else if let Some(Reads::Words(field, words)) = &self.payload {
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
        self.redirect_copy(f, self.residual);

        // Extend the producer slot through the successor reads. Compaction
        // drops storage markers of the two retired places.
        for addr in [self.arg, self.out] {
            f.retire_slot(SlotId(f.inst(addr).aux));
        }
        for v in [self.arg, self.out, self.init, self.call, self.end] {
            f.inst_mut(v).mark_dead();
        }
    }

    fn redirect_copy(&self, f: &mut Function, v: ValueId) {
        let r = f.inst(v);
        let args = f.extra_slice(r.a, r.b);
        let (start, _) = f.push_extra(&[args[0], self.src.0, args[2]]);
        let copy = f.inst_mut(v);
        copy.a = start;
        copy.flags &= !(inst_flags::TYPED_COPY | inst_flags::MOVED_SOURCE);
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
            checked::specialize(f, &sites, &addresses, callees);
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
