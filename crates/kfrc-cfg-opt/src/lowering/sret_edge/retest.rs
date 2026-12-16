//! Split a repacking join that immediately repeats the return-tag test.
//! Keep the join for equality; the inequality edge already has the precise
//! SSA arguments needed by its continuation, including any repacked lanes.
use super::*;
use crate::util::const_scalar_of;

struct Test {
    tag: ValueId,
    key: u64,
    cond: ValueId,
    equal: JumpTarget,
    other: JumpTarget,
}

fn test(f: &Function, bb: BlockId) -> Option<Test> {
    let branch = crate::util::EqualityBranch::read(f, bb)?;
    let (cond, equal, other) = (branch.cond, branch.equal, branch.other);
    if f.inst(cond).is_pinned() || equal.block == other.block {
        return None;
    }
    // Physical tags and literals may be u64 and usize respectively.
    let (tag, literal) = branch.with_literal(f)?;
    let (bits, false) = crate::util::integer(f, tag)? else { return None };
    if crate::util::integer(f, literal) != Some((bits, false)) {
        return None;
    }
    Some(Test {
        tag,
        key: const_scalar_of(f, literal)?,
        cond,
        equal,
        other,
    })
}

// All uses must stay dominated after splitting. Count both private targets
// and the retest itself. Exclude shared operand storage (extra/edge args)
// from the arm we rewrite; those uses, like any later use, veto threading.
fn confined(f: &Function, params: &[ValueId], again: &Test) -> bool {
    let mut counts = vec![0u32; params.len()];
    let mut count = |v| {
        if let Some(i) = params.iter().position(|&p| p == v) {
            counts[i] += 1;
        }
    };
    count(again.tag);
    for target in [again.equal, again.other] {
        let b = &f.blocks[target.block.index()];
        for &v in &b.insts {
            let r = f.inst(v);
            if !r.is_dead() && (target == again.equal || !r.op.uses_extra_slice()) {
                f.for_each_operand(v, &mut count);
            }
        }
        if target == again.equal {
            f.for_each_term_operand(&b.term, &mut count);
        } else if let Some(v) = b.term.operand() {
            count(v);
        }
    }
    params.iter().zip(counts).all(|(&p, n)| {
        let uses = f.inst(p).uses;
        uses != u8::MAX && u32::from(uses) == n
    })
}

fn bypass(f: &mut Function, head: BlockId, first: Test, preds: &[Vec<BlockId>]) -> Option<()> {
    let eq = first.equal.block;
    let ne = first.other.block;
    let Terminator::Goto(a) = f.blocks[eq.index()].term else {
        return None;
    };
    let join = a.block;
    let again = test(f, join)?;
    let (prev, b) = if ne == join {
        (head, first.other)
    } else {
        let Terminator::Goto(b) = f.blocks[ne.index()].term else {
            return None;
        };
        if b.block != join || preds[ne.index()] != [head] {
            return None;
        }
        (ne, b)
    };
    let yes = again.equal.block;
    let no = again.other.block;
    let block = &f.blocks[join.index()];
    if [eq, ne, join, yes, no].iter().any(|&bb| {
        let arm = &f.blocks[bb.index()];
        bb == head
            || bb == BlockId(0)
            || arm.is_feature_guard
            || arm.required_features != f.blocks[head.index()].required_features
    }) || preds[eq.index()] != [head]
        || preds[join.index()].len() != 2
        || preds[yes.index()] != [join]
        || preds[no.index()] != [join]
        || !again.equal.args.is_empty()
        || !again.other.args.is_empty()
        || first.key != again.key
        || f.ty(first.tag) != f.ty(again.tag)
        || f.inst(again.cond).uses != 1
        || !block.insts.contains(&again.cond)
    {
        return None;
    }
    let i = block.params.iter().position(|&p| p == again.tag)?;
    let literal = *f.edge_arg_slice(a.args).get(i)?;
    let args = f.edge_arg_slice(b.args);
    if f.inst(literal).op != Opcode::Const
        || const_scalar_of(f, literal)? != first.key
        || f.ty(literal) != f.ty(first.tag)
        || *args.get(i)? != first.tag
        || block
            .params
            .iter()
            .zip(args)
            .any(|(&p, &v)| f.ty(p) != f.ty(v))
    {
        return None;
    }
    let mut dead = None;
    for &v in &block.insts {
        let r = f.inst(v);
        if v == again.cond || r.is_dead() {
            continue;
        }
        if r.op != Opcode::StorageDead || r.uses != 0 || dead.replace(v).is_some() {
            return None;
        }
    }
    if !confined(f, &block.params, &again) {
        return None;
    }

    let params = block.params.clone();
    let args = args.to_vec();
    let map = |v| params.iter().position(|&p| p == v).map_or(v, |i| args[i]);
    for i in 0..f.blocks[no.index()].insts.len() {
        let v = f.blocks[no.index()].insts[i];
        let r = f.inst(v);
        if !r.is_dead() && !r.op.uses_extra_slice() {
            f.remap_inst_operands(v, map);
        }
    }
    f.remap_term_operands(no, map);
    if let Some(v) = dead {
        let marker = f.alloc_inst(f.inst(v), f.ty(v), f.fact(v));
        f.blocks[no.index()].insts.insert(0, marker);
    }
    f.blocks[prev.index()].term.retarget(join, again.other);
    f.set_term(join, Terminator::Goto(again.equal));
    f.mark_dead(again.cond);
    f.bump_mem_epoch();
    Some(())
}

pub(super) fn thread(f: &mut Function) {
    let mut preds = None;
    for head in f.compute_rpo() {
        if f.blocks[head.index()].is_feature_guard {
            continue;
        }
        let Some(first) = test(f, head) else { continue };
        if f.inst(first.tag).op != Opcode::Load
            || !snapshot(f, head).is_some_and(|(_, loads)| loads.contains(&first.tag))
        {
            continue;
        }
        let incoming = preds.get_or_insert_with(|| {
            f.recompute_uses();
            f.predecessors()
        });
        if bypass(f, head, first, incoming).is_some() {
            preds = None;
        }
    }
}
