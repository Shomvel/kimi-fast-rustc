use super::{Converter, intrinsic_arity};
use kfrc_body::{
    BlockId, Callee, CastKind, Constant, ConstantKind, FunctionAbi, LocalDecl, Mutability, Operand,
    PassMode, Place, Rvalue, StatementKind, Terminator, UnwindAction,
};
use kfrc_cfg::runtime::VolatileOperation;
use rustc_middle::ty::{self, Instance, Ty};

pub(crate) fn volatile_operation_of_name(name: &str) -> Option<VolatileOperation> {
    Some(match name {
        "volatile_load" | "unaligned_volatile_load" => VolatileOperation::Load,
        "volatile_store" | "unaligned_volatile_store" => VolatileOperation::Store,
        _ => return None,
    })
}

impl<'tcx> Converter<'tcx> {
    pub(super) fn intrinsic_volatile(
        &mut self,
        instance: Instance<'tcx>,
        name: &str,
        args: Vec<Operand>,
        destination: Place,
        target: Option<BlockId>,
        unwind: UnwindAction,
    ) -> Result<Terminator, String> {
        let operation = volatile_operation_of_name(name)
            .ok_or_else(|| format!("unsupported volatile intrinsic `{name}`"))?;
        let arity = match operation {
            VolatileOperation::Load => 1,
            VolatileOperation::Store => 2,
        };
        intrinsic_arity(name, &args, arity)?;
        let ty = instance.args.type_at(0);
        if matches!(ty.kind(), ty::Float(f) if !matches!(f, ty::FloatTy::F32 | ty::FloatTy::F64)) {
            return Err(format!(
                "floating-point volatile intrinsic `{name}` for `{ty}` is not implemented"
            ));
        }
        let size = self.intrinsic_layout(ty)?.0;
        if size == 0 {
            let ptr_ty = match operation {
                VolatileOperation::Load => Ty::new_imm_ptr(self.tcx, ty),
                VolatileOperation::Store => Ty::new_mut_ptr(self.tcx, ty),
            };
            self.intrinsic_temp(ptr_ty, Rvalue::Opaque(args[0]));
            let dest_ty = match operation {
                VolatileOperation::Load => self.ty(ty),
                VolatileOperation::Store => self.ty(self.tcx.types.unit),
            };
            let zero_sized = Operand::Constant(self.builder.add_constant(Constant {
                ty: dest_ty,
                kind: ConstantKind::ZeroSized,
            }));
            self.builder
                .push_statement(StatementKind::Assign(destination, Rvalue::Use(zero_sized)));
            return target
                .map(Terminator::Goto)
                .ok_or_else(|| format!("returning intrinsic `{name}` has no successor"));
        }
        if matches!(
            ty.kind(),
            ty::Int(_)
                | ty::Uint(_)
                | ty::Bool
                | ty::Char
                | ty::RawPtr(..)
                | ty::Ref(..)
                | ty::FnPtr(..)
        ) && matches!(size, 1 | 2 | 4 | 8)
        {
            let bits = (size * 8) as u8;
            let signed = matches!(ty.kind(), ty::Int(_));
            let fn_ty = self.ty(self.tcx.types.unit);
            let callee = self.builder.add_constant(Constant {
                ty: fn_ty,
                kind: ConstantKind::Function(Callee::Function {
                    symbol: crate::volatile::symbol(self.tcx, operation, bits, signed),
                    abi: FunctionAbi {
                        args: vec![PassMode::Direct; args.len()],
                        ret: match operation {
                            VolatileOperation::Load => PassMode::Direct,
                            VolatileOperation::Store => PassMode::Ignore,
                        },
                        c_variadic: false,
                    },
                }),
            });
            return Ok(Terminator::Call {
                callee: Operand::Constant(callee),
                args,
                destination,
                target,
                unwind,
            });
        }
        // Non-scalar or wider sized types copy through an opaque byte-loop
        // helper so padding is preserved and the semantic optimizer keeps the
        // unknown read/write effect.
        let ty_id = self.ty(ty);
        let temp = self.builder.add_local(LocalDecl {
            ty: ty_id,
            mutability: Mutability::Mut,
            name: None,
        });
        let mut_u8 = Ty::new_mut_ptr(self.tcx, self.tcx.types.u8);
        let imm_u8 = Ty::new_imm_ptr(self.tcx, self.tcx.types.u8);
        let mut_u8_id = self.ty(mut_u8);
        let imm_u8_id = self.ty(imm_u8);
        let len = self.intrinsic_constant(self.tcx.types.usize, u128::from(size));
        let fn_ty = self.ty(self.tcx.types.unit);
        let copy_callee = Operand::Constant(self.builder.add_constant(Constant {
            ty: fn_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: crate::volatile::copy_symbol(self.tcx),
                abi: FunctionAbi {
                    args: vec![PassMode::Direct; 3],
                    ret: PassMode::Ignore,
                    c_variadic: false,
                },
            }),
        }));
        match operation {
            VolatileOperation::Load => {
                let target =
                    target.ok_or_else(|| format!("returning intrinsic `{name}` has no successor"))?;
                let dst_raw = self.intrinsic_temp(
                    Ty::new_mut_ptr(self.tcx, ty),
                    Rvalue::RawPointer(Mutability::Mut, Place::local(temp)),
                );
                let dst = self.intrinsic_temp(
                    mut_u8,
                    Rvalue::Cast(CastKind::PtrToPtr, dst_raw, mut_u8_id),
                );
                let src = self.intrinsic_temp(
                    imm_u8,
                    Rvalue::Cast(CastKind::PtrToPtr, args[0], imm_u8_id),
                );
                let unit_ty = self.ty(self.tcx.types.unit);
                let unit_local = self.builder.add_local(LocalDecl {
                    ty: unit_ty,
                    mutability: Mutability::Mut,
                    name: None,
                });
                let next = BlockId((self.original_blocks + self.pending_blocks.len()) as u32);
                self.pending_blocks.push((
                    vec![StatementKind::Assign(
                        destination,
                        Rvalue::Use(Operand::Copy(Place::local(temp))),
                    )],
                    Terminator::Goto(target),
                ));
                Ok(Terminator::Call {
                    callee: copy_callee,
                    args: vec![dst, src, len],
                    destination: Place::local(unit_local),
                    target: Some(next),
                    unwind,
                })
            }
            VolatileOperation::Store => {
                self.builder
                    .push_statement(StatementKind::Assign(Place::local(temp), Rvalue::Use(args[1])));
                let src_raw = self.intrinsic_temp(
                    Ty::new_imm_ptr(self.tcx, ty),
                    Rvalue::RawPointer(Mutability::Not, Place::local(temp)),
                );
                let dst = self.intrinsic_temp(
                    mut_u8,
                    Rvalue::Cast(CastKind::PtrToPtr, args[0], mut_u8_id),
                );
                let src = self.intrinsic_temp(
                    imm_u8,
                    Rvalue::Cast(CastKind::PtrToPtr, src_raw, imm_u8_id),
                );
                Ok(Terminator::Call {
                    callee: copy_callee,
                    args: vec![dst, src, len],
                    destination,
                    target,
                    unwind,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::volatile_operation_of_name;
    use kfrc_cfg::runtime::VolatileOperation;

    #[test]
    fn maps_volatile_load_and_store_intrinsics() {
        assert_eq!(
            volatile_operation_of_name("volatile_load"),
            Some(VolatileOperation::Load)
        );
        assert_eq!(
            volatile_operation_of_name("unaligned_volatile_load"),
            Some(VolatileOperation::Load)
        );
        assert_eq!(
            volatile_operation_of_name("volatile_store"),
            Some(VolatileOperation::Store)
        );
        assert_eq!(
            volatile_operation_of_name("unaligned_volatile_store"),
            Some(VolatileOperation::Store)
        );
        assert_eq!(volatile_operation_of_name("read_via_copy"), None);
        assert_eq!(volatile_operation_of_name("atomic_load"), None);
    }
}
