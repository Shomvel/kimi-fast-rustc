//! Loop-carried SLP: pack four lanes of `a += u32::from(byte); b += a`.
//! Lane order comes from adjacent byte addresses, independent of block parameter order.

use kfrc_body::{BinaryOp, CastKind, Simd128Op as S, TyId, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
    decode_binop, decode_cast, encode_simd_op,
};

mod wide;

const LANES: usize = 4;
const MAX_PARAMS: usize = 64;
const MAX_INSTS: usize = 256;

#[derive(Clone, Copy)]
struct Lane {
    accum: usize,
    sum: usize,
    load: ValueId,
    base: ValueId,
    offset: u64,
    alias: AliasDomain,
}

struct Pack {
    head: BlockId,
    pre: BlockId,
    exit: JumpTarget,
    cond: ValueId,
    self_on_true: bool,
    initial: Vec<ValueId>,
    next: Vec<ValueId>,
    lanes: [Lane; LANES],
}

/// Keep provenance intact: only peel constant FieldAddr steps. In particular,
/// do not trace through integer arithmetic, narrowing casts, or separate roots.
fn byte_address(f: &Function, load: InstRec) -> Option<(ValueId, u64)> {
    let mut ptr = ValueId(load.a);
    let mut offset = u64::from(load.aux);
    for _ in 0..8 {
        if !matches!(
            f.types.shape(f.ty(ptr)),
            TypeShape::RawPointer { .. }
                | TypeShape::Reference { .. }
                | TypeShape::PlaceAddress { .. }
        ) {
            return None;
        }
        let r = f.inst(ptr);
        if r.op != Opcode::FieldAddr {
            return Some((ptr, offset));
        }
        offset = offset.checked_add(u64::from(r.aux))?;
        ptr = ValueId(r.a);
    }
    None
}

fn addend(f: &Function, param: ValueId, update: ValueId) -> Option<ValueId> {
    let r = f.inst(update);
    if r.op != Opcode::BinOp
        || decode_binop(r.aux) != BinaryOp::Add
        || f.scalar_int_info(f.ty(update)) != Some((32, false))
        || f.ty(param) != f.ty(update)
        || f.inst(param).uses != 1
    {
        return None;
    }
    if r.a == param.0 {
        Some(ValueId(r.b))
    } else if r.b == param.0 {
        Some(ValueId(r.a))
    } else {
        None
    }
}

