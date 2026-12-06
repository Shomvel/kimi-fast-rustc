//! Native 128-bit integer SIMD lowering (`Opcode::Simd128`) to Cranelift SSE2/XMM ops.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    ConstantData, Endianness, InstBuilder, MemFlagsData, Type, Value, types,
};
use kfrc_body::Simd128Op;
use kfrc_son::{NodeId, Opcode};

use super::{Exporter, LowerError};

pub(super) fn simd_bitcast_flags() -> MemFlagsData {
    MemFlagsData::new().with_endianness(Endianness::Little)
}

impl Exporter<'_, '_> {
    pub(super) fn xmm_zero(&mut self) -> Value {
        let zero = self.builder.ins().iconst(types::I8, 0);
        self.builder.ins().splat(types::I8X16, zero)
    }

    pub(super) fn xmm_const(&mut self, bits: u128) -> Value {
        if bits == 0 {
            return self.xmm_zero();
        }
        let handle = self
            .builder
            .func
            .dfg
            .constants
            .insert(ConstantData::from(bits.to_le_bytes().as_slice()));
        self.builder.ins().vconst(types::I8X16, handle)
    }

    /// Returns an XMM `Value` of vector type `vec_ty` for `node`, reusing any
    /// already-cached XMM representation to avoid GPR<->XMM round-trips.
    pub(super) fn as_xmm(&mut self, node: NodeId, vec_ty: Type) -> Result<Value, LowerError> {
        let resolved = self.graph.resolve(node);
        let base = if let Some(&cached) = self.xmm_values.get(&resolved) {
            cached
        } else {
            match self.graph.op(resolved) {
                Opcode::Const => self.xmm_const(self.graph.constant_value(resolved)),
                Opcode::Undefined => self.xmm_zero(),
                Opcode::Simd128 => {
                    let op = Simd128Op::from_payload(self.graph.payload(resolved))
                        .ok_or_else(|| LowerError::Malformed("invalid Simd128 payload".into()))?;
                    if op.is_bitmask() {
                        let val = self.value(resolved)?;
                        self.builder
                            .ins()
                            .bitcast(types::I8X16, simd_bitcast_flags(), val)
                    } else {
                        self.emit_simd128_vec(resolved)?
                    }
                }
                _ => {
                    let val = self.value(resolved)?;
                    if let Some(&cached) = self.xmm_values.get(&resolved) {
                        cached
                    } else {
                        // Do not cache foreign-block bitcasts in `xmm_values` so we
                        // never violate SSA dominance across sibling blocks.
                        self.builder
                            .ins()
                            .bitcast(types::I8X16, simd_bitcast_flags(), val)
                    }
                }
            }
        };
        let base_ty = self.builder.func.dfg.value_type(base);
        if base_ty == vec_ty {
            Ok(base)
        } else {
            Ok(self
                .builder
                .ins()
                .bitcast(vec_ty, simd_bitcast_flags(), base))
        }
    }

    pub(super) fn cache_xmm(&mut self, node: NodeId, vec: Value) {
        let ty = self.builder.func.dfg.value_type(vec);
        let canonical = if ty == types::I8X16 {
            vec
        } else {
            self.builder
                .ins()
                .bitcast(types::I8X16, simd_bitcast_flags(), vec)
        };
        self.xmm_values.insert(node, canonical);
    }

    /// Emits a `PreserveAll` helper call `(xmm0, xmm1) -> xmm0` with zero clobbers.
    fn emit_preserve_all_xmm_helper(&mut self, symbol: &str, a: Value, b: Value) -> Value {
        let mut sig = cranelift_codegen::ir::Signature::new(
            cranelift_codegen::isa::CallConv::PreserveAll,
        );
        sig.params
            .push(cranelift_codegen::ir::AbiParam::new(types::I8X16));
        sig.params
            .push(cranelift_codegen::ir::AbiParam::new(types::I8X16));
        sig.returns
            .push(cranelift_codegen::ir::AbiParam::new(types::I8X16));
        let sig_ref = self.signature_reference(sig);
        let func_ref = self.function_reference(symbol, sig_ref);
        let call = self.builder.ins().call(func_ref, &[a, b]);
        self.builder.inst_results(call)[0]
    }

