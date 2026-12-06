//! Floating-point (`f32`/`f64`) lowering to Cranelift SSE2 IR and libm/compiler-builtins.

use cranelift_codegen::ir::condcodes::{CondCode, FloatCC};
use cranelift_codegen::ir::{self, AbiParam, BlockArg, InstBuilder, Type, Value, types};
use cranelift_codegen::isa::CallConv;
use kfrc_son::{FloatIntrinsicOp, FloatPredicate, NodeId, Opcode};

use super::{Exporter, LowerError, Scalar};

pub(super) fn float_type(bits: u8) -> Option<Type> {
    match bits {
        32 => Some(types::F32),
        64 => Some(types::F64),
        _ => None,
    }
}

fn float_cc(predicate: FloatPredicate) -> FloatCC {
    match predicate {
        FloatPredicate::Equal => FloatCC::Equal,
        FloatPredicate::NotEqual => FloatCC::NotEqual,
        FloatPredicate::Less => FloatCC::LessThan,
        FloatPredicate::LessEqual => FloatCC::LessThanOrEqual,
        FloatPredicate::Greater => FloatCC::GreaterThan,
        FloatPredicate::GreaterEqual => FloatCC::GreaterThanOrEqual,
    }
}

impl Exporter<'_, '_> {
    pub(super) fn float_constant(&mut self, ty: Type, bits: u128) -> Value {
        if ty == types::F32 {
            self.builder.ins().f32const(f32::from_bits(bits as u32))
        } else {
            self.builder.ins().f64const(f64::from_bits(bits as u64))
        }
    }

    fn call_float_libcall(
        &mut self,
        symbol: &str,
        params: &[Type],
        ret: Type,
        args: &[Value],
    ) -> Value {
        let mut sig = ir::Signature::new(CallConv::SystemV);
        for &param in params {
            sig.params.push(AbiParam::new(param));
        }
        sig.returns.push(AbiParam::new(ret));
        let sig_ref = self.signature_reference(sig);
        let func_ref = self.function_reference(symbol, sig_ref);
        let call = self.builder.ins().call(func_ref, args);
        self.builder.inst_results(call)[0]
    }

    pub(super) fn emit_float_binary(&mut self, node: NodeId) -> Result<Value, LowerError> {
        let graph = self.graph;
        let op = graph.op(node);
        let scalar = self.scalar_of_node(node)?;
        let ty = scalar
            .ty()
            .ok_or_else(|| LowerError::Malformed("float op lacks float type".into()))?;
        let lhs = self.value(graph.input(node, 0))?;
        let rhs = self.value(graph.input(node, 1))?;
        Ok(match op {
            Opcode::FloatAdd => self.builder.ins().fadd(lhs, rhs),
            Opcode::FloatSub => self.builder.ins().fsub(lhs, rhs),
            Opcode::FloatMul => self.builder.ins().fmul(lhs, rhs),
            Opcode::FloatDiv => self.builder.ins().fdiv(lhs, rhs),
            Opcode::FloatRem => {
                let sym = if ty == types::F32 { "fmodf" } else { "fmod" };
                self.call_float_libcall(sym, &[ty, ty], ty, &[lhs, rhs])
            }
            _ => unreachable!("not a float binary op"),
        })
    }

    pub(super) fn emit_float_compare(
        &mut self,
        node: NodeId,
        complement: bool,
    ) -> Result<Value, LowerError> {
        let graph = self.graph;
        let lhs = self.value(graph.input(node, 0))?;
        let rhs = self.value(graph.input(node, 1))?;
        let mut cc = float_cc(FloatPredicate::from_payload(graph.payload(node)));
        if complement {
            cc = cc.complement();
        }
        Ok(self.builder.ins().fcmp(cc, lhs, rhs))
    }

