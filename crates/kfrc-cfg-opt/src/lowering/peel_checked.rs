//! Peel an initially empty checked multiply-add recurrence. A zero
//! accumulator times any factor, plus the first unsigned item, is just
//! that item. The range and length predicates still guard the first read.
use super::range_table::{literal, op};
use crate::reducers::plain_target;
use kfrc_body::{BinaryOp, CastKind, TypeShape};
use kfrc_cfg_ir::ir::{
    BlockId, DomTree, Function, JumpTarget, Opcode, Terminator, ValueFact, ValueId, decode_binop,
    decode_cast,
};

fn branch(f: &Function, bb: BlockId) -> Option<(ValueId, BlockId, BlockId)> {
    let b = &f.blocks[bb.index()];
    let Terminator::Branch {
        cond,
        then_target: t,
        else_target: e,
    } = b.term
    else {
        return None;
    };
    (t.block != e.block
        && t.args.is_empty()
        && e.args.is_empty()
        && !b.is_feature_guard
        && b.required_features == 0)
        .then_some((cond, t.block, e.block))
}

fn checked(f: &Function, v: ValueId, kind: BinaryOp) -> Option<(ValueId, ValueId)> {
    let r = f.inst(v);
    (r.op == Opcode::CheckedBinOp
        && !r.is_dead()
        && !r.is_signed()
        && !r.is_pinned()
        && decode_binop(r.aux) == kind)
        .then_some((ValueId(r.a), ValueId(r.b)))
}

fn extract(f: &Function, v: ValueId, source: ValueId, index: u32) -> bool {
    let r = f.inst(v);
    r.op == Opcode::ExtractWord && r.aux == index && r.a == source.0
}

fn unsigned(f: &Function, v: ValueId, n: u8) -> bool {
    matches!(f.types.shape(f.ty(v)),TypeShape::Int{width,signed:false} if width.bits(64)==n)
}

fn initial(f: &Function, v: ValueId) -> bool {
    !f.inst(v).is_dead() && (f.inst(v).op == Opcode::Param || f.blocks[0].insts.contains(&v))
}

// Values defined in the header do not dominate an early exit from the
// peeled iteration. Remap the two induction variables on the empty path;
// the only other definitions we bypass must be private branch conditions.
// At a shared continuation the header no longer dominates either, so
// reject any further references to these induction variables there.
fn empty_region(
    f: &Function,
    dom: &DomTree,
    empty: BlockId,
    head: BlockId,
    i: ValueId,
    acc: ValueId,
) -> Option<Vec<BlockId>> {
    let mut work = vec![empty];
    let mut seen = vec![false; f.blocks.len()];
    let mut rewrite = Vec::new();
    while let Some(bb) = work.pop() {
        if bb == head || bb == BlockId(0) {
            return None;
        }
        if std::mem::replace(&mut seen[bb.index()], true) {
            continue;
        }
        let b = &f.blocks[bb.index()];
        let mut uses = false;
        let mut check = |v| uses |= v == i || v == acc;
        for &v in &b.insts {
            if !f.inst(v).is_dead() {
                f.for_each_operand(v, &mut check);
            }
        }
        crate::module_opt::for_each_term_operand(f, &b.term, &mut check);
        if uses {
            if !dom.dominates(empty, bb) {
                return None;
            }
            rewrite.push(bb);
        }
        b.term.for_each_target(|t| work.push(t.block));
    }
    Some(rewrite)
}

// remap_* writes pooled operand lists in place. Detach slices first:
// a call or jump on another path may share the same list.
fn rewrite_empty(f: &mut Function, blocks: &[BlockId], map: impl Fn(ValueId) -> ValueId + Copy) {
    for &bb in blocks {
        for j in 0..f.blocks[bb.index()].insts.len() {
            let v = f.blocks[bb.index()].insts[j];
            let rec = f.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op.uses_extra_slice() && rec.b != 0 {
                let args = f.extra_slice(rec.a, rec.b).to_vec();
                f.inst_mut(v).a = f.push_extra(&args).0;
            }
            f.remap_inst_operands(v, map);
        }
        let mut term = f.blocks[bb.index()].term.clone();
        term.for_each_target_mut(|t| {
            if !t.args.is_empty() {
                let args = f.edge_arg_slice(t.args).to_vec();
                t.args = f.push_edge_args(&args);
            }
        });
        f.set_term(bb, term);
        f.remap_term_operands(bb, map);
    }
}