fn match_pack(f: &Function, head: BlockId, preds: &[Vec<BlockId>]) -> Option<Pack> {
    let h = &f.blocks[head.index()];
    if !(2 * LANES..=MAX_PARAMS).contains(&h.params.len())
        || h.insts.len() > MAX_INSTS
        || preds[head.index()].len() != 2
    {
        return None;
    }
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = h.term
    else {
        return None;
    };
    let self_on_true = then_target.block == head;
    let (back, exit) = if self_on_true {
        (then_target, else_target)
    } else {
        (else_target, then_target)
    };
    // A unique exit predecessor lets all outside uses keep their SSA identities as
    // unpack operations at exit entry, where the packed updates dominate them.
    if back.block != head
        || exit.block == head
        || exit.args.len != 0
        || preds[exit.block.index()] != [head]
    {
        return None;
    }
    let pre = *preds[head.index()].iter().find(|&&b| b != head)?;
    let Terminator::Goto(entry) = f.blocks[pre.index()].term else {
        return None;
    };
    let next = f.edge_arg_slice(back.args);
    let initial = f.edge_arg_slice(entry.args);
    if next.len() != h.params.len() || initial.len() != h.params.len() {
        return None;
    }
    // A widened load may move past independent scalar math, never a write, trap or barrier.
    if h.insts.iter().any(|&v| {
        let r = f.inst(v);
        !r.is_dead() && (r.is_pinned() || (r.op == Opcode::BinOp && decode_binop(r.aux).may_trap()))
    }) {
        return None;
    }

    let updates: Vec<_> = h
        .params
        .iter()
        .zip(next)
        .map(|(&p, &v)| h.insts.contains(&v).then(|| addend(f, p, v)).flatten())
        .collect();
    let mut candidates = Vec::new();
    for (accum, cast) in updates.iter().enumerate() {
        let Some(cast) = *cast else { continue };
        let cr = f.inst(cast);
        if cr.op != Opcode::Cast
            || decode_cast(cr.aux) != CastKind::IntToInt
            || cr.uses != 1
            || f.scalar_int_info(f.ty(cast)) != Some((32, false))
            || !h.insts.contains(&cast)
        {
            continue;
        }
        let load = ValueId(cr.a);
        let lr = f.inst(load);
        if lr.op != Opcode::Load
            || lr.is_pinned()
            || lr.uses != 1
            || f.scalar_int_info(f.ty(load)) != Some((8, false))
            || !h.insts.contains(&load)
        {
            continue;
        }
        let Some(sum) = updates.iter().position(|v| *v == Some(next[accum])) else {
            continue;
        };
        let Some((base, offset)) = byte_address(f, lr) else {
            continue;
        };
        candidates.push(Lane {
            accum,
            sum,
            load,
            base,
            offset,
            alias: lr.alias,
        });
    }
    candidates.sort_by_key(|l| (l.base.0, l.offset));
    for slice in candidates.windows(LANES) {
        let lanes: [Lane; LANES] = slice.try_into().ok()?;
        let first = lanes[0];
        if !lanes.iter().enumerate().all(|(i, l)| {
            l.base == first.base
                && l.alias == first.alias
                && first.offset.checked_add(i as u64) == Some(l.offset)
        }) {
            continue;
        }
        let indices = lanes.map(|l| [l.accum, l.sum]);
        let has_index = |i: usize| indices.iter().any(|pair| pair.contains(&i));
        let outputs = indices.map(|pair| pair.map(|i| next[i]));
        let output = |v: ValueId| outputs.iter().any(|pair| pair.contains(&v));
        if output(cond)
            || next
                .iter()
                .enumerate()
                .any(|(i, &v)| !has_index(i) && output(v))
        {
            continue;
        }
        if h.insts.iter().any(|&v| {
            if f.inst(v).is_dead() || outputs.iter().any(|pair| pair[1] == v) {
                return false;
            }
            let mut used = false;
            f.for_each_operand(v, |arg| used |= output(arg));
            used
        }) {
            continue;
        }
        return Some(Pack {
            head,
            pre,
            exit,
            cond,
            self_on_true,
            initial: initial.to_vec(),
            next: next.to_vec(),
            lanes,
        });
    }
    None
}

fn simd(
    f: &mut Function,
    b: BlockId,
    ty: TyId,
    op: S,
    a: ValueId,
    rhs: Option<ValueId>,
) -> ValueId {
    f.append_inst(
        b,
        InstRec::new(
            if rhs.is_some() {
                Opcode::VecBinOp
            } else {
                Opcode::VecUnary
            },
            AliasDomain::NONE,
            encode_simd_op(op),
            a.0,
            rhs.map_or(0, |v| v.0),
        ),
        ty,
        ValueFact::Unknown,
    )
}

fn pack_initial(f: &mut Function, b: BlockId, ty: TyId, vs: [ValueId; LANES]) -> ValueId {
    let mut packed = simd(f, b, ty, S::ScalarToVecZero, vs[LANES - 1], None);
    for &v in vs[..LANES - 1].iter().rev() {
        let shift = simd(f, b, ty, S::Pslldq(4), packed, None);
        let low = simd(f, b, ty, S::ScalarToVecZero, v, None);
        packed = simd(f, b, ty, S::BitOr, shift, Some(low));
    }
    packed
}

