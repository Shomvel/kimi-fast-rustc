//! The platform entry point. This follows rustc's `main -> lang_start`
//! contract, including runtime initialization and `Termination::report`.

use kfrc_body::{
    BodyBuilder, CodeRelocation, CodeRelocationKind, ConstantKind, DataObject, EncodedFunction,
    FunctionAbi, PassMode, RecordedTypes,
};
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_hir::LangItem;
use rustc_middle::mir::{self, interpret::AllocId};
use rustc_middle::ty::{self, Instance, Ty, TyCtxt, TypingEnv};
use rustc_session::config::EntryFnType;
use rustc_span::DUMMY_SP;
use rustc_span::def_id::DefId;

/// One emitted adapter function and the data objects it owns.
pub(crate) type CompiledFunction = (EncodedFunction, Vec<DataObject>);

/// The compiler-generated unit/ExitCode `main` adapter in the shell.
/// The process runtime itself remains the real `std::rt::lang_start_internal`.
/// Vtable bytes and method symbols are rustc's recorded answers, rather than
/// a second, hard-coded trait-object layout.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MainRetKind {
    Unit,
    ExitCode,
    Other,
}

pub(crate) struct UnitEntryPlan<'tcx> {
    start: Instance<'tcx>,
    internal: Instance<'tcx>,
    closure: DefId,
    vtable: AllocId,
    ret_kind: MainRetKind,
}

impl<'tcx> UnitEntryPlan<'tcx> {
    pub(crate) fn new(tcx: TyCtxt<'tcx>) -> Option<Self> {
        Self::try_new(tcx).unwrap_or_else(|error| tcx.dcx().fatal(error))
    }

