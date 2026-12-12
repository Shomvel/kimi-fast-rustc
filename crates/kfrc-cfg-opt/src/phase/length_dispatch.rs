//! Group a chain of short equality diamonds by their common length operand.
//! Compute the short-site proofs *before* threading away their length guards.
use super::*;
use kfrc_cfg_ir::ir::{decode_binop, decode_cast};
use kfrc_cfg_ir::pointer::scalar_const_u64;

struct Arm {
    guard: BlockId,
    compare: JumpTarget,
    miss: JumpTarget,
    len: ValueId,
    bytes: u8,
}

fn arm(f: &Function, guard: BlockId) -> Option<Arm> {
    let block = &f.blocks[guard.index()];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = block.term
    else {
        return None;
    };
    let r = f.inst(cond);
    if r.op != Opcode::BinOp || block.is_feature_guard {
        return None;
    }
    let (compare, miss) = match decode_binop(r.aux) {
        BinaryOp::Eq => (then_target, else_target),
        BinaryOp::Ne => (else_target, then_target),
        _ => return None,
    };
    if !compare.args.is_empty() || !miss.args.is_empty() || compare.block == miss.block {
        return None;
    }
    let body = &f.blocks[compare.block.index()];
    let Terminator::Branch {
        then_target,
        else_target,
        ..
    } = body.term
    else {
        return None;
    };
    if body.is_feature_guard || (then_target != miss && else_target != miss) {
        return None;
    }
    // Single-byte arms may already be scalar loads. The guard alone
    // determines which body runs; no inspection of that body's effects.
    let (len, k) = if f.inst(ValueId(r.a)).op == Opcode::SliceLen {
        (ValueId(r.a), ValueId(r.b))
    } else {
        (ValueId(r.b), ValueId(r.a))
    };
    if f.inst(len).op != Opcode::SliceLen
        || f.scalar_int_info(f.ty(len)) != Some((64, false))
        || f.ty(k) != f.ty(len)
        || f.inst(k).op != Opcode::Const
    {
        return None;
    }
    let bytes @ 0..=8 = scalar_const_u64(f, k)? else {
        return None;
    };
    Some(Arm {
        guard,
        compare,
        miss,
        len,
        bytes: bytes as u8,
    })
}

// Only literal construction and comparisons may move to the dispatch block.
// In particular, leave every memory access behind its original length test.
fn can_hoist(f: &Function, bb: BlockId) -> bool {
    let block = &f.blocks[bb.index()];
    block.params.is_empty()
        && block.required_features == f.blocks[0].required_features
        && block.insts.iter().all(|&v| {
            let r = f.inst(v);
            r.is_dead()
                || (!r.is_pinned()
                    && match r.op {
                        Opcode::Const => true,
                        Opcode::MakeSlice => [r.a, r.b]
                            .iter()
                            .all(|&x| f.inst(ValueId(x)).op == Opcode::Const),
                        Opcode::Cast => {
                            decode_cast(r.aux) == CastKind::Transmute
                                && f.inst(ValueId(r.a)).op == Opcode::MakeSlice
                                && super::short_equality::byte_slice(f, v)
                                && super::short_equality::byte_slice(f, ValueId(r.a))
                        }
                        Opcode::BinOp => {
                            matches!(block.term, Terminator::Branch { cond,.. } if cond==v)
                                && matches!(decode_binop(r.aux), BinaryOp::Eq | BinaryOp::Ne)
                        }
                        _ => false,
                    })
        })
}

pub(super) fn group(f: &mut Function) -> bool {
    if f.has_loops {
        return false;
    }
    let Some(first) = arm(f, BlockId(0)) else {
        return false;
    };
    let len = first.len;
    let preds = f.predecessors();
    let mut arms = Vec::new();
    let mut current = first;
    loop {
        // No external entry may observe a threaded miss or bypass a definition.
        if preds[current.compare.block.index()] != [current.guard] || current.len != len {
            break;
        }
        let next = current.miss.block;
        let incoming = &preds[next.index()];
        let closed = incoming.len() == 2
            && incoming.contains(&current.guard)
            && incoming.contains(&current.compare.block);
        arms.push(current);
        if !closed || !can_hoist(f, next) || arms.len() >= 64 {
            break;
        }
        let Some(a) = arm(f, next) else { break };
        current = a;
    }
    if arms.len() < 6 {
        return false;
    }
    let otherwise = arms.last().unwrap().miss;
    let mut heads = [None; 9];
    // Work backwards: a failed comparison tries the next literal of this
    // length, or the original continuation if the group has been exhausted.
    for a in arms.iter().rev() {
        let next = heads[a.bytes as usize]
            .replace(a.compare)
            .unwrap_or(otherwise);
        f.blocks[a.compare.block.index()]
            .term
            .for_each_target_mut(|t| {
                if *t == a.miss {
                    *t = next;
                }
            });
    }
    for a in arms.iter().skip(1) {
        let insts = std::mem::take(&mut f.blocks[a.guard.index()].insts);
        f.blocks[0].insts.extend(insts);
        f.blocks[a.guard.index()].term = Terminator::Unreachable;
    }
    let cases = heads
        .into_iter()
        .enumerate()
        .filter_map(|(k, t)| Some((k as u64, t?)))
        .collect();
    f.set_term(
        BlockId(0),
        Terminator::Switch {
            discriminant: len,
            cases,
            otherwise,
        },
    );
    true
}

#[cfg(test)]
#[path = "length_dispatch_tests.rs"]
mod tests;