    pub(super) fn emit_float_cast(&mut self, node: NodeId) -> Result<Value, LowerError> {
        let graph = self.graph;
        let src_node = graph.input(node, 0);
        let src_scalar = self.scalar_of_node(src_node)?;
        let dst_scalar = self.scalar_of_node(node)?;
        let src_ty = src_scalar
            .ty()
            .ok_or_else(|| LowerError::Malformed("FloatCast source has no type".into()))?;
        let dst_ty = dst_scalar
            .ty()
            .ok_or_else(|| LowerError::Malformed("FloatCast destination has no type".into()))?;
        let src_val = self.value(src_node)?;

        match (src_scalar.float, dst_scalar.float) {
            // Float -> Float
            (true, true) => Ok(if src_ty == dst_ty {
                src_val
            } else if dst_ty.bits() > src_ty.bits() {
                self.builder.ins().fpromote(dst_ty, src_val)
            } else {
                self.builder.ins().fdemote(dst_ty, src_val)
            }),
            // Int -> Float
            (false, true) => {
                if src_scalar.bits == 128 {
                    let sym = match (src_scalar.signed, dst_ty == types::F32) {
                        (true, true) => "__floattisf",
                        (true, false) => "__floattidf",
                        (false, true) => "__floatuntisf",
                        (false, false) => "__floatuntidf",
                    };
                    return Ok(self.call_float_libcall(sym, &[types::I128], dst_ty, &[src_val]));
                }
                // Cranelift x64 fcvt_from_sint/uint accepts I8/I16/I32/I64 directly,
                // coerce ensures exact source width (e.g. bool -> I8).
                let int_val = self.coerce(src_val, src_scalar, src_scalar.bits);
                Ok(if src_scalar.signed {
                    self.builder.ins().fcvt_from_sint(dst_ty, int_val)
                } else {
                    self.builder.ins().fcvt_from_uint(dst_ty, int_val)
                })
            }
            // Float -> Int (Rust saturating semantics)
            (true, false) => self.emit_float_to_int_sat(src_val, src_ty, dst_scalar),
            (false, false) => Err(LowerError::Malformed(
                "FloatCast between two integers".into(),
            )),
        }
    }

    fn emit_float_to_int_sat(
        &mut self,
        src_val: Value,
        src_ty: Type,
        dst_scalar: Scalar,
    ) -> Result<Value, LowerError> {
        if dst_scalar.bits == 128 {
            return Ok(self.emit_float_to_int128_sat(src_val, src_ty, dst_scalar.signed));
        }
        let wide_ty = if dst_scalar.bits <= 32 {
            types::I32
        } else {
            types::I64
        };
        let mut wide = if dst_scalar.signed {
            self.builder.ins().fcvt_to_sint_sat(wide_ty, src_val)
        } else {
            self.builder.ins().fcvt_to_uint_sat(wide_ty, src_val)
        };
        if dst_scalar.bits < 32 {
            if dst_scalar.signed {
                let min_v = -(1i64 << (dst_scalar.bits - 1));
                let max_v = (1i64 << (dst_scalar.bits - 1)) - 1;
                let min_c = self.builder.ins().iconst(types::I32, min_v);
                let max_c = self.builder.ins().iconst(types::I32, max_v);
                wide = self.builder.ins().smax(wide, min_c);
                wide = self.builder.ins().smin(wide, max_c);
            } else {
                let max_v = (1i64 << dst_scalar.bits) - 1;
                let max_c = self.builder.ins().iconst(types::I32, max_v);
                wide = self.builder.ins().umin(wide, max_c);
            }
            let dst_ty = dst_scalar.ty().expect("narrow integer type");
            wide = self.builder.ins().ireduce(dst_ty, wide);
        }
        Ok(wide)
    }

    fn emit_float_to_int128_sat(&mut self, src_val: Value, src_ty: Type, signed: bool) -> Value {
        let call_block = self.builder.create_block();
        let sat_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        let result = self.builder.append_block_param(merge_block, types::I128);

        let fconst = |b: &mut cranelift_frontend::FunctionBuilder<'_>, v: f64| -> Value {
            if src_ty == types::F32 {
                b.ins().f32const(v as f32)
            } else {
                b.ins().f64const(v)
            }
        };

