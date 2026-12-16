//! Thread a known tag past a join that only dispatches on that tag. Both
//! local reloads and scalarized constructor arguments occur after lowering.
//! Other predecessors still execute the original join.
use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, JumpTarget, Opcode, Terminator, ValueId, decode_binop,
};

enum Source {
    Reload(ValueId),
    Argument(usize),
}

struct Guard {
    tag: Source,
    literal: ValueId,
    equal: JumpTarget,
    other: JumpTarget,
}

fn guard(f: &Function, bb: BlockId) -> Option<Guard> {
    let b = &f.blocks[bb.index()];
    if b.is_feature_guard || b.insts.len() > 32 {
        return None;
    }
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = b.term
    else {
        return None;
    };
    if then_target.block == else_target.block || !b.insts.contains(&cond) {
        return None;
    }
    let cmp = f.inst(cond);
    if cmp.op != Opcode::BinOp {
        return None;
    }
    let (equal, other) = match decode_binop(cmp.aux) {
        BinaryOp::Eq => (then_target, else_target),
        BinaryOp::Ne => (else_target, then_target),
        _ => return None,
    };
    if [bb, BlockId(0)].contains(&equal.block) || [bb, BlockId(0)].contains(&other.block) {
        return None;
    }
    let (a, bval) = (ValueId(cmp.a), ValueId(cmp.b));
    let (mut load, literal) = if f.inst(a).op == Opcode::Const {
        (bval, a)
    } else {
        (a, bval)
    };
    let ty = f.ty(literal);
    if f.inst(literal).op != Opcode::Const
        || !matches!(f.types.shape(ty), TypeShape::Int { .. })
        || !matches!(f.scalar_int_info(ty)?.0, 8 | 16 | 32 | 64)
    {
        return None;
    }
    if !b.params.is_empty() {
        let lane = b.params.iter().position(|&v| v == load)?;
        // Lowered tags are often a word compared with an unsigned pointer-sized
        // discriminant. Only the bit pattern matters for equality.
        if !matches!(f.types.shape(f.ty(load)), TypeShape::Int { .. })
            || f.scalar_int_info(f.ty(load)) != f.scalar_int_info(ty)
            || b.params.len() < 2
            || b.insts.iter().any(|&v| {
                let r = f.inst(v);
                !r.is_dead() && (r.is_pinned() || (v != cond && r.op != Opcode::Const))
            })
        {
            return None;
        }
        return Some(Guard {
            tag: Source::Argument(lane),
            literal,
            equal,
            other,
        });
    }
    if f.ty(load) != ty {
        return None;
    }
    // CFG coalescing represents the former join parameter as a Copy.
    if f.inst(load).op == Opcode::Copy {
        load = ValueId(f.inst(load).a);
    }
    let tag = f.inst(load);
    if !b.insts.contains(&load) || f.ty(load) != ty || tag.op != Opcode::Load {
        return None;
    }
    let addr = f.inst(ValueId(tag.a));
    if addr.op != Opcode::SlotAddr || !tag.alias.is_local() {
        return None;
    }
    let slot = &f.slots[addr.aux as usize];
    if slot.is_indirect_ret || slot.alias != tag.alias {
        return None;
    }
    for &v in &b.insts {
        let r = f.inst(v);
        if r.is_dead() {
            continue;
        }
        if r.is_pinned() {
            return None;
        }
        match r.op {
            Opcode::Copy | Opcode::Const => (),
            Opcode::BinOp if v == cond => (),
            Opcode::Load
                if r.a == tag.a
                    && r.alias == tag.alias
                    && matches!(f.types.shape(f.ty(v)), TypeShape::Int { .. })
                    && u64::from(r.aux).checked_add(f.types.size_align(f.ty(v))?.size)?
                        <= u64::from(slot.size) =>
            {
                ()
            }
            _ => return None,
        }
    }
    Some(Guard {
        tag: Source::Reload(load),
        literal,
        equal,
        other,
    })
}

