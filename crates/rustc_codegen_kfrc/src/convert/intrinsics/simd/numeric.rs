//! Lane-wise integer arithmetic, bit operations and comparison masks.

use super::*;
use kfrc_body::Simd128Op as V;

/// Largest native width for this operation. Unsigned word and dword
/// comparisons need a sign-bit adjustment only implemented for XMM.
fn native_binary(name: &str, bits: u64, signed: bool) -> Option<(V, bool, usize)> {
    use V::*;
    let lane = match bits {
        8 => 0,
        16 => 1,
        32 => 2,
        64 => 3,
        _ => return None,
    };
    let op = match name {
        "simd_and" => BitAnd,
        "simd_or" => BitOr,
        "simd_xor" => BitXor,
        "simd_add" => [Add8, Add16, Add32, Add64][lane],
        "simd_sub" => [Sub8, Sub16, Sub32, Sub64][lane],
        "simd_mul" if bits == 16 && !kfrc_cfg::PassEnv::get().is_disabled("simd_mullo16") => {
            MulLo16
        }
        "simd_saturating_sub" if !kfrc_cfg::PassEnv::get().is_disabled("simd_sat_sub") => {
            let ops = if signed {
                [SatSubS8, SatSubS16]
            } else {
                [SatSubU8, SatSubU16]
            };
            *ops.get(lane)?
        }
        "simd_eq" | "simd_ne" => [CmpEq8, CmpEq16, CmpEq32, CmpEq64][lane],
        "simd_gt" | "simd_le" | "simd_lt" | "simd_ge" => {
            let ops = match (signed, matches!(name, "simd_gt" | "simd_le")) {
                (true, true) => [CmpGtS8, CmpGtS16, CmpGtS32],
                (true, false) => [CmpLtS8, CmpLtS16, CmpLtS32],
                (false, true) => [CmpGtU8, CmpGtU16, CmpGtU32],
                (false, false) => [CmpLtU8, CmpLtU16, CmpLtU32],
            };
            *ops.get(lane)?
        }
        "simd_imin" if bits == 8 => {
            if signed {
                MinS8
            } else {
                MinU8
            }
        }
        "simd_imax" if bits == 8 => {
            if signed {
                MaxS8
            } else {
                MaxU8
            }
        }
        _ => return None,
    };
    let max_chunks = match op {
        BitAnd | BitOr | BitXor | Add32 | Add64 | Sub32 | Sub64 => 4,
        CmpGtU16 | CmpGtU32 | CmpLtU16 | CmpLtU32 => 1,
        _ => 2,
    };
    Some((
        op,
        matches!(name, "simd_ne" | "simd_le" | "simd_ge"),
        max_chunks,
    ))
}

