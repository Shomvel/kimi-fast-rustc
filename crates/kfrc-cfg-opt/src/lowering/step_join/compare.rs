//! Thread a cheap direct item through a comparison at the end of a
//! variable-step scan. The index is needed only on a successful match.
use super::*;
use crate::{lowering::range_table::literal, reducers::plain_target};
use kfrc_cfg_ir::ir::JumpTarget;

fn thread(f: &mut Function, pred: BlockId, target: JumpTarget) -> Option<()> {
    let dst = target.block;
    let b = &f.blocks[dst.index()];
    let p = &f.blocks[pred.index()];
    if pred == dst
        || p.is_feature_guard
        || b.is_feature_guard
        || b.loop_depth == 0
        || p.required_features != b.required_features
    {
        return None;
    }
    let &[advance, item] = f.edge_arg_slice(target.args) else {
        return None;
    };
    let &[next, decoded] = b.params.as_slice() else {
        return None;
    };
    let (index, one) = op(f, advance, BinaryOp::Add)?;
    if literal(f, one) != Some(1)
        || !word(f, index)
        || f.ty(advance) != f.ty(next)
        || f.ty(item) != f.ty(decoded)
        || !p.insts.contains(&advance)
        || !p.insts.contains(&item)
    {
        return None;
    }
    let direct = f.inst(item);
    if direct.op != Opcode::Cast
        || direct.is_pinned()
        || direct.is_dead()
        || decode_cast(direct.aux) != CastKind::IntToInt
    {
        return None;
    }
    let Terminator::Branch {
        cond,
        then_target: yes,
        else_target: no,
    } = b.term
    else {
        return None;
    };

    let (needle, key) = op(f, cond, BinaryOp::Eq)?;
    let cast = f.inst(key);
    if cast.op != Opcode::Cast
        || cast.is_dead()
        || cast.is_pinned()
        || cast.a != decoded.0
        || decode_cast(cast.aux) != CastKind::Transmute
        || f.ty(needle) != f.ty(key)
        || f.scalar_int_info(f.ty(key))?.0 != 32
        || f.scalar_int_info(f.ty(decoded))?.0 != 32
        || yes.block == no.block
        || yes.block == dst
        || no.block == dst
        || f.edge_arg_slice(yes.args) != [next]
        || f.inst(index).op != Opcode::BlockParam
        || f.inst(index).a != yes.block.0
    {
        return None;
    }
    // Count the exact uses in the join and in its backedge. All other
    // values (including a mismatch argument) must come from outside it.
    if ![advance, next, decoded, key, cond]
        .into_iter()
        .all(|v| f.inst(v).uses == 1)
        || !b.insts.contains(&key)
        || !b.insts.contains(&cond)
        || b.insts
            .iter()
            .any(|&v| v != key && v != cond && !f.inst(v).is_dead())
    {
        return None;
    }
    let required = b.required_features;
    let mut convert = cast;
    convert.a = item.0;
    let local = f.append_inst(pred, convert, f.ty(key), ValueFact::Unknown);
    let mut cmp = f.inst(cond);
    cmp.b = local.0;
    let match_item = f.append_inst(pred, cmp, f.ty(cond), ValueFact::Unknown);
    let step = f.new_block();
    f.blocks[step.index()].required_features = required;
    f.blocks[pred.index()].insts.retain(|&v| v != advance);
    f.blocks[step.index()].insts.push(advance);
    let args = f.push_edge_args(&[advance]);
    f.set_term(
        step,
        Terminator::Goto(JumpTarget {
            block: yes.block,
            args,
        }),
    );
    let args = f.edge_arg_slice(no.args).to_vec();
    let mismatch = JumpTarget {
        block: no.block,
        args: f.push_edge_args(&args),
    };
    f.set_term(
        pred,
        Terminator::Branch {
            cond: match_item,
            then_target: plain_target(step),
            else_target: mismatch,
        },
    );
    f.recompute_uses();
    Some(())
}

pub(in crate::lowering) fn fold(f: &mut Function) -> bool {
    for i in 1..f.blocks.len() {
        if let Terminator::Goto(t) = f.blocks[i].term
            && t.args.len == 2
            && thread(f, BlockId(i as u32), t).is_some()
        {
            return true;
        }
    }
    false
}