// A successful return often branches on a single byte of its payload.
// Let the success block take that lane explicitly instead of depending
// on a definition in the tag join that this path will skip.
fn branch_lane(f: &Function, bb: BlockId, g: &Guard, preds: &[Vec<BlockId>]) -> Option<usize> {
    let dst = g.equal.block;
    let ok = &f.blocks[dst.index()];
    if !matches!(g.tag, Source::Argument(_))
        || dst == BlockId(0) || dst == bb || preds[dst.index()] != [bb]
        || g.equal.args.len != 0 || !ok.params.is_empty()
        || ok.is_feature_guard || ok.required_features != f.blocks[bb.index()].required_features
    {
        return None;
    }
    let Terminator::Branch { cond, .. } = ok.term else { return None };
    if !matches!(f.types.shape(f.ty(cond)), TypeShape::Int { .. } | TypeShape::Bool)
        || !matches!(f.scalar_int_info(f.ty(cond))?.0, 1 | 8 | 16 | 32 | 64)
    {
        return None;
    }
    f.blocks[bb.index()].params.iter().position(|&v| v == cond)
}

// Every definition we skip must remain available at every surviving use.
// Count uses in the join, on the untaken arm and the forwarded test only.
fn uses_confined(
    f: &Function,
    bb: BlockId,
    g: &Guard,
    preds: &[Vec<BlockId>],
    lane: Option<usize>,
) -> bool {
    let b = &f.blocks[bb.index()];
    let mut counts: HashMap<_, u32> = b
        .insts
        .iter()
        .copied()
        .chain(b.params.iter().copied())
        .filter(|&v| !f.inst(v).is_dead())
        .map(|v| (v, 0))
        .collect();
    let mut count = |v| {
        if let Some(n) = counts.get_mut(&v) {
            *n += 1;
        }
    };
    let Terminator::Branch { cond, .. } = b.term else {
        return false;
    };
    count(cond);
    if let Some(i) = lane {
        count(b.params[i]);
    }
    // Deliberately exclude equal.args: values on the new edge must already
    // dominate the join, not be defined by any instruction we skip.
    for &v in f.edge_arg_slice(g.other.args) {
        count(v);
    }
    for &v in &b.insts {
        if !f.inst(v).is_dead() {
            f.for_each_operand(v, &mut count);
        }
    }
    if preds[g.other.block.index()] == [bb] {
        let other = &f.blocks[g.other.block.index()];
        for &v in &other.insts {
            if !f.inst(v).is_dead() {
                f.for_each_operand(v, &mut count);
            }
        }
        // Other uses (e.g. a return or a further successor) conservatively veto.
    }
    counts.into_iter().all(|(v, n)| {
        let uses = f.inst(v).uses;
        uses != u8::MAX && u32::from(uses) == n
    })
}

