//! Shared internal utilities for `kfrc-cfg-opt` passes (single source of truth).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{BlockId, DomTree, Function, ValueFact, ValueId};

/// Ordinary shifts wrap at the width of the left operand. On the defined
/// inputs of unchecked shifts the same mask is an identity.
pub(crate) fn scalar_shift_count(func: &Function, lhs: ValueId, count: u64) -> Option<u64> {
    let (bits, _) = func.scalar_int_info(func.ty(lhs))?;
    (bits <= 64 && bits.is_power_of_two()).then(|| count & u64::from(bits - 1))
}

/// Integer values only: pointers, chars and booleans are distinct even
/// when their machine representation has the same width.
pub(crate) fn integer(f: &Function, v: ValueId) -> Option<(u8, bool)> {
    match f.types.shape(f.ty(v)) {
        TypeShape::Int { width, signed } if width.bits(64) <= 64 => Some((width.bits(64), *signed)),
        _ => None,
    }
}

pub(crate) fn unsigned_word(f: &Function, v: ValueId) -> bool {
    integer(f, v) == Some((64, false))
}

pub(crate) fn alloc_scalar_const_in(func: &mut Function, val: u64, ty: kfrc_body::TyId) -> ValueId {
    use kfrc_cfg_ir::{alias::AliasDomain, ir::{ConstData, InstRec, Opcode}};
    let cid = func.add_const(ConstData::Scalar(u128::from(val)));
    func.alloc_inst(
        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
        ty,
        ValueFact::Const(val),
    )
}

/// A known scalar that fits in a word. Unlike a literal, this may come
/// from a proof about a parameter or an expression.
#[inline]
pub(crate) fn const_scalar_of(func: &Function, v: ValueId) -> Option<u64> {
    let bits = match func.facts().get(v.index())? {
        ValueFact::Const(c) => *c,
        _ => func.scalar_literal(v)?.try_into().ok()?,
    };
    if func.types.size_align(func.ty(v)).is_some_and(|sa| sa.size > 8) {
        return None;
    }
    Some(bits)
}

/// Collect all blocks belonging to the natural loop rooted at `header` from `back_preds`.
/// Returns `None` if the loop is irreducible (any reachable predecessor is not dominated by `header`).
/// The returned `Vec<BlockId>` is sorted deterministically in RPO order (`header` first).
pub(crate) fn collect_natural_loop(
    preds: &[Vec<BlockId>],
    dom: &DomTree,
    header: BlockId,
    back_preds: &[BlockId],
) -> Option<Vec<BlockId>> {
    let mut visited: HashSet<BlockId> = HashSet::default();
    visited.insert(header);
    let mut work: Vec<BlockId> = back_preds.to_vec();
    while let Some(b) = work.pop() {
        if !dom.dominates(header, b) {
            return None;
        }
        if visited.insert(b) {
            for &p in &preds[b.index()] {
                if !visited.contains(&p) {
                    work.push(p);
                }
            }
        }
    }
    let mut blocks: Vec<BlockId> = visited.into_iter().collect();
    blocks.sort_by_key(|b| dom.rpo_pos[b.index()]);
    Some(blocks)
}

/// Follow a `ValueId -> ValueId` remap chain to its fixpoint.
#[inline]
pub(crate) fn resolve_remap_chain(map: &HashMap<ValueId, ValueId>, mut v: ValueId) -> ValueId {
    while let Some(&nv) = map.get(&v) {
        if nv == v {
            break;
        }
        v = nv;
    }
    v
}
