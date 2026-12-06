//! Crate-private volatile runtime routines. The semantic call remains an
//! unknown read/write barrier so the semantic optimizer never drops, forwards,
//! merges or reorders volatile accesses. Only referenced routines are emitted.

use kfrc_cranelift::VolatileOperation;
use rustc_middle::ty::TyCtxt;
use rustc_symbol_mangling::mangle_internal_symbol;
use std::collections::{BTreeMap, BTreeSet};

use crate::{codegen, emission, machine};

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

pub(crate) fn register(
    tcx: TyCtxt<'_>,
    graphs: &codegen::CrateGraphs,
    jobs: &mut [emission::CguJob],
    adapters: &mut BTreeMap<String, machine::CompiledFunction>,
) -> Result<(), codegen::CompileError> {
    let references: BTreeSet<_> = graphs
        .bodies
        .values()
        .flat_map(|graph| graph.callees.iter().map(|callee| callee.symbol.as_str()))
        .collect();
    for &operation in VolatileOperation::ALL {
        for bits in [8, 16, 32, 64] {
            for signed in [false, true] {
                let symbol = symbol(tcx, operation, bits, signed);
                if !references.contains(symbol.as_str()) {
                    continue;
                }
                let function = machine::volatile_runtime(&symbol, operation, bits, signed)
                    .map_err(|message| codegen::CompileError {
                        symbol: symbol.clone(),
                        message,
                    })?;
                jobs[0]
                    .pending_functions
                    .insert(symbol.clone(), kfrc_object::SymbolBinding::Local);
                adapters.insert(symbol, (function, Vec::new()));
            }
        }
    }
    let copy = copy_symbol(tcx);
    if references.contains(copy.as_str()) {
        let function = machine::volatile_copy_runtime(&copy).map_err(|message| {
            codegen::CompileError {
                symbol: copy.clone(),
                message,
            }
        })?;
        jobs[0]
            .pending_functions
            .insert(copy.clone(), kfrc_object::SymbolBinding::Local);
        adapters.insert(copy, (function, Vec::new()));
    }
    let clmul = clmul_symbol(tcx);
    if references.contains(clmul.as_str()) {
        let function = kfrc_cranelift::lower_clmul_u64(&clmul);
        jobs[0]
            .pending_functions
            .insert(clmul.clone(), kfrc_object::SymbolBinding::Local);
        adapters.insert(clmul, (function, Vec::new()));
    }
    Ok(())
}