    pub(crate) fn try_new(tcx: TyCtxt<'tcx>) -> Result<Option<Self>, String> {
        let Some((main_def_id, _)) = tcx.entry_fn(()) else {
            return Ok(None);
        };
        let main_ret_ty = tcx.fn_sig(main_def_id).no_bound_vars().unwrap().output();
        let main_ret_ty = tcx.normalize_erasing_regions(
            TypingEnv::fully_monomorphized(),
            main_ret_ty.no_bound_vars().unwrap(),
        );
        let ret_kind = if main_ret_ty.is_unit() {
            MainRetKind::Unit
        } else if let ty::Adt(adt, _) = main_ret_ty.kind()
            && tcx.crate_name(adt.did().krate).as_str() == "std"
            && tcx.item_name(adt.did()).as_str() == "ExitCode"
            && tcx
                .lang_items()
                .start_fn()
                .is_some_and(|start| start.krate == adt.did().krate)
            && crate::type_identity::in_root_module(tcx, adt.did(), "process")
            && tcx
                .layout_of(TypingEnv::fully_monomorphized().as_query_input(main_ret_ty))
                .is_ok_and(|l| l.size.bytes() == 1)
        {
            MainRetKind::ExitCode
        } else {
            MainRetKind::Other
        };
        let start = Instance::expect_resolve(
            tcx,
            TypingEnv::fully_monomorphized(),
            tcx.require_lang_item(LangItem::Start, DUMMY_SP),
            tcx.mk_args(&[main_ret_ty.into()]),
            DUMMY_SP,
        );
        let body = tcx.instance_mir(start.def);
        let mut closure_ty = None;
        let mut principal = None;
        let mut internal = None;
        for block in body.basic_blocks.iter() {
            for statement in &block.statements {
                if let mir::StatementKind::Assign(assignment) = &statement.kind {
                    match &assignment.1 {
                        mir::Rvalue::Aggregate(kind, _) => {
                            if let mir::AggregateKind::Closure(def_id, args) = &**kind {
                                let ty = Ty::new_closure(tcx, *def_id, args);
                                closure_ty = Some(monomorphize(tcx, start, ty));
                            }
                        }
                        mir::Rvalue::Cast(_, _, target) => {
                            let target = monomorphize(tcx, start, *target);
                            if let ty::Dynamic(predicates, _) = target.peel_refs().kind() {
                                principal = predicates.principal().map(|principal| {
                                    tcx.instantiate_bound_regions_with_erased(principal)
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let mir::TerminatorKind::Call { func, .. } = &block.terminator().kind {
                let ty = monomorphize(tcx, start, func.ty(&body.local_decls, tcx));
                if let ty::FnDef(def_id, args) = *ty.kind()
                    && tcx.item_name(def_id).as_str() == "lang_start_internal"
                {
                    internal = Some(Instance::expect_resolve(
                        tcx,
                        TypingEnv::fully_monomorphized(),
                        def_id,
                        args,
                        DUMMY_SP,
                    ));
                }
            }
        }
        let (Some(closure_ty), Some(principal), Some(internal)) = (closure_ty, principal, internal)
        else {
            return Err("kfrc: rustc's unit `lang_start` MIR does not match the supported runtime adapter contract".into());
        };
        let ty::Closure(closure, _) = *closure_ty.kind() else {
            return Err("kfrc: `lang_start` capture is not a closure".into());
        };
        let layout = tcx
            .layout_of(TypingEnv::fully_monomorphized().as_query_input(closure_ty))
            .map_err(|error| format!("kfrc: unit entry capture layout: {error:?}"))?;
        if layout.size.bytes() != 8 || layout.align.abi.bytes() > 8 {
            return Err(
                "kfrc: unit `lang_start` capture must contain exactly one function pointer".into(),
            );
        }
        let abi = crate::abi::instance_abi(tcx, internal)
            .map_err(|error| format!("kfrc: unit runtime ABI: {error}"))?;
        if abi.args.len() != 4
            || !abi.args[0].is_pair()
            || !abi.args[1..].iter().all(|mode| mode.is_direct())
            || abi.ret != PassMode::Direct
        {
            return Err(format!(
                "kfrc: unsupported lang_start_internal ABI: {abi:?}"
            ));
        }
        let vtable = tcx.vtable_allocation((closure_ty, Some(principal)));
        Ok(Some(Self {
            start,
            internal,
            closure,
            vtable,
            ret_kind,
        }))
    }

    pub(crate) fn compile(
        &self,
        tcx: TyCtxt<'tcx>,
        instance: Instance<'tcx>,
    ) -> Option<CompiledFunction> {
        if instance == self.start {
            return Some(self.compile_start(tcx));
        }
        let is_closure = instance.def_id() == self.closure
            || instance.args.iter().any(|arg| {
                arg.as_type().is_some_and(|ty| ty.walk().any(|arg| {
                    matches!(arg.as_type().map(|ty| *ty.kind()), Some(ty::Closure(def_id, _)) if def_id == self.closure)
                }))
            });
        if !is_closure || self.ret_kind == MainRetKind::Other {
            return None;
        }
        let symbol = tcx.symbol_name(instance).name.to_owned();
        let abi = tcx
            .fn_abi_of_instance(
                TypingEnv::fully_monomorphized().as_query_input((instance, ty::List::empty())),
            )
            .unwrap_or_else(|error| {
                tcx.dcx()
                    .fatal(format!("kfrc: unit entry closure ABI: {error:?}"))
            });
        let mut bytes = Vec::with_capacity(24);
        if abi.ret.layout.ty.is_unit() {
            // The capture is a function pointer, so its drop glue is empty.
            if !matches!(instance.def, ty::InstanceKind::DropGlue(..)) {
                tcx.dcx().fatal(format!(
                    "kfrc: unsupported unit entry closure helper `{instance}`"
                ));
            }
            bytes.push(0xc3); // ret
        } else {
            if abi.ret.layout.ty != tcx.types.i32
                || abi.args.is_empty()
                || !matches!(
                    abi.args[0].mode,
                    rustc_target::callconv::PassMode::Direct(_)
                )
                || abi
                    .args
                    .iter()
                    .skip(1)
                    .any(|arg| !matches!(arg.mode, rustc_target::callconv::PassMode::Ignore))
            {
                tcx.dcx().fatal(format!(
                    "kfrc: unsupported unit entry closure helper ABI `{instance}`"
                ));
            }
            bytes.extend_from_slice(&[0x55, 0x48, 0x89, 0xe5]); // push %rbp; mov %rsp, %rbp
            match abi.args[0].layout.ty.kind() {
                ty::Ref(..) | ty::RawPtr(..) => {
                    bytes.extend_from_slice(&[0x48, 0x8b, 0x07]); // movq (%rdi), %rax
                }
                ty::Closure(def_id, _) if *def_id == self.closure => {
                    bytes.extend_from_slice(&[0x48, 0x89, 0xf8]); // movq %rdi, %rax
                }
                _ => tcx.dcx().fatal(format!(
                    "kfrc: unsupported receiver of unit entry helper `{instance}`"
                )),
            }
            bytes.extend_from_slice(&[0xff, 0xd0]); // call *%rax
            match self.ret_kind {
                MainRetKind::Unit => {
                    bytes.extend_from_slice(&[0x31, 0xc0]); // xorl %eax, %eax
                }
                MainRetKind::ExitCode => {
                    bytes.extend_from_slice(&[0x25, 0xff, 0x00, 0x00, 0x00]); // andl $0xff, %eax
                }
                MainRetKind::Other => unreachable!(),
            }
            bytes.extend_from_slice(&[0x5d, 0xc3]); // pop %rbp; ret
        }
        Some((
            EncodedFunction {
                symbol,
                bytes,
                align: 16,
                relocations: Vec::new(),
                section_tier: kfrc_body::CodeSectionTier::Normal,
            },
            Vec::new(),
        ))
    }

    fn compile_start(&self, tcx: TyCtxt<'tcx>) -> CompiledFunction {
        let symbol = tcx.symbol_name(self.start).name.to_owned();
        let mut builder = BodyBuilder::new(
            &symbol,
            FunctionAbi {
                args: Vec::new(),
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            RecordedTypes::new(),
        );
        let mut constants = crate::constants::ConstantCx::new(tcx, &symbol);
        let address = constants
            .address(self.vtable, 0, &mut builder)
            .unwrap_or_else(|error| tcx.dcx().fatal(format!("kfrc: unit entry vtable: {error}")));
        let ConstantKind::Address {
            symbol: vtable_symbol,
            addend,
        } = address
        else {
            tcx.dcx()
                .fatal("kfrc: unit entry vtable did not produce a symbol address");
        };
        let internal_symbol = tcx.symbol_name(self.internal).name.to_owned();
        let mut bytes = Vec::with_capacity(48);
        let mut relocations = Vec::with_capacity(2);
        bytes.extend_from_slice(&[0x55, 0x48, 0x89, 0xe5]); // push %rbp; mov %rsp, %rbp
        bytes.extend_from_slice(&[0x48, 0x83, 0xec, 0x10]); // sub $16, %rsp
        bytes.extend_from_slice(&[0x48, 0x89, 0x7d, 0xf8]); // movq %rdi, -8(%rbp)
        bytes.extend_from_slice(&[0x49, 0x89, 0xc8]); // movq %rcx, %r8
        bytes.extend_from_slice(&[0x48, 0x89, 0xd1]); // movq %rdx, %rcx
        bytes.extend_from_slice(&[0x48, 0x89, 0xf2]); // movq %rsi, %rdx
        let lea_off = bytes.len();
        bytes.extend_from_slice(&[0x48, 0x8d, 0x35, 0x00, 0x00, 0x00, 0x00]); // leaq vtable(%rip), %rsi
        relocations.push(CodeRelocation {
            offset: (lea_off + 3) as u64,
            target: vtable_symbol,
            addend: addend - 4,
            kind: CodeRelocationKind::PcRelative,
        });
        bytes.extend_from_slice(&[0x48, 0x8d, 0x7d, 0xf8]); // leaq -8(%rbp), %rdi
        let call_off = bytes.len();
        bytes.extend_from_slice(&[0xe8, 0x00, 0x00, 0x00, 0x00]); // call lang_start_internal
        relocations.push(CodeRelocation {
            offset: (call_off + 1) as u64,
            target: internal_symbol,
            addend: -4,
            kind: CodeRelocationKind::Call,
        });
        bytes.extend_from_slice(&[0x48, 0x83, 0xc4, 0x10]); // add $16, %rsp
        bytes.extend_from_slice(&[0x5d, 0xc3]); // pop %rbp; ret
        (
            EncodedFunction {
                symbol,
                bytes,
                align: 16,
                relocations,
                section_tier: kfrc_body::CodeSectionTier::Normal,
            },
            builder.finish().data_objects,
        )
    }
}

fn monomorphize<'tcx, T>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>, value: T) -> T
where
    T: ty::TypeFoldable<TyCtxt<'tcx>>,
{
    instance.instantiate_mir_and_normalize_erasing_regions(
        tcx,
        TypingEnv::fully_monomorphized(),
        ty::EarlyBinder::bind(value),
    )
}

/// Pre-build the executable entry wrapper on the `rustc` main thread so async
/// `codegen_crate_cfg` can attach it to the primary object without holding `tcx`.
/// Returns `(local_main_symbol_if_local, entry_name, wrapper)`.
pub(crate) fn prepare_entry_wrapper<'tcx>(
    tcx: TyCtxt<'tcx>,
) -> Option<(Option<String>, String, ObjectFunction)> {
    let (main_def_id, EntryFnType::Main { sigpipe }) = tcx.entry_fn(())?;
    let main_instance = Instance::mono(tcx, main_def_id);
    let main_symbol = tcx.symbol_name(main_instance).name.to_owned();
    let local_main = main_def_id.is_local().then(|| main_symbol.clone());

    let main_ret_ty = tcx.fn_sig(main_def_id).no_bound_vars().unwrap().output();
    let main_ret_ty = tcx.normalize_erasing_regions(
        ty::TypingEnv::fully_monomorphized(),
        main_ret_ty.no_bound_vars().unwrap(),
    );
    let start_def_id = tcx.require_lang_item(LangItem::Start, DUMMY_SP);
    let start_instance = Instance::expect_resolve(
        tcx,
        ty::TypingEnv::fully_monomorphized(),
        start_def_id,
        tcx.mk_args(&[main_ret_ty.into()]),
        DUMMY_SP,
    );
    let start_symbol = tcx.symbol_name(start_instance).name.to_owned();
    let entry_name = tcx.sess.target.options.entry_name.to_string();

    // SysV x86-64: C main(argc, argv) arrives in rdi/rsi. Move both arguments
    // before loading the Rust main function address into rdi.
    let mut bytes = Vec::with_capacity(32);
    let mut relocations = Vec::with_capacity(2);
    bytes.extend_from_slice(&[0x55, 0x48, 0x89, 0xe5]); // push %rbp; mov %rsp, %rbp
    bytes.extend_from_slice(&[0x48, 0x89, 0xf2]); // movq %rsi, %rdx
    bytes.extend_from_slice(&[0x48, 0x89, 0xfe]); // movq %rdi, %rsi
    let lea_off = bytes.len();
    bytes.extend_from_slice(&[0x48, 0x8d, 0x3d, 0x00, 0x00, 0x00, 0x00]); // leaq main(%rip), %rdi
    relocations.push(CodeRelocation {
        offset: (lea_off + 3) as u64,
        target: main_symbol,
        addend: -4,
        kind: CodeRelocationKind::PcRelative,
    });
    bytes.push(0xb9); // movl $sigpipe, %ecx
    bytes.extend_from_slice(&u32::from(sigpipe).to_le_bytes());
    let call_off = bytes.len();
    bytes.extend_from_slice(&[0xe8, 0x00, 0x00, 0x00, 0x00]); // call lang_start
    relocations.push(CodeRelocation {
        offset: (call_off + 1) as u64,
        target: start_symbol,
        addend: -4,
        kind: CodeRelocationKind::Call,
    });
    bytes.extend_from_slice(&[0x5d, 0xc3]); // pop %rbp; ret

    let wrapper = ObjectFunction {
        function: EncodedFunction {
            symbol: entry_name.clone(),
            bytes,
            align: 16,
            relocations,
            section_tier: kfrc_body::CodeSectionTier::Normal,
        },
        binding: SymbolBinding::Global { hidden: false },
    };
    Some((local_main, entry_name, wrapper))
}
