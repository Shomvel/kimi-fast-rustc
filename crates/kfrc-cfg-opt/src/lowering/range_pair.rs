//! Turn two equal unsigned intervals that only differ by one bit into one
//! membership test. The bit must be constant throughout either interval.
use crate::util::const_scalar_of;
use kfrc_body::{BinaryOp, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
    decode_binop,
};

struct Interval {
    x: ValueId,
    low: ValueId,
    length: ValueId,
    sub: ValueId,
    test: ValueId,
    hit: JumpTarget,
    miss: JumpTarget,
}

fn interval(f: &Function, bb: BlockId) -> Option<Interval> {
    let Terminator::Branch {
        cond,
        then_target: hit,
        else_target: miss,
    } = f.blocks[bb.index()].term
    else {
        return None;
    };
    let cmp = f.inst(cond);
    if cmp.op != Opcode::BinOp
        || decode_binop(cmp.aux) != BinaryOp::Le
        || cmp.is_signed()
        || cmp.is_pinned()
    {
        return None;
    }
    let sub = ValueId(cmp.a);
    let s = f.inst(sub);
    if s.op != Opcode::BinOp || decode_binop(s.aux) != BinaryOp::Sub || s.is_pinned() {
        return None;
    }
    let x = ValueId(s.a);
    let low = ValueId(s.b);
    let length = ValueId(cmp.b);
    if [sub, low, length].iter().any(|&v| f.ty(v) != f.ty(x)) {
        return None;
    }
    Some(Interval {
        x,
        low,
        length,
        sub,
        test: cond,
        hit,
        miss,
    })
}

fn folded_mask(a: u64, b: u64, width: u64, bits: u8) -> Option<u64> {
    let bit = a ^ b;
    if !bit.is_power_of_two() || (a & (bit - 1)).checked_add(width)? >= bit {
        return None;
    }
    let full = u64::MAX
        .checked_shr(u32::from(64u8.checked_sub(bits)?))
        .unwrap_or(0);
    if (a | b | width) & !full != 0 {
        return None;
    }
    Some(full ^ bit)
}

pub(super) fn fold(f: &mut Function) {
    for bi in 0..f.blocks.len() {
        let bb = BlockId(bi as u32);
        let Some(a) = interval(f, bb) else { continue };
        let middle = a.miss.block;
        if middle == bb || a.miss.args.len != 0 {
            continue;
        }
        let Some(b) = interval(f, middle) else {
            continue;
        };
        // The second test is bypassed only on its hit; on rejection it
        // still runs. Other predecessors of the second test are unchanged.
        if a.x != b.x
            || a.hit.block != b.hit.block
            || a.hit.block == middle
            || f.edge_arg_slice(a.hit.args) != f.edge_arg_slice(b.hit.args)
        {
            continue;
        }
        let mid = &f.blocks[middle.index()];
        if mid.is_feature_guard
            || mid.required_features != f.blocks[bi].required_features
            || mid.insts.iter().any(|&v| {
                let r = f.inst(v);
                !r.is_dead()
                    && (r.is_pinned() || (v != b.sub && v != b.test && r.op != Opcode::Const))
            })
        {
            continue;
        }
        let (Some(lo), Some(hi), Some(n), Some(m)) = (
            const_scalar_of(f, a.low),
            const_scalar_of(f, b.low),
            const_scalar_of(f, a.length),
            const_scalar_of(f, b.length),
        ) else {
            continue;
        };
        if n != m {
            continue;
        }
        let ty = f.ty(a.x);
        let TypeShape::Int { width, .. } = f.types.shape(ty) else {
            continue;
        };
        let Some(mask) = folded_mask(lo, hi, n, width.bits(64)) else {
            continue;
        };
        let base = if lo < hi { a.low } else { b.low };
        // A constant from the second block may not dominate the first.
        let literal = |f: &mut Function, x: u64| {
            let c = f.add_const(ConstData::Scalar(u128::from(x)));
            f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                ty,
                ValueFact::Const(x),
            )
        };
        let base = if base == a.low { base } else { literal(f, hi) };
        let key = literal(f, mask);
        let x = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::BitAnd, false, a.x.0, key.0),
            ty,
            ValueFact::Unknown,
        );
        let off = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Sub, false, x.0, base.0),
            ty,
            ValueFact::Unknown,
        );
        let cond = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Le, false, off.0, a.length.0),
            f.ty(a.test),
            ValueFact::Unknown,
        );
        f.set_term(
            bb,
            Terminator::Branch {
                cond,
                then_target: a.hit,
                else_target: a.miss,
            },
        );
    }
}

// In "x < a && x < b", failure of the first comparison implies failure
// of the second when b <= a. After copy cleanup the two miss edges may
// carry identical values even if their original block parameters differed.
pub(super) fn fold_nested_bounds(f: &mut Function) -> bool {
    let mut changed = false;
    for i in 0..f.blocks.len() {
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = f.blocks[i].term
        else {
            continue;
        };
        let outer = f.inst(cond);
        if outer.op != Opcode::BinOp
            || outer.is_signed()
            || then_target.args.len != 0
            || !matches!(decode_binop(outer.aux), BinaryOp::Lt | BinaryOp::Le)
        {
            continue;
        }
        let mid = &f.blocks[then_target.block.index()];
        let Terminator::Branch {
            cond: test,
            else_target: miss,
            ..
        } = mid.term
        else {
            continue;
        };
        let inner = f.inst(test);
        if inner.op != Opcode::BinOp
            || inner.is_signed()
            || inner.aux != outer.aux
            || inner.a != outer.a
            || then_target.block.index() == i
            || miss.block != else_target.block
            || f.edge_arg_slice(miss.args) != f.edge_arg_slice(else_target.args)
            || mid.is_feature_guard
            || f.blocks[i].is_feature_guard
            || mid.required_features != f.blocks[i].required_features
            || mid.insts.iter().any(|&v| {
                let r = f.inst(v);
                !r.is_dead() && (r.is_pinned() || (v != test && r.op != Opcode::Const))
            })
        {
            continue;
        }
        let ty = f.ty(ValueId(outer.a));
        let TypeShape::Int {
            width,
            signed: false,
        } = f.types.shape(ty)
        else {
            continue;
        };
        let bits = width.bits(64);
        let (a, b) = (ValueId(outer.b), ValueId(inner.b));
        if bits > 64 || f.ty(a) != ty || f.ty(b) != ty {
            continue;
        }
        if let (Some(x), Some(y)) = (const_scalar_of(f, a), const_scalar_of(f, b))
            && y <= x
            && (bits == 64 || x < 1u64 << bits)
        {
            f.set_term(BlockId(i as u32), Terminator::Goto(then_target));
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests;
