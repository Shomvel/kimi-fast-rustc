//! A pair such as (pointer, length) or (start, end) is often selected
//! together, then tested again by comparing its first word to a sentinel.
//! Keep the payload only on the edge that has excluded that sentinel.
use super::*;
use kfrc_body::BinaryOp;
use kfrc_cfg_ir::ir::{DomTree, ValueFact, decode_binop};

#[derive(Clone, Copy)]
struct Guard {
    tag: ValueId,
    predicate: ValueId,
    present_if: bool,
    literal: u64,
    can_bypass: bool,
}

fn width(f: &Function, v: ValueId) -> Option<u8> {
    let n = f.scalar_int_info(f.ty(v))?.0;
    matches!(n, 8 | 16 | 32 | 64).then_some(n)
}

// Return the selected word, literal bits and comparison polarity. The
// width of the *comparison result* may differ from both operands.
fn test(f: &Function, v: ValueId) -> Option<(ValueId, u64, bool)> {
    let r = f.inst(v);
    if r.op != Opcode::BinOp || r.is_pinned() || r.is_dead() {
        return None;
    }
    let ne = match decode_binop(r.aux) {
        BinaryOp::Eq => false,
        BinaryOp::Ne => true,
        _ => return None,
    };
    let (a, b) = (ValueId(r.a), ValueId(r.b));
    let (tag, k) = if f.inst(a).op == Opcode::Select {
        (a, b)
    } else if f.inst(b).op == Opcode::Select {
        (b, a)
    } else {
        return None;
    };
    let bits = width(f, tag)?;
    let value = scalar_const_u64(f, k)?;
    (width(f, k)? == bits && value <= u64::MAX >> (64 - bits)).then_some((tag, value, ne))
}

impl Guard {
    fn new(f: &Function, tag: ValueId, literal: u64) -> Option<Self> {
        let r = f.inst(tag);
        let predicate = ValueId(r.aux);
        if r.is_pinned()
            || r.is_dead()
            || !matches!(f.types.shape(f.ty(predicate)), TypeShape::Bool)
        {
            return None;
        }
        let bits = width(f, tag)?;
        let (a, b) = (ValueId(r.a), ValueId(r.b));
        if width(f, a)? != bits || width(f, b)? != bits {
            return None;
        }
        let (present_if, payload) = if scalar_const_u64(f, b) == Some(literal) {
            (true, a)
        } else if scalar_const_u64(f, a) == Some(literal) {
            (false, b)
        } else {
            return None;
        };
        // A raw pointer type alone never implies a nonzero value.
        let can_bypass = match f.fact(payload) {
            ValueFact::UnsignedRange { min, max }
                if min <= max && max <= u64::MAX >> (64 - bits) =>
            {
                !(min..=max).contains(&literal)
            }
            ValueFact::NonNull => bits == 64 && literal == 0,
            ValueFact::Const(k) => k <= u64::MAX >> (64 - bits) && k != literal,
            _ => false,
        };
        Some(Self {
            tag,
            predicate,
            present_if,
            literal,
            can_bypass,
        })
    }

    fn payload(self, f: &Function, mut v: ValueId) -> ValueId {
        for _ in 0..4 {
            let r = f.inst(v);
            if r.op != Opcode::Select || r.is_dead() || r.is_pinned() {
                break;
            }
            let p = ValueId(r.aux);
            let take = if p == self.predicate {
                self.present_if
            } else if let Some((tag, k, ne)) = test(f, p)
                && tag == self.tag
                && k == self.literal
            {
                ne
            } else {
                break;
            };
            let arm = ValueId(if take { r.a } else { r.b });
            if width(f, v).is_none() || width(f, v) != width(f, arm) {
                break;
            }
            v = arm;
        }
        v
    }
}

