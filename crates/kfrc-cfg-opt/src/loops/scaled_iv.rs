//! Carry a scaled integer alongside a zero-based unit-step IV when a loop
//! computes both i*k and (i+1)*k, or base+i*k and its successor.
//! Keep the existing bounds/overflow guards.
use kfrc_body::{BinaryOp, TyId, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{BlockId, DomTree, Function, InstRec, Opcode, ValueId, decode_binop};
use kfrc_cfg_ir::pointer::scalar_const_u64;

fn int64(f: &Function, ty: TyId) -> bool {
    matches!(f.types.shape(ty),TypeShape::Int{width,..} if width.bits(64)==64)
}

fn mul(f: &Function, v: ValueId) -> Option<(ValueId, ValueId)> {
    let r = f.inst(v);
    if r.is_dead()
        || r.is_pinned()
        || r.op != Opcode::BinOp
        || decode_binop(r.aux) != BinaryOp::Mul
        || !int64(f, f.ty(v))
    {
        return None;
    }
    let a = ValueId(r.a);
    let k = ValueId(r.b);
    if !int64(f, f.ty(a)) || !int64(f, f.ty(k)) {
        return None;
    }
    let n = scalar_const_u64(f, k)?;
    // Cheap scaled-index addressing needs no extra loop-carried register.
    (n > 1 && n <= i32::MAX as u64 && !n.is_power_of_two()).then_some((a, k))
}

fn incoming(f: &Function, p: BlockId, h: BlockId, param: usize) -> Option<ValueId> {
    let mut arg = None;
    let mut count = 0;
    f.blocks[p.index()].term.for_each_target(|t| {
        if t.block == h {
            count += 1;
            arg = f.edge_arg_slice(t.args).get(param).copied();
        }
    });
    if count == 1 { arg } else { None }
}

fn pass_arg(f: &mut Function, p: BlockId, h: BlockId, val: ValueId) {
    let mut term = f.blocks[p.index()].term.clone();
    term.for_each_target_mut(|edge| {
        if edge.block == h {
            let mut args = f.edge_arg_slice(edge.args).to_vec();
            args.push(val);
            edge.args = f.push_edge_args(&args);
        }
    });
    f.set_term(p, term);
}

pub(crate) fn reduce(f: &mut Function) -> bool {
    if !f.has_loops {
        return false;
    }
    // First find paired multiplies locally; only then build dominance.
    let mut pairs = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if b.loop_depth == 0 {
            continue;
        }
        for (i, &bumped) in b.insts.iter().enumerate() {
            // Another common form already has the increment but starts at
            // a runtime base: start = base + i*k; end = start + k.
            if let Some((iv, next, current, k, base)) = offset_pair(f, &b.insts[..i], bumped) {
                let p = f.inst(iv);
                pairs.push((
                    BlockId(bi as u32),
                    BlockId(p.a),
                    p.aux as usize,
                    next,
                    current,
                    bumped,
                    k,
                    Some(base),
                ));
                continue;
            }
            let Some((next, k)) = mul(f, bumped) else {
                continue;
            };
            let add = f.inst(next);
            if add.op != Opcode::BinOp
                || !matches!(
                    decode_binop(add.aux),
                    BinaryOp::Add | BinaryOp::AddUnchecked
                )
                || !int64(f, f.ty(ValueId(add.b)))
                || scalar_const_u64(f, ValueId(add.b)) != Some(1)
            {
                continue;
            }
            let iv = ValueId(add.a);
            let p = f.inst(iv);
            if p.op != Opcode::BlockParam || !int64(f, f.ty(iv)) {
                continue;
            }
            if let Some(&current) = b.insts[..i]
                .iter()
                .rev()
                .take(12)
                .find(|&&v| mul(f, v) == Some((iv, k)) && f.ty(v) == f.ty(bumped))
            {
                pairs.push((
                    BlockId(bi as u32),
                    BlockId(p.a),
                    p.aux as usize,
                    next,
                    current,
                    bumped,
                    k,
                    None,
                ));
            }
        }
    }
    if pairs.is_empty() {
        return false;
    }
    let dom = DomTree::build(f);
    let preds = f.predecessors();
    let mut used = Vec::new();
    for (body, h, idx, next, current, bumped, k, base) in pairs {
        if used.contains(&h) || !dom.dominates(h, body) {
            continue;
        }
        let incoming_blocks = &preds[h.index()];
        if incoming_blocks
            .iter()
            .any(|p| dom.rpo_pos[p.index()] == u32::MAX)
        {
            continue;
        }
        let (latches, entries): (Vec<_>, Vec<_>) = incoming_blocks
            .iter()
            .copied()
            .partition(|&p| dom.dominates(h, p));
        let &[pre] = entries.as_slice() else { continue };
        // Every path to a backedge must compute the same bumped value. Reject
        // duplicate targets within one terminator (incoming requires a unique edge).
        if latches.is_empty()
            || latches
                .iter()
                .any(|&p| !dom.dominates(body, p) || incoming(f, p, h, idx) != Some(next))
        {
            continue;
        }
        let Some(init) = incoming(f, pre, h, idx) else {
            continue;
        };
        if !int64(f, f.ty(init)) || scalar_const_u64(f, init) != Some(0) {
            continue;
        }
        let ty = f.ty(current);
        let scaled = f.add_block_param(h, ty);
        let seed = base.unwrap_or_else(|| {
            let zero = super::bump::alloc_scalar_const_in(f, 0, ty);
            f.blocks[pre.index()].insts.push(zero);
            zero
        });
        *f.inst_mut(current) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, scaled.0, 0);
        *f.inst_mut(bumped) = InstRec::binop(BinaryOp::Add, false, scaled.0, k.0);
        pass_arg(f, pre, h, seed);
        for latch in latches {
            pass_arg(f, latch, h, bumped);
        }
        used.push(h);
    }
    !used.is_empty()
}

fn offset_pair(
    f: &Function,
    prior: &[ValueId],
    end: ValueId,
) -> Option<(ValueId, ValueId, ValueId, ValueId, ValueId)> {
    let add = |v| {
        let r = f.inst(v);
        (!r.is_dead()
            && !r.is_pinned()
            && r.op == Opcode::BinOp
            && decode_binop(r.aux) == BinaryOp::Add)
            .then_some((ValueId(r.a), ValueId(r.b)))
    };
    let (start, k) = add(end)?;
    let (base, product) = add(start)?;
    let (iv, scale) = mul(f, product)?;
    if k != scale
        || f.inst(iv).op != Opcode::BlockParam
        || f.inst(base).op != Opcode::Param
        || !int64(f, f.ty(start))
        || f.ty(end) != f.ty(start)
        || f.ty(base) != f.ty(start)
        || !prior.iter().rev().take(12).any(|&v| v == start)
    {
        return None;
    }
    let next = *prior.iter().rev().take(12).find(|&&v| {
        add(v)
            .is_some_and(|(x, c)| x == iv && int64(f, f.ty(v)) && scalar_const_u64(f, c) == Some(1))
    })?;
    Some((iv, next, start, k, base))
}

#[cfg(test)]
mod tests;
