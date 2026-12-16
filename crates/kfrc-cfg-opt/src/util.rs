//! Shared internal utilities for `kfrc-cfg-opt` passes (single source of truth).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::TypeOracle;
use kfrc_cfg_ir::ir::{BlockId, ConstData, DomTree, Function, Opcode, ValueFact, ValueId};

/// Ordinary shifts wrap at the width of the left operand. On the defined
/// inputs of unchecked shifts the same mask is an identity.
pub(crate) fn scalar_shift_count(func: &Function, lhs: ValueId, count: u64) -> Option<u64> {
    let (bits, _) = func.scalar_int_info(func.ty(lhs))?;
    (bits <= 64 && bits.is_power_of_two()).then(|| count & u64::from(bits - 1))
}

/// Extract a compile-time `u64` scalar constant from `v` (up to 8 bytes wide).
pub(crate) fn const_scalar_of(func: &Function, v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    if let ValueFact::Const(c) = func.fact(v) {
        if func
            .types
            .size_align(func.ty(v))
            .is_some_and(|sa| sa.size > 8)
        {
            return None;
        }
        return Some(c);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let ConstData::Scalar(c) = func.consts[rec.aux as usize]
    {
        if func
            .types
            .size_align(func.ty(v))
            .is_some_and(|sa| sa.size > 8)
        {
            return None;
        }
        return Some(c as u64);
    }
    None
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
