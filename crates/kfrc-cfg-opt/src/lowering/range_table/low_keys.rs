//! Shorten a fixed, read-only binary search for keys below its searchable
//! range. The recurrence can only retain the current base or advance to mid.
//! With base zero and a key below all nonzero rows, every iteration retains
//! zero. Starting with length one then produces the same index in one step.
use super::*;

struct Search {
    key: ValueId,
    table: ValueId,
    stride: u32,
    offset: usize,
    width: usize,
    local: [ValueId; 8],
}

fn search(f: &Function, bb: BlockId) -> Option<Search> {
    let block = &f.blocks[bb.index()];
    let &[size, base] = block.params.as_slice() else {
        return None;
    };
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = block.term
    else {
        return None;
    };
    if then_target.block != bb || else_target.block == bb || !word(f, size) || !word(f, base) {
        return None;
    }
    let &[next, selected] = f.edge_arg_slice(then_target.args) else {
        return None;
    };
    let (test, one) = op(f, cond, BinaryOp::Gt)?;
    if test != next || literal(f, one)? != 1 || !word(f, next) {
        return None;
    }
    let (n, half) = op(f, next, BinaryOp::Sub)?;
    let (n2, shift) = op(f, half, BinaryOp::Shr)?;
    if n != size || n2 != size || literal(f, shift)? != 1 || !word(f, half) {
        return None;
    }
    let s = f.inst(selected);
    if s.op != Opcode::Select || s.is_pinned() || !word(f, selected) {
        return None;
    }
    let compare = ValueId(s.aux);
    let (key, low, mid) = if s.a == base.0 {
        let (key, low) = op(f, compare, BinaryOp::Lt)?;
        (key, low, ValueId(s.b))
    } else if s.b == base.0 {
        let (low, key) = op(f, compare, BinaryOp::Le)?;
        (key, low, ValueId(s.a))
    } else {
        return None;
    };
    if op(f, mid, BinaryOp::Add)? != (base, half) || !word(f, mid) || f.ty(low) != f.ty(key) {
        return None;
    }
    let (row, offset) = read_at(f, low)?;
    let addr = f.inst(row);
    if addr.op != Opcode::IndexAddr || addr.b != mid.0 || addr.aux == 0 || addr.is_pinned() {
        return None;
    }
    let local = [half, mid, row, low, compare, selected, next, cond];
    let mut live = block
        .insts
        .iter()
        .copied()
        .filter(|&v| !f.inst(v).is_dead());
    if live.clone().count() != local.len()
        || !live.all(|v| local.contains(&v))
        || local.contains(&key)
        || block.params.contains(&key)
    {
        return None;
    }
    Some(Search {
        key,
        table: ValueId(addr.a),
        stride: addr.aux,
        offset,
        width: field_width(f, key)?,
        local,
    })
}

// Changing the step count must not change any other observed value, including
// inputs to exit-edge phis. Check fresh use counts rather than cached facts.
fn isolated(f: &Function, bb: BlockId, plan: &Search) -> bool {
    let [half, mid, row, low, compare, _, next, cond] = plan.local;
    let p = &f.blocks[bb.index()].params;
    [p[0], p[1], half, mid, next]
        .iter()
        .all(|&v| f.inst(v).uses == 2)
        && [row, low, compare, cond]
            .iter()
            .all(|&v| f.inst(v).uses == 1)
}

fn threshold(f: &Function, plan: &Search, n: u64) -> Option<u64> {
    if n < 16 {
        return None;
    }
    let bytes = table_bytes(f, plan.table, n, plan.stride)?;
    let mut min = u64::MAX;
    for row in bytes.chunks_exact(plan.stride as usize).skip(1) {
        min = min.min(field(row, plan.offset, plan.width)?);
    }
    if min == 0
        || (matches!(f.types.shape(f.ty(plan.key)), TypeShape::Char)
            && char::from_u32(min as u32).is_none())
    {
        return None;
    }
    Some(min)
}

