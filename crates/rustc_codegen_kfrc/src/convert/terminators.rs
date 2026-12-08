//! Control-flow edges, drop glue, and explicit panic failure blocks.

use super::Converter;
use kfrc_body::{
    BlockId, Callee, Constant, ConstantKind, LocalDecl, Mutability, Operand, Place, Rvalue,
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
                ..
            } => {
                if targets.len() == 1 && is_x86_fence_inline_asm(template) {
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
                if !is_noop_inline_asm(template) || targets.len() != 1 {
                    return self.convert_inline_asm(template, operands, *options, targets);
                }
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
                                self.builder
                                    .push_statement(StatementKind::Assign(dst, Rvalue::Opaque(val)));
                            } else {
                                let mir = self.tcx.instance_mir(self.instance.def);
                                let val_ty =
                                    self.monomorphize(in_value.ty(&mir.local_decls, self.tcx));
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
                        mir::InlineAsmOperand::Out { .. } | mir::InlineAsmOperand::Label { .. } => {
                            return Err("terminator \"InlineAsm\"".to_owned());
                        }
                    }
                }
                Terminator::Goto(block(&targets[0]))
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
            b'#' | b';' => {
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