impl<'tcx> Converter<'tcx> {
    pub(super) fn simd_binary(
        &mut self,
        name: &str,
        input: SimdType<'tcx>,
        result: SimdType<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if input.lanes != result.lanes {
            return Err("SIMD binary operation has different input/output lengths".to_owned());
        }
        let comparison = matches!(
            name,
            "simd_eq" | "simd_ne" | "simd_lt" | "simd_le" | "simd_gt" | "simd_ge"
        );
        let chunks = Self::simd_chunks_128_count(input);
        let native = chunks.and_then(|n| {
            let (op, invert, max) =
                native_binary(name, input.bits, matches!(input.element.kind(), ty::Int(_)))?;
            Some((n, op, invert, max))
        });
        if (!comparison && input.element != result.element)
            || (comparison
                && (input.bits != result.bits
                    || !matches!(result.element.kind(), ty::Int(_) | ty::Uint(_))))
        {
            let kind = match (native, name) {
                (None, "simd_imax" | "simd_imin") => "min/max",
                (None, "simd_saturating_add" | "simd_saturating_sub") => "saturating op",
                _ => "operation",
            };
            return Err(format!("SIMD {kind} has incompatible result lane type"));
        }
        if let Some((chunks, op, invert, max)) = native {
            let bits = (chunks * 128) as u16;
            if chunks > 1 && chunks <= max && self.cfg_supports_simd_wide(bits) {
                let wide = |op, a, b| Rvalue::SimdWide {
                    bits,
                    op,
                    args: vec![a, b],
                };
                let mut value = wide(op, args[0], args[1]);
                if invert {
                    // Comparing a vector with itself produces all ones.
                    let cmp = self.intrinsic_temp(result.ty, value);
                    let ones = self.intrinsic_temp(result.ty, wide(V::CmpEq8, cmp, cmp));
                    value = wide(V::BitXor, cmp, ones);
                }
                self.builder.assign(destination, value);
                return Ok(());
            }
            let ty = self.simd_vec128_ty_id();
            let lhs = self.simd_read_chunks_128(args[0], chunks);
            let rhs = self.simd_read_chunks_128(args[1], chunks);
            let ones = invert.then(|| {
                let ff = self.intrinsic_constant(self.tcx.types.u8, 0xff);
                self.intrinsic_temp_id(ty, Rvalue::Simd128(V::Splat8, vec![ff]))
            });
            let mut out = Vec::with_capacity(chunks);
            for (l, r) in lhs.into_iter().zip(rhs) {
                let mut v = self.intrinsic_temp_id(ty, Rvalue::Simd128(op, vec![l, r]));
                if let Some(mask) = ones {
                    v = self.intrinsic_temp_id(ty, Rvalue::Simd128(V::BitXor, vec![v, mask]));
                }
                out.push(v);
            }
            return self.simd_write_chunks_128(destination, result, &out);
        }

        // Read both inputs before any output lane is assigned.
        enum Scalar {
            Select(BinaryOp),
            Saturate(IntegerIntrinsic),
            Binary(BinaryOp),
        }
        let operation = match name {
            "simd_imax" => Scalar::Select(BinaryOp::Gt),
            "simd_imin" => Scalar::Select(BinaryOp::Lt),
            "simd_saturating_add" => Scalar::Saturate(IntegerIntrinsic::SaturatingAdd),
            "simd_saturating_sub" => Scalar::Saturate(IntegerIntrinsic::SaturatingSub),
            _ => Scalar::Binary(match name {
                "simd_and" => BinaryOp::BitAnd,
                "simd_or" => BinaryOp::BitOr,
                "simd_xor" => BinaryOp::BitXor,
                "simd_add" => BinaryOp::Add,
                "simd_sub" => BinaryOp::Sub,
                "simd_mul" => BinaryOp::Mul,
                "simd_shl" => BinaryOp::Shl,
                "simd_shr" => BinaryOp::Shr,
                "simd_eq" => BinaryOp::Eq,
                "simd_ne" => BinaryOp::Ne,
                "simd_lt" => BinaryOp::Lt,
                "simd_le" => BinaryOp::Le,
                "simd_gt" => BinaryOp::Gt,
                "simd_ge" => BinaryOp::Ge,
                _ => unreachable!(),
            }),
        };
        let left = self.simd_read_lanes(args[0], input);
        let right = self.simd_read_lanes(args[1], input);
        let mut values = Vec::with_capacity(left.len());
        let boolean = self.tcx.types.bool;
        for (l, r) in left.into_iter().zip(right) {
            let value = match operation {
                Scalar::Select(op) => {
                    let cond = self.intrinsic_temp(boolean, Rvalue::BinaryOp(op, l, r));
                    self.simd_choose(cond, result.element, l, r)
                }
                Scalar::Saturate(ref op) => self.intrinsic_temp(
                    result.element,
                    Rvalue::IntegerIntrinsic(op.clone(), vec![l, r]),
                ),
                Scalar::Binary(op) if comparison => {
                    let cond = self.intrinsic_temp(boolean, Rvalue::BinaryOp(op, l, r));
                    self.simd_bool_mask(cond, result.element)
                }
                Scalar::Binary(op) => {
                    self.intrinsic_temp(input.element, Rvalue::BinaryOp(op, l, r))
                }
            };
            values.push(value);
        }
        self.simd_write_lanes(destination, result, &values)
    }

