//! A guarded binary search starting at size > 1 always finishes at
//! size 2: ceil(n/2) is at least 2 for n > 2 and strictly smaller than n.
//! Peel that step into a fixed +1 probe. One entry test replaces the last
//! shift, size update, comparison, and branch; no extra table row is read.
use super::*;
use kfrc_cfg_ir::ir::{JumpTarget, RangeU32};

pub(super) fn peel(
    f: &mut Function,
    head: BlockId,
    plan: &Search,
    pred: BlockId,
    args: RangeU32,
) -> Option<()> {
    let &[n, start] = f.edge_arg_slice(args) else {
        return None;
    };
    let [_, mid, row, low, cmp, selected, _, test] = plan.local;
    let entry = &f.blocks[pred.index()];
    let body = &f.blocks[head.index()];
    let features = entry.required_features;
    let Terminator::Branch {
        cond,
        then_target,
        else_target: small,
    } = entry.term
    else {
        return None;
    };
    let Terminator::Branch {
        then_target: back,
        else_target: exit,
        ..
    } = body.term
    else {
        return None;
    };
    let (len, one) = op(f, cond, BinaryOp::Gt)?;
    if entry.is_feature_guard
        || body.is_feature_guard
        || entry.infrequent()
        || features != body.required_features
        || then_target.block != head
        || len != n
        || !word(f, n)
        || literal(f, one) != Some(1)
        || !word(f, one)
        || literal(f, start) != Some(0)
        || !word(f, start)
        || small.block != exit.block
        || exit.block == pred
        || exit.block == BlockId(0)
        || f.edge_arg_slice(small.args) != [start]
        || f.edge_arg_slice(exit.args) != [selected]
        || f.inst(selected).uses != 2
        || f.inst(low).a != row.0
        || f.inst(plan.table).op != Opcode::IndexAddr
    {
        return None;
    }
    let base = body.params[1];
    let check = f.new_block();
    let tail = f.new_block();
    f.blocks[check.index()].required_features = features;
    f.blocks[tail.index()].required_features = features;
    let id = f.add_const(ConstData::Scalar(2));
    let two = f.append_inst(
        pred,
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
        f.ty(one),
        ValueFact::Const(2),
    );
    let large = f.append_inst(
        check,
        InstRec::binop(BinaryOp::Gt, false, n.0, two.0),
        f.ty(cond),
        ValueFact::Unknown,
    );
    let init = f.push_edge_args(&[start]);
    f.set_term(
        pred,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: check,
                args: RangeU32::EMPTY,
            },
            else_target: small,
        },
    );
    f.set_term(
        check,
        Terminator::Branch {
            cond: large,
            then_target,
            else_target: JumpTarget {
                block: tail,
                args: init,
            },
        },
    );

    // The test alone changes in the main loop. Its false edge now
    // carries the index entering the final iteration, not the result.
    f.inst_table.get_mut(test).b = two.0;
    f.set_fact(test, ValueFact::Unknown);
    f.set_term(
        head,
        Terminator::Branch {
            cond: test,
            then_target: back,
            else_target: JumpTarget {
                block: tail,
                args: exit.args,
            },
        },
    );

    let cur = f.add_block_param(tail, f.ty(base));
    let mut map = vec![(base, cur), (plan.local[0], one)];
    let mut result = cur;
    for v in [mid, row, low, cmp, selected] {
        let mut rec = f.inst(v);
        rec.uses = 0;
        result = f.append_inst(tail, rec, f.ty(v), ValueFact::Unknown);
        f.remap_inst_operands(result, |old| {
            map.iter()
                .find(|&&(k, _)| k == old)
                .map_or(old, |&(_, new)| new)
        });
        map.push((v, result));
    }
    let args = f.push_edge_args(&[result]);
    f.set_term(tail, Terminator::Goto(JumpTarget { args, ..exit }));
    f.bump_def_epoch();
    Some(())
}
