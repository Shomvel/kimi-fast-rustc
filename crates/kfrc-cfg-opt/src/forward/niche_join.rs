//! Project Eq/Ne on a whole-word niche into its incoming enum constructors.
//! Example: chars.next().is_some() needn't assemble a Unicode scalar when
//! the two paths have already chosen the variants.

use super::*;
use crate::reducers::emit_scalar_const;
use kfrc_cfg_ir::abi::{decode_niche_variant, encode_niche_tag, niche_tag_mask};

#[derive(Clone, Copy)]
pub(super) struct Test {
    cmp: ValueId,
    ty: TyId,
    variant: u32,
    word: u64,
    invert: bool,
}

pub(super) fn recognize(func: &Function, bp: ValueId, cmp: ValueId) -> Option<Test> {
    let c = func.inst(cmp);
    let op = decode_binop(c.aux);
    if !matches!(op, BinaryOp::Eq | BinaryOp::Ne)
        || c.is_pinned()
        || func.scalar_int_info(func.ty(cmp))?.0 > 64
        || !matches!(
            func.types.shape(func.ty(cmp)),
            TypeShape::Bool | TypeShape::Int { .. }
        )
    {
        return None;
    }
    let ty = func.ty(bp);
    let tag = func.types.enum_layout(ty)?.tag.as_ref()?;
    let size = func.types.size_align(ty)?.size;
    let k = ValueId(if c.a == bp.0 { c.b } else { c.a });
    if tag.offset != 0
        || !matches!(size, 1 | 2 | 4 | 8)
        || func.types.size_align(tag.ty)?.size != size
        || !matches!(func.types.shape(tag.ty), TypeShape::Int { .. })
        || !matches!(
            func.types.shape(func.ty(k)),
            TypeShape::Int { signed: false, .. }
        )
        || u64::from(func.scalar_int_info(func.ty(k))?.0) != size * 8
    {
        return None;
    }
    let word = const_scalar_of(func, k)?;
    let (variant, _) = decode_niche_variant(&func.types, ty, word.into())?;
    // The untagged variant can have many physical values. Only an exact
    // canonical tag implies equality for a particular variant.
    if encode_niche_tag(&func.types, ty, variant)? != u128::from(word) {
        return None;
    }
    Some(Test {
        cmp,
        ty,
        variant,
        word,
        invert: op == BinaryOp::Ne,
    })
}

impl Test {
    fn project(self, f: &Function, target: JumpTarget) -> Option<bool> {
        let &[value] = f.edge_arg_slice(target.args) else {
            return None;
        };
        if f.ty(value) != self.ty {
            return None;
        }
        let rec = f.inst(value);
        let equal = match rec.op {
            Opcode::MakeVariant => rec.aux == self.variant,
            Opcode::Const => {
                let ConstData::Scalar(bits) = f.consts[rec.aux as usize] else {
                    return None;
                };
                if bits > u128::from(niche_tag_mask(&f.types, self.ty)) {
                    return None;
                }
                bits == u128::from(self.word)
            }
            _ => return None,
        };
        Some(equal ^ self.invert)
    }
}

pub(super) fn fold(
    f: &mut Function,
    stats: &mut ForwardStats,
    rpo: &[BlockId],
    candidates: &[(usize, Test)],
) {
    let mut plans = vec![None; f.blocks.len()];
    for &(bi, test) in candidates {
        plans[bi] = Some(test);
    }
    for &bb in rpo {
        f.blocks[bb.index()].term.for_each_target(|t| {
            let plan = &mut plans[t.block.index()];
            if plan.is_some_and(|p| p.project(f, t).is_none()) {
                *plan = None;
            }
        });
    }
    if plans.iter().all(Option::is_none) {
        return;
    }
    for &(bi, test) in candidates {
        if plans[bi].is_none() {
            continue;
        }
        let bp = f.blocks[bi].params[0];
        f.set_ty(bp, f.ty(test.cmp));
        f.insts_mut()[test.cmp.index()] = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, bp.0, 0);
        for id in [bp, test.cmp] {
            f.facts_mut()[id.index()] = ValueFact::UnsignedRange { min: 0, max: 1 };
        }
        stats.variants_folded += 1;
    }

    // Propagate uniform outcomes backwards. A backedge with no known
    // outcome stops propagation, as do traps, calls, and pinned reads.
    let mut uniform = vec![None; f.blocks.len()];
    for &bb in rpo.iter().rev() {
        let mut term = std::mem::replace(&mut f.blocks[bb.index()].term, Terminator::Unreachable);
        term.for_each_target_mut(|t| {
            if let Some(test) = plans[t.block.index()] {
                let bit = test.project(f, *t).expect("validated niche edge");
                let v = emit_scalar_const(f, bb, bit.into(), f.ty(test.cmp));
                t.args = f.push_edge_args(&[v]);
            }
        });
        let outcome = |t: JumpTarget| {
            let from = &f.blocks[bb.index()];
            if from.is_feature_guard
                || from.required_features != f.blocks[t.block.index()].required_features
            {
                return None;
            }
            if plans[t.block.index()].is_some() {
                let v = f.edge_arg_slice(t.args)[0];
                Some((t.block, const_scalar_of(f, v)?))
            } else {
                uniform[t.block.index()]
            }
        };
        let result = match term {
            Terminator::Goto(t) => outcome(t),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => match (outcome(then_target), outcome(else_target)) {
                (Some((a, x)), Some((b, y))) if a == b && a != bb => {
                    if x == y {
                        Some((a, x))
                    } else {
                        // Each side reaches the same one-parameter join with
                        // a different constant. Hence the skipped regions are
                        // disjoint and neither can define a live-out at the join.
                        let ty = f.ty(f.blocks[a.index()].params[0]);
                        let yes = emit_scalar_const(f, bb, x, ty);
                        let no = emit_scalar_const(f, bb, y, ty);
                        let v = f.append_inst(
                            bb,
                            InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, yes.0, no.0),
                            ty,
                            ValueFact::UnsignedRange { min: 0, max: 1 },
                        );
                        term = Terminator::Goto(JumpTarget {
                            block: a,
                            args: f.push_edge_args(&[v]),
                        });
                        stats.branches_folded += 1;
                        None
                    }
                }
                _ => None,
            },
            _ => None,
        };
        f.set_term(bb, term);
        if result.is_some()
            && f.blocks[bb.index()].insts.iter().all(|&v| {
                let r = f.inst(v);
                r.is_dead()
                    || (!r.is_pinned()
                        && (r.op.is_pure_for_gvn() || matches!(r.op, Opcode::Load | Opcode::Copy)))
            })
        {
            uniform[bb.index()] = result;
        }
    }
}

#[cfg(test)]
mod tests;
