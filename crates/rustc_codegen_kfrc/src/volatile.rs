//! Crate-private volatile and PCLMULQDQ runtime symbol names. The semantic call
//! remains an unknown read/write barrier so the optimizer never drops, forwards,
//! merges, or reorders volatile accesses. Only referenced routines are emitted.

use kfrc_cfg::runtime::VolatileOperation;
use rustc_middle::ty::TyCtxt;
use rustc_symbol_mangling::mangle_internal_symbol;

pub(crate) fn symbol(
    tcx: TyCtxt<'_>,
    operation: VolatileOperation,
    bits: u8,
    signed: bool,
) -> String {
    mangle_internal_symbol(
        tcx,
        &format!(
            "__kfrc_volatile_{}_{}{bits}",
            operation.name(),
            if signed { "i" } else { "u" }
        ),
    )
}

pub(crate) fn copy_symbol(tcx: TyCtxt<'_>) -> String {
    mangle_internal_symbol(tcx, "__kfrc_volatile_copy")
}

pub(crate) fn clmul_symbol(tcx: TyCtxt<'_>) -> String {
    mangle_internal_symbol(tcx, "__kfrc_clmul_u64")
}
