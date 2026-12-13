//! A rotated fill can carry both a destination cursor and a logical length.
//! On the taken entry edge start < end, so the exact trip count is end-start.
//! Rebuild the exit arguments, including the final pointer, from that count.
use super::*;

pub(super) fn run(f: &mut Function, stats: &mut LoopOptStats) {
    if !f
        .blocks
        .iter()
        .any(|b| b.loop_depth > 0 && (2..=3).contains(&b.params.len()))
    {
        return;
    }
    let preds = f.predecessors();
    f.recompute_uses();
    for bb in f.compute_rpo() {
        if lower(f, bb, &preds).is_some() {
            stats.loops_idiom_lowered += 1;
        }
    }
}

fn lower(f: &mut Function, bb: BlockId, preds: &[Vec<BlockId>]) -> Option<()> {
    let body = &f.blocks[bb.index()];
    if body.loop_depth == 0
        || body.is_cold
        || body.is_feature_guard
        || bb == BlockId(0)
        || !(2..=3).contains(&body.params.len())
        || preds[bb.index()].len() != 2
    {
        return None;
    }
    let Terminator::Branch {
        cond,
        then_target: back,
        else_target: exit,
    } = body.term
    else {
        return None;
    };
    if back.block != bb || exit.block == bb {
        return None;
    }
    let pre = *preds[bb.index()].iter().find(|&&p| p != bb)?;
    let p = &f.blocks[pre.index()];
    let Terminator::Goto(input) = p.term else {
        return None;
    };
    let &[guard] = preds[pre.index()].as_slice() else {
        return None;
    };
    let Terminator::Branch {
        cond: test,
        then_target,
        else_target,
    } = f.blocks[guard.index()].term
    else {
        return None;
    };
    if then_target.block != pre
        || else_target.block == pre
        || guard == bb
        || pre == BlockId(0)
        || !p.params.is_empty()
        || p.insts.iter().any(|&v| !f.inst(v).is_dead())
    {
        return None;
    }
    let lt = |v| {
        let r = f.inst(v);
        (r.op == Opcode::BinOp && !r.is_signed() && decode_binop(r.aux) == BinaryOp::Lt)
            .then_some((ValueId(r.a), ValueId(r.b)))
    };
    let (start, limit) = lt(test)?;
    let (next, bound) = lt(cond)?;
    let word = |v| {
        matches!(f.types.shape(f.ty(v)), TypeShape::Int { signed: false, .. })
            && f.scalar_int_info(f.ty(v)) == Some((64, false))
    };
    if bound != limit
        || !word(start)
        || !word(limit)
        || const_u64(f, limit).is_some_and(|n| n <= 32)
    {
        return None;
    }
    let initial = f.edge_arg_slice(input.args);
    let updates = f.edge_arg_slice(back.args);
    if initial.len() != body.params.len() || updates.len() != body.params.len() {
        return None;
    }
    let mut ptr = None;
    let mut counter = None;
    for (i, (&arg, &update)) in body.params.iter().zip(updates).enumerate() {
        let r = f.inst(update);
        if !body.insts.contains(&update)
            || r.a != arg.0
            || r.is_pinned()
            || f.ty(arg) != f.ty(update)
        {
            return None;
        }
        match r.op {
            Opcode::FieldAddr
                if r.aux == 1
                    && ptr.is_none()
                    && matches!(f.types.shape(f.ty(arg)), TypeShape::RawPointer { .. }) =>
            {
                ptr = Some(i)
            }
            Opcode::BinOp
                if word(arg)
                    && matches!(decode_binop(r.aux), BinaryOp::Add | BinaryOp::AddUnchecked)
                    && const_u64(f, ValueId(r.b)) == Some(1) =>
            {
                if update == next && initial[i] == start {
                    counter = Some(i);
                }
            }
            _ => return None,
        }
    }
    let dst = body.params[ptr?];
    let iv = body.params[counter?];
    let mut store = None;
    let mut locals = body.params.clone();
    for &v in &body.insts {
        let r = f.inst(v);
        if r.is_dead() {
            continue;
        }
        locals.push(v);
        if v == cond || updates.contains(&v) {
            continue;
        }
        if r.op != Opcode::Store || r.a != dst.0 || r.aux != 0 || store.replace(r).is_some() {
            return None;
        }
    }
    let st = store?;
    let byte = ValueId(st.b);
    let out = f.edge_arg_slice(exit.args);
    if locals.contains(&byte)
        || f.scalar_int_info(f.ty(byte)) != Some((8, false))
        || !body.insts.contains(&cond)
        || out.iter().any(|v| !updates.contains(v))
    {
        return None;
    }
    // Count all local uses, including both outgoing edges. No direct use
    // outside the loop may refer to a value we are about to retire.
    for &v in &locals {
        let mut n = usize::from(v == cond);
        for &inst in &body.insts {
            if !f.inst(inst).is_dead() {
                f.for_each_operand(inst, |op| n += usize::from(op == v));
            }
        }
        n += updates.iter().chain(out).filter(|&&op| op == v).count();
        if n >= 255 || n != usize::from(f.inst(v).uses) {
            return None;
        }
    }
    let exit_values: Vec<_> = out
        .iter()
        .map(|v| {
            let i = updates.iter().position(|u| u == v).unwrap();
            (body.params[i], f.ty(*v))
        })
        .collect();
    let old = std::mem::take(&mut f.blocks[bb.index()].insts);
    for v in old {
        f.inst_mut(v).mark_dead();
    }
    let count = f.append_inst(
        bb,
        InstRec::binop(BinaryOp::Sub, false, limit.0, iv.0),
        f.ty(limit),
        ValueFact::Unknown,
    );
    super::idiom::emit_fill(f, bb, dst, byte, count, st.alias);
    let mut args = Vec::new();
    for (base, ty) in exit_values {
        let r = if base == dst {
            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, base.0, count.0)
        } else {
            InstRec::binop(BinaryOp::Add, false, base.0, count.0)
        };
        args.push(f.append_inst(bb, r, ty, ValueFact::Unknown));
    }
    let args = f.push_edge_args(&args);
    f.set_term(bb, Terminator::Goto(JumpTarget { args, ..exit }));
    f.bump_mem_epoch();
    f.bump_def_epoch();
    Some(())
}
