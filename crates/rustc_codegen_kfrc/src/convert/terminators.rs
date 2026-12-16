//! Control-flow edges, drop glue, and explicit panic failure blocks.

use super::Converter;
use kfrc_body::{
    AsmOperand, AsmOptions, AsmReg, AsmRegClass, AsmRegSpec, AsmTemplatePiece, BlockId, Callee,
    Constant, ConstantKind, InlineAsmStmt, LocalDecl, Mutability, Operand, Place, Rvalue,
    StatementKind, SwitchTargets, Terminator, UnwindAction,
};
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, InstanceKind, Ty};

impl<'tcx> Converter<'tcx> {
    pub(super) fn unwind(&self, action: &mir::UnwindAction) -> UnwindAction {
        match action {
            mir::UnwindAction::Continue => UnwindAction::Continue,
            mir::UnwindAction::Unreachable => UnwindAction::Unreachable,
            mir::UnwindAction::Terminate(_) => UnwindAction::Terminate,
            mir::UnwindAction::Cleanup(block) => UnwindAction::Cleanup(BlockId(block.as_u32())),
        }
    }

    pub(super) fn terminator(
        &mut self,
        terminator: &mir::Terminator<'tcx>,
    ) -> Result<Terminator, String> {
        let block = |target: &mir::BasicBlock| BlockId(target.as_u32());
        Ok(match &terminator.kind {
            mir::TerminatorKind::Goto { target } => Terminator::Goto(block(target)),
            mir::TerminatorKind::FalseEdge { real_target, .. }
            | mir::TerminatorKind::FalseUnwind { real_target, .. } => {
                Terminator::Goto(block(real_target))
            }
            mir::TerminatorKind::SwitchInt { discr, targets } => Terminator::SwitchInt {
                discriminant: self.operand(discr)?,
                targets: SwitchTargets {
                    cases: targets
                        .iter()
                        .map(|(value, target)| (value, block(&target)))
                        .collect(),
                    otherwise: block(&targets.otherwise()),
                },
            },
            mir::TerminatorKind::Return => Terminator::Return,
            mir::TerminatorKind::Unreachable => Terminator::Unreachable,
            mir::TerminatorKind::UnwindResume => Terminator::UnwindResume,
            mir::TerminatorKind::UnwindTerminate(_) => Terminator::UnwindTerminate,
            mir::TerminatorKind::Drop {
                place,
                target,
                unwind,
                ..
            } => {
                let mir = self.tcx.instance_mir(self.instance.def);
                let dropped_ty = self.monomorphize(place.ty(&mir.local_decls, self.tcx).ty);
                if matches!(dropped_ty.kind(), ty::Dynamic(..)) {
                    return self.dynamic_drop(
                        *place,
                        dropped_ty,
                        block(target),
                        self.unwind(unwind),
                    );
                }
                let instance = Instance::resolve_drop_in_place(self.tcx, dropped_ty);
                if matches!(instance.def, InstanceKind::DropGlue(_, None)) {
                    return Ok(Terminator::Goto(block(target)));
                }
                let ptr_ty = self.ty(Ty::new_mut_ptr(self.tcx, dropped_ty));
                let pointer = self.builder.add_local(LocalDecl {
                    ty: ptr_ty,
                    mutability: Mutability::Not,
                    name: None,
                });
                let dropped_place = self.place(*place)?;
                self.builder.push_statement(StatementKind::Assign(
                    Place::local(pointer),
                    Rvalue::RawPointer(Mutability::Mut, dropped_place),
                ));
                let abi = crate::abi::instance_abi(self.tcx, instance)?;
                let mut args = vec![Operand::Copy(Place::local(pointer))];
                if instance.def.requires_caller_location(self.tcx) {
                    args.push(self.caller_location(terminator.source_info)?);
                }
                let fn_ty = self.ty(Ty::new_fn_def(self.tcx, instance.def_id(), instance.args));
                let callee = Operand::Constant(self.builder.add_constant(Constant {
                    ty: fn_ty,
                    kind: ConstantKind::Function(Callee::Function {
                        symbol: self.tcx.symbol_name(instance).name.to_string(),
                        abi,
                    }),
                }));
                let unit_ty = self.ty(self.tcx.types.unit);
                let result = self.builder.add_local(LocalDecl {
                    ty: unit_ty,
                    mutability: Mutability::Not,
                    name: None,
                });
                Terminator::Call {
                    callee,
                    args,
                    destination: Place::local(result),
                    target: Some(block(target)),
                    unwind: self.unwind(unwind),
                }
            }
            mir::TerminatorKind::Call { .. } => return self.call_terminator(terminator),
            mir::TerminatorKind::Assert {
                cond,
                expected,
                msg,
                target,
                ..
            } => {
                if !self.tcx.sess.overflow_checks() && msg.is_optional_overflow_check() {
                    return Ok(Terminator::Goto(block(target)));
                }
                let condition = self.operand(cond)?;
                let mut args = Vec::new();
                let lang_item = match &**msg {
                    mir::AssertKind::BoundsCheck { len, index } => {
                        args.push(self.operand(index)?);
                        args.push(self.operand(len)?);
                        rustc_hir::LangItem::PanicBoundsCheck
                    }
                    mir::AssertKind::MisalignedPointerDereference { required, found } => {
                        args.push(self.operand(required)?);
                        args.push(self.operand(found)?);
                        rustc_hir::LangItem::PanicMisalignedPointerDereference
                    }
                    mir::AssertKind::NullPointerDereference => {
                        rustc_hir::LangItem::PanicNullPointerDereference
                    }
                    mir::AssertKind::InvalidEnumConstruction(source) => {
                        args.push(self.operand(source)?);
                        rustc_hir::LangItem::PanicInvalidEnumConstruction
                    }
                    other => other.panic_function(),
                };
                args.push(self.caller_location(terminator.source_info)?);
                let def_id = self
                    .tcx
                    .require_lang_item(lang_item, terminator.source_info.span);
                let callee = self.callee(def_id, ty::List::empty(), terminator.source_info.span)?;
                let function_ty = self.ty(Ty::new_fn_def(
                    self.tcx,
                    def_id,
                    ty::List::<ty::GenericArg<'tcx>>::empty(),
                ));
                let callee = Operand::Constant(self.builder.add_constant(Constant {
                    ty: function_ty,
                    kind: ConstantKind::Function(callee),
                }));
                let failure = BlockId((self.original_blocks + self.pending_blocks.len()) as u32);
                let never_ty = self.ty(self.tcx.types.never);
                let result = self.builder.add_local(LocalDecl {
                    ty: never_ty,
                    mutability: Mutability::Not,
                    name: None,
                });
                self.pending_blocks.push((
                    Vec::new(),
                    Terminator::Call {
                        callee,
                        args,
                        destination: Place::local(result),
                        target: None,
                        unwind: UnwindAction::Unreachable,
                    },
                ));
                Terminator::SwitchInt {
                    discriminant: condition,
                    targets: SwitchTargets {
                        cases: vec![(u128::from(*expected), block(target))],
                        otherwise: failure,
                    },
                }
            }
            mir::TerminatorKind::InlineAsm {
                template,
                operands,
                options,
                targets,
                unwind,
                ..
            } => {
                if targets.len() == 1 && operands.is_empty() && is_x86_fence_inline_asm(template) {
                    let unit_ty = self.ty(self.tcx.types.unit);
                    let sink = self.builder.add_local(LocalDecl {
                        ty: unit_ty,
                        mutability: Mutability::Mut,
                        name: None,
                    });
                    let callee = self.builder.add_constant(Constant {
                        ty: unit_ty,
                        kind: ConstantKind::Function(Callee::Function {
                            symbol: crate::atomic::symbol(
                                self.tcx,
                                kfrc_cfg::runtime::AtomicOperation::Fence,
                                64,
                                false,
                            ),
                            abi: kfrc_body::FunctionAbi {
                                args: Vec::new(),
                                ret: kfrc_body::PassMode::Ignore,
                                c_variadic: false,
                            },
                        }),
                    });
                    return Ok(Terminator::Call {
                        callee: Operand::Constant(callee),
                        args: Vec::new(),
                        destination: Place::local(sink),
                        target: Some(block(&targets[0])),
                        unwind: UnwindAction::Unreachable,
                    });
                }
                if is_noop_inline_asm(template)
                    && options.contains(rustc_ast::InlineAsmOptions::NOMEM)
                    && options.contains(rustc_ast::InlineAsmOptions::PRESERVES_FLAGS)
                    && targets.len() == 1
                    && operands.iter().all(|op| {
                        !matches!(
                            op,
                            mir::InlineAsmOperand::Out { .. } | mir::InlineAsmOperand::Label { .. }
                        )
                    })
                {
                    for operand in operands.iter() {
                        match operand {
                            mir::InlineAsmOperand::In { value, .. } => {
                                let val = self.operand(value)?;
                                let mir = self.tcx.instance_mir(self.instance.def);
                                let val_ty = self.monomorphize(value.ty(&mir.local_decls, self.tcx));
                                let local_ty = self.ty(val_ty);
                                let sink = self.builder.add_local(LocalDecl {
                                    ty: local_ty,
                                    mutability: Mutability::Not,
                                    name: None,
                                });
                                self.builder.push_statement(StatementKind::Assign(
                                    Place::local(sink),
                                    Rvalue::Opaque(val),
                                ));
                            }
                            mir::InlineAsmOperand::InOut {
                                in_value,
                                out_place,
                                ..
                            } => {
                                let val = self.operand(in_value)?;
                                if let Some(place) = out_place {
                                    let dst = self.place(*place)?;
                                    self.builder.push_statement(StatementKind::Assign(
                                        dst,
                                        Rvalue::Opaque(val),
                                    ));
                                } else {
                                    let mir = self.tcx.instance_mir(self.instance.def);
                                    let val_ty = self
                                        .monomorphize(in_value.ty(&mir.local_decls, self.tcx));
                                    let local_ty = self.ty(val_ty);
                                    let sink = self.builder.add_local(LocalDecl {
                                        ty: local_ty,
                                        mutability: Mutability::Not,
                                        name: None,
                                    });
                                    self.builder.push_statement(StatementKind::Assign(
                                        Place::local(sink),
                                        Rvalue::Opaque(val),
                                    ));
                                }
                            }
                            mir::InlineAsmOperand::Const { .. }
                            | mir::InlineAsmOperand::SymFn { .. }
                            | mir::InlineAsmOperand::SymStatic { .. } => {}
                            mir::InlineAsmOperand::Out { .. }
                            | mir::InlineAsmOperand::Label { .. } => unreachable!(),
                        }
                    }
                    return Ok(Terminator::Goto(block(&targets[0])));
                }
                if let Ok(term) = self.convert_inline_asm(template, operands, *options, targets) {
                    return Ok(term);
                }
                if targets.len() > 1 {
                    return Err("terminator \"InlineAsm\" (asm_goto labels)".to_owned());
                }
                let mir = self.tcx.instance_mir(self.instance.def);
                let mut conv_template = Vec::with_capacity(template.len());
                for piece in template.iter() {
                    match piece {
                        rustc_ast::InlineAsmTemplatePiece::String(s) => {
                            conv_template.push(AsmTemplatePiece::Str(s.to_string()));
                        }
                        rustc_ast::InlineAsmTemplatePiece::Placeholder {
                            operand_idx,
                            modifier,
                            ..
                        } => {
                            conv_template.push(AsmTemplatePiece::Placeholder {
                                operand_idx: *operand_idx as u16,
                                modifier: *modifier,
                            });
                        }
                    }
                }
                let mut conv_operands = Vec::with_capacity(operands.len());
                for operand in operands.iter() {
                    match operand {
                        mir::InlineAsmOperand::In { reg, value } => {
                            let spec = convert_x86_reg_spec(*reg, false)?;
                            let val = self.operand(value)?;
                            let val_ty = self.monomorphize(value.ty(&mir.local_decls, self.tcx));
                            let ty = self.ty(val_ty);
                            conv_operands.push(AsmOperand::In { reg: spec, val, ty });
                        }
                        mir::InlineAsmOperand::Out { reg, late, place } => {
                            let spec = convert_x86_reg_spec(*reg, place.is_none())?;
                            let (pl, ty) = if let Some(p) = place {
                                let p_ty = self
                                    .monomorphize(p.ty(&mir.local_decls, self.tcx).ty);
                                (Some(self.place(*p)?), Some(self.ty(p_ty)))
                            } else {
                                (None, None)
                            };
                            conv_operands.push(AsmOperand::Out {
                                reg: spec,
                                late: *late,
                                place: pl,
                                ty,
                            });
                        }
                        mir::InlineAsmOperand::InOut {
                            reg,
                            late,
                            in_value,
                            out_place,
                        } => {
                            let spec = convert_x86_reg_spec(*reg, false)?;
                            let in_val = self.operand(in_value)?;
                            let in_mir_ty =
                                self.monomorphize(in_value.ty(&mir.local_decls, self.tcx));
                            let in_ty = self.ty(in_mir_ty);
                            let (out_pl, out_ty) = if let Some(p) = out_place {
                                let p_ty = self
                                    .monomorphize(p.ty(&mir.local_decls, self.tcx).ty);
                                (Some(self.place(*p)?), Some(self.ty(p_ty)))
                            } else {
                                (None, None)
                            };
                            conv_operands.push(AsmOperand::InOut {
                                reg: spec,
                                late: *late,
                                in_val,
                                out_place: out_pl,
                                in_ty,
                                out_ty,
                            });
                        }
                        mir::InlineAsmOperand::Const { value } => {
                            let c = self.monomorphize(value.const_);
                            let bits = c
                                .try_eval_bits(self.tcx, ty::TypingEnv::fully_monomorphized())
                                .ok_or_else(|| {
                                    "terminator \"InlineAsm\" (non-scalar const)".to_owned()
                                })?;
                            let c_ty = c.ty();
                            let text = if c_ty.is_signed() {
                                let sz = self
                                    .tcx
                                    .layout_of(
                                        ty::TypingEnv::fully_monomorphized().as_query_input(c_ty),
                                    )
                                    .map_err(|_| {
                                        "terminator \"InlineAsm\" (const layout)".to_owned()
                                    })?
                                    .size
                                    .bits();
                                let signed = if sz < 128 {
                                    ((bits << (128 - sz)) as i128) >> (128 - sz)
                                } else {
                                    bits as i128
                                };
                                signed.to_string()
                            } else {
                                bits.to_string()
                            };
                            conv_operands.push(AsmOperand::Const(text));
                        }
                        mir::InlineAsmOperand::SymFn { value } => {
                            let fn_ty = self.monomorphize(value.ty());
                            let ty::FnDef(def_id, args) = *fn_ty.kind() else {
                                return Err(format!(
                                    "InlineAsm SymFn non-FnDef type: {fn_ty}"
                                ));
                            };
                            let inst = Instance::try_resolve(
                                self.tcx,
                                ty::TypingEnv::fully_monomorphized(),
                                def_id,
                                args,
                            )
                            .ok()
                            .flatten()
                            .ok_or_else(|| format!("InlineAsm SymFn unresolved: {fn_ty}"))?;
                            crate::constants::require_direct_linkage(self.tcx, inst.def_id())?;
                            let sym = self.tcx.symbol_name(inst).name.to_string();
                            conv_operands.push(AsmOperand::SymFn(sym));
                        }
                        mir::InlineAsmOperand::SymStatic { def_id } => {
                            crate::constants::require_direct_linkage(self.tcx, *def_id)?;
                            let sym = self
                                .tcx
                                .symbol_name(Instance::mono(self.tcx, *def_id))
                                .name
                                .to_string();
                            conv_operands.push(AsmOperand::SymStatic(sym));
                        }
                        mir::InlineAsmOperand::Label { .. } => {
                            return Err("terminator \"InlineAsm\" (Label operand)".to_owned());
                        }
                    }
                }
                let conv_options = AsmOptions {
                    att_syntax: options.contains(rustc_ast::InlineAsmOptions::ATT_SYNTAX),
                    preserves_flags: options
                        .contains(rustc_ast::InlineAsmOptions::PRESERVES_FLAGS),
                    pure: options.contains(rustc_ast::InlineAsmOptions::PURE),
                    nomem: options.contains(rustc_ast::InlineAsmOptions::NOMEM),
                    readonly: options.contains(rustc_ast::InlineAsmOptions::READONLY),
                    noreturn: options.contains(rustc_ast::InlineAsmOptions::NORETURN),
                    nostack: options.contains(rustc_ast::InlineAsmOptions::NOSTACK),
                    clobber_abi_c: false,
                };
                Terminator::InlineAsm(Box::new(InlineAsmStmt {
                    template: conv_template,
                    operands: conv_operands,
                    options: conv_options,
                    target: targets.first().map(block),
                    unwind: self.unwind(unwind),
                }))
            }
            other => return Err(format!("terminator {:?}", other.name())),
        })
    }
}