        if signed {
            // -2^127 and +2^127 are exactly representable in both f32 and f64.
            let min_f = fconst(&mut self.builder, -170141183460469231731687303715884105728.0_f64);
            let max_f = fconst(&mut self.builder, 170141183460469231731687303715884105728.0_f64);
            let gt_min = self.builder.ins().fcmp(FloatCC::GreaterThan, src_val, min_f);
            let lt_max = self.builder.ins().fcmp(FloatCC::LessThan, src_val, max_f);
            let in_range = self.builder.ins().band(gt_min, lt_max);
            self.builder
                .ins()
                .brif(in_range, call_block, &[], sat_block, &[]);

            self.builder.switch_to_block(call_block);
            let sym = if src_ty == types::F32 {
                "__fixsfti"
            } else {
                "__fixdfti"
            };
            let converted = self.call_float_libcall(sym, &[src_ty], types::I128, &[src_val]);
            self.builder
                .ins()
                .jump(merge_block, &[BlockArg::Value(converted)]);

            self.builder.switch_to_block(sat_block);
            let ge_max = self
                .builder
                .ins()
                .fcmp(FloatCC::GreaterThanOrEqual, src_val, max_f);
            let le_min = self
                .builder
                .ins()
                .fcmp(FloatCC::LessThanOrEqual, src_val, min_f);
            let zero = self.integer_constant_u128(types::I128, 0);
            let min_i128 = self.integer_constant_u128(types::I128, i128::MIN as u128);
            let max_i128 = self.integer_constant_u128(types::I128, i128::MAX as u128);
            let min_or_zero = self.builder.ins().select(le_min, min_i128, zero);
            let sat = self.builder.ins().select(ge_max, max_i128, min_or_zero);
            self.builder
                .ins()
                .jump(merge_block, &[BlockArg::Value(sat)]);
        } else {
            // 0.0 and +2^128 are exactly representable in both f32 and f64.
            let zero_f = fconst(&mut self.builder, 0.0);
            let max_f = fconst(&mut self.builder, 340282366920938463463374607431768211456.0_f64);
            let ge_zero = self
                .builder
                .ins()
                .fcmp(FloatCC::GreaterThanOrEqual, src_val, zero_f);
            let lt_max = self.builder.ins().fcmp(FloatCC::LessThan, src_val, max_f);
            let in_range = self.builder.ins().band(ge_zero, lt_max);
            self.builder
                .ins()
                .brif(in_range, call_block, &[], sat_block, &[]);

            self.builder.switch_to_block(call_block);
            let sym = if src_ty == types::F32 {
                "__fixunssfti"
            } else {
                "__fixunsdfti"
            };
            let converted = self.call_float_libcall(sym, &[src_ty], types::I128, &[src_val]);
            self.builder
                .ins()
                .jump(merge_block, &[BlockArg::Value(converted)]);

            self.builder.switch_to_block(sat_block);
            let ge_max = self
                .builder
                .ins()
                .fcmp(FloatCC::GreaterThanOrEqual, src_val, max_f);
            let zero = self.integer_constant_u128(types::I128, 0);
            let max_u128 = self.integer_constant_u128(types::I128, u128::MAX);
            let sat = self.builder.ins().select(ge_max, max_u128, zero);
            self.builder
                .ins()
                .jump(merge_block, &[BlockArg::Value(sat)]);
        }

