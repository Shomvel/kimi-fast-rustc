//! Crate-private atomic runtime symbol names. The semantic call remains an
//! unknown read/write barrier; only referenced routines are emitted by `kfrc-cfg`.
//! The crate disambiguator prevents cross-crate aliasing.

use kfrc_cfg::runtime::AtomicOperation;
use rustc_middle::ty::TyCtxt;
use rustc_symbol_mangling::mangle_internal_symbol;

pub(crate) fn symbol(
    tcx: TyCtxt<'_>,
    operation: AtomicOperation,
    bits: u8,
    signed: bool,
) -> String {
    mangle_internal_symbol(
        tcx,
        &format!(
            "__kfrc_atomic_{}_{}{bits}",
            operation.name(),
            if signed { "i" } else { "u" }
        ),
    )
}

pub(crate) fn store_release_symbol(tcx: TyCtxt<'_>, bits: u8, signed: bool) -> String {
    mangle_internal_symbol(
        tcx,
        &format!(
            "__kfrc_atomic_store_rel_{}{bits}",
            if signed { "i" } else { "u" }
        ),
    )
}