    /// Emits a non-bitmask `Opcode::Simd128` node directly as an `I8X16` value,
    /// caching it in `self.xmm_values` without eagerly bitcasting to `I128`.
    pub(super) fn emit_simd128_vec(&mut self, node: NodeId) -> Result<Value, LowerError> {
        if let Some(&cached) = self.xmm_values.get(&node) {
            return Ok(cached);
        }
        let op = Simd128Op::from_payload(self.graph.payload(node))
            .ok_or_else(|| LowerError::Malformed("invalid Simd128 payload".into()))?;
        let in0 = self.graph.input(node, 0);
        if let Some(bits) = op.splat_bits() {
            let scalar = self.value(in0)?;
            let vec_ty = match bits {
                8 => types::I8X16,
                16 => types::I16X8,
                32 => types::I32X4,
                64 => types::I64X2,
                _ => unreachable!(),
            };
            let vec = self.builder.ins().splat(vec_ty, scalar);
            self.cache_xmm(node, vec);
            return Ok(self.xmm_values[&node]);
        }
        let in1 = self.graph.input(node, 1);
        let vec = match op {
            Simd128Op::BitAnd => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().band(a, b)
            }
            Simd128Op::BitOr => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().bor(a, b)
            }
            Simd128Op::BitXor => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().bxor(a, b)
            }
            Simd128Op::Add8 | Simd128Op::Add16 | Simd128Op::Add32 | Simd128Op::Add64 => {
                let ty = match op {
                    Simd128Op::Add8 => types::I8X16,
                    Simd128Op::Add16 => types::I16X8,
                    Simd128Op::Add32 => types::I32X4,
                    Simd128Op::Add64 => types::I64X2,
                    _ => unreachable!(),
                };
                let a = self.as_xmm(in0, ty)?;
                let b = self.as_xmm(in1, ty)?;
                self.builder.ins().iadd(a, b)
            }
            Simd128Op::Sub8 | Simd128Op::Sub16 | Simd128Op::Sub32 | Simd128Op::Sub64 => {
                let ty = match op {
                    Simd128Op::Sub8 => types::I8X16,
                    Simd128Op::Sub16 => types::I16X8,
                    Simd128Op::Sub32 => types::I32X4,
                    Simd128Op::Sub64 => types::I64X2,
                    _ => unreachable!(),
                };
                let a = self.as_xmm(in0, ty)?;
                let b = self.as_xmm(in1, ty)?;
                self.builder.ins().isub(a, b)
            }
            Simd128Op::CmpEq8
            | Simd128Op::CmpEq16
            | Simd128Op::CmpEq32
            | Simd128Op::CmpEq64
            | Simd128Op::CmpGtS8
            | Simd128Op::CmpGtS16
            | Simd128Op::CmpGtS32
            | Simd128Op::CmpLtS8
            | Simd128Op::CmpLtS16
            | Simd128Op::CmpLtS32
            | Simd128Op::CmpGtU8
            | Simd128Op::CmpGtU16
            | Simd128Op::CmpGtU32
            | Simd128Op::CmpLtU8
            | Simd128Op::CmpLtU16
            | Simd128Op::CmpLtU32 => {
                let (ty, cc) = match op {
                    Simd128Op::CmpEq8 => (types::I8X16, IntCC::Equal),
                    Simd128Op::CmpEq16 => (types::I16X8, IntCC::Equal),
                    Simd128Op::CmpEq32 => (types::I32X4, IntCC::Equal),
                    Simd128Op::CmpEq64 => (types::I64X2, IntCC::Equal),
                    Simd128Op::CmpGtS8 => (types::I8X16, IntCC::SignedGreaterThan),
                    Simd128Op::CmpGtS16 => (types::I16X8, IntCC::SignedGreaterThan),
                    Simd128Op::CmpGtS32 => (types::I32X4, IntCC::SignedGreaterThan),
                    Simd128Op::CmpLtS8 => (types::I8X16, IntCC::SignedLessThan),
                    Simd128Op::CmpLtS16 => (types::I16X8, IntCC::SignedLessThan),
                    Simd128Op::CmpLtS32 => (types::I32X4, IntCC::SignedLessThan),
                    Simd128Op::CmpGtU8 => (types::I8X16, IntCC::UnsignedGreaterThan),
                    Simd128Op::CmpGtU16 => (types::I16X8, IntCC::UnsignedGreaterThan),
                    Simd128Op::CmpGtU32 => (types::I32X4, IntCC::UnsignedGreaterThan),
                    Simd128Op::CmpLtU8 => (types::I8X16, IntCC::UnsignedLessThan),
                    Simd128Op::CmpLtU16 => (types::I16X8, IntCC::UnsignedLessThan),
                    Simd128Op::CmpLtU32 => (types::I32X4, IntCC::UnsignedLessThan),
                    _ => unreachable!(),
                };
                let a = self.as_xmm(in0, ty)?;
                let b = self.as_xmm(in1, ty)?;
                self.builder.ins().icmp(cc, a, b)
            }
            Simd128Op::MinU8 => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().umin(a, b)
            }
            Simd128Op::MaxU8 => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().umax(a, b)
            }
            Simd128Op::MinS8 => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().smin(a, b)
            }
            Simd128Op::MaxS8 => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                self.builder.ins().smax(a, b)
            }
            Simd128Op::Pshufb
            | Simd128Op::Pclmul00
            | Simd128Op::Pclmul01
            | Simd128Op::Pclmul10
            | Simd128Op::Pclmul11
            | Simd128Op::PsadBw
            | Simd128Op::PmaddUbSw
            | Simd128Op::PmaddWd => {
                let a = self.as_xmm(in0, types::I8X16)?;
                let b = self.as_xmm(in1, types::I8X16)?;
                let sym = op.helper_symbol().expect("SIMD helper op has symbol");
                self.emit_preserve_all_xmm_helper(sym, a, b)
            }
            Simd128Op::Shl32 => {
                let a = self.as_xmm(in0, types::I32X4)?;
                let c_resolved = self.graph.resolve(in1);
                if self.graph.op(c_resolved) == Opcode::Const {
                    let count = self.graph.constant_value(c_resolved) as u32;
                    if count >= 32 {
                        self.xmm_zero()
                    } else if count == 0 {
                        a
                    } else {
                        let k = self.builder.ins().iconst(types::I32, count as i64);
                        self.builder.ins().ishl(a, k)
                    }
                } else {
                    let count = self.operand(in1, 32)?;
                    let shifted = self.builder.ins().ishl(a, count);
                    let limit = self.builder.ins().iconst(types::I32, 32);
                    let ok = self.builder.ins().icmp(IntCC::UnsignedLessThan, count, limit);
                    let zero = self.builder.ins().iconst(types::I32, 0);
                    let ones = self.builder.ins().iconst(types::I32, -1);
                    let lane_mask = self.builder.ins().select(ok, ones, zero);
                    let vec_mask = self.builder.ins().splat(types::I32X4, lane_mask);
                    self.builder.ins().band(shifted, vec_mask)
                }
            }
            Simd128Op::Bitmask8
            | Simd128Op::Bitmask16
            | Simd128Op::Bitmask32
            | Simd128Op::Bitmask64
            | Simd128Op::Splat8
            | Simd128Op::Splat16
            | Simd128Op::Splat32
            | Simd128Op::Splat64 => unreachable!(),
        };
        self.cache_xmm(node, vec);
        Ok(self.xmm_values[&node])
    }

    pub(super) fn emit_simd128(&mut self, node: NodeId) -> Result<Value, LowerError> {
        let op = Simd128Op::from_payload(self.graph.payload(node))
            .ok_or_else(|| LowerError::Malformed("invalid Simd128 payload".into()))?;
        if op.is_bitmask() {
            let in0 = self.graph.input(node, 0);
            let vec_ty = match op {
                Simd128Op::Bitmask8 => types::I8X16,
                Simd128Op::Bitmask16 => types::I16X8,
                Simd128Op::Bitmask32 => types::I32X4,
                Simd128Op::Bitmask64 => types::I64X2,
                _ => unreachable!(),
            };
            let v = self.as_xmm(in0, vec_ty)?;
            return Ok(self.builder.ins().vhigh_bits(types::I32, v));
        }
        let vec = self.emit_simd128_vec(node)?;
        Ok(self
            .builder
            .ins()
            .bitcast(types::I128, simd_bitcast_flags(), vec))
    }
}
