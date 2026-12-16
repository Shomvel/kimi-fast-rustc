//! Reuse the updated state on the second leg of an unrolled loop.
//! After reassociation, keeping x live for x + 2*k prevents both exits
//! from using the same register for the loop state. The first leg already
//! computes x + k; use that value for the next step as well.
use crate::util::const_scalar_of;
use kfrc_body::{BinaryOp, TypeShape};
use kfrc_cfg_ir::ir::{BlockId, Function, JumpTarget, Opcode, Terminator, ValueId, decode_binop};

fn addend(f: &Function, value: ValueId, base: ValueId) -> Option<(ValueId, u64)> {
    let r = f.inst(value);
    if r.op != Opcode::BinOp
        || r.is_dead()
        || r.is_pinned()
        || r.is_signed()
        || decode_binop(r.aux) != BinaryOp::Add
        || f.ty(value) != f.ty(base)
    {
        return None;
    }
    let k = match (ValueId(r.a), ValueId(r.b)) {
        (a, b) if a == base => b,
        (a, b) if b == base => a,
        _ => return None,
    };
    if f.ty(k) != f.ty(base) || f.inst(k).op != Opcode::Const {
        return None;
    }
    Some((k, const_scalar_of(f, k)?))
}

fn pair(
    f: &Function,
    latch: BlockId,
    back: JumpTarget,
    exit: JumpTarget,
) -> Option<(ValueId, ValueId, ValueId, ValueId)> {
    let head = &f.blocks[back.block.index()];
    if back.args.is_empty()
        || exit.args.is_empty()
        || back.block == latch
        || exit.block == back.block
        || exit.block == latch
        || head.loop_depth == 0
    {
        return None;
    }
    let Terminator::Branch {
        then_target,
        else_target,
        ..
    } = head.term
    else {
        return None;
    };
    let first_exit = if then_target.block == latch {
        else_target
    } else if else_target.block == latch {
        then_target
    } else {
        return None;
    };
    if first_exit.block != exit.block {
        return None;
    }
    for (&base, &second) in head.params.iter().zip(f.edge_arg_slice(back.args)) {
        let Some((_, twice)) = addend(f, second, base) else {
            continue;
        };
        // Small displacements can already use independent LEAs.
        if i32::try_from(twice as i64).is_ok()
            || !matches!(f.types.shape(f.ty(base)), TypeShape::Int { width, signed: false } if width.bits(64) == 64)
            || !f.blocks[latch.index()].insts.contains(&second)
        {
            continue;
        }
        for (&first, &out) in f
            .edge_arg_slice(first_exit.args)
            .iter()
            .zip(f.edge_arg_slice(exit.args))
        {
            if out != second {
                continue;
            }
            let Some((step, k)) = addend(f, first, base) else {
                continue;
            };
            if k.wrapping_mul(2) == twice && head.insts.contains(&first) {
                return Some((base, first, second, step));
            }
        }
    }
    None
}

pub(super) fn fold(f: &mut Function) -> bool {
    let mut changed = false;
    let mut preds = None;
    for i in 1..f.blocks.len() {
        let b = &f.blocks[i];
        if b.loop_depth == 0 {
            continue;
        }
        let Terminator::Branch {
            then_target: a,
            else_target: b,
            ..
        } = b.term
        else {
            continue;
        };
        let latch = BlockId(i as u32);
        let Some((base, first, second, step)) =
            pair(f, latch, a, b).or_else(|| pair(f, latch, b, a))
        else {
            continue;
        };
        // Do not pay for another traversal unless both additions match.
        // A sole predecessor proves that the first addition dominates the latch.
        let preds = preds.get_or_insert_with(|| {
            f.recompute_uses();
            f.predecessors()
        });
        if preds[i].len() != 1 || f.inst(base).uses != 2 {
            continue;
        }
        let update = f.inst_mut(second);
        update.a = first.0;
        update.b = step.0;
        changed = true;
    }
    if changed {
        f.bump_def_epoch();
    }
    changed
}

#[cfg(test)]
mod tests;
