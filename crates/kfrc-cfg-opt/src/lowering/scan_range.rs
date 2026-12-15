//! Prioritize the range which continues a scan over a disjoint exit.
//!
//! Swap the bounds and true destinations of two unsigned range tests.
//! Their miss edges stay in place; intermediate guards must miss on both
//! ranges. No comparisons are duplicated or speculated onto other paths.
use super::range_table::{literal, op};
use kfrc_body::{BinaryOp, TypeShape};
use kfrc_cfg_ir::ir::{BlockId, DomTree, Function, JumpTarget, Terminator, ValueFact, ValueId};

#[derive(Clone, Copy)]
struct Span {
    lo: u64,
    hi: u64,
}

impl Span {
    fn disjoint(self, other: Self) -> bool {
        self.lo > other.hi || other.lo > self.hi
    }
}

#[derive(Clone, Copy)]
struct Test {
    block: BlockId,
    key: ValueId,
    sub: ValueId,
    cmp: ValueId,
    max: u64,
    span: Span,
    hit: JumpTarget,
    miss: JumpTarget,
}

fn test(f: &Function, block: BlockId) -> Option<Test> {
    let b = &f.blocks[block.index()];
    let Terminator::Branch {
        cond: cmp,
        then_target: hit,
        else_target: miss,
    } = b.term
    else {
        return None;
    };
    if hit.block == miss.block || !hit.args.is_empty() || !miss.args.is_empty() {
        return None;
    }
    let (sub, width) = op(f, cmp, BinaryOp::Le)?;
    let (key, base) = op(f, sub, BinaryOp::Sub)?;
    let ty = f.ty(key);
    let bits = match f.types.shape(ty) {
        TypeShape::Char => 32,
        TypeShape::Int {
            signed: false,
            width,
        } if width.bits(64) <= 64 => width.bits(64),
        _ => return None,
    };
    if [sub, base, width].iter().any(|&v| f.ty(v) != ty) || !b.insts.ends_with(&[sub, cmp]) {
        return None;
    }
    let lo = literal(f, base)?;
    let hi = lo.checked_add(literal(f, width)?)?;
    let max = u64::MAX >> (64 - bits);
    (hi <= max).then_some(Test {
        block,
        key,
        sub,
        cmp,
        max,
        span: Span { lo, hi },
        hit,
        miss,
    })
}

const MAX_GUARDS: usize = 8;

fn candidate(f: &Function, first: Test) -> Option<Test> {
    let root = &f.blocks[first.block.index()];
    let mut block = first.miss.block;
    let mut guards = [Span { lo: 0, hi: 0 }; MAX_GUARDS];
    for i in 0..MAX_GUARDS {
        let b = &f.blocks[block.index()];
        if b.is_feature_guard
            || b.required_features != root.required_features
            || b.loop_depth != root.loop_depth
            || !b.params.is_empty()
        {
            return None;
        }
        let (span, next) = match &b.term {
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } if *discriminant == first.key && b.insts.is_empty() && otherwise.args.is_empty() => {
                let &[(k, t)] = cases.as_slice() else {
                    return None;
                };
                if k > first.max || !t.args.is_empty() {
                    return None;
                }
                (Span { lo: k, hi: k }, *otherwise)
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } if b.insts.as_slice() == [*cond]
                && then_target.args.is_empty()
                && else_target.args.is_empty() =>
            {
                let (v, lim) = op(f, *cond, BinaryOp::Gt)?;
                if v != first.key || f.ty(lim) != f.ty(v) {
                    return None;
                }
                let limit = literal(f, lim)?;
                if limit > first.max {
                    return None;
                }
                (
                    Span {
                        lo: limit.checked_add(1)?,
                        hi: u64::MAX,
                    },
                    *else_target,
                )
            }
            _ if b.insts.len() == 2 => {
                let t = test(f, block)?;
                if t.key != first.key {
                    return None;
                }
                let hit = &f.blocks[t.hit.block.index()];
                if hit.loop_depth == root.loop_depth
                    && !hit.infrequent()
                    && matches!(hit.term, Terminator::Goto(_))
                {
                    return (first.span.disjoint(t.span)
                        && guards[..i].iter().all(|g| g.disjoint(t.span)))
                    .then_some(t);
                }
                (t.span, t.miss)
            }
            _ => return None,
        };
        if !span.disjoint(first.span) {
            return None;
        }
        guards[i] = span;
        block = next.block;
    }
    None
}