fn is_x86_fence_inline_asm(template: &[rustc_ast::InlineAsmTemplatePiece]) -> bool {
    let mut rendered = String::new();
    for piece in template {
        match piece {
            rustc_ast::InlineAsmTemplatePiece::String(s) => rendered.push_str(s),
            rustc_ast::InlineAsmTemplatePiece::Placeholder { .. } => return false,
        }
    }
    let norm: String = rendered
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    matches!(
        norm.as_str(),
        "mfence"
            | "lock or qword ptr [rsp], 0"
            | "lock or dword ptr [rsp], 0"
            | "lock or byte ptr [rsp], 0"
            | "lock or qword ptr [rsp - 8], 0"
            | "lock; orl $0, (%rsp)"
            | "lock; orq $0, (%rsp)"
            | "lock orl $0, (%rsp)"
            | "lock orq $0, (%rsp)"
    )
}

/// Returns `true` when an `asm!` template contains only whitespace and
/// assembler comments (`/* ... */`, `# ...`, `// ...`, `; ...`), so it emits
/// zero machine instructions and acts purely as an optimization barrier.
fn is_noop_inline_asm(template: &[rustc_ast::InlineAsmTemplatePiece]) -> bool {
    let mut rendered = String::new();
    for piece in template {
        match piece {
            rustc_ast::InlineAsmTemplatePiece::String(s) => rendered.push_str(s),
            rustc_ast::InlineAsmTemplatePiece::Placeholder { .. } => rendered.push('X'),
        }
    }
    let bytes = rendered.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'#' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            _ => return false,
        }
    }
    true
}

