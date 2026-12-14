//! Forward a known tag across a repacking join and its immediate re-test.
//! The residual may be reassembled from differently sized fields. Leave all
//! of that code on the original path; only bypass it on a proven constant edge.
use super::*;

#[cfg(test)]
#[path = "tag_path_tests.rs"]
mod tests;

fn equality(f: &Function, bb: BlockId) -> Option<(ValueId, u64, JumpTarget, JumpTarget)> {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = f.blocks[bb.index()].term
    else {
        return None;
    };
    let cmp = f.inst(cond);
    if cmp.op != Opcode::BinOp || cmp.is_pinned() {
        return None;
    }
    let (eq, ne) = match decode_binop(cmp.aux) {
        BinaryOp::Ne => (else_target, then_target),
        BinaryOp::Eq => (then_target, else_target),
        _ => return None,
    };
    let (lhs, rhs) = (ValueId(cmp.a), ValueId(cmp.b));
    let (bits, signed) = f.scalar_int_info(f.ty(lhs))?;
    if !matches!(f.types.shape(f.ty(lhs)), TypeShape::Int { .. })
        || signed
        || bits > 64
        || f.ty(lhs) != f.ty(rhs)
    {
        return None;
    }
    Some((lhs, const_scalar_of(f, rhs)?, eq, ne))
}

// A scratch slot is invisible on a bypass only when every address use
// belongs to this pack and the pack cannot read a previous iteration.
fn private_pack(f: &Function, insts: &[ValueId], addr: ValueId) -> bool {
    let root = f.inst(addr);
    if root.op != Opcode::SlotAddr || root.uses == u8::MAX {
        return false;
    }
    let slot = &f.slots[root.aux as usize];
    if slot.is_indirect_ret
        || slot.size > 64
        || !slot.alias.is_local()
        || f.insts()
            .iter()
            .filter(|r| !r.is_dead() && r.op == Opcode::SlotAddr && r.aux == root.aux)
            .count()
            != 1
    {
        return false;
    }
    let mut count = 0;
    let mut written = 0u64;
    for &v in insts {
        let r = f.inst(v);
        if r.a != addr.0 || !matches!(r.op, Opcode::Store | Opcode::Load) {
            continue;
        }
        let data = if r.op == Opcode::Store {
            ValueId(r.b)
        } else {
            v
        };
        let Some((bits, _)) = f.scalar_int_info(f.ty(data)) else {
            return false;
        };
        if bits == 0
            || bits % 8 != 0
            || u64::from(r.aux) + u64::from(bits / 8) > u64::from(slot.size)
        {
            return false;
        }
        let mask = (u64::MAX >> (64 - bits / 8)) << r.aux;
        if r.op == Opcode::Store {
            written |= mask;
        } else if mask & !written != 0 {
            return false;
        }
        count += 1;
    }
    count == usize::from(root.uses)
}

