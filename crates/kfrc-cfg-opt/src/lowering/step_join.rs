//! An iterator may merge several next pointers, then recover the number
//! of bytes consumed by comparing the old and new remaining lengths.
//! For every incoming edge that supplies base + step, in word arithmetic:
//!
//! `index + (len - ((base + len) - (base + step))) = index + step`
//!
//! Merge the updated indices instead. No pointer is ever dereferenced by
//! this transformation and no assumption about the scanned data is needed.
use super::range_table::op;
use crate::reducers::emit_scalar_const;
use kfrc_body::{BinaryOp, CastKind, TypeShape};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{
        BlockId, DomTree, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_cast,
    },
};

fn word(f: &Function, v: ValueId) -> bool {
    matches!(f.types.shape(f.ty(v)),TypeShape::Int{width,signed:false} if width.bits(64)==64)
}
fn sub(f: &Function, v: ValueId) -> Option<(ValueId, ValueId)> {
    op(f, v, BinaryOp::Sub).or_else(|| op(f, v, BinaryOp::SubUnchecked))
}

// Strip only identity casts, retaining the actual pointer producer.
fn origin(f: &Function, mut v: ValueId) -> Option<ValueId> {
    for _ in 0..5 {
        let r = f.inst(v);
        if r.is_dead() || r.is_pinned() || f.scalar_int_info(f.ty(v))?.0 != 64 {
            return None;
        }
        if r.op == Opcode::Cast
            && matches!(decode_cast(r.aux), CastKind::IntToInt | CastKind::PtrToPtr)
        {
            v = ValueId(r.a);
        } else {
            return Some(v);
        }
    }
    None
}

struct Step {
    sum: ValueId,
    consumed: [ValueId; 3],
    index: ValueId,
    param: ValueId,
    lane: usize,
    base: ValueId,
}

fn candidate(f: &Function, bb: BlockId, sum: ValueId) -> Option<Step> {
    let (index, delta) = op(f, sum, BinaryOp::Add)?;
    let (len, rest) = sub(f, delta)?;
    let (limit, next) = sub(f, rest)?;
    let param = origin(f, next)?;
    let lane = f.blocks[bb.index()]
        .params
        .iter()
        .position(|&p| p == param)?;
    if ![index, delta, len, rest, limit, next]
        .into_iter()
        .all(|v| f.ty(v) == f.ty(sum))
        || !word(f, sum)
        || !word(f, param)
        || f.inst(index).op != Opcode::BlockParam
        || ![param, next, rest, delta]
            .into_iter()
            .all(|v| f.inst(v).uses == 1)
    {
        return None;
    }
    // No intermediate cast of the incoming pointer may remain live.
    if next != param && f.inst(next).a != param.0 {
        return None;
    }
    let end = f.inst(origin(f, limit)?);
    if end.op != Opcode::IndexAddr || end.aux != 1 || end.b != len.0 {
        return None;
    }
    let base = origin(f, ValueId(end.a))?;
    Some(Step {
        sum,
        consumed: [delta, rest, next],
        index,
        param,
        lane,
        base,
    })
}

fn on_edge(f: &Function, bb: BlockId, pred: BlockId, step: &Step) -> Option<u32> {
    let b = &f.blocks[pred.index()];
    if b.is_feature_guard || b.required_features != f.blocks[bb.index()].required_features {
        return None;
    }
    let edge = match b.term {
        Terminator::Goto(t) if t.block == bb => t,
        Terminator::Branch {
            then_target: t,
            else_target: e,
            ..
        } if (t.block == bb) != (e.block == bb) => {
            if t.block == bb {
                t
            } else {
                e
            }
        }
        _ => return None,
    };
    let value = *f.edge_arg_slice(edge.args).get(step.lane)?;
    let r = f.inst(origin(f, value)?);
    (r.op == Opcode::FieldAddr
        && (1..=127).contains(&r.aux)
        && origin(f, ValueId(r.a))? == step.base)
        .then_some(r.aux)
}

fn apply(f: &mut Function, bb: BlockId, s: Step) -> Option<()> {
    let (dom, preds) = DomTree::build_with_predecessors(f);
    let incoming = &preds[bb.index()];
    if !(2..=8).contains(&incoming.len()) {
        return None;
    }
    let header = BlockId(f.inst(s.index).a);
    if header == bb || !dom.dominates(header, bb) {
        return None;
    }
    let mut arms = Vec::with_capacity(incoming.len());
    for &p in incoming {
        // A backedge can refer to an older version of the base pointer.
        if dom.dominates(bb, p) || !dom.dominates(header, p) {
            return None;
        }
        arms.push((p, on_edge(f, bb, p, &s)?));
    }
    let ty = f.ty(s.sum);
    for (p, n) in arms {
        let d = emit_scalar_const(f, p, u64::from(n), ty);
        // This add may execute before a conditional branch. Never copy
        // unchecked flags to an expression on a speculative path.
        let sum = f.append_inst(
            p,
            InstRec::binop(BinaryOp::Add, false, s.index.0, d.0),
            ty,
            ValueFact::Unknown,
        );
        let mut term = f.blocks[p.index()].term.clone();
        term.for_each_target_mut(|t| {
            if t.block == bb {
                let mut args = f.edge_arg_slice(t.args).to_vec();
                args[s.lane] = sum;
                t.args = f.push_edge_args(&args);
            }
        });
        f.set_term(p, term);
    }
    // All uses of the old distance expression were proven unique. Its
    // optional pointer cast is invalid once the phi becomes an index.
    for v in s.consumed {
        if v != s.param {
            f.mark_dead(v);
        }
    }
    f.set_ty(s.param, ty);
    f.set_fact(s.param, ValueFact::Unknown);
    *f.inst_mut(s.sum) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, s.param.0, 0);
    f.set_fact(s.sum, ValueFact::Unknown);
    f.bump_def_epoch();
    f.recompute_uses_in(&dom.rpo);
    Some(())
}

// Called immediately after LIR cleanup, with fresh use counts.
pub(super) fn fold(f: &mut Function) -> bool {
    if !f.has_loops {
        return false;
    }
    for bi in 1..f.blocks.len() {
        let b = &f.blocks[bi];
        if b.is_feature_guard || b.loop_depth == 0 || b.params.is_empty() || b.insts.len() > 24 {
            continue;
        }
        let bb = BlockId(bi as u32);
        let step = b.insts.iter().find_map(|&v| candidate(f, bb, v));
        if let Some(step) = step
            && apply(f, bb, step).is_some()
        {
            return true;
        }
    }
    false
}

pub(super) mod compare;

#[cfg(test)]
mod tests;