// Every visit to the second test must have passed the first in this
// iteration. In particular neither hit may re-enter the suffix directly.
// Other incoming paths (e.g. a non-ASCII lookup) remain untouched.
fn safe_entry(preds: &[Vec<BlockId>], first: Test, last: Test) -> bool {
    let mut seen = vec![false; preds.len()];
    let mut stack = vec![last.block];
    while let Some(b) = stack.pop() {
        if seen[b.index()] {
            continue;
        }
        seen[b.index()] = true;
        if b == BlockId(0) || b == first.hit.block || b == last.hit.block {
            return false;
        }
        for &prev in &preds[b.index()] {
            if prev == last.block {
                return false;
            }
            if prev != first.block {
                stack.push(prev);
            }
        }
    }
    true
}

// The direct miss chain contains only private tests. Hence the literals
// used by the last test already dominate the first one (which ends in
// sub/cmp), and any SSA definition live into either hit remains available.
fn apply(f: &mut Function, a: Test, b: Test) -> bool {
    let (dom, preds) = DomTree::build_with_predecessors(f);
    let Terminator::Goto(back) = f.blocks[b.hit.block.index()].term else {
        return false;
    };
    if !dom.dominates(back.block, a.block) || !safe_entry(&preds, a, b) {
        return false;
    }
    f.recompute_uses_in(&dom.rpo);
    if f.inst(a.sub).uses != 1 || f.inst(a.cmp).uses != 1 {
        return false;
    }
    let mut cursor = a.miss.block;
    let mut skipped = Vec::new();
    loop {
        let block = &f.blocks[cursor.index()];
        if block.insts.iter().any(|&v| f.inst(v).uses != 1) {
            return false;
        }
        let next = match block.term {
            Terminator::Switch { otherwise, .. } => otherwise,
            Terminator::Branch { else_target, .. } => else_target,
            _ => return false,
        };
        if cursor == b.block {
            break;
        }
        skipped.extend_from_slice(&block.insts);
        cursor = next.block;
    }
    for v in skipped {
        f.set_fact(v, ValueFact::Unknown);
    }
    for (x, y) in [(a.sub, b.sub), (a.cmp, b.cmp)] {
        let saved = f.inst(x).b;
        f.inst_mut(x).b = f.inst(y).b;
        f.inst_mut(y).b = saved;
        f.set_fact(x, ValueFact::Unknown);
        f.set_fact(y, ValueFact::Unknown);
    }
    for (old, new) in [(a, b), (b, a)] {
        f.set_term(
            old.block,
            Terminator::Branch {
                cond: old.cmp,
                then_target: new.hit,
                else_target: old.miss,
            },
        );
    }
    f.bump_def_epoch();
    true
}

pub(super) fn fold(f: &mut Function) -> bool {
    if !f.has_loops || f.blocks.len() < 5 {
        return false;
    }
    for i in 0..f.blocks.len() {
        let root = &f.blocks[i];
        let Terminator::Branch { then_target, .. } = root.term else {
            continue;
        };
        if root.loop_depth == 0
            || root.is_feature_guard
            || root.infrequent()
            || f.blocks[then_target.block.index()].loop_depth >= root.loop_depth
        {
            continue;
        }
        if let Some(a) = test(f, BlockId(i as u32))
            && (root.params.contains(&a.key) || root.insts.contains(&a.key))
            && let Some(b) = candidate(f, a)
            && apply(f, a, b)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
