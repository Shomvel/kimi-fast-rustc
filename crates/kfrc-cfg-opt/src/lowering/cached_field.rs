//! Forward a checked cache entry across its initialization diamond.
//! A hit already has the word; a miss ends with the exact replacement
//! store. Reads that might see another write are left alone.
use kfrc_body::{BinaryOp, CastKind, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact, ValueId, decode_binop,
    encode_cast,
};
use kfrc_cfg_ir::pointer::scalar_const_u64;

struct Test {
    load: ValueId,
    invalid: u64,
    hit: JumpTarget,
}

fn test(f: &Function, bb: BlockId) -> Option<Test> {
    let block = &f.blocks[bb.index()];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = block.term
    else {
        return None;
    };
    if block.is_feature_guard || then_target.block == else_target.block {
        return None;
    }
    let c = f.inst(cond);
    if c.op != Opcode::BinOp || c.is_dead() || c.is_pinned() {
        return None;
    }
    let hit = match decode_binop(c.aux) {
        BinaryOp::Eq => else_target,
        BinaryOp::Ne => then_target,
        _ => return None,
    };
    let (a, b) = (ValueId(c.a), ValueId(c.b));
    let (load, k) = if f.inst(a).op == Opcode::Load {
        (a, b)
    } else {
        (b, a)
    };
    let r = f.inst(load);
    if r.op != Opcode::Load
        || r.alias.is_none()
        || r.is_dead()
        || r.is_pinned()
        || f.ty(load) != f.ty(k)
        || !matches!(
            f.types.shape(f.ty(load)),
            TypeShape::Int { signed: false, .. }
        )
    {
        return None;
    }
    let invalid = scalar_const_u64(f, k)?;
    Some(Test { load, invalid, hit })
}

fn pure(f: &Function, insts: &[ValueId]) -> bool {
    insts.iter().all(|&v| {
        let r = f.inst(v);
        r.is_dead() || (!r.is_pinned() && !r.op.has_side_effects())
    })
}

fn same_location(a: InstRec, b: InstRec) -> bool {
    a.a == b.a && a.aux == b.aux && a.alias == b.alias
}

fn replacement(f: &Function, probe: &Test, from: BlockId, init: BlockId) -> Option<ValueId> {
    use kfrc_body::TypeOracle;
    let read = f.inst(probe.load);
    let at = &f.blocks[from.index()].insts;
    let pos = at.iter().position(|&v| v == probe.load)?;
    if !pure(f, &at[pos + 1..]) {
        return None;
    }
    let store = f.blocks[init.index()]
        .insts
        .iter()
        .rev()
        .map(|&v| f.inst(v))
        .find(|r| !r.is_dead())?;
    // Stores are pinned by construction. Keep the write exactly where
    // it was and forward only its operand to the following unpinned read.
    if store.op != Opcode::Store || !same_location(read, store) {
        return None;
    }
    let val = ValueId(store.b);
    let ty = f.ty(val);
    let bytes = f.types.size_align(f.ty(probe.load))?.size;
    if !matches!(bytes, 1 | 2 | 4 | 8) || f.types.size_align(ty)?.size != bytes {
        return None;
    }
    // A narrow enum is useful here, but a product with padding or a
    // pointer niche must never be reinterpreted as an integer word.
    match f.types.shape(ty) {
        TypeShape::Int { .. } | TypeShape::Char => {}
        TypeShape::Adt { .. }
            if bytes == 1
                && f.types.semantic().is_enum(ty)
                && f.types.scalar_valid_range(ty)?.bits() == 8 => {}
        _ => return None,
    }
    let max_value = u64::MAX >> (64 - 8 * bytes);
    let (lo, hi) = match f.fact(val) {
        ValueFact::UnsignedRange { min, max } => (min, max),
        ValueFact::Const(k) => (k, k),
        _ => return None,
    };
    (lo <= hi
        && hi <= max_value
        && probe.invalid <= max_value
        && !(lo..=hi).contains(&probe.invalid))
    .then_some(val)
}

fn recheck(f: &Function, preds: &[Vec<BlockId>], probe: &Test) -> Option<(BlockId, Test)> {
    let join = probe.hit.block;
    let b = &f.blocks[join.index()];
    let matches = |bb: BlockId| {
        let checked = test(f, bb)?;
        let insts = &f.blocks[bb.index()].insts;
        let i = insts.iter().position(|&v| v == checked.load)?;
        (checked.invalid == probe.invalid
            && f.ty(checked.load) == f.ty(probe.load)
            && same_location(f.inst(checked.load), f.inst(probe.load))
            && pure(f, &insts[..i]))
        .then_some((bb, checked))
    };
    if let Some(direct) = matches(join) {
        return Some(direct);
    }
    if !pure(f, &b.insts) {
        return None;
    }
    let mut result = None;
    b.term.for_each_target(|edge| {
        let dest = edge.block;
        if result.is_none()
            && dest != BlockId(0)
            && dest != join
            && preds[dest.index()] == [join]
            && f.blocks[dest.index()].required_features == b.required_features
        {
            result = matches(dest);
        }
    });
    result
}

pub(super) fn fold(f: &mut Function) -> bool {
    // Rewrites only remove edges. A stale predecessor can prevent a match
    // but cannot hide a new source of data for a later check.
    let mut preds = None;
    let mut changed = false;
    for i in 0..f.blocks.len() {
        let from = BlockId(i as u32);
        let Some(probe) = test(f, from) else { continue };
        let join = probe.hit.block;
        let features = f.blocks[i].required_features;
        let b = &f.blocks[join.index()];
        if join == BlockId(0)
            || join == from
            || b.is_feature_guard
            || b.required_features != features
            || probe.hit.args.len != 0
            || !b.params.is_empty()
            || !matches!(b.term, Terminator::Branch { .. })
        {
            continue;
        }
        let preds = preds.get_or_insert_with(|| f.predecessors());
        let [a, b] = preds[join.index()][..] else {
            continue;
        };
        let init = if a == from {
            b
        } else if b == from {
            a
        } else {
            continue;
        };
        let tail = &f.blocks[init.index()];
        if init == BlockId(0)
            || init == from
            || init == join
            || tail.is_feature_guard
            || tail.required_features != features
            || !matches!(tail.term, Terminator::Goto(t) if t.block == join && t.args.len == 0)
        {
            continue;
        }
        let Some(val) = replacement(f, &probe, from, init) else {
            continue;
        };
        let Some((checked, guard)) = recheck(f, preds, &probe) else {
            continue;
        };
        if checked == BlockId(0) || checked == from || checked == init {
            continue;
        }
        let ty = f.ty(probe.load);
        let new = if f.ty(val) == ty {
            val
        } else {
            f.append_inst(
                init,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::Transmute),
                    val.0,
                    0,
                ),
                ty,
                f.fact(val),
            )
        };
        let param = f.add_block_param(join, ty);
        for (src, word) in [(from, probe.load), (init, new)] {
            let args = f.push_edge_args(&[word]);
            f.blocks[src.index()].term.for_each_target_mut(|t| {
                if t.block == join {
                    t.args = args;
                }
            });
        }
        *f.inst_mut(guard.load) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, param.0, 0);
        f.set_fact(guard.load, ValueFact::Unknown);
        f.set_term(checked, Terminator::Goto(guard.hit));
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests;