    pub(super) fn simd_cast(
        &mut self,
        input: SimdType<'tcx>,
        result: SimdType<'tcx>,
        value: Operand,
        destination: Place,
    ) -> Result<(), String> {
        if input.lanes != result.lanes {
            return Err("SIMD cast has different input/output lengths".to_owned());
        }
        // Each F16C operation converts four lanes. Process the two halves
        // in lockstep for eight lanes so all reads precede the shared cast.
        let widening = matches!(
            (input.element.kind(), result.element.kind()),
            (ty::Float(ty::FloatTy::F16), ty::Float(ty::FloatTy::F32))
        );
        let narrowing = matches!(
            (input.element.kind(), result.element.kind()),
            (ty::Float(ty::FloatTy::F32), ty::Float(ty::FloatTy::F16))
        );
        if (widening || narrowing) && matches!(input.lanes, 4 | 8) {
            let word = self.tcx.types.u64;
            let wide = self.tcx.types.u128;
            let word_id = self.ty(word);
            let wide_id = self.ty(wide);
            let vec_id = self.simd_vec128_ty_id();
            let dst = self.ty(result.ty);
            let pair_ty = |this: &mut Self, words| {
                if words {
                    this.ty(Ty::new_array(this.tcx, word, 2))
                } else {
                    this.simd_vec128_array_ty_id(2)
                }
            };
            let (src_ty, dst_ty, op) = if widening {
                (word_id, vec_id, V::VcvtPh2Ps)
            } else {
                (vec_id, word_id, V::VcvtPs2Ph(0))
            };
            let mut parts =
                if input.lanes == 4 {
                    vec![self.intrinsic_temp_id(
                        src_ty,
                        Rvalue::Cast(CastKind::Transmute, value, src_ty),
                    )]
                } else {
                    let ty = pair_ty(self, widening);
                    let Operand::Copy(pair) =
                        self.intrinsic_temp_id(ty, Rvalue::Cast(CastKind::Transmute, value, ty))
                    else {
                        unreachable!()
                    };
                    (0..2)
                        .map(|i| {
                            let p = self.simd_lane_place(pair, 2, i);
                            self.intrinsic_temp_id(src_ty, Rvalue::Use(Operand::Copy(p)))
                        })
                        .collect()
                };
            if widening {
                for v in &mut parts {
                    *v = self.intrinsic_cast(*v, wide);
                }
                for v in &mut parts {
                    *v = self
                        .intrinsic_temp_id(vec_id, Rvalue::Cast(CastKind::Transmute, *v, vec_id));
                }
            }
            for v in &mut parts {
                *v = self.intrinsic_temp_id(vec_id, Rvalue::Simd128(op, vec![*v]));
            }
            if narrowing {
                for v in &mut parts {
                    *v = self
                        .intrinsic_temp_id(wide_id, Rvalue::Cast(CastKind::Transmute, *v, wide_id));
                }
                for v in &mut parts {
                    *v = self.intrinsic_cast(*v, word);
                }
            }
            let result = if parts.len() == 1 {
                parts[0]
            } else {
                let ty = pair_ty(self, narrowing);
                self.intrinsic_temp_id(
                    ty,
                    Rvalue::Aggregate(kfrc_body::AggregateKind::Array(dst_ty), parts),
                )
            };
            self.builder
                .assign(destination, Rvalue::Cast(CastKind::Transmute, result, dst));
            return Ok(());
        }
        // Same-width integer sign-reinterpret (`i8x32 <-> u8x32`, `i8x16 <-> u8x16`,
        // `i64x8 <-> u64x8`, etc.) is a pure bitwise identity (`Transmute`)!
        if input.bits == result.bits
            && matches!(input.element.kind(), ty::Int(_) | ty::Uint(_))
            && matches!(result.element.kind(), ty::Int(_) | ty::Uint(_))
        {
            let dst_ty = self.ty(result.ty);
            self.builder.assign(
                destination,
                Rvalue::Cast(CastKind::Transmute, value, dst_ty),
            );
            return Ok(());
        }
        // L20: Dispatch the proper scalar CastKind when casting float/int SIMD lanes!
        let cast_kind = match (input.element.kind(), result.element.kind()) {
            (ty::Float(_), ty::Float(_)) => CastKind::FloatToFloat,
            (ty::Float(_), ty::Int(_) | ty::Uint(_)) => CastKind::FloatToInt,
            (ty::Int(_) | ty::Uint(_), ty::Float(_)) => CastKind::IntToFloat,
            _ => CastKind::IntToInt,
        };
        let target_elem_id = self.ty(result.element);
        let lanes = self.simd_read_lanes(value, input);
        let lanes = lanes
            .into_iter()
            .map(|lane| {
                self.intrinsic_temp(
                    result.element,
                    Rvalue::Cast(cast_kind, lane, target_elem_id),
                )
            })
            .collect::<Vec<_>>();
        self.simd_write_lanes(destination, result, &lanes)
    }
}
