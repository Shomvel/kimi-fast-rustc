//! After enum lowering, a selected integer tag can retest the predicate
//! which has already selected its payload. Recover the guard before DCE.
use kfrc_body::{CastKind, TypeShape};
use kfrc_cfg_ir::ir::{BlockId, Function, Opcode, Terminator, ValueId, decode_cast};
use kfrc_cfg_ir::pointer::scalar_const_u64;

fn predicate(f: &Function, v: ValueId) -> Option<ValueId> {
    let r = f.inst(v);
    let bit = if r.op == Opcode::Cast
        && decode_cast(r.aux) == CastKind::IntToInt
        && matches!(f.types.shape(f.ty(v)), TypeShape::Int { .. })
        && f.scalar_int_info(f.ty(v))?.0 <= 64
    {
        ValueId(r.a)
    } else {
        v
    };
    matches!(f.types.shape(f.ty(bit)), TypeShape::Bool).then_some(bit)
}

fn tag(f: &Function, v: ValueId) -> Option<(ValueId, bool)> {
    let r = f.inst(v);
    if r.op != Opcode::Select
        || r.is_pinned()
        || !matches!(
            f.types.shape(f.ty(v)),
            TypeShape::Int { .. } | TypeShape::Bool
        )
        || f.scalar_int_info(f.ty(v))?.0 > 64
    {
        return None;
    }
    let guard = predicate(f, ValueId(r.aux))?;
    match (
        scalar_const_u64(f, ValueId(r.a)),
        scalar_const_u64(f, ValueId(r.b)),
    ) {
        (Some(1), Some(0)) => Some((guard, true)),
        (Some(0), Some(1)) => Some((guard, false)),
        _ => None,
    }
}

pub(super) fn fold(f: &mut Function) {
    let mut guards = Vec::new();
    for i in 0..f.blocks.len() {
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = f.blocks[i].term
        else {
            continue;
        };
        let Some((guard, direct)) = tag(f, cond) else {
            continue;
        };
        if then_target.block == else_target.block {
            continue;
        }
        // Target a tag/payload pair. A lone select may be a profitable cmov.
        if !f.blocks[i].insts.iter().any(|&v| {
            let r = f.inst(v);
            v != cond
                && !r.is_dead()
                && r.op == Opcode::Select
                && predicate(f, ValueId(r.aux)) == Some(guard)
        }) {
            continue;
        }
        let (yes, no) = if direct {
            (then_target, else_target)
        } else {
            (else_target, then_target)
        };
        f.set_term(
            BlockId(i as u32),
            Terminator::Branch {
                cond: guard,
                then_target: yes,
                else_target: no,
            },
        );
        guards.push((BlockId(i as u32), guard, yes.block, no.block));
    }
    if guards.is_empty() {
        return;
    }
    let preds = f.predecessors();
    let mut by_block = vec![None; f.blocks.len()];
    for (bb, guard, yes, no) in guards {
        by_block[bb.index()] = Some((guard, yes, no));
    }
    for i in 0..f.blocks.len() {
        // Walk only a short chain of unique incoming edges: no fact from a
        // sibling or before a join is valid here. Do not cross a loop header.
        let mut facts = [(ValueId::NONE, false); 4];
        let mut count = 0;
        let mut bb = BlockId(i as u32);
        for _ in 0..facts.len() {
            if bb == BlockId(0) || f.blocks[bb.index()].loop_depth != 0 {
                break;
            }
            let [pred] = preds[bb.index()][..] else { break };
            if let Some((guard, yes, no)) = by_block[pred.index()] {
                if bb != yes && bb != no {
                    break;
                }
                facts[count] = (guard, bb == yes);
                count += 1;
            }
            bb = pred;
        }
        if count == 0 {
            continue;
        }
        for j in 0..f.blocks[i].insts.len() {
            let v = f.blocks[i].insts[j];
            let mut r = f.inst(v);
            if r.is_dead() || r.op != Opcode::BinOp {
                continue;
            }
            // Only change arithmetic operands here, leaving any independent
            // uses of the original selected value (including errors) intact.
            let simplify = |mut x: ValueId| {
                for _ in 0..3 {
                    let s = f.inst(x);
                    if s.op != Opcode::Select || s.is_pinned() {
                        break;
                    }
                    let Some(guard) = predicate(f, ValueId(s.aux)) else {
                        break;
                    };
                    let Some((_, truth)) = facts[..count].iter().find(|(k, _)| *k == guard) else {
                        break;
                    };
                    let chosen = ValueId(if *truth { s.a } else { s.b });
                    if f.ty(x) != f.ty(chosen) {
                        break;
                    }
                    x = chosen;
                }
                x
            };
            let (a, b) = (simplify(ValueId(r.a)).0, simplify(ValueId(r.b)).0);
            if (r.a, r.b) != (a, b) {
                (r.a, r.b) = (a, b);
                *f.inst_mut(v) = r;
                f.bump_def_epoch();
            }
        }
    }
}

pub(super) mod niche;

#[cfg(test)]
mod tests;