// If a switch dispatches all low keys to this search, a single branch
// can bypass both the switch and the loop. Only the index escapes; keep
// the final row validation and every non-default switch edge intact.
fn bypass(
    f: &mut Function,
    head: BlockId,
    plan: &Search,
    pred: BlockId,
    min: u64,
    zero: ValueId,
) -> bool {
    use kfrc_cfg_ir::ir::{JumpTarget, RangeU32};

    let dispatch = &f.blocks[pred.index()];
    let Terminator::Switch {
        discriminant,
        cases,
        otherwise,
    } = &dispatch.term
    else {
        return false;
    };
    if *discriminant != plan.key
        || otherwise.block != head
        || cases.is_empty()
        || cases.iter().any(|&(k, _)| k < min)
        || dispatch.infrequent()
        || dispatch.is_feature_guard
    {
        return false;
    }
    let body = &f.blocks[head.index()];
    let Terminator::Branch {
        then_target,
        else_target,
        cond,
    } = body.term
    else {
        return false;
    };
    let exit = else_target.block;
    if exit == BlockId(0)
        || exit == pred
        || !else_target.args.is_empty()
        || !f.blocks[exit.index()].params.is_empty()
        || body.required_features != dispatch.required_features
        || body.is_feature_guard
        || f.blocks.iter().enumerate().any(|(i, block)| {
            let mut other = false;
            if i != head.index() {
                block.term.for_each_target(|t| other |= t.block == exit);
            }
            other
        })
    {
        return false;
    }
    let features = dispatch.required_features;
    let [_, _, _, _, cmp, selected, next, _] = plan.local;
    let limit = f.add_const(ConstData::Scalar(min.into()));
    let limit = f.append_inst(
        pred,
        InstRec::new(Opcode::Const, AliasDomain::NONE, limit.0, 0, 0),
        f.ty(plan.key),
        ValueFact::Const(min),
    );
    let small = f.append_inst(
        pred,
        InstRec::binop(BinaryOp::Lt, false, plan.key.0, limit.0),
        f.ty(cmp),
        ValueFact::Unknown,
    );
    let result = f.add_block_param(exit, f.ty(selected));
    f.remap_all_operands(|v| if v == selected { result } else { v });
    // The only in-loop use of selected was the backedge; it still needs
    // the current iteration's value rather than the exit parameter.
    let back = f.push_edge_args(&[next, selected]);
    let normal = f.push_edge_args(&[selected]);
    let fast = f.push_edge_args(&[zero]);
    f.set_term(
        head,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                args: back,
                ..then_target
            },
            else_target: JumpTarget {
                block: exit,
                args: normal,
            },
        },
    );
    let slow = f.new_block();
    let old = std::mem::replace(
        &mut f.blocks[pred.index()].term,
        Terminator::Branch {
            cond: small,
            then_target: JumpTarget {
                block: exit,
                args: fast,
            },
            else_target: JumpTarget {
                block: slow,
                args: RangeU32::EMPTY,
            },
        },
    );
    f.blocks[slow.index()].required_features = features;
    f.set_term(slow, old);
    f.bump_def_epoch();
    true
}

fn shorten(f: &mut Function, bb: BlockId, plan: &Search, rpo: &[BlockId]) -> Option<()> {
    if !isolated(f, bb, plan) {
        return None;
    }
    // Only reachable predecessors have a dominance guarantee for the key.
    // Multiple switch labels can share one argument slice.
    let mut entries = Vec::new();
    for &pred in rpo {
        if pred == bb {
            continue;
        }
        f.blocks[pred.index()].term.for_each_target(|t| {
            if t.block == bb {
                entries.push((pred, t.args));
            }
        });
    }
    let &(_, first) = entries.first()?;
    let &[n, z] = f.edge_arg_slice(first) else {
        return None;
    };
    if literal(f, n).is_none() {
        if let &[(pred, args)] = entries.as_slice()
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("search_tail")
        {
            return tail::peel(f, bb, plan, pred, args);
        }
        return None;
    }
    let count = literal(f, n)?;
    if literal(f, z)? != 0
        || !word(f, z)
        || !word(f, n)
        || entries
            .iter()
            .any(|&(_, args)| f.edge_arg_slice(args) != [n, z])
    {
        return None;
    }
    let min = threshold(f, plan, count)?;
    entries.dedup_by_key(|(p, _)| *p);
    if let &[(pred, _)] = entries.as_slice()
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("low_key_bypass")
        && bypass(f, bb, plan, pred, min, z)
    {
        return Some(());
    }
    let bit = f.ty(plan.local[4]);
    let key_ty = f.ty(plan.key);
    let size_ty = f.ty(n);
    for (pred, _) in entries {
        let mut lit = |x: u64, ty| {
            let c = f.add_const(ConstData::Scalar(x.into()));
            f.append_inst(
                pred,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                ty,
                ValueFact::Const(x),
            )
        };
        let limit = lit(min, key_ty);
        let one = lit(1, size_ty);
        let small = f.append_inst(
            pred,
            InstRec::binop(BinaryOp::Lt, false, plan.key.0, limit.0),
            bit,
            ValueFact::Unknown,
        );
        let len = f.append_inst(
            pred,
            InstRec::new(Opcode::Select, AliasDomain::NONE, small.0, one.0, n.0),
            size_ty,
            ValueFact::Unknown,
        );
        let args = f.push_edge_args(&[len, z]);
        f.blocks[pred.index()].term.for_each_target_mut(|t| {
            if t.block == bb {
                t.args = args;
            }
        });
    }
    let size = f.blocks[bb.index()].params[0];
    f.set_fact(size, ValueFact::Unknown);
    for v in plan.local {
        f.set_fact(v, ValueFact::Unknown);
    }
    f.bump_def_epoch();
    Some(())
}

pub(in crate::lowering) fn run(f: &mut Function) {
    if !f.has_loops || f.data_objects.is_empty() {
        return;
    }
    let mut order = None;
    for bi in 1..f.blocks.len() {
        let bb = BlockId(bi as u32);
        if f.blocks[bi].loop_depth == 0 || f.blocks[bi].is_cold {
            continue;
        }
        let Some(plan) = search(f, bb) else { continue };
        let rpo = order.get_or_insert_with(|| f.compute_rpo());
        if !rpo.contains(&bb) {
            continue;
        }
        f.recompute_uses_in(rpo);
        let epoch = f.cfg_epoch;
        if shorten(f, bb, &plan, rpo).is_some() {
            if epoch != f.cfg_epoch {
                f.analyze_cfg_and_uses();
                order = None;
            } else {
                f.recompute_uses_in(rpo);
            }
        }
    }
}

mod tail;

#[cfg(test)]
mod tests;