fn peel(f: &mut Function) -> Option<()> {
    let entry = BlockId(0);
    let pre = &f.blocks[0];
    let Terminator::Goto(init) = pre.term else {
        return None;
    };
    if init.args.len != 2 || pre.is_feature_guard || pre.required_features != 0 {
        return None;
    }
    let head = init.block;
    let h = &f.blocks[head.index()];
    let &[i, acc] = h.params.as_slice() else {
        return None;
    };
    let &[z, zero] = f.edge_arg_slice(init.args) else {
        return None;
    };
    let (bound, read, exit) = branch(f, head)?;
    if h.insts != [bound]
        || !unsigned(f, i, 64)
        || !unsigned(f, acc, 64)
        || f.ty(i) != f.ty(z)
        || f.ty(acc) != f.ty(zero)
        || literal(f, z) != Some(0)
        || literal(f, zero) != Some(0)
    {
        return None;
    }
    let (idx, len) = op(f, bound, BinaryOp::Lt)?;
    if idx != i || f.ty(len) != f.ty(i) {
        return None;
    }
    let (ok, guard, stop) = branch(f, read)?;
    let &[at, load, digit, test] = f.blocks[read.index()].insts.as_slice() else {
        return None;
    };
    let ptr = f.inst(at);
    let byte = f.inst(load);
    let (src, offset) = op(f, digit, BinaryOp::Sub)?;
    let (item, max) = op(f, ok, BinaryOp::Le)?;
    if stop != exit
        || ok != test
        || src != load
        || item != digit
        || ptr.op != Opcode::IndexAddr
        || ptr.aux != 1
        || ptr.b != i.0
        || byte.op != Opcode::Load
        || byte.aux != 0
        || byte.a != at.0
        || ![load, digit, max, offset]
            .into_iter()
            .all(|v| unsigned(f, v, 8))
    {
        return None;
    }

    let (acc_zero, check, mul) = branch(f, guard)?;
    let (later, reject, product) = branch(f, check)?;
    let (nonempty, positive, empty) = branch(f, exit)?;
    if product != mul
        || f.blocks[guard.index()].insts != [acc_zero]
        || f.blocks[check.index()].insts != [later]
        || f.blocks[exit.index()].insts != [nonempty]
        || op(f, acc_zero, BinaryOp::Eq) != Some((acc, zero))
        || op(f, later, BinaryOp::Gt) != Some((i, z))
        || op(f, nonempty, BinaryOp::Gt) != Some((i, z))
    {
        return None;
    }

    let (of1, overflow, add) = branch(f, mul)?;
    let (of2, overflow2, latch) = branch(f, add)?;
    let &[m, lo, flag1] = f.blocks[mul.index()].insts.as_slice() else {
        return None;
    };
    let &[wide, a, flag2] = f.blocks[add.index()].insts.as_slice() else {
        return None;
    };
    let (left, factor) = checked(f, m, BinaryOp::MulWithOverflow)?;
    let cast = f.inst(wide);
    if of1 != flag1
        || of2 != flag2
        || overflow != overflow2
        || !extract(f, lo, m, 0)
        || !extract(f, of1, m, 1)
        || !extract(f, of2, a, 1)
        || left != acc
        || cast.op != Opcode::Cast
        || cast.a != digit.0
        || decode_cast(cast.aux) != CastKind::IntToInt
        || checked(f, a, BinaryOp::AddWithOverflow) != Some((lo, wide))
    {
        return None;
    }
    let tail = &f.blocks[latch.index()];
    let &[sum, step] = tail.insts.as_slice() else {
        return None;
    };
    let (index, one) = op(f, step, BinaryOp::Add)?;
    if !matches!(tail.term,Terminator::Goto(t) if t.block==head && f.edge_arg_slice(t.args)==[step,sum])
        || tail.is_feature_guard
        || tail.required_features != 0
        || index != i
        || literal(f, one) != Some(1)
        || f.ty(step) != f.ty(i)
        || f.ty(one) != f.ty(i)
        || (op(f, sum, BinaryOp::AddUnchecked) != Some((lo, wide)) && !extract(f, sum, a, 0))
        || ![wide, factor, lo, sum]
            .into_iter()
            .all(|v| f.ty(v) == f.ty(acc))
        || ![z, zero, one, len, ValueId(ptr.a), offset, max, factor]
            .into_iter()
            .all(|v| initial(f, v))
    {
        return None;
    }

    let (dom, preds) = DomTree::build_with_predecessors(f);
    let from = |bb: BlockId| preds[bb.index()].as_slice();
    let pair = |bb, x, y| from(bb) == [x, y] || from(bb) == [y, x];
    if !from(entry).is_empty()
        || !pair(head, entry, latch)
        || !pair(exit, head, read)
        || !pair(mul, guard, check)
        || from(read) != [head]
        || from(guard) != [read]
        || from(check) != [guard]
        || from(add) != [mul]
        || from(latch) != [add]
        || from(empty) != [exit]
    {
        return None;
    }
    for bb in [head, read, exit, guard, check, mul, add, latch] {
        let b = &f.blocks[bb.index()];
        if (bb != head && !b.params.is_empty())
            || b.insts.iter().any(|&v| {
                let r = f.inst(v);
                r.is_dead() || r.is_pinned()
            })
        {
            return None;
        }
    }
    let rewrite = empty_region(f, &dom, empty, head, i, acc)?;
    f.recompute_uses_in(&dom.rpo);
    if f.inst(bound).uses != 1 || f.inst(nonempty).uses != 1 {
        return None;
    }

    rewrite_empty(f, &rewrite, |v| {
        if v == i {
            z
        } else if v == acc {
            zero
        } else {
            v
        }
    });

    // Keep the length test ahead of the only new memory access. The
    // element is read exactly once even when it fails the range check.
    let first = f.new_block();
    f.set_term(
        entry,
        Terminator::Branch {
            cond: len,
            then_target: plain_target(first),
            else_target: plain_target(empty),
        },
    );
    let clone = |f: &mut Function, old, a: ValueId| {
        let mut r = f.inst(old);
        r.a = a.0;
        r.uses = 0;
        f.append_inst(first, r, f.ty(old), ValueFact::Unknown)
    };
    let byte = clone(f, load, ValueId(ptr.a));
    let item = clone(f, digit, byte);
    let valid = clone(f, ok, item);
    let widened = clone(f, wide, item);
    let args = f.push_edge_args(&[one, widened]);
    f.set_term(
        first,
        Terminator::Branch {
            cond: valid,
            then_target: JumpTarget { block: head, args },
            else_target: plain_target(empty),
        },
    );

    // Every remaining index is positive: the original unsigned i<len
    // dominates each unit increment, so even len=MAX cannot wrap it.
    f.set_term(check, Terminator::Goto(plain_target(reject)));
    f.set_term(exit, Terminator::Goto(plain_target(positive)));
    if from(positive) == [exit]
        && let Some((cond, yes, _)) = branch(f, positive)
        && cond == i
    {
        f.set_term(positive, Terminator::Goto(plain_target(yes)));
        // A shared string has a character boundary at both ends and
        // after every consumed ASCII byte. Only this verified prefix
        // may reach the boundary test we redirect.
        if from(yes) == [positive]
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("ascii_boundary")
            && f.blocks[positive.index()]
                .insts
                .iter()
                .all(|&v| f.inst(v).op == Opcode::Const)
            && let Some(ok) = str_boundary::successor(f, yes, i, len, ValueId(ptr.a), offset, max)
        {
            f.set_term(yes, Terminator::Goto(plain_target(ok)));
        }
    }
    f.bump_mem_epoch();
    Some(())
}

pub(super) fn fold(f: &mut Function) -> bool {
    f.has_loops && (12..=256).contains(&f.blocks.len()) && peel(f).is_some()
}

mod str_boundary;

#[cfg(test)]
mod tests;
