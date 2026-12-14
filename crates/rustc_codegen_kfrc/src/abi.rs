//! Rust ABI queries and the MIR-to-ABI argument correspondence.
//!
//! MIR retains the tuple argument of `extern "rust-call"` functions, while
//! rustc's `FnAbi` spreads that tuple into separate arguments. This mapping is
//! explicit so the converter can reconstruct the MIR local on entry and use
//! exactly the same ordering at call sites. An implicit caller location comes
//! after all spread arguments.

use kfrc_body::{CastExtension, FunctionAbi, PassMode, ScalarAbi};
use rustc_abi::ExternAbi;
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, PolyFnSig, Ty, TyCtxt, TypingEnv};
use rustc_target::callconv;

mod cast;
mod vector;

pub struct ArgumentPart<'tcx> {
    /// `None` is rustc's implicit `#[track_caller]` argument.
    pub local: Option<mir::Local>,
    /// A field of `local` if MIR retains a tuple that the ABI spreads.
    pub field: Option<usize>,
    pub ty: Ty<'tcx>,
}

pub struct DefinitionArgs<'tcx> {
    /// One entry per `FunctionAbi::args`, including ignored zero-sized values.
    pub parts: Vec<ArgumentPart<'tcx>>,
    pub spread_local: Option<mir::Local>,
}

pub fn instance_callee_hints<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    extra_args: Option<&'tcx ty::List<Ty<'tcx>>>,
) -> kfrc_body::CalleeHints {
    use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags as Attr;
    let flags = tcx.codegen_fn_attrs(instance.def_id()).flags;
    let cold = flags.contains(Attr::COLD);
    let deallocator = flags.contains(Attr::DEALLOCATOR);
    let extra = extra_args.unwrap_or_else(ty::List::empty);
    let noreturn = tcx
        .fn_abi_of_instance(TypingEnv::fully_monomorphized().as_query_input((instance, extra)))
        .is_ok_and(|abi| abi.ret.layout.is_uninhabited());
    kfrc_body::CalleeHints {
        noreturn,
        cold,
        deallocator,
    }
}

pub fn instance_is_cold<'tcx>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>) -> bool {
    tcx.codegen_fn_attrs(instance.def_id())
        .flags
        .contains(rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags::COLD)
}

pub fn instance_abi<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
) -> Result<FunctionAbi, String> {
    let abi = tcx
        .fn_abi_of_instance(
            TypingEnv::fully_monomorphized().as_query_input((instance, ty::List::empty())),
        )
        .map_err(|error| format!("no ABI for `{instance}`: {error:?}"))?;
    record_abi(tcx, abi, false)
}

/// Direct call-site ABI query. Passes monomorphized `extra_args` so rustc
/// computes the full `FnAbi` for C-variadic calls while definitions remain
/// rejected by `instance_abi`.
pub fn call_instance_abi<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    extra_args: &'tcx ty::List<Ty<'tcx>>,
) -> Result<FunctionAbi, String> {
    let abi = tcx
        .fn_abi_of_instance(
            TypingEnv::fully_monomorphized().as_query_input((instance, extra_args)),
        )
        .map_err(|error| format!("no ABI for `{instance}`: {error:?}"))?;
    record_abi(tcx, abi, true)
}

/// Function-pointer calls use rustc's dedicated query. Querying an invented
/// instance would lose the function pointer's calling convention and signature.
pub fn call_fn_pointer_abi<'tcx>(
    tcx: TyCtxt<'tcx>,
    signature: PolyFnSig<'tcx>,
    extra_args: &'tcx ty::List<Ty<'tcx>>,
) -> Result<FunctionAbi, String> {
    let abi = tcx
        .fn_abi_of_fn_ptr(
            TypingEnv::fully_monomorphized().as_query_input((signature, extra_args)),
        )
        .map_err(|error| format!("no ABI for function pointer `{signature}`: {error:?}"))?;
    record_abi(tcx, abi, true)
}

pub fn definition_args<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    body: &mir::Body<'tcx>,
) -> Result<DefinitionArgs<'tcx>, String> {
    let mut parts = Vec::new();
    for local in body.args_iter() {
        let ty = instance.instantiate_mir_and_normalize_erasing_regions(
            tcx,
            TypingEnv::fully_monomorphized(),
            ty::EarlyBinder::bind(body.local_decls[local].ty),
        );
        if Some(local) == body.spread_arg {
            let ty::Tuple(fields) = ty.kind() else {
                return Err(format!(
                    "spread argument {local:?} of `{instance}` is not a tuple: `{ty}`"
                ));
            };
            parts.extend(fields.iter().enumerate().map(|(field, ty)| ArgumentPart {
                local: Some(local),
                field: Some(field),
                ty,
            }));
        } else {
            parts.push(ArgumentPart {
                local: Some(local),
                field: None,
                ty,
            });
        }
    }
    if instance.def.requires_caller_location(tcx) {
        parts.push(ArgumentPart {
            local: None,
            field: None,
            ty: tcx.caller_location_ty(),
        });
    }
    let abi = instance_abi(tcx, instance)?;
    if parts.len() != abi.args.len() {
        return Err(format!(
            "argument normalization for `{instance}` produced {} arguments but rustc's ABI has {}",
            parts.len(),
            abi.args.len()
        ));
    }
    Ok(DefinitionArgs {
        parts,
        spread_local: body.spread_arg,
    })
}