pub(super) fn bypass(
    f: &mut Function,
    head: BlockId,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    uses: &HashMap<ValueId, Vec<BlockId>>,
) -> Option<usize> {
    let (tag, k, eq, ne) = equality(f, head)?;
    let join = eq.block;
    if join == head || join != ne.block || join == BlockId(0) || preds[join.index()] != [head, head]
    {
        return None;
    }
    let a = &f.blocks[head.index()];
    let b = &f.blocks[join.index()];
    let (again, expected, next, other) = equality(f, join)?;
    let index = b.params.iter().position(|&v| v == again)?;
    let arg = *f.edge_arg_slice(eq.args).get(index)?;
    if f.ty(arg) != f.ty(again)
        || const_scalar_of(f, arg)? != expected
        || [head, join, other.block].contains(&next.block)
        || [head, join, BlockId(0)].contains(&other.block)
        || preds[other.block.index()] != [join]
        || a.is_feature_guard
        || b.is_feature_guard
        || a.required_features != b.required_features
        || a.required_features != f.blocks[next.block.index()].required_features
    {
        return None;
    }

    // All local definitions except literals must be dead on the bypass.
    // The opposite arm has only one predecessor, so it keeps its dominators.
    let live = |bb: BlockId| {
        f.blocks[bb.index()]
            .insts
            .iter()
            .copied()
            .filter(|&v| !f.inst(v).is_dead())
            .collect::<Vec<_>>()
    };
    let first = live(head);
    let second = live(join);
    if first.len() > 32 || second.len() > 8 {
        return None;
    }
    let mut hoist = Vec::new();
    for &v in a
        .params
        .iter()
        .chain(&b.params)
        .chain(&first)
        .chain(&second)
    {
        if uses.get(&v).is_some_and(|blocks| {
            blocks
                .iter()
                .any(|&bb| ![head, join, other.block].contains(&bb))
        }) || f.edge_arg_slice(next.args).contains(&v)
        {
            if f.inst(v).op != Opcode::Const || const_scalar_of(f, v).is_none() {
                return None;
            }
            hoist.push(v);
        }
    }

    let mut scratch = None;
    for &v in &first {
        let r = f.inst(v);
        match r.op {
            Opcode::Store if r.uses == 0 => {
                let addr = ValueId(r.a);
                if scratch.is_some_and(|s| s != addr) {
                    return None;
                }
                scratch = Some(addr);
            }
            Opcode::Load if !r.is_pinned() && f.inst(ValueId(r.a)).op == Opcode::SlotAddr => {}
            _ if !r.is_pinned() && r.op.is_pure_for_gvn() => {}
            _ => return None,
        }
    }
    if let Some(addr) = scratch
        && !private_pack(f, &first, addr)
    {
        return None;
    }
    let mut ends = Vec::new();
    for &v in &second {
        let r = f.inst(v);
        if r.op == Opcode::StorageDead && r.uses == 0 {
            ends.push(v);
        } else if r.is_pinned() || !r.op.is_pure_for_gvn() {
            return None;
        }
    }

    let param = a.params.iter().position(|&v| v == tag);
    let load = f.inst(tag);
    let mut direct = Vec::new();
    for &pred in &preds[head.index()] {
        let p = &f.blocks[pred.index()];
        let Terminator::Goto(t) = p.term else {
            continue;
        };
        if p.is_feature_guard
            || p.required_features != a.required_features
            || dom.rpo_pos[pred.index()] >= dom.rpo_pos[head.index()]
        {
            continue;
        }
        let incoming = if let Some(i) = param {
            *f.edge_arg_slice(t.args).get(i)?
        } else if load.op == Opcode::Load && first.contains(&tag) && scratch.is_none() {
            // No intervening write between this store and the tag read.
            let Some(last) = p
                .insts
                .iter()
                .rev()
                .map(|&v| f.inst(v))
                .find(|r| !r.is_dead())
            else {
                continue;
            };
            if last.op != Opcode::Store || last.a != load.a || last.aux != load.aux {
                continue;
            }
            ValueId(last.b)
        } else {
            return None;
        };
        if f.ty(incoming) == f.ty(tag) && const_scalar_of(f, incoming) == Some(k) {
            direct.push(pred);
        }
    }
    if direct.is_empty() {
        return None;
    }
    if !hoist.is_empty() {
        for bb in [head, join] {
            f.blocks[bb.index()].insts.retain(|v| !hoist.contains(v));
        }
        f.blocks[dom.idom[head.index()].index()].insts.extend(hoist);
    }
    for &pred in &direct {
        for &v in &ends {
            f.append_inst(pred, f.inst(v), f.ty(v), ValueFact::Unknown);
        }
        let args = f.edge_arg_slice(next.args).to_vec();
        let args = f.push_edge_args(&args);
        f.set_term(pred, Terminator::Goto(JumpTarget { args, ..next }));
    }
    f.bump_def_epoch();
    f.bump_mem_epoch();
    Some(direct.len())
}

