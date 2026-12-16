//! Carry only one of two counters separated by a constant. This works
//! across multiple latches: a path may advance the pair or leave it alone.
//! Reconstruct the successor at its first common use, not at loop entry.

use super::*;
use crate::lowering::matchers::{literal, op};
use kfrc_cfg_ir::ir::RangeU32;

fn source(f: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..4 {
        let r = f.inst(v);
        if r.op != Opcode::Copy || r.is_pinned() || r.is_dead() || f.ty(v) != f.ty(ValueId(r.a)) {
            break;
        }
        v = ValueId(r.a);
    }
    v
}

struct Pair {
    base: ValueId,
    next: ValueId,
    delta: u64,
}

fn pair(f: &Function, params: &[ValueId], edges: &[RangeU32], index: usize) -> Option<Pair> {
    let next = params[index];
    let ty = f.ty(next);
    if !crate::util::unsigned_word(f, next) {
        return None;
    }
    // An advancing edge supplies (next, next + delta). It identifies the
    // other parameter without comparing all pairs in a large header.
    let (i, delta) = edges.iter().find_map(|&edge| {
        let args = f.edge_arg_slice(edge);
        let (x, d) = op(f, source(f, args[index]), BinaryOp::Add)?;
        if source(f, x) != next || f.ty(d) != ty {
            return None;
        }
        let delta = literal(f, d)?;
        let i = args.iter().position(|&arg| source(f, arg) == next)?;
        (i != index && i32::try_from(delta as i64).is_ok() && delta != 0).then_some((i, delta))
    })?;
    let base = params[i];
    if f.ty(base) != ty {
        return None;
    }
    let mut initialized = false;
    for &edge in edges {
        let args = f.edge_arg_slice(edge);
        let a = source(f, args[i]);
        let b = source(f, args[index]);
        if f.ty(a) != ty || f.ty(b) != ty {
            return None;
        }
        if a == base && b == next {
            continue;
        }
        if a == next {
            let (x, d) = op(f, b, BinaryOp::Add)?;
            if source(f, x) != next || f.ty(d) != ty || literal(f, d)? != delta {
                return None;
            }
        } else {
            if literal(f, a)?.wrapping_add(delta) != literal(f, b)? {
                return None;
            }
            initialized = true;
        }
    }
    initialized.then_some(Pair { base, next, delta })
}

pub(in crate::lowering) fn reduce(f: &mut Function) -> bool {
    if !f
        .blocks
        .iter()
        .any(|b| b.loop_depth > 0 && (2..=16).contains(&b.params.len()))
    {
        return false;
    }
    let rpo = f.compute_rpo();
    let mut incoming = vec![Vec::new(); f.blocks.len()];
    for &bb in &rpo {
        f.blocks[bb.index()].term.for_each_target(|t| {
            if t.args.len >= 2 {
                incoming[t.block.index()].push(t.args);
            }
        });
    }
    let mut masks = Vec::new();
    let mut derived = Vec::new();
    for &head in &rpo {
        let b = &f.blocks[head.index()];
        if b.loop_depth == 0 || !(2..=16).contains(&b.params.len()) || b.is_feature_guard {
            continue;
        }
        let edges = &incoming[head.index()];
        if edges.len() < 2 || edges.iter().any(|e| e.len as usize != b.params.len()) {
            continue;
        }
        let mut keep = vec![true; b.params.len()];
        let mut pairs = Vec::new();
        for i in 0..b.params.len() {
            if let Some(p) = pair(f, &b.params, edges, i)
                && !pairs
                    .iter()
                    .any(|q: &Pair| q.base == p.next || q.next == p.base)
            {
                keep[i] = false;
                pairs.push(p);
            }
        }
        if pairs.is_empty() {
            continue;
        }
        if masks.is_empty() {
            masks.resize(f.blocks.len(), None);
        }
        let params: Vec<_> = b
            .params
            .iter()
            .zip(&keep)
            .filter_map(|(&v, &k)| k.then_some(v))
            .collect();
        for (i, &v) in params.iter().enumerate() {
            f.inst_mut(v).aux = i as u32;
        }
        f.blocks[head.index()].params = params;
        masks[head.index()] = Some(keep);
        let mut prefix = Vec::new();
        for Pair { base, next, delta } in pairs {
            let ty = f.ty(next);
            let k = crate::util::alloc_scalar_const_in(f, delta, ty);
            *f.inst_mut(next) = InstRec::binop(BinaryOp::Add, false, base.0, k.0);
            prefix.extend([k, next]);
            derived.push((head, k, next));
        }
        prefix.append(&mut f.blocks[head.index()].insts);
        f.blocks[head.index()].insts = prefix;
    }
    if derived.is_empty() {
        return false;
    }
    crate::forward::filter_edge_args(f, &rpo, &masks);
    f.bump_def_epoch();

    // Remove superseded updates and transparent copies before finding
    // the use sites. Edge arguments count as uses in the predecessor.
    crate::lowering::post_lir::lir_cleanup(f);
    let dom = DomTree::build(f);
    // In a dominator preorder every subtree is contiguous, so the LCA
    // of the first and last uses covers all uses. Walk up the tree once
    // per counter rather than once per use on long chains.
    let mut order = Vec::with_capacity(dom.rpo.len());
    let mut stack = vec![BlockId(0)];
    while let Some(bb) = stack.pop() {
        order.push(bb);
        stack.extend_from_slice(&dom.children[bb.index()]);
    }
    let mut homes = kfrc_body::fx_hash::HashMap::default();
    for &(_, _, v) in &derived {
        homes.insert(v, (BlockId::NONE, BlockId::NONE));
    }
    f.recompute_uses_and_visit(&order, |bb, v| {
        if let Some((first, last)) = homes.get_mut(&v) {
            if !first.is_valid() {
                *first = bb;
            }
            *last = bb;
        }
    });
    for (head, k, v) in derived {
        let (first, last) = homes[&v];
        let at = crate::fsched::dom_lca(&dom, first, last);
        if !at.is_valid()
            || at == head
            || !dom.dominates(head, at)
            || f.inst(k).uses != 1
            || f.inst(v).op != Opcode::BinOp
            || f.inst(v).b != k.0
            || f.blocks[at.index()].loop_depth > f.blocks[head.index()].loop_depth
        {
            continue;
        }
        f.blocks[head.index()]
            .insts
            .retain(|&id| id != k && id != v);
        f.blocks[at.index()].insts.splice(0..0, [k, v]);
    }
    true
}
