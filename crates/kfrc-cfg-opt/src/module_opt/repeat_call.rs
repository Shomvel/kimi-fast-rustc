//! Reuse a local read-only computation after it has already returned.
//! Only returning paths need be effect-free: a repeated call with exactly
//! the same arguments and memory follows the same path, so panic-only
//! formatting and other diverging exits need not disqualify a getter.
use super::{FxHashMap, HashSet, for_each_term_operand};
use kfrc_body::{PassMode, TypeShape};
use kfrc_cfg_ir::{
    LirFunction,
    ir::{BlockId, Function, Opcode, Terminator, ValueId},
    verify::VerifyError,
};

fn scalar(mode: PassMode) -> bool {
    matches!(mode, PassMode::Direct)
        || matches!(mode,PassMode::DirectScalar(s) if !s.is_float && s.bits<=64)
}

// No address of a frame local may affect a result or a decision on any
// returning path. Allow a direct store to a private local, e.g. preparation
// for formatting an error. Its address can otherwise only appear off-path.
fn repeatable(f: &Function) -> bool {
    if f.has_loops
        || f.blocks.len() > 64
        || f.abi.c_variadic
        || !scalar(f.abi.ret)
        || !f.abi.args.iter().all(|&m| scalar(m))
        || !matches!(
            f.types.shape(f.return_ty),
            TypeShape::Int { .. } | TypeShape::Bool | TypeShape::Char
        )
        || !f
            .scalar_int_info(f.return_ty)
            .is_some_and(|(bits, _)| bits <= 64)
    {
        return false;
    }
    let mut returns = vec![None; f.blocks.len()];
    let local = |v| f.inst(v).op == Opcode::SlotAddr;
    for bb in f.compute_rpo().into_iter().rev() {
        let b = &f.blocks[bb.index()];
        if b.is_feature_guard {
            return false;
        }
        let mut can_return = matches!(b.term, Terminator::Return(_));
        let mut cycle = false;
        b.term
            .for_each_target(|edge| match returns[edge.block.index()] {
                None => cycle = true,
                Some(reaches) => can_return |= reaches,
            });
        if cycle {
            return false;
        }
        returns[bb.index()] = Some(can_return);
        if !can_return {
            continue;
        }
        let mut exposed = false;
        for_each_term_operand(f, &b.term, |v| exposed |= local(v));
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if r.op == Opcode::Store {
                let addr = f.inst(ValueId(r.a));
                if addr.op != Opcode::SlotAddr
                    || f.slots[addr.aux as usize].is_indirect_ret
                    || !r.alias.is_local()
                    || local(ValueId(r.b))
                {
                    return false;
                }
                continue;
            }
            if r.is_pinned()
                || r.op.has_side_effects()
                || matches!(r.op, Opcode::TlsAddr | Opcode::FloatIntrinsic)
                || matches!(f.types.shape(f.ty(v)), TypeShape::Float { .. })
            {
                return false;
            }
            f.for_each_rec_operand(r, |v| exposed |= local(v));
        }
        if exposed {
            return false;
        }
    }
    returns[0] == Some(true)
}

fn duplicate(f: &Function) -> bool {
    // Most functions have no repeated callee. Do not build predecessor
    // or availability tables until at least two call sites can match.
    if f.callees.is_empty() || f.num_insts() > 512 {
        return false;
    }
    let mut seen = 0u64;
    for r in f.insts() {
        if r.op == Opcode::Call && !r.is_dead() && r.b != 0 {
            let bit = 1u64 << (r.aux & 63);
            if seen & bit != 0 {
                return true;
            }
            seen |= bit;
        }
    }
    false
}

fn candidate(f: &Function, mut safe: impl FnMut(u32) -> bool) -> Option<(ValueId, ValueId)> {
    if !duplicate(f) {
        return None;
    }
    let preds = f.predecessors();
    let mut outgoing = vec![None::<ValueId>; f.blocks.len()];
    for bb in f.compute_rpo() {
        let b = &f.blocks[bb.index()];
        let incoming = &preds[bb.index()];
        let mut prior = incoming.first().and_then(|p| outgoing[p.index()]);
        if prior.is_some()
            && (bb == BlockId(0) || incoming.iter().any(|p| outgoing[p.index()] != prior))
        {
            prior = None;
        }
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if r.op == Opcode::Call && r.b != 0 {
                if let Some(other) = prior {
                    let p = f.inst(other);
                    if r.aux == p.aux
                        && f.ty(v) == f.ty(other)
                        && f.extra_slice(r.a, r.b) == f.extra_slice(p.a, p.b)
                        && safe(r.aux)
                    {
                        return Some((v, other));
                    }
                }
                prior = Some(v);
            } else if r.is_pinned() || r.op.has_side_effects() {
                prior = None;
            }
        }
        outgoing[bb.index()] = prior;
    }
    None
}

pub fn fold(
    funcs: &mut FxHashMap<String, LirFunction>,
    internal: &HashSet<String>,
    address_taken: &HashSet<String>,
) -> Result<usize, VerifyError> {
    let changes: Vec<_> = funcs
        .iter()
        .filter_map(|(name, f)| {
            let (v, prior) = candidate(f, |id| {
                let decl = &f.callees[id as usize];
                let sym = &decl.symbol;
                decl.atomic_kind.is_none()
                    && name != sym
                    && internal.contains(sym)
                    && !address_taken.contains(sym)
                    && funcs.get(sym).is_some_and(|body| {
                        body.abi == decl.abi
                            && body.calling_conv == decl.calling_conv
                            && repeatable(body)
                    })
            })?;
            Some((name.clone(), v, prior))
        })
        .collect();
    let count = changes.len();
    for (name, v, prior) in changes {
        let mut f = funcs.remove(&name).unwrap().into_unsealed();
        f.remap_all_operands(|x| if x == v { prior } else { x });
        f.mark_dead(v);
        f.analyze_cfg_and_uses();
        funcs.insert(name, LirFunction::try_seal(f)?);
    }
    Ok(count)
}

#[cfg(test)]
mod tests;
