//! Stable semantic identities for nominal types and statically resolved items.
//! Display paths are diagnostics, never interner keys by themselves: nested
//! generic arguments can contain different definitions with identical names.
use std::cell::RefCell;

use kfrc_body::fx_hash::HashMap;
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::stable_hasher::{HashStable, StableHasher};
use rustc_middle::ty::{Ty, TyCtxt};
use rustc_span::def_id::DefId;

/// Consult the defining module directly. Formatting a diagnostic path can
/// traverse all dependencies looking for re-exports (visible_parent_map).
pub(crate) fn in_root_module(tcx: TyCtxt<'_>, id: DefId, module: &str) -> bool {
    use rustc_hir::definitions::DefPathData;
    matches!(tcx.def_path(id).data.first().map(|p| p.data),
        Some(DefPathData::TypeNs(name)) if name.as_str() == module)
}

thread_local! {
    static TYPE_NAME_CACHE: RefCell<HashMap<usize, String>> = RefCell::new(HashMap::default());
}

/// Hash the complete Rust type (including nested arguments and DefPathHashes).
/// Regions are erased/anonymized exactly as rustc does for type identity; the
/// hashing context excludes source spans and process-local interner addresses.
/// A function item type carries both its DefId and complete GenericArgs, so the
/// same helper also keys R Resolve questions without a second identity scheme.
pub(crate) fn name<'tcx>(tcx: TyCtxt<'tcx>, ty: Ty<'tcx>) -> String {
    let ptr_key = std::ptr::from_ref(ty.kind()) as usize;
    if let Some(cached) = TYPE_NAME_CACHE.with(|c| c.borrow().get(&ptr_key).cloned()) {
        return cached;
    }
    let canonical = tcx.erase_and_anonymize_regions(ty);
    let canon_key = std::ptr::from_ref(canonical.kind()) as usize;
    if canon_key != ptr_key
        && let Some(cached) = TYPE_NAME_CACHE.with(|c| c.borrow().get(&canon_key).cloned())
    {
        TYPE_NAME_CACHE.with(|c| {
            c.borrow_mut().insert(ptr_key, cached.clone());
        });
        return cached;
    }
    let fingerprint: Fingerprint = tcx.with_stable_hashing_context(|mut context| {
        let mut hasher = StableHasher::new();
        context.while_hashing_spans(false, |context| canonical.hash_stable(context, &mut hasher));
        hasher.finish()
    });
    let result = if crate::config::get().dump_body {
        format!("{canonical}#{fingerprint}")
    } else {
        format!("t#{fingerprint}")
    };
    TYPE_NAME_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        map.insert(canon_key, result.clone());
        map.insert(ptr_key, result.clone());
    });
    result
}