/// The *last* source argument must be unpacked exactly once for RustCall.
/// This intentionally does not infer spreading from a tuple type alone: normal
/// Rust functions may also take tuples without spreading their ABI argument.
pub fn call_tuple_fields<'tcx>(
    tcx: TyCtxt<'tcx>,
    function_ty: Ty<'tcx>,
) -> Result<Option<Vec<Ty<'tcx>>>, String> {
    if !function_ty.is_fn() {
        return Err(format!("call target has non-function type `{function_ty}`"));
    }
    let signature = function_ty.fn_sig(tcx);
    if signature.abi() != ExternAbi::RustCall {
        return Ok(None);
    }
    let signature = signature.skip_binder();
    let Some(tuple) = signature.inputs().last() else {
        return Err("rust-call signature has no tuple argument".to_owned());
    };
    let ty::Tuple(fields) = tuple.kind() else {
        return Err(format!("last rust-call argument is not a tuple: `{tuple}`"));
    };
    Ok(Some(fields.iter().collect()))
}

fn record_abi<'tcx>(
    tcx: TyCtxt<'tcx>,
    abi: &callconv::FnAbi<'tcx, Ty<'tcx>>,
    allow_c_variadic: bool,
) -> Result<FunctionAbi, String> {
    if abi.c_variadic && !allow_c_variadic {
        return Err("C-variadic function definitions are not implemented".to_owned());
    }
    let legacy = crate::config::get().legacy_scalar_abi;
    if abi.c_variadic {
        for argument in abi.args.iter().chain(std::iter::once(&abi.ret)) {
            if uses_float_or_vector_repr(&argument.layout.backend_repr) {
                return Err(
                    "floating-point or vector arguments in C-variadic calls are not implemented"
                        .to_owned(),
                );
            }
        }
    }
    let args = abi
        .args
        .iter()
        .map(|arg| pass_mode(tcx, arg, legacy))
        .collect::<Result<Vec<_>, _>>()?;
    let ret = pass_mode(tcx, &abi.ret, legacy)?;
    if abi.c_variadic
        && args
            .iter()
            .chain(std::iter::once(&ret))
            .any(|mode| matches!(mode, PassMode::Vector { .. }))
    {
        return Err(
            "floating-point or vector arguments in C-variadic calls are not implemented".to_owned(),
        );
    }
    Ok(FunctionAbi {
        args,
        ret,
        c_variadic: abi.c_variadic,
    })
}

fn uses_float_or_vector_repr(repr: &rustc_abi::BackendRepr) -> bool {
    match repr {
        rustc_abi::BackendRepr::Scalar(scalar) => {
            matches!(scalar.primitive(), rustc_abi::Primitive::Float(_))
        }
        rustc_abi::BackendRepr::ScalarPair(a, b) => {
            matches!(a.primitive(), rustc_abi::Primitive::Float(_))
                || matches!(b.primitive(), rustc_abi::Primitive::Float(_))
        }
        rustc_abi::BackendRepr::SimdVector { .. }
        | rustc_abi::BackendRepr::ScalableVector { .. } => true,
        rustc_abi::BackendRepr::Memory { .. } => false,
    }
}

