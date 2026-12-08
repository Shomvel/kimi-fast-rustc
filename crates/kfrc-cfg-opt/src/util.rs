//! Shared internal utilities for `kfrc-cfg-opt` passes (single source of truth).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{TyId, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{BlockId, ConstData, DomTree, Function, Opcode, ValueFact, ValueId};

/// Extract a compile-time `u64` scalar constant from `v` (up to 8 bytes wide).
pub(crate) fn const_scalar_of(func: &Function, v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.insts.len() {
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

/// True if `ty` is a thin (`<= 8` byte) Rust type statically guaranteed non-null
/// (`&T`, `&mut T`, `NonNull<T>`, `Box<T>`, `NonZero*`).
pub(crate) fn is_thin_non_null_type(func: &Function, ty: TyId) -> bool {
    if !func.types.size_align(ty).is_some_and(|sa| sa.size <= 8) {
        return false;
    }
    match func.types.shape(ty) {
        TypeShape::Reference { .. } => true,
        TypeShape::Adt { name } => {
            name.starts_with("core::ptr::non_null::NonNull<")
                || name.starts_with("alloc::boxed::Box<")
                || name.starts_with("core::num::nonzero::NonZero<")
                || name.starts_with("core::num::NonZero")
        }
        _ => false,
    }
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
