//! Split short loop joins of local addresses before classifying slot escapes.
//! Distributing the *uses* onto the incoming paths avoids both a pointer phi
//! and speculative reads of the unselected (possibly uninitialized) slot.

use super::*;

#[cfg(test)]
mod tests;

const MAX_BODY: usize = 12;

enum Choice {
    Tuple {
        param: ValueId,
        edges: [(BlockId, ValueId); 2],
    },
    Select {
        cond: ValueId,
        start: usize,
    },
}

fn local_address(f: &Function, v: ValueId, ty: TyId) -> bool {
    let addr = f.inst(v);
    addr.op == Opcode::SlotAddr
        && addr.alias.is_local()
        && !f.slots[addr.aux as usize].is_indirect_ret
        && matches!(
            f.types.shape(ty),
            TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
        )
        && f.types.size_align(ty).is_some_and(|s| {
            f.types
                .size_align(f.ty(v))
                .is_some_and(|a| a.size == s.size)
        })
}

fn choice(f: &Function, graph: &SlotGraph, join: BlockId) -> Option<Choice> {
    let b = &f.blocks[join.index()];
    if let [param] = b.params[..]
        && matches!(f.types.shape(f.ty(param)), TypeShape::Tuple(_))
        && let Some(edges) = inputs(f, graph, join, param)
    {
        return Some(Choice::Tuple { param, edges });
    }
    // Diamond simplification can turn the same choice into independent
    // selects. Only inspect the suffix we would be willing to duplicate.
    let start = b.insts.len().saturating_sub(MAX_BODY);
    for (i, &v) in b.insts[start..].iter().enumerate() {
        let r = f.inst(v);
        if r.op == Opcode::Select
            && !r.is_dead()
            && local_address(f, ValueId(r.a), f.ty(v))
            && local_address(f, ValueId(r.b), f.ty(v))
        {
            return Some(Choice::Select {
                cond: ValueId(r.aux),
                start: start + i,
            });
        }
    }
    None
}

pub(super) fn split(f: &mut Function, graph: &SlotGraph, stats: &mut ForwardStats) -> bool {
    if !graph.has_loop || PassEnv::get().is_disabled("slot_join") {
        return false;
    }
    let mut counts = None;
    for &join in &graph.dom.rpo {
        let b = &f.blocks[join.index()];
        if b.loop_depth == 0 || b.infrequent() || b.is_feature_guard {
            continue;
        }
        let Some(choice) = choice(f, graph, join) else {
            continue;
        };
        let uses = counts.get_or_insert_with(|| f.use_counts_and_visit(&graph.dom.rpo, |_, _| {}));
        let Some(region) = region(f, graph, join, &choice, uses) else {
            continue;
        };
        if matches!(choice, Choice::Tuple { .. }) {
            stats.aggregates_folded += 2;
        }
        specialize(f, region, choice);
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
        // Only forward edges. Never rescan a high-fanout switch once per join.
        let term = &f.blocks[pred.index()].term;
        if graph.dom.rpo_pos[pred.index()] >= graph.dom.rpo_pos[join.index()]
            || !matches!(term, Terminator::Branch { .. } | Terminator::Goto(_))
        {
            return None;
        }
        term.for_each_target(|t| {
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
            if !local_address(f, ValueId(arg), ty) {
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
    choice: &Choice,
    uses: &[u8],
) -> Option<Vec<BlockId>> {
    let (param, start) = match *choice {
        Choice::Tuple { param, edges } => {
            if edges.iter().any(|&(_, pack)| uses[pack.index()] != 1) {
                return None;
            }
            (Some(param), 0)
        }
        Choice::Select { start, .. } => (None, start),
    };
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
            > MAX_BODY + start
    {
        return None;
    }
    let mut local = HashMap::default();
    if let Some(p) = param {
        local.insert(p, 0u8);
    }
    let mut addresses = Vec::new();
    let mut written = false;
    for &bb in &blocks {
        let b = &f.blocks[bb.index()];
        let skip = if bb == join { start } else { 0 };
        for &v in &b.insts[skip..] {
            let r = f.inst(v);
            let a = ValueId(r.a);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Select
                    if matches!(*choice, Choice::Select { cond, .. } if cond.0 == r.aux)
                        && bb == join
                        && local_address(f, a, f.ty(v))
                        && local_address(f, ValueId(r.b), f.ty(v)) =>
                {
                    addresses.push(v)
                }
                Opcode::Field if Some(a) == param => {
                    let TypeShape::Tuple(fields) = f.types.shape(f.ty(a)) else {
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
                if (Some(arg) == param && r.op != Opcode::Field)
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
                && Some(cond) != param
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

fn specialize(f: &mut Function, mut region: Vec<BlockId>, choice: Choice) {
    let join = region[0];
    if let Choice::Select { start, .. } = choice {
        // Keep the condition, block parameters and prefix in their original
        // block, including any loop backedges. Fork only the memory suffix.
        let tail = f.new_block();
        let suffix = f.blocks[join.index()].insts.split_off(start);
        f.blocks[tail.index()] = kfrc_cfg_ir::ir::BlockData {
            insts: suffix,
            params: Vec::new(),
            term: f.blocks[join.index()].term.clone(),
            ..f.blocks[join.index()]
        };
        region[0] = tail;
    }
    // Clone one arm first; the second reuses the original blocks and SSA IDs.
    let mut targets = [region[0]; 2];
    for (arm, target) in targets.iter_mut().enumerate() {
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
        *target = blocks[0];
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
                if matches!(rec.op, Opcode::Field | Opcode::Select) {
                    let addr = match choice {
                        Choice::Tuple { edges, .. } => {
                            let make = f.inst(edges[arm].1);
                            ValueId(f.extra_slice(make.a, make.b)[rec.aux as usize])
                        }
                        Choice::Select { .. } => ValueId([rec.a, rec.b][arm]),
                    };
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
    }
    let [yes, no] = targets.map(|block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    });
    match choice {
        Choice::Select { cond, .. } => f.set_term(
            join,
            Terminator::Branch {
                cond,
                then_target: yes,
                else_target: no,
            },
        ),
        Choice::Tuple { param, edges } => {
            for ((pred, pack), target) in edges.into_iter().zip([yes, no]) {
                let mut term = f.blocks[pred.index()].term.clone();
                term.for_each_target_mut(|t| {
                    if t.block == join && f.edge_arg_slice(t.args) == [pack] {
                        *t = target;
                    }
                });
                f.set_term(pred, term);
                f.mark_dead(pack);
            }
            f.mark_dead(param);
        }
    }
}
