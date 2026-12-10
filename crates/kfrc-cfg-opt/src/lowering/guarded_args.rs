//! Drop a redundant choice of block arguments when the join retests the same
//! scalar. On the equality edge the tag already equals the constant, and
//! values consumed exclusively on the inequality path are unobservable.
use crate::util::const_scalar_of;
use kfrc_body::BinaryOp;
use kfrc_body::fx_hash::HashMap;
use kfrc_cfg_ir::ir::{BlockId, Function, JumpTarget, Opcode, Terminator, ValueId, decode_binop};

struct Choice {
    input: BlockId,
    keep: JumpTarget,
    unequal: JumpTarget,
    differing: Vec<ValueId>,
}

// Return (value, constant, true on equality). Exclude float/pointer and
// wider-than-u64 comparisons; the constant must describe the tested type.
fn test(f: &Function, v: ValueId) -> Option<(ValueId, u64, bool)> {
    let r = f.inst(v);
    if r.op != Opcode::BinOp {
        return None;
    }
    let eq = match decode_binop(r.aux) {
        BinaryOp::Eq => true,
        BinaryOp::Ne => false,
        _ => return None,
    };
    let (a, b) = (ValueId(r.a), ValueId(r.b));
    if f.ty(a) != f.ty(b) || f.scalar_int_info(f.ty(a))?.0 > 64 {
        return None;
    }
    if let Some(k) = const_scalar_of(f, b) {
        Some((a, k, eq))
    } else {
        Some((b, const_scalar_of(f, a)?, eq))
    }
}

fn choice(f: &Function, input: BlockId) -> Option<Choice> {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = f.blocks[input.index()].term
    else {
        return None;
    };
    if then_target.block != else_target.block || then_target.args == else_target.args {
        return None;
    }
    let join = &f.blocks[then_target.block.index()];
    let Terminator::Branch {
        cond: retest,
        then_target: yes,
        else_target: no,
    } = join.term
    else {
        return None;
    };
    if yes.block == no.block {
        return None;
    }
    let (x, k, eq) = test(f, cond)?;
    let (tag, rhs, eq2) = test(f, retest)?;
    if k != rhs || f.ty(tag) != f.ty(x) {
        return None;
    }
    let tag_i = join.params.iter().position(|&p| p == tag)?;
    let (equal, keep) = if eq {
        (then_target, else_target)
    } else {
        (else_target, then_target)
    };
    let a = f.edge_arg_slice(equal.args);
    let b = f.edge_arg_slice(keep.args);
    if b[tag_i] != x || !(a[tag_i] == x || const_scalar_of(f, a[tag_i]) == Some(k)) {
        return None;
    }
    let differing = join
        .params
        .iter()
        .enumerate()
        .filter_map(|(i, &p)| (i != tag_i && a[i] != b[i]).then_some(p))
        .collect();
    Some(Choice {
        input,
        keep,
        unequal: if eq2 { no } else { yes },
        differing,
    })
}

pub(super) fn fold(f: &mut Function) {
    let choices: Vec<_> = (0..f.blocks.len())
        .filter_map(|i| choice(f, BlockId(i as u32)))
        .collect();
    if choices.is_empty() {
        return;
    }
    f.recompute_uses();
    let preds = f.predecessors();
    for Choice {
        input,
        keep,
        unequal,
        differing,
    } in choices
    {
        // Count only uses known to execute on inequality. A use in a shared
        // successor or after reconvergence must keep the original arguments.
        let mut covered: HashMap<_, u32> = differing.iter().map(|&p| (p, 0)).collect();
        let mut count = |v| {
            if let Some(n) = covered.get_mut(&v) {
                *n += 1;
            }
        };
        for &v in f.edge_arg_slice(unequal.args) {
            count(v);
        }
        if unequal.block != BlockId(0) && preds[unequal.block.index()] == [keep.block] {
            for &v in &f.blocks[unequal.block.index()].insts {
                if !f.inst(v).is_dead() {
                    f.for_each_operand(v, &mut count);
                }
            }
        }
        if covered.iter().all(|(&p, &n)| {
            let uses = f.inst(p).uses;
            uses != u8::MAX && u32::from(uses) == n
        }) {
            // Keep the join and every instruction in it (including lifetimes).
            // Only replace the two parallel edges with one of the original edges.
            f.set_term(input, Terminator::Goto(keep));
        }
    }
}

#[cfg(test)]
mod tests;