fn convert_x86_reg_spec(
    reg: rustc_target::asm::InlineAsmRegOrRegClass,
    is_discarded_clobber: bool,
) -> Result<AsmRegSpec, String> {
    use rustc_target::asm::{
        InlineAsmReg, InlineAsmRegClass, InlineAsmRegOrRegClass, X86InlineAsmReg as R,
        X86InlineAsmRegClass as C,
    };
    match reg {
        InlineAsmRegOrRegClass::Reg(InlineAsmReg::X86(r)) => {
            let mapped = match r {
                R::ax | R::al => AsmReg::Gpr(0),
                R::cx | R::cl => AsmReg::Gpr(1),
                R::dx | R::dl => AsmReg::Gpr(2),
                R::bx | R::bl => AsmReg::Gpr(3),
                R::si | R::sil => AsmReg::Gpr(6),
                R::di | R::dil => AsmReg::Gpr(7),
                R::r8 | R::r8b => AsmReg::Gpr(8),
                R::r9 | R::r9b => AsmReg::Gpr(9),
                R::r10 | R::r10b => AsmReg::Gpr(10),
                R::r11 | R::r11b => AsmReg::Gpr(11),
                R::r12 | R::r12b => AsmReg::Gpr(12),
                R::r13 | R::r13b => AsmReg::Gpr(13),
                R::r14 | R::r14b => AsmReg::Gpr(14),
                R::r15 | R::r15b => AsmReg::Gpr(15),
                R::xmm0 => AsmReg::Xmm(0),
                R::xmm1 => AsmReg::Xmm(1),
                R::xmm2 => AsmReg::Xmm(2),
                R::xmm3 => AsmReg::Xmm(3),
                R::xmm4 => AsmReg::Xmm(4),
                R::xmm5 => AsmReg::Xmm(5),
                R::xmm6 => AsmReg::Xmm(6),
                R::xmm7 => AsmReg::Xmm(7),
                R::xmm8 => AsmReg::Xmm(8),
                R::xmm9 => AsmReg::Xmm(9),
                R::xmm10 => AsmReg::Xmm(10),
                R::xmm11 => AsmReg::Xmm(11),
                R::xmm12 => AsmReg::Xmm(12),
                R::xmm13 => AsmReg::Xmm(13),
                R::xmm14 => AsmReg::Xmm(14),
                R::xmm15 => AsmReg::Xmm(15),
                R::ymm0 => AsmReg::Ymm(0),
                R::ymm1 => AsmReg::Ymm(1),
                R::ymm2 => AsmReg::Ymm(2),
                R::ymm3 => AsmReg::Ymm(3),
                R::ymm4 => AsmReg::Ymm(4),
                R::ymm5 => AsmReg::Ymm(5),
                R::ymm6 => AsmReg::Ymm(6),
                R::ymm7 => AsmReg::Ymm(7),
                R::ymm8 => AsmReg::Ymm(8),
                R::ymm9 => AsmReg::Ymm(9),
                R::ymm10 => AsmReg::Ymm(10),
                R::ymm11 => AsmReg::Ymm(11),
                R::ymm12 => AsmReg::Ymm(12),
                R::ymm13 => AsmReg::Ymm(13),
                R::ymm14 => AsmReg::Ymm(14),
                R::ymm15 => AsmReg::Ymm(15),
                R::zmm0 => AsmReg::Zmm(0),
                R::zmm1 => AsmReg::Zmm(1),
                R::zmm2 => AsmReg::Zmm(2),
                R::zmm3 => AsmReg::Zmm(3),
                R::zmm4 => AsmReg::Zmm(4),
                R::zmm5 => AsmReg::Zmm(5),
                R::zmm6 => AsmReg::Zmm(6),
                R::zmm7 => AsmReg::Zmm(7),
                R::zmm8 => AsmReg::Zmm(8),
                R::zmm9 => AsmReg::Zmm(9),
                R::zmm10 => AsmReg::Zmm(10),
                R::zmm11 => AsmReg::Zmm(11),
                R::zmm12 => AsmReg::Zmm(12),
                R::zmm13 => AsmReg::Zmm(13),
                R::zmm14 => AsmReg::Zmm(14),
                R::zmm15 => AsmReg::Zmm(15),
                _ if is_discarded_clobber => AsmReg::OtherClobber,
                other => return Err(format!("InlineAsm unsupported x86 reg: {other:?}")),
            };
            Ok(AsmRegSpec::Explicit(mapped))
        }
        InlineAsmRegOrRegClass::RegClass(InlineAsmRegClass::X86(c)) => {
            let mapped = match c {
                C::reg => AsmRegClass::Reg,
                C::reg_abcd => AsmRegClass::RegAbcd,
                C::reg_byte => AsmRegClass::RegByte,
                C::xmm_reg => AsmRegClass::XmmReg,
                C::ymm_reg => AsmRegClass::YmmReg,
                C::zmm_reg => AsmRegClass::ZmmReg,
                other => return Err(format!("InlineAsm unsupported x86 reg_class: {other:?}")),
            };
            Ok(AsmRegSpec::Class(mapped))
        }
        other => Err(format!("InlineAsm unsupported reg spec: {other:?}")),
    }
}
