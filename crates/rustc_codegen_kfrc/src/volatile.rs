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
    let mut needed_simd_helpers = std::collections::BTreeSet::new();
    for graph in graphs.bodies.values() {
        for node in graph.ids() {
            if graph.op(node) == kfrc_son::Opcode::Simd128
                && let Some(op) = kfrc_body::Simd128Op::from_payload(graph.payload(node))
                && op.helper_symbol().is_some()
            {
                needed_simd_helpers.insert(op.to_payload());
            }
        }
    }
    for payload in needed_simd_helpers {
        let op = kfrc_body::Simd128Op::from_payload(payload).unwrap();
        let sym = op.helper_symbol().unwrap().to_owned();
        let function = match op {
            kfrc_body::Simd128Op::Pshufb => kfrc_cranelift::lower_pshufb_128(&sym),
            kfrc_body::Simd128Op::PsadBw => kfrc_cranelift::lower_psadbw_128(&sym),
            kfrc_body::Simd128Op::PmaddUbSw => kfrc_cranelift::lower_pmaddubsw_128(&sym),
            kfrc_body::Simd128Op::PmaddWd => kfrc_cranelift::lower_pmaddwd_128(&sym),
            _ => {
                let imm = op.pclmul_imm().expect("known SIMD helper op");
                kfrc_cranelift::lower_pclmul_128(&sym, imm)
            }
        };
        jobs[0]
            .pending_functions
            .insert(sym.clone(), kfrc_object::SymbolBinding::Weak { hidden: true });
        adapters.insert(sym, (function, Vec::new()));
    }
    Ok(())
}
