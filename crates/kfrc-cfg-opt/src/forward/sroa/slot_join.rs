//! Split short loop joins of local addresses before classifying slot escapes.
//! Distributing the *uses* onto the incoming paths avoids both a pointer phi
//! and speculative reads of the unselected (possibly uninitialized) slot.

use super::*;

#[cfg(test)]
mod tests;

pub(super) fn split(f: &mut Function, graph: &SlotGraph, stats: &mut ForwardStats) -> bool {
    if !graph.has_loop || PassEnv::get().is_disabled("slot_join") {
        return false;
    }
    let mut counts = None;
    for &join in &graph.dom.rpo {
        let b = &f.blocks[join.index()];
        let [param] = b.params[..] else { continue };
        if b.loop_depth == 0
            || b.infrequent()
            || !matches!(f.types.shape(f.ty(param)), TypeShape::Tuple(_))
        {
            continue;
        }
        let Some(inputs) = inputs(f, graph, join, param) else {
            continue;
        };
        let uses = counts.get_or_insert_with(|| f.use_counts_and_visit(&graph.dom.rpo, |_, _| {}));
        if inputs.iter().any(|&(_, pack)| uses[pack.index()] != 1) {
            continue;
        }
        let Some(region) = region(f, graph, join, param, uses) else {
            continue;
        };
        specialize(f, &region, inputs, param);
        stats.aggregates_folded += 2;
        f.analyze_cfg_and_uses();
        // The predecessor and dominance information is now stale.
        return true;
    }
    false
}

fn inputs(
    f: &Function,
    graph: &SlotGraph,
    join: BlockId,
    param: ValueId,
) -> Option<[(BlockId, ValueId); 2]> {
    let [a, b] = graph.preds[join.index()][..] else {
        return None;
    };
    let mut edges = Vec::new();
    for pred in [a, b] {
        if !graph.reachable[pred.index()] || graph.dom.dominates(join, pred) {
            return None;
        }
        f.blocks[pred.index()].term.for_each_target(|t| {
            if t.block == join
                && let &[v] = f.edge_arg_slice(t.args)
            {
                edges.push((pred, v));
            }
        });
        if a == b {
            break;
        }
    }
    let TypeShape::Tuple(fields) = f.types.shape(f.ty(param)) else {
        return None;
    };
    for &(_, pack) in &edges {
        let r = f.inst(pack);
        if r.op != Opcode::MakeAggregate
            || f.ty(pack) != f.ty(param)
            || r.b as usize != fields.len()
        {
            return None;
        }
        for (&arg, &ty) in f.extra_slice(r.a, r.b).iter().zip(fields) {
            let addr = f.inst(ValueId(arg));
            if addr.op != Opcode::SlotAddr
                || !addr.alias.is_local()
                || f.slots[addr.aux as usize].is_indirect_ret
                || !matches!(
                    f.types.shape(ty),
                    TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                )
                || f.types.size_align(ty)?.size != f.types.size_align(f.ty(ValueId(arg)))?.size
            {
                return None;
            }
        }
    }
    edges.try_into().ok()
}