pub(super) fn thread(f: &mut Function) -> bool {
    if f.slots.is_empty() && !f.blocks.iter().any(|b| b.params.len() >= 2) {
        return false;
    }
    let mut sites: Vec<_> = f
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(i, _)| {
            let bb = BlockId(i as u32);
            guard(f, bb).map(|g| (bb, g))
        })
        .collect();
    if sites.is_empty() {
        return false;
    }
    // Only reachable instructions contribute to recompute_uses().
    let mut live = vec![false; f.blocks.len()];
    let rpo = f.compute_rpo();
    for &bb in &rpo {
        live[bb.index()] = true;
    }
    sites.retain(|(bb, _)| live[bb.index()]);
    let preds = f.predecessors();
    f.recompute_uses_in(&rpo);
    let mut edits = Vec::new();
    let mut rechecks = Vec::new();
    let mut carried = Vec::new();
    for (bb, g) in sites {
        let lane = branch_lane(f, bb, &g, &preds);
        let before = edits.len();
        if !uses_confined(f, bb, &g, &preds, lane) {
            continue;
        }
        for &p in &preds[bb.index()] {
            let b = &f.blocks[p.index()];
            if !live[p.index()]
                || b.required_features != f.blocks[g.equal.block.index()].required_features
                || b.required_features != f.blocks[bb.index()].required_features
                || b.is_feature_guard
                || p == bb
            {
                continue;
            }
            let target = match b.term {
                Terminator::Goto(t) if t.block == bb => t,
                Terminator::Branch {
                    then_target: a,
                    else_target: z,
                    ..
                } if a.block != z.block && matches!(g.tag, Source::Argument(_)) => {
                    if a.block == bb { a } else { z }
                }
                _ => continue,
            };
            let proven = match g.tag {
                Source::Reload(load) => {
                    let tag = f.inst(load);
                    // The final store and first reload address the identical bytes;
                    // no call, alias write or lifetime transition intervenes.
                    target.args.len == 0
                        && b.insts
                            .iter()
                            .rev()
                            .map(|&v| f.inst(v))
                            .find(|r| !r.is_dead())
                            .is_some_and(|store| {
                                store.op == Opcode::Store
                                    && store.a == tag.a
                                    && store.aux == tag.aux
                                    && store.alias == tag.alias
                                    && ValueId(store.b) == g.literal
                            })
                }
                Source::Argument(lane) => {
                    let args = f.edge_arg_slice(target.args);
                    if args.len() != f.blocks[bb.index()].params.len() {
                        continue;
                    }
                    let arg = args[lane];
                    let r = f.inst(arg);
                    r.op == Opcode::Const
                        && f.ty(arg) == f.ty(f.blocks[bb.index()].params[lane])
                        && matches!((&f.consts[r.aux as usize], &f.consts[f.inst(g.literal).aux as usize]),
                            (ConstData::Scalar(a), ConstData::Scalar(k)) if a == k)
                }
            };
            if proven {
                let payload = lane.map(|i| f.edge_arg_slice(target.args)[i]);
                if let (Some(i), Some(v)) = (lane, payload)
                    && f.ty(v) != f.ty(f.blocks[bb.index()].params[i])
                {
                    continue;
                }
                edits.push((p, target, g.equal, payload));
                if matches!(g.tag, Source::Argument(_))
                    && matches!(b.term, Terminator::Branch { .. })
                {
                    rechecks.push((p, bb));
                }
            }
        }
        if before != edits.len() && let Some(i) = lane {
            carried.push((bb, g.equal, f.blocks[bb.index()].params[i]));
        }
    }
    let changed = !edits.is_empty();
    for (bb, target, source) in carried {
        let param = f.add_block_param(target.block, f.ty(source));
        let args = f.push_edge_args(&[source]);
        f.blocks[bb.index()].term.for_each_target_mut(|t| {
            if *t == target {
                t.args = args;
            }
        });
        let Terminator::Branch { cond, .. } = &mut f.blocks[target.block.index()].term else {
            unreachable!()
        };
        *cond = param;
    }
    for (p, old, mut dest, payload) in edits {
        // Later passes may rewrite one edge in place; give it its own operands.
        if let Some(v) = payload {
            dest.args = f.push_edge_args(&[v]);
        } else if dest.args.len != 0 {
            let args = f.edge_arg_slice(dest.args).to_vec();
            dest.args = f.push_edge_args(&args);
        }
        f.blocks[p.index()].term.for_each_target_mut(|t| {
            if *t == old {
                *t = dest;
            }
        });
    }
    if changed {
        f.bump_cfg_epoch();
        if !rechecks.is_empty() {
            let preds = f.predecessors();
            for (p, join) in rechecks {
                if let Some((cond, other)) = recheck::redundant(f, &preds, p, join) {
                    f.set_term(join, Terminator::Goto(other));
                    f.mark_dead(cond);
                }
            }
        }
        f.recompute_uses();
    }
    changed
}

mod recheck;

#[cfg(test)]
mod tests;