fn pass_mode<'tcx>(
    tcx: TyCtxt<'tcx>,
    argument: &callconv::ArgAbi<'tcx, Ty<'tcx>>,
    legacy: bool,
) -> Result<PassMode, String> {
    Ok(match &argument.mode {
        callconv::PassMode::Ignore => PassMode::Ignore,
        callconv::PassMode::Direct(_)
            if matches!(
                argument.layout.backend_repr,
                rustc_abi::BackendRepr::SimdVector { .. }
            ) =>
        {
            vector::direct(argument.layout.size.bytes())?
        }
        callconv::PassMode::Direct(attributes) if !legacy => match argument.layout.backend_repr {
            rustc_abi::BackendRepr::Scalar(scalar) => {
                let scalar = scalar_abi(tcx, scalar, attributes)?;
                if scalar.bits < 64 || scalar.is_float {
                    PassMode::DirectScalar(scalar)
                } else {
                    PassMode::Direct
                }
            }
            _ if attributes.arg_ext == callconv::ArgExtension::None
                && !attributes.contains(callconv::ArgAttribute::InReg) =>
            {
                PassMode::Direct
            }
            _ => return Err("non-scalar direct ABI attributes are not implemented".to_owned()),
        },
        callconv::PassMode::Pair(first, second) if !legacy => {
            let rustc_abi::BackendRepr::ScalarPair(a, b) = argument.layout.backend_repr else {
                return Err("ScalarPair ABI without two scalar layouts".to_owned());
            };
            let scalars = [scalar_abi(tcx, a, first)?, scalar_abi(tcx, b, second)?];
            if scalars.iter().any(|scalar| scalar.bits < 64 || scalar.is_float) {
                PassMode::ScalarPair(scalars)
            } else {
                PassMode::Pair
            }
        }
        callconv::PassMode::Direct(_) => PassMode::Direct,
        callconv::PassMode::Pair(..) => PassMode::Pair,
        callconv::PassMode::Cast { pad_i32, cast } => {
            if let Some(mode) = vector::cast(argument.layout.size.bytes(), *pad_i32, cast)? {
                mode
            } else {
                PassMode::Cast(cast::record_cast(
                    tcx,
                    argument.layout.size.bytes(),
                    *pad_i32,
                    cast,
                )?)
            }
        }
        callconv::PassMode::Indirect {
            meta_attrs: Some(_),
            ..
        } => {
            return Err(format!(
                "unsized indirect ABI argument `{}`",
                argument.layout.ty
            ));
        }
        callconv::PassMode::Indirect {
            on_stack: false, ..
        } => PassMode::Indirect,
        callconv::PassMode::Indirect { on_stack: true, .. } => PassMode::IndirectOnStack,
    })
}

fn scalar_abi(
    tcx: TyCtxt<'_>,
    scalar: rustc_abi::Scalar,
    attributes: &callconv::ArgAttributes,
) -> Result<ScalarAbi, String> {
    if attributes.contains(callconv::ArgAttribute::InReg) {
        return Err("scalar ABI with an `inreg` attribute is not implemented".to_owned());
    }
    let is_float = matches!(scalar.primitive(), rustc_abi::Primitive::Float(_));
    let bits = if scalar.is_bool() {
        1
    } else {
        scalar.size(&tcx).bits()
    };
    let bits = u8::try_from(bits).map_err(|_| "scalar ABI wider than 128 bits")?;
    let extension = match attributes.arg_ext {
        callconv::ArgExtension::None => CastExtension::None,
        callconv::ArgExtension::Zext => CastExtension::Zero,
        callconv::ArgExtension::Sext => CastExtension::Sign,
    };
    let scalar = ScalarAbi {
        bits,
        extension,
        is_float,
    };
    if !scalar.is_supported() {
        return Err(format!("unsupported scalar ABI {scalar:?}"));
    }
    Ok(scalar)
}

#[cfg(test)]
mod tests {
    use super::uses_float_or_vector_repr;
    use rustc_abi::{BackendRepr, Float, Integer, Primitive, Scalar, WrappingRange};

    fn scalar(primitive: Primitive) -> Scalar {
        Scalar::Initialized {
            value: primitive,
            valid_range: WrappingRange::full(match primitive {
                Primitive::Int(int, _) => int.size(),
                Primitive::Float(float) => float.size(),
                Primitive::Pointer(_) => rustc_abi::Size::from_bytes(8),
            }),
        }
    }

    #[test]
    fn variadic_float_and_vector_repr_filter_accepts_only_integer_and_pointer_scalars() {
        let i64_s = scalar(Primitive::Int(Integer::I64, true));
        let ptr_s = scalar(Primitive::Pointer(rustc_abi::AddressSpace::ZERO));
        let f64_s = scalar(Primitive::Float(Float::F64));
        let f32_s = scalar(Primitive::Float(Float::F32));

        assert!(!uses_float_or_vector_repr(&BackendRepr::Scalar(i64_s)));
        assert!(!uses_float_or_vector_repr(&BackendRepr::Scalar(ptr_s)));
        assert!(!uses_float_or_vector_repr(&BackendRepr::ScalarPair(
            i64_s, ptr_s
        )));
        assert!(!uses_float_or_vector_repr(&BackendRepr::Memory {
            sized: true
        }));

        assert!(uses_float_or_vector_repr(&BackendRepr::Scalar(f64_s)));
        assert!(uses_float_or_vector_repr(&BackendRepr::Scalar(f32_s)));
        assert!(uses_float_or_vector_repr(&BackendRepr::ScalarPair(
            i64_s, f64_s
        )));
        assert!(uses_float_or_vector_repr(&BackendRepr::SimdVector {
            element: i64_s,
            count: 2,
        }));
    }
}