// Keep growth bounded: one short block, plus a private update block if
// the join guards its writes. No outgoing edge carries a cloned value.
fn region(
    f: &Function,
    graph: &SlotGraph,
    join: BlockId,
    param: ValueId,
    uses: &[u8],
) -> Option<Vec<BlockId>> {
    let mut blocks = vec![join];
    if let Terminator::Branch {
        then_target,
        else_target,
        ..
    } = f.blocks[join.index()].term
    {
        for bb in [then_target.block, else_target.block] {
            let b = &f.blocks[bb.index()];
            if bb != BlockId(0)
                && graph.preds[bb.index()] == [join]
                && b.params.is_empty()
                && matches!(b.term, Terminator::Goto(_))
                && b.insts.iter().any(|&v| f.inst(v).op == Opcode::Store)
            {
                blocks.push(bb);
            }
        }
    }
    if blocks.len() > 2
        || blocks
            .iter()
            .map(|bb| f.blocks[bb.index()].insts.len())
            .sum::<usize>()
            > 12
    {
        return None;
    }
    let mut local = HashMap::default();
    local.insert(param, 0u8);
    let mut addresses = Vec::new();
    let mut written = false;
    for &bb in &blocks {
        let b = &f.blocks[bb.index()];
        for &v in &b.insts {
            let r = f.inst(v);
            let a = ValueId(r.a);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Field if a == param => {
                    let TypeShape::Tuple(fields) = f.types.shape(f.ty(param)) else {
                        return None;
                    };
                    if fields.get(r.aux as usize) != Some(&f.ty(v)) {
                        return None;
                    }
                    addresses.push(v);
                }
                Opcode::FieldAddr if addresses.contains(&a) => addresses.push(v),
                Opcode::Load if addresses.contains(&a) => {}
                Opcode::Store if addresses.contains(&a) => written = true,
                Opcode::BinOp | Opcode::Const => {}
                _ => return None,
            }
            let mut escapes = false;
            f.for_each_operand(v, |arg| {
                if let Some(n) = local.get_mut(&arg) {
                    *n += 1;
                }
                if (arg == param && r.op != Opcode::Field)
                    || (addresses.contains(&arg)
                        && (arg != a
                            || r.op == Opcode::BinOp
                            || (r.op == Opcode::Store && arg.0 == r.b)))
                {
                    escapes = true;
                }
            });
            if escapes {
                return None;
            }
            local.insert(v, 0);
        }
        match b.term {
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } if then_target.args.is_empty()
                && else_target.args.is_empty()
                && cond != param
                && !addresses.contains(&cond) =>
            {
                if let Some(n) = local.get_mut(&cond) {
                    *n += 1;
                }
            }
            Terminator::Goto(t) if t.args.is_empty() => {}
            _ => return None,
        }
    }
    (written && local.into_iter().all(|(v, n)| uses[v.index()] == n)).then_some(blocks)
}

fn specialize(
    f: &mut Function,
    region: &[BlockId],
    inputs: [(BlockId, ValueId); 2],
    param: ValueId,
) {
    // Clone one arm first; the second can reuse the original blocks and SSA IDs.
    for (arm, (pred, pack)) in inputs.into_iter().enumerate() {
        let blocks: Vec<_> = region
            .iter()
            .map(|&src| {
                if arm == 1 {
                    return src;
                }
                let dst = f.new_block();
                f.blocks[dst.index()] = f.blocks[src.index()].clone();
                dst
            })
            .collect();
        let make = f.inst(pack);
        let mut map = HashMap::default();
        for &dst in &blocks {
            let b = &mut f.blocks[dst.index()];
            b.params.clear();
            let body = std::mem::take(&mut b.insts);
            for v in body {
                let rec = f.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::Field {
                    let addr = ValueId(f.extra_slice(make.a, make.b)[rec.aux as usize]);
                    map.insert(v, addr);
                    if arm == 1 {
                        f.mark_dead(v);
                    }
                    continue;
                }
                let new = if arm == 0 {
                    let new = f.alloc_inst(rec, f.ty(v), f.fact(v));
                    map.insert(v, new);
                    new
                } else {
                    v
                };
                f.remap_inst_operands(new, |x| map.get(&x).copied().unwrap_or(x));
                if matches!(rec.op, Opcode::FieldAddr | Opcode::Load | Opcode::Store) {
                    f.inst_mut(new).alias = f.ptr_access_alias(ValueId(f.inst(new).a));
                }
                f.blocks[dst.index()].insts.push(new);
            }
            f.remap_term_operands(dst, |x| map.get(&x).copied().unwrap_or(x));
            f.blocks[dst.index()].term.for_each_target_mut(|t| {
                if let Some(i) = region.iter().position(|&bb| t.block == bb) {
                    t.block = blocks[i];
                }
            });
        }
        let mut term = f.blocks[pred.index()].term.clone();
        term.for_each_target_mut(|t| {
            if t.block == region[0] && f.edge_arg_slice(t.args) == [pack] {
                *t = JumpTarget {
                    block: blocks[0],
                    args: RangeU32::EMPTY,
                };
            }
        });
        f.set_term(pred, term);
        f.mark_dead(pack);
    }
    f.mark_dead(param);
}