        self.builder.switch_to_block(merge_block);
        result
    }

    pub(super) fn emit_float_intrinsic(&mut self, node: NodeId) -> Result<Value, LowerError> {
        let graph = self.graph;
        let op = FloatIntrinsicOp::from_payload(graph.payload(node))
            .ok_or_else(|| LowerError::Malformed("invalid FloatIntrinsic payload".into()))?;
        if op == FloatIntrinsicOp::FloatToIntUnchecked {
            return self.emit_float_cast(node);
        }
        let scalar = self.scalar_of_node(node)?;
        let ty = scalar
            .ty()
            .ok_or_else(|| LowerError::Malformed("FloatIntrinsic lacks float type".into()))?;
        let is_f32 = ty == types::F32;
        Ok(match op {
            FloatIntrinsicOp::Abs => {
                let x = self.value(graph.input(node, 0))?;
                self.builder.ins().fabs(x)
            }
            FloatIntrinsicOp::Sqrt => {
                let x = self.value(graph.input(node, 0))?;
                self.builder.ins().sqrt(x)
            }
            FloatIntrinsicOp::Floor => {
                let x = self.value(graph.input(node, 0))?;
                self.call_float_libcall(if is_f32 { "floorf" } else { "floor" }, &[ty], ty, &[x])
            }
            FloatIntrinsicOp::Ceil => {
                let x = self.value(graph.input(node, 0))?;
                self.call_float_libcall(if is_f32 { "ceilf" } else { "ceil" }, &[ty], ty, &[x])
            }
            FloatIntrinsicOp::Trunc => {
                let x = self.value(graph.input(node, 0))?;
                self.call_float_libcall(if is_f32 { "truncf" } else { "trunc" }, &[ty], ty, &[x])
            }
            FloatIntrinsicOp::Round => {
                let x = self.value(graph.input(node, 0))?;
                self.call_float_libcall(if is_f32 { "roundf" } else { "round" }, &[ty], ty, &[x])
            }
            FloatIntrinsicOp::RoundTiesEven => {
                let x = self.value(graph.input(node, 0))?;
                self.call_float_libcall(if is_f32 { "rintf" } else { "rint" }, &[ty], ty, &[x])
            }
            FloatIntrinsicOp::CopySign => {
                let a = self.value(graph.input(node, 0))?;
                let b = self.value(graph.input(node, 1))?;
                self.builder.ins().fcopysign(a, b)
            }
            FloatIntrinsicOp::Minimum => {
                let a = self.value(graph.input(node, 0))?;
                let b = self.value(graph.input(node, 1))?;
                self.builder.ins().fmin(a, b)
            }
            FloatIntrinsicOp::Maximum => {
                let a = self.value(graph.input(node, 0))?;
                let b = self.value(graph.input(node, 1))?;
                self.builder.ins().fmax(a, b)
            }
            FloatIntrinsicOp::MinNum => {
                let a = self.value(graph.input(node, 0))?;
                let b = self.value(graph.input(node, 1))?;
                let a_nan = self.builder.ins().fcmp(FloatCC::Unordered, a, a);
                let b_nan = self.builder.ins().fcmp(FloatCC::Unordered, b, b);
                let min_ab = self.builder.ins().fmin(a, b);
                let r1 = self.builder.ins().select(a_nan, b, min_ab);
                self.builder.ins().select(b_nan, a, r1)
            }
            FloatIntrinsicOp::MaxNum => {
                let a = self.value(graph.input(node, 0))?;
                let b = self.value(graph.input(node, 1))?;
                let a_nan = self.builder.ins().fcmp(FloatCC::Unordered, a, a);
                let b_nan = self.builder.ins().fcmp(FloatCC::Unordered, b, b);
                let max_ab = self.builder.ins().fmax(a, b);
                let r1 = self.builder.ins().select(a_nan, b, max_ab);
                self.builder.ins().select(b_nan, a, r1)
            }
            FloatIntrinsicOp::Fma => {
                let a = self.value(graph.input(node, 0))?;
                let b = self.value(graph.input(node, 1))?;
                let c = self.value(graph.input(node, 2))?;
                self.call_float_libcall(
                    if is_f32 { "fmaf" } else { "fma" },
                    &[ty, ty, ty],
                    ty,
                    &[a, b, c],
                )
            }
            FloatIntrinsicOp::FloatToIntUnchecked => unreachable!(),
        })
    }
}
