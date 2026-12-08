use super::{Converter, intrinsic_arity};
use kfrc_body::{
    BlockId, Callee, Constant, ConstantKind, FunctionAbi, Operand, PassMode, Place, Terminator,
    UnwindAction,
};
use kfrc_cranelift::AtomicOperation;
use rustc_middle::ty::{self, Instance};

pub(crate) fn atomic_operation_of_name(name: &str) -> Option<AtomicOperation> {
    Some(match name {
        "atomic_load" => AtomicOperation::Load,
        "atomic_store" => AtomicOperation::Store,
        "atomic_xsub" => AtomicOperation::Sub,
        "atomic_xadd" => AtomicOperation::Add,
        "atomic_and" => AtomicOperation::And,
        "atomic_nand" => AtomicOperation::Nand,
        "atomic_or" => AtomicOperation::Or,
        "atomic_xor" => AtomicOperation::Xor,
        "atomic_max" => AtomicOperation::Smax,
        "atomic_min" => AtomicOperation::Smin,
        "atomic_umax" => AtomicOperation::Umax,
        "atomic_umin" => AtomicOperation::Umin,
        "atomic_xchg" => AtomicOperation::Exchange,
        // Strong CAS is a valid implementation of weak CAS (no spurious failure).
        "atomic_cxchg" | "atomic_cxchgweak" => AtomicOperation::CompareExchange,
        // Conservative strengthening: single-thread fences map to the full fence.
        "atomic_fence" | "atomic_singlethreadfence" => AtomicOperation::Fence,
        _ => return None,
    })
}

impl<'tcx> Converter<'tcx> {
    pub(super) fn intrinsic_atomic(
        &mut self,
        instance: Instance<'tcx>,
        name: &str,
        args: Vec<Operand>,
        destination: Place,
        target: Option<BlockId>,
        unwind: UnwindAction,
    ) -> Result<Terminator, String> {
        let operation = atomic_operation_of_name(name)
            .ok_or_else(|| format!("unsupported atomic intrinsic `{name}`"))?;
        let arity = match operation {
            AtomicOperation::Load => 1,
            AtomicOperation::Store
            | AtomicOperation::Sub
            | AtomicOperation::Add
            | AtomicOperation::And
            | AtomicOperation::Nand
            | AtomicOperation::Or
            | AtomicOperation::Xor
            | AtomicOperation::Smax
            | AtomicOperation::Smin
            | AtomicOperation::Umax
            | AtomicOperation::Umin
            | AtomicOperation::Exchange => 2,
            AtomicOperation::CompareExchange => 3,
            AtomicOperation::Fence => 0,
        };
        intrinsic_arity(name, &args, arity)?;
        let (bits, signed) = if operation == AtomicOperation::Fence {
            (64, false)
        } else {
            let ty = instance.args.type_at(0);
            match operation {
                AtomicOperation::Smax | AtomicOperation::Smin => {
                    if !matches!(ty.kind(), ty::Int(_)) {
                        return Err(format!(
                            "signed atomic intrinsic `{name}` requires signed integer, got `{ty}`"
                        ));
                    }
                }
                AtomicOperation::Umax | AtomicOperation::Umin => {
                    if !matches!(ty.kind(), ty::Uint(_)) {
                        return Err(format!(
                            "unsigned atomic intrinsic `{name}` requires unsigned integer, got `{ty}`"
                        ));
                    }
                }
                _ => {
                    if !matches!(ty.kind(), ty::Int(_) | ty::Uint(_) | ty::RawPtr(..)) {
                        return Err(format!(
                            "atomic intrinsic `{name}` requires integer or thin pointer, got `{ty}`"
                        ));
                    }
                }
            }
            let bits = self.intrinsic_layout(ty)?.0 * 8;
            if !matches!(bits, 8 | 16 | 32 | 64) {
                return Err(format!(
                    "{bits}-bit atomic intrinsic `{name}` is not implemented"
                ));
            }
            (bits as u8, matches!(ty.kind(), ty::Int(_)))
        };
        let fn_ty = self.ty(self.tcx.types.unit);
        let sym = if operation == AtomicOperation::Store && self.is_cfg_backend() {
            // `core::intrinsics::AtomicOrdering`: Relaxed=0, Release=1, Acquire=2, AcqRel=3, SeqCst=4.
            // Note: rustc represents enum const generics as `ValTree::Branch(&[ValTree::Leaf(discr)])`!
            // On x86-64 TSO, Relaxed/Release atomic stores need only an aligned `mov` (no `mfence`).
            let is_seq_cst = instance
                .args
                .get(1)
                .and_then(|a| a.as_const())
                .and_then(|c| {
                    let c = self.tcx.normalize_erasing_regions(
                        ty::TypingEnv::fully_monomorphized(),
                        self.monomorphize(c),
                    );
                    c.try_to_leaf().or_else(|| {
                        c.try_to_branch()
                            .and_then(|b| b.first())
                            .and_then(|f| f.try_to_leaf())
                    })
                })
                .is_none_or(|s| s.to_bits_unchecked() == 4);
            if is_seq_cst {
                crate::atomic::symbol(self.tcx, operation, bits, signed)
            } else {
                crate::atomic::store_release_symbol(self.tcx, bits, signed)
            }
        } else {
            crate::atomic::symbol(self.tcx, operation, bits, signed)
        };
        let callee = self.builder.add_constant(Constant {
            ty: fn_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: sym,
                abi: FunctionAbi {
                    args: vec![PassMode::Direct; args.len()],
                    ret: match operation {
                        AtomicOperation::Store | AtomicOperation::Fence => PassMode::Ignore,
                        AtomicOperation::CompareExchange => PassMode::Pair,
                        _ => PassMode::Direct,
                    },
                    c_variadic: false,
                },
            }),
        });
        Ok(Terminator::Call {
            callee: Operand::Constant(callee),
            args,
            destination,
            target,
            unwind,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::atomic_operation_of_name;
    use kfrc_cranelift::AtomicOperation;

    #[test]
    fn maps_all_supported_atomic_intrinsics_including_bitwise_minmax_and_fences() {
        let cases = [
            ("atomic_load", AtomicOperation::Load),
            ("atomic_store", AtomicOperation::Store),
            ("atomic_xsub", AtomicOperation::Sub),
            ("atomic_xadd", AtomicOperation::Add),
            ("atomic_and", AtomicOperation::And),
            ("atomic_nand", AtomicOperation::Nand),
            ("atomic_or", AtomicOperation::Or),
            ("atomic_xor", AtomicOperation::Xor),
            ("atomic_max", AtomicOperation::Smax),
            ("atomic_min", AtomicOperation::Smin),
            ("atomic_umax", AtomicOperation::Umax),
            ("atomic_umin", AtomicOperation::Umin),
            ("atomic_xchg", AtomicOperation::Exchange),
            ("atomic_cxchg", AtomicOperation::CompareExchange),
            ("atomic_cxchgweak", AtomicOperation::CompareExchange),
            ("atomic_fence", AtomicOperation::Fence),
            ("atomic_singlethreadfence", AtomicOperation::Fence),
        ];
        for (name, expected) in cases {
            assert_eq!(atomic_operation_of_name(name), Some(expected), "{name}");
        }
        // Every AtomicOperation variant must be reachable from MIR intrinsic lowering.
        for &op in AtomicOperation::ALL {
            assert!(
                cases.iter().any(|(_, mapped)| *mapped == op),
                "unmapped AtomicOperation::{op:?}"
            );
        }
        assert_eq!(atomic_operation_of_name("atomic_unknown"), None);
        assert_eq!(atomic_operation_of_name("volatile_load"), None);
    }
}