fn rewrite(f: &mut Function, m: Pack) -> bool {
    let wide = wide::Countdown::recognize(f, &m);
    let Pack {
        head,
        pre,
        exit,
        cond,
        self_on_true,
        initial,
        next,
        lanes,
    } = m;
    let word = f.ty(next[lanes[0].accum]);
    let vector = f.intern_simd_ty(word, LANES as u16);
    let groups = [lanes.map(|l| l.accum), lanes.map(|l| l.sum)];
    let seeds = groups.map(|indices| pack_initial(f, pre, vector, indices.map(|i| initial[i])));
    let zero_id = f.add_const(ConstData::VecZero);
    let zero = f.append_inst(
        pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, zero_id.0, 0, 0),
        vector,
        ValueFact::Unknown,
    );

    // Rebuild both incoming edges in lockstep with the parameter list.
    let mut entry_args = Vec::new();
    let mut back_args = Vec::new();
    for (i, p) in std::mem::take(&mut f.blocks[head.index()].params)
        .into_iter()
        .enumerate()
    {
        if groups.iter().any(|group| group.contains(&i)) {
            f.inst_mut(p).mark_dead();
        } else {
            f.inst_mut(p).aux = entry_args.len() as u32;
            f.blocks[head.index()].params.push(p);
            entry_args.push(initial[i]);
            back_args.push(next[i]);
        }
    }
    let a = f.add_block_param(head, vector);
    let b = f.add_block_param(head, vector);
    let lr = f.inst(lanes[0].load);
    let four = f.append_inst(
        head,
        InstRec::new(Opcode::Load, lr.alias, lr.aux, lr.a, 0),
        word,
        ValueFact::Unknown,
    );
    let bytes = simd(f, head, vector, S::ScalarToVecZero, four, None);
    let halves = simd(f, head, vector, S::UnpackLo8, bytes, Some(zero));
    let words = simd(f, head, vector, S::UnpackLo16, halves, Some(zero));
    let new_a = simd(f, head, vector, S::Add32, a, Some(words));
    let new_b = simd(f, head, vector, S::Add32, b, Some(new_a));
    let old_exit = std::mem::take(&mut f.blocks[exit.block.index()].insts);
    let updates = groups.map(|indices| indices.map(|i| next[i]));
    f.blocks[head.index()]
        .insts
        .retain(|v| !updates.iter().any(|group| group.contains(v)));
    for (group, source) in updates.into_iter().zip([new_a, new_b]) {
        for (i, v) in group.into_iter().enumerate() {
            let low = if i == 0 {
                source
            } else {
                simd(
                    f,
                    exit.block,
                    vector,
                    S::Psrldq((4 * i) as u8),
                    source,
                    None,
                )
            };
            *f.inst_mut(v) = InstRec::new(
                Opcode::VecUnary,
                AliasDomain::NONE,
                encode_simd_op(S::ExtractLane0),
                low.0,
                0,
            );
            f.blocks[exit.block.index()].insts.push(v);
        }
    }
    f.blocks[exit.block.index()].insts.extend(old_exit);
    entry_args.extend(seeds);
    back_args.extend([new_a, new_b]);
    let args = f.push_edge_args(&entry_args);
    f.blocks[pre.index()].term = Terminator::Goto(JumpTarget { block: head, args });
    let args = f.push_edge_args(&back_args);
    let self_edge = JumpTarget { block: head, args };
    let (then_target, else_target) = if self_on_true {
        (self_edge, exit)
    } else {
        (exit, self_edge)
    };
    f.blocks[head.index()].term = Terminator::Branch {
        cond,
        then_target,
        else_target,
    };
    if let Some(wide) = wide {
        wide.add_prefix(f, head, pre, &entry_args, zero);
        true
    } else {
        false
    }
}

pub(crate) fn run(f: &mut Function) -> bool {
    if !f.has_loops
        || !f
            .blocks
            .iter()
            .any(|b| b.loop_depth != 0 && (2 * LANES..=MAX_PARAMS).contains(&b.params.len()))
    {
        return false;
    }
    f.recompute_uses();
    let preds = f.predecessors();
    let mut changed = false;
    let mut cfg_changed = false;
    for head in 0..f.blocks.len() {
        if let Some(m) = match_pack(f, BlockId(head as u32), &preds) {
            cfg_changed |= rewrite(f, m);
            f.recompute_uses();
            changed = true;
        }
    }
    if cfg_changed {
        f.analyze_cfg_and_escapes();
    }
    changed
}

#[cfg(test)]
mod tests;