/// (x <= limit ? widen(x) : other) == k, for k <= limit and other != k,
/// is simply x == k. Fold a wrapping discriminant bias in its original
/// width, *before* extending; signed and truncating casts are excluded.
fn bounded_case(f: &Function, tag: ValueId, k: u64) -> Option<(ValueId, u64)> {
    let pick = f.inst(tag);
    if pick.is_dead() || pick.is_pinned() {
        return None;
    }
    let check = f.inst(ValueId(pick.aux));
    if check.op != Opcode::BinOp || check.is_signed() || check.is_dead() || check.is_pinned() {
        return None;
    }
    let (a, b) = (ValueId(pick.a), ValueId(pick.b));
    let (payload, other) = match decode_binop(check.aux) {
        BinaryOp::Le => (a, b),
        BinaryOp::Gt => (b, a),
        _ => return None,
    };
    let bits = width(f, tag)?;
    let x = ValueId(check.a);
    let hi = ValueId(check.b);
    let n = width(f, x)?;
    let mask = u64::MAX >> (64 - n);
    let limit = scalar_const_u64(f, hi)?;
    if !matches!(f.types.shape(f.ty(x)), TypeShape::Int { signed: false, .. })
        || f.ty(x) != f.ty(hi)
        || n > bits
        || limit > mask
        || k > limit
        || width(f, payload)? != bits
        || width(f, other)? != bits
        || scalar_const_u64(f, other)? & (u64::MAX >> (64 - bits)) == k
    {
        return None;
    }
    let cast = f.inst(payload);
    if payload != x
        && !(cast.op == Opcode::Cast
            && cast.a == x.0
            && !cast.is_pinned()
            && !cast.is_dead()
            && decode_cast(cast.aux) == CastKind::IntToInt
            && matches!(f.types.shape(f.ty(payload)), TypeShape::Int { .. }))
    {
        return None;
    }
    let sub = f.inst(x);
    if sub.op == Opcode::BinOp
        && decode_binop(sub.aux) == BinaryOp::Sub
        && !sub.is_pinned()
        && f.ty(ValueId(sub.a)) == f.ty(x)
        && f.ty(ValueId(sub.b)) == f.ty(x)
        && let Some(base) = scalar_const_u64(f, ValueId(sub.b))
    {
        return Some((ValueId(sub.a), base.wrapping_add(k) & mask));
    }
    Some((x, k))
}

/// A non-sentinel value always implies the payload arm. The converse
/// requires a range proof; without it the original comparison stays.
pub(crate) fn fold(f: &mut Function) -> bool {
    let mut analysis = None;
    let mut changed = false;
    let mut stack = Vec::new();
    for i in 0..f.blocks.len() {
        let block = &f.blocks[i];
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = block.term
        else {
            continue;
        };
        if block.is_feature_guard || then_target.block == else_target.block {
            continue;
        }
        let Some((tag, key, ne)) = test(f, cond) else {
            continue;
        };
        let Some(g) = Guard::new(f, tag, key) else {
            if let Some((src, k)) = bounded_case(f, tag, key)
                && let Some(pos) = block.insts.iter().position(|&v| v == cond)
            {
                use kfrc_cfg_ir::{
                    alias::AliasDomain,
                    ir::{ConstData, InstRec},
                };
                let c = f.add_const(ConstData::Scalar(k.into()));
                let literal = f.alloc_inst(
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                    f.ty(src),
                    ValueFact::Const(k),
                );
                f.blocks[i].insts.insert(pos, literal);
                let op = if ne { BinaryOp::Ne } else { BinaryOp::Eq };
                *f.inst_mut(cond) = InstRec::binop(op, false, src.0, literal.0);
                changed = true;
            }
            continue;
        };
        let (yes, no) = if ne {
            (then_target, else_target)
        } else {
            (else_target, then_target)
        };
        let parent = BlockId(i as u32);
        if g.can_bypass {
            let (then_target, else_target) = if g.present_if { (yes, no) } else { (no, yes) };
            f.set_term(
                parent,
                Terminator::Branch {
                    cond: g.predicate,
                    then_target,
                    else_target,
                },
            );
            changed = true;
        }

        // Replacing a condition or swapping successors preserves the set
        // of edges, so this dominance tree is valid for the whole sweep.
        let (dom, preds) = analysis.get_or_insert_with(|| DomTree::build_with_predecessors(f));
        let root = yes.block;
        if root == BlockId(0)
            || root == parent
            || preds[root.index()] != [parent]
            || dom.idom[root.index()] != parent
        {
            continue;
        }
        stack.clear();
        stack.push(root);
        for _ in 0..8 {
            let Some(bb) = stack.pop() else { break };
            if f.blocks[bb.index()].is_feature_guard {
                continue;
            }
            for j in 0..f.blocks[bb.index()].insts.len() {
                let v = f.blocks[bb.index()].insts[j];
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                let mut new = r;
                match r.op {
                    Opcode::Store => new.b = g.payload(f, ValueId(r.b)).0,
                    Opcode::BinOp if matches!(decode_binop(r.aux), BinaryOp::Eq | BinaryOp::Ne) => {
                        new.a = g.payload(f, ValueId(r.a)).0;
                        new.b = g.payload(f, ValueId(r.b)).0;
                    }
                    Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => {
                        let src = g.payload(f, ValueId(r.a));
                        if matches!(f.types.shape(f.ty(src)), TypeShape::RawPointer { .. }) {
                            new.a = src.0;
                        }
                    }
                    _ => continue,
                }
                if r.a != new.a || r.b != new.b {
                    *f.inst_mut(v) = new;
                    f.bump_def_epoch();
                    changed = true;
                }
            }
            stack.extend(dom.children[bb.index()].iter().copied().take(8));
        }
    }
    changed
}
