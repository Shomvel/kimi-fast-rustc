//! Carry a frequently rewritten word through a loop without moving stores.
//! Other reads (including aliases) must still see each intermediate value.
//! The only writes allowed are exact updates of the tracked word.
use super::*;

pub(super) fn run(
    f: &mut Function,
    pre: BlockId,
    blocks: &[BlockId],
    preds: &[Vec<BlockId>],
    dom: &DomTree,
    defs: &[BlockId],
) -> bool {
    if blocks.len() > 48 || blocks.len() < 3 {
        return false;
    }
    let header = blocks[0];
    if preds[header.index()]
        .iter()
        .any(|&p| p != pre && !blocks.contains(&p))
    {
        return false;
    }
    let Some(&read) = f.blocks[header.index()].insts.first() else {
        return false;
    };
    let first = f.inst(read);
    if first.is_dead() || first.op != Opcode::Load
        || first.is_pinned()
        || !word(f, read)
        || !matches!(f.types.shape(f.ty(read)), TypeShape::Int { .. })
    {
        return false;
    }
    let ptr = ValueId(first.a);
    let def = defs[ptr.index()];
    if !def.is_valid() || !dom.dominates(def, pre) {
        return false;
    }
    let same = |r: InstRec| r.a == first.a && r.aux == first.aux;
    let mut writes = 0;
    for &b in blocks {
        if preds[b.index()].is_empty()
            || b != header
                && preds[b.index()].iter().any(|p| {
                    !blocks.contains(p) || dom.rpo_pos[p.index()] >= dom.rpo_pos[b.index()]
                })
        {
            return false;
        }
        for &v in &f.blocks[b.index()].insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if r.op == Opcode::Store {
                if !same(r) || !word(f, ValueId(r.b)) {
                    return false;
                }
                writes += 1;
            } else if r.op.has_side_effects() || r.is_pinned() {
                return false;
            }
        }
    }
    if writes < 2 {
        return false;
    }
    // Move the first read only across an unconditional edge. The incoming
    // value is refreshed by every store and merged in RPO. No new loads
    // are speculated, and exits need no writeback (even on early returns).
    let ty = f.ty(read);
    let initial = f.append_inst(pre, first, ty, f.fact(read));
    let mut outgoing = vec![initial; f.blocks.len()];
    let mut joins = Vec::new();
    for &b in blocks {
        let incoming = &preds[b.index()];
        let mut cur = outgoing[incoming[0].index()];
        if b == header || incoming.iter().any(|p| outgoing[p.index()] != cur) {
            cur = f.add_block_param(b, ty);
            joins.push(b);
        }
        let old = std::mem::take(&mut f.blocks[b.index()].insts);
        for v in old {
            let r = f.inst(v);
            if !r.is_dead() && r.op == Opcode::Load && same(r) && f.ty(v) == ty {
                *f.inst_mut(v) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cur.0, 0);
            }
            f.blocks[b.index()].insts.push(v);
            if !r.is_dead() && r.op == Opcode::Store {
                cur = ValueId(r.b);
                if f.ty(cur) != ty {
                    cur = f.append_inst(
                        b,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            cur.0,
                            0,
                        ),
                        ty,
                        ValueFact::Unknown,
                    );
                }
            }
        }
        outgoing[b.index()] = cur;
    }
    for b in std::iter::once(pre).chain(blocks.iter().copied()) {
        let mut term = f.blocks[b.index()].term.clone();
        term.for_each_target_mut(|t| {
            if joins.contains(&t.block) {
                let mut args = f.edge_arg_slice(t.args).to_vec();
                args.push(outgoing[b.index()]);
                t.args = f.push_edge_args(&args);
            }
        });
        f.blocks[b.index()].term = term;
    }
    true
}

fn word(f: &Function, v: ValueId) -> bool {
    matches!(
        f.types.shape(f.ty(v)),
        TypeShape::Int { .. } | TypeShape::RawPointer { .. }
    ) && f.types.size_align(f.ty(v)).is_some_and(|s| s.size == 8)
}
