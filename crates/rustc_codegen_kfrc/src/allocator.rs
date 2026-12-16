//! Allocator forwarding symbols, generated from rustc's allocator contract.
//!
//! Custom global allocator implementations are already emitted as mono items.
//! Only rustc's requested default allocator/error-handler methods need wrappers.

use kfrc_body::{CodeRelocation, CodeRelocationKind, EncodedFunction};
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_ast::expand::allocator::{NO_ALLOC_SHIM_IS_UNSTABLE, default_fn_name, global_fn_name};
use rustc_codegen_ssa::base::{allocator_kind_for_codegen, allocator_shim_contents};
use rustc_codegen_ssa::{CompiledModule, ModuleKind};
use rustc_middle::mir::mono::CodegenUnitNameBuilder;
use rustc_middle::ty::TyCtxt;
use rustc_session::config::OutputType;
use rustc_span::def_id::LOCAL_CRATE;
use rustc_symbol_mangling::mangle_internal_symbol;

/// Both rustc and this backend emit the internal allocator marker as
/// an empty function. A user-defined symbol with the bare name is unrelated.
pub(crate) fn is_empty_marker(tcx: TyCtxt<'_>, id: rustc_span::def_id::DefId, symbol: &str) -> bool {
    use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as Attr;
    tcx.is_foreign_item(id)
        && tcx
            .codegen_fn_attrs(id)
            .flags
            .contains(Attr::RUSTC_STD_INTERNAL_SYMBOL)
        && symbol == mangle_internal_symbol(tcx, NO_ALLOC_SHIM_IS_UNSTABLE)
}

pub(crate) fn codegen(tcx: TyCtxt<'_>) -> Option<CompiledModule> {
    let kind = allocator_kind_for_codegen(tcx)?;
    let mut functions = Vec::new();
    for method in allocator_shim_contents(tcx, kind) {
        let name = mangle_internal_symbol(tcx, &global_fn_name(method.name));
        let target = mangle_internal_symbol(tcx, &default_fn_name(method.name));
        // Tail-jump (`jmp rel32`) forwards all SysV argument registers and preserves
        // 16-byte stack alignment for the callee with zero frame overhead.
        functions.push(ObjectFunction {
            function: EncodedFunction {
                symbol: name,
                bytes: vec![0xe9, 0x00, 0x00, 0x00, 0x00],
                align: 16,
                relocations: vec![CodeRelocation {
                    offset: 1,
                    target,
                    addend: -4,
                    kind: CodeRelocationKind::Call,
                }],
                section_tier: kfrc_body::CodeSectionTier::Normal,
            },
            binding: SymbolBinding::Global { hidden: true },
        });
    }

    functions.push(ObjectFunction {
        function: EncodedFunction {
            symbol: mangle_internal_symbol(tcx, NO_ALLOC_SHIM_IS_UNSTABLE),
            bytes: vec![0xc3], // ret
            align: 16,
            relocations: Vec::new(),
            section_tier: kfrc_body::CodeSectionTier::Normal,
        },
        binding: SymbolBinding::Global { hidden: true },
    });

    let name = CodegenUnitNameBuilder::new(tcx)
        .build_cgu_name(LOCAL_CRATE, &["crate"], Some("allocator"))
        .to_string();
    let outputs = tcx.output_filenames(());
    let path = outputs.temp_path_for_cgu(
        OutputType::Object,
        &name,
        tcx.sess.invocation_temp.as_deref(),
    );
    let bytes = kfrc_object::write_object(&functions)
        .unwrap_or_else(|error| tcx.dcx().fatal(format!("kfrc: allocator shim: {error}")));
    std::fs::write(&path, bytes).unwrap_or_else(|error| {
        tcx.dcx()
            .fatal(format!("kfrc: writing {}: {error}", path.display()))
    });
    Some(CompiledModule {
        name,
        kind: ModuleKind::Allocator,
        object: Some(path),
        dwarf_object: None,
        bytecode: None,
        assembly: None,
        llvm_ir: None,
        links_from_incr_cache: Vec::new(),
    })
}