// A guard and a subsequent payload check can both reach a second test of
// the same tag. Resolve that test separately on the two incoming paths.
// Once separated, ordinary variant threading can sink the payload.
pub(super) fn split_retest(f: &mut Function, join: BlockId, preds: &[Vec<BlockId>]) -> Option<()> {
    let b = &f.blocks[join.index()];
    let (discriminant, key, check, exit, is_branch) = match b.term {
        Terminator::Switch {
            discriminant,
            ref cases,
            otherwise,
        } => {
            let &[(key, taken)] = cases.as_slice() else {
                return None;
            };
            (discriminant, key, taken.block, otherwise.block, false)
        }
        Terminator::Branch {
            cond: join_cond,
            then_target,
            else_target,
        } if !kfrc_cfg_ir::PassEnv::get().is_disabled("split_retest_branch") => {
            let t = then_target.block;
            let e = else_target.block;
            if t == e {
                return None;
            }
            // Either `then` is the intermediate payload check (`cond != 0`, key = 1) or
            // `else` is the intermediate payload check (`cond == 0`, key = 0).
            if preds[t.index()] == [join] && preds[e.index()].contains(&t) {
                (join_cond, 1u64, t, e, true)
            } else if preds[e.index()] == [join] && preds[t.index()].contains(&e) {
                (join_cond, 0u64, e, t, true)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    if [join, BlockId(0)].contains(&check)
        || [join, check, BlockId(0)].contains(&exit)
        || preds[check.index()] != [join]
        || !preds[exit.index()].contains(&check)
        || preds[exit.index()].iter().any(|&p| p != join && p != check)
    {
        return None;
    }
    let end = &f.blocks[exit.index()];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = end.term
    else {
        return None;
    };
    let idx = b.params.iter().position(|&v| v == cond)?;
    let is_bool_direct =
        is_branch && discriminant == cond && matches!(f.types.shape(f.ty(cond)), TypeShape::Bool);
    if !is_bool_direct {
        let (bits, signed) = f.scalar_int_info(f.ty(cond))?;
        if !(1..=64).contains(&bits) || key > u64::MAX >> (64 - bits) {
            return None;
        }
        if discriminant != cond {
            let d = f.inst(discriminant);
            let (width, _) = f.scalar_int_info(f.ty(discriminant))?;
            if d.op != Opcode::Cast
                || decode_cast(d.aux) != CastKind::IntToInt
                || d.a != cond.0
                || signed
                || bits > width
                || width > 64
            {
                return None;
            }
        }
    }

    // For `Terminator::Branch`, truth (`!= 0` vs `== 0`) is already decided on both edges.
    // For `Terminator::Switch`, matching zero decides truth on either edge; for any other key,
    // also prove the default can only carry zero.
    if !is_branch && key != 0 {
        if preds[join.index()].len() > 8 {
            return None;
        }
        for &p in &preds[join.index()] {
            let mut ok = true;
            f.blocks[p.index()].term.for_each_target(|t| {
                if t.block == join {
                    let v = f.edge_arg_slice(t.args)[idx];
                    ok &= f.ty(v) == f.ty(cond)
                        && const_scalar_of(f, v).is_some_and(|n| n == 0 || n == key);
                }
            });
            if !ok {
                return None;
            }
        }
    }
    if !end.params.is_empty()
        || !then_target.args.is_empty()
        || !else_target.args.is_empty()
        || [join, check, exit, then_target.block, else_target.block]
            .iter()
            .any(|bb| {
                let block = &f.blocks[bb.index()];
                block.is_feature_guard || block.required_features != b.required_features
            })
        || end.insts.iter().any(|&v| {
            let r = f.inst(v);
            !r.is_dead()
                && (r.is_pinned()
                    || r.op != Opcode::Const
                    || !matches!(f.consts[r.aux as usize], ConstData::Scalar(_)))
        })
    {
        return None;
    }

    // Both incoming edges are dominated by join, so any shared literals
    // defined before the retest remain available on both paths.
    let literals = std::mem::take(&mut f.blocks[exit.index()].insts);
    f.blocks[join.index()].insts.extend(literals);
    let (hit, miss) = if key == 0 {
        (else_target, then_target)
    } else {
        (then_target, else_target)
    };
    f.blocks[check.index()].term.for_each_target_mut(|t| {
        if t.block == exit {
            *t = hit;
        }
    });
    f.set_term(exit, Terminator::Goto(miss));
    f.bump_def_epoch();
    Some(())
}

// When only one edge carries a repacked residual, put the complete pack
// on that edge. The test must be independent of the pack. No load moves
// across another memory access, and no definition escapes the edge.
pub(super) fn sink_pack(
    f: &mut Function,
    bb: BlockId,
    uses: &HashMap<ValueId, Vec<BlockId>>,
) -> Option<()> {
    let b = &f.blocks[bb.index()];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = b.term
    else {
        return None;
    };
    if b.is_feature_guard
        || b.insts.len() > 40
        || then_target.block == else_target.block
        || f.inst(cond).op != Opcode::Discriminant
    {
        return None;
    }
    let mut group = Vec::new();
    let mut scratch = None;
    for &v in &b.insts {
        let r = f.inst(v);
        if r.is_dead() || v == cond {
            continue;
        }
        match r.op {
            Opcode::SlotAddr | Opcode::Const if !r.is_pinned() => continue,
            Opcode::StorageLive if group.is_empty() => continue,
            Opcode::Load if !r.is_pinned() && f.inst(ValueId(r.a)).op == Opcode::SlotAddr => {}
            Opcode::Store if r.uses == 0 => {
                let addr = ValueId(r.a);
                if scratch.is_some_and(|s| s != addr) {
                    return None;
                }
                scratch = Some(addr);
            }
            Opcode::Cast | Opcode::BinOp if !r.is_pinned() => {}
            _ => return None,
        }
        if f.inst(cond).a == v.0 || uses.get(&v).is_some_and(|u| u.iter().any(|&x| x != bb)) {
            return None;
        }
        group.push(v);
    }
    let carries = |t: JumpTarget| f.edge_arg_slice(t.args).iter().any(|v| group.contains(v));
    let selected = match (carries(then_target), carries(else_target)) {
        (true, false) => then_target,
        (false, true) => else_target,
        _ => return None,
    };
    if selected.block == bb || !private_pack(f, &group, scratch?) {
        return None;
    }
    let features = b.required_features;
    let split = f.new_block();
    f.blocks[split.index()].required_features = features;
    f.blocks[bb.index()].insts.retain(|v| !group.contains(v));
    f.blocks[split.index()].insts = group;
    f.set_term(split, Terminator::Goto(selected));
    f.blocks[bb.index()].term.for_each_target_mut(|t| {
        if t.block == selected.block {
            *t = JumpTarget {
                block: split,
                args: RangeU32::EMPTY,
            };
        }
    });
    f.bump_def_epoch();
    f.bump_mem_epoch();
    Some(())
}
