//! Lane-wise integer arithmetic, bit operations and comparison masks.

use super::*;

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
        // Native 128-bit SSE2 fast path for 16-, 32-, and 64-byte integer vectors.
        if let Some(chunks) = Self::simd_chunks_128_count(input) {
            let signed = matches!(input.element.kind(), ty::Int(_));
            let native_op: Option<(kfrc_body::Simd128Op, bool)> = match (name, input.bits, signed) {
                ("simd_and", _, _) => Some((kfrc_body::Simd128Op::BitAnd, false)),
                ("simd_or", _, _) => Some((kfrc_body::Simd128Op::BitOr, false)),
                ("simd_xor", _, _) => Some((kfrc_body::Simd128Op::BitXor, false)),
                ("simd_add", 8, _) => Some((kfrc_body::Simd128Op::Add8, false)),
                ("simd_add", 16, _) => Some((kfrc_body::Simd128Op::Add16, false)),
                ("simd_add", 32, _) => Some((kfrc_body::Simd128Op::Add32, false)),
                ("simd_add", 64, _) => Some((kfrc_body::Simd128Op::Add64, false)),
                ("simd_sub", 8, _) => Some((kfrc_body::Simd128Op::Sub8, false)),
                ("simd_sub", 16, _) => Some((kfrc_body::Simd128Op::Sub16, false)),
                ("simd_sub", 32, _) => Some((kfrc_body::Simd128Op::Sub32, false)),
                ("simd_sub", 64, _) => Some((kfrc_body::Simd128Op::Sub64, false)),
                ("simd_mul", 16, _) if !kfrc_cfg::PassEnv::get().is_disabled("simd_mullo16") => {
                    Some((kfrc_body::Simd128Op::MulLo16, false))
                }
                ("simd_saturating_sub", _, _) if kfrc_cfg::PassEnv::get().is_disabled("simd_sat_sub") => None,
                ("simd_saturating_sub", 8, false) => Some((kfrc_body::Simd128Op::SatSubU8, false)),
                ("simd_saturating_sub", 16, false) => Some((kfrc_body::Simd128Op::SatSubU16, false)),
                ("simd_saturating_sub", 8, true) => Some((kfrc_body::Simd128Op::SatSubS8, false)),
                ("simd_saturating_sub", 16, true) => Some((kfrc_body::Simd128Op::SatSubS16, false)),
                ("simd_eq", 8, _) => Some((kfrc_body::Simd128Op::CmpEq8, false)),
                ("simd_eq", 16, _) => Some((kfrc_body::Simd128Op::CmpEq16, false)),
                ("simd_eq", 32, _) => Some((kfrc_body::Simd128Op::CmpEq32, false)),
                ("simd_eq", 64, _) => Some((kfrc_body::Simd128Op::CmpEq64, false)),
                ("simd_ne", 8, _) => Some((kfrc_body::Simd128Op::CmpEq8, true)),
                ("simd_ne", 16, _) => Some((kfrc_body::Simd128Op::CmpEq16, true)),
                ("simd_ne", 32, _) => Some((kfrc_body::Simd128Op::CmpEq32, true)),
                ("simd_ne", 64, _) => Some((kfrc_body::Simd128Op::CmpEq64, true)),
                ("simd_gt", 8, true) => Some((kfrc_body::Simd128Op::CmpGtS8, false)),
                ("simd_gt", 16, true) => Some((kfrc_body::Simd128Op::CmpGtS16, false)),
                ("simd_gt", 32, true) => Some((kfrc_body::Simd128Op::CmpGtS32, false)),
                ("simd_lt", 8, true) => Some((kfrc_body::Simd128Op::CmpLtS8, false)),
                ("simd_lt", 16, true) => Some((kfrc_body::Simd128Op::CmpLtS16, false)),
                ("simd_lt", 32, true) => Some((kfrc_body::Simd128Op::CmpLtS32, false)),
                ("simd_gt", 8, false) => Some((kfrc_body::Simd128Op::CmpGtU8, false)),
                ("simd_gt", 16, false) => Some((kfrc_body::Simd128Op::CmpGtU16, false)),
                ("simd_gt", 32, false) => Some((kfrc_body::Simd128Op::CmpGtU32, false)),
                ("simd_lt", 8, false) => Some((kfrc_body::Simd128Op::CmpLtU8, false)),
                ("simd_lt", 16, false) => Some((kfrc_body::Simd128Op::CmpLtU16, false)),
                ("simd_lt", 32, false) => Some((kfrc_body::Simd128Op::CmpLtU32, false)),
                ("simd_ge", 8, true) => Some((kfrc_body::Simd128Op::CmpLtS8, true)),
                ("simd_ge", 16, true) => Some((kfrc_body::Simd128Op::CmpLtS16, true)),
                ("simd_ge", 32, true) => Some((kfrc_body::Simd128Op::CmpLtS32, true)),
                ("simd_le", 8, true) => Some((kfrc_body::Simd128Op::CmpGtS8, true)),
                ("simd_le", 16, true) => Some((kfrc_body::Simd128Op::CmpGtS16, true)),
                ("simd_le", 32, true) => Some((kfrc_body::Simd128Op::CmpGtS32, true)),
                ("simd_ge", 8, false) => Some((kfrc_body::Simd128Op::CmpLtU8, true)),
                ("simd_ge", 16, false) => Some((kfrc_body::Simd128Op::CmpLtU16, true)),
                ("simd_ge", 32, false) => Some((kfrc_body::Simd128Op::CmpLtU32, true)),
                ("simd_le", 8, false) => Some((kfrc_body::Simd128Op::CmpGtU8, true)),
                ("simd_le", 16, false) => Some((kfrc_body::Simd128Op::CmpGtU16, true)),
                ("simd_le", 32, false) => Some((kfrc_body::Simd128Op::CmpGtU32, true)),
                ("simd_imax", 8, false) => Some((kfrc_body::Simd128Op::MaxU8, false)),
                ("simd_imin", 8, false) => Some((kfrc_body::Simd128Op::MinU8, false)),
                ("simd_imax", 8, true) => Some((kfrc_body::Simd128Op::MaxS8, false)),
                ("simd_imin", 8, true) => Some((kfrc_body::Simd128Op::MinS8, false)),
                _ => None,
            };
            if let Some((op, invert)) = native_op {
                let is_cmp = matches!(
                    name,
                    "simd_eq" | "simd_ne" | "simd_lt" | "simd_le" | "simd_gt" | "simd_ge"
                );
                if (!is_cmp && input.element != result.element)
                    || (is_cmp
                        && (input.bits != result.bits
                            || !matches!(result.element.kind(), ty::Int(_) | ty::Uint(_))))
                {
                    return Err("SIMD operation has incompatible result lane type".to_owned());
                }
                // Native 256-bit (AVX2 YMM) & 512-bit (AVX-512F ZMM) fast path!
                let native_wide_ok = match chunks {
                    2 => {
                        self.cfg_supports_simd_wide(256)
                            && matches!(
                                op,
                                kfrc_body::Simd128Op::BitAnd
                                    | kfrc_body::Simd128Op::BitOr
                                    | kfrc_body::Simd128Op::BitXor
                                    | kfrc_body::Simd128Op::Add8
                                    | kfrc_body::Simd128Op::Add16
                                    | kfrc_body::Simd128Op::Add32
                                    | kfrc_body::Simd128Op::Add64
                                    | kfrc_body::Simd128Op::Sub8
                                    | kfrc_body::Simd128Op::Sub16
                                    | kfrc_body::Simd128Op::Sub32
                                    | kfrc_body::Simd128Op::Sub64
                                    | kfrc_body::Simd128Op::MulLo16
                                    | kfrc_body::Simd128Op::SatSubU8
                                    | kfrc_body::Simd128Op::SatSubU16
                                    | kfrc_body::Simd128Op::SatSubS8
                                    | kfrc_body::Simd128Op::SatSubS16
                                    | kfrc_body::Simd128Op::CmpEq8
                                    | kfrc_body::Simd128Op::CmpEq16
                                    | kfrc_body::Simd128Op::CmpEq32
                                    | kfrc_body::Simd128Op::CmpEq64
                                    | kfrc_body::Simd128Op::CmpGtS8
                                    | kfrc_body::Simd128Op::CmpGtS16
                                    | kfrc_body::Simd128Op::CmpGtS32
                                    | kfrc_body::Simd128Op::CmpLtS8
                                    | kfrc_body::Simd128Op::CmpLtS16
                                    | kfrc_body::Simd128Op::CmpLtS32
                                    | kfrc_body::Simd128Op::CmpGtU8
                                    | kfrc_body::Simd128Op::CmpLtU8
                                    | kfrc_body::Simd128Op::MinU8
                                    | kfrc_body::Simd128Op::MaxU8
                                    | kfrc_body::Simd128Op::MinS8
                                    | kfrc_body::Simd128Op::MaxS8
                            )
                    }
                    4 => {
                        !invert
                            && self.cfg_supports_simd_wide(512)
                            && matches!(
                                op,
                                kfrc_body::Simd128Op::BitAnd
                                    | kfrc_body::Simd128Op::BitOr
                                    | kfrc_body::Simd128Op::BitXor
                                    | kfrc_body::Simd128Op::Add32
                                    | kfrc_body::Simd128Op::Add64
                                    | kfrc_body::Simd128Op::Sub32
                                    | kfrc_body::Simd128Op::Sub64
                            )
                    }
                    _ => false,
                };
                if native_wide_ok {
                    let wide_bits = (chunks as u16) * 128;
                    if !invert {
                        self.builder.push_statement(StatementKind::Assign(
                            destination,
                            Rvalue::SimdWide {
                                bits: wide_bits,
                                op,
                                args: vec![args[0], args[1]],
                            },
                        ));
                    } else {
                        let cmp_v = self.intrinsic_temp(
                            result.ty,
                            Rvalue::SimdWide {
                                bits: wide_bits,
                                op,
                                args: vec![args[0], args[1]],
                            },
                        );
                        // All-ones mask via `vpcmpeqb(cmp_v, cmp_v)` — zero memory/splat!
                        let ones_v = self.intrinsic_temp(
                            result.ty,
                            Rvalue::SimdWide {
                                bits: wide_bits,
                                op: kfrc_body::Simd128Op::CmpEq8,
                                args: vec![cmp_v, cmp_v],
                            },
                        );
                        self.builder.push_statement(StatementKind::Assign(
                            destination,
                            Rvalue::SimdWide {
                                bits: wide_bits,
                                op: kfrc_body::Simd128Op::BitXor,
                                args: vec![cmp_v, ones_v],
                            },
                        ));
                    }
                    return Ok(());
                }
                let vec128_id = self.simd_vec128_ty_id();
                let lhs = self.simd_read_chunks_128(args[0], input, chunks);
                let rhs = self.simd_read_chunks_128(args[1], input, chunks);
                let all_ones = if invert {
                    let ff = self.intrinsic_constant(self.tcx.types.u8, 0xff);
                    Some(self.intrinsic_temp_id(
                        vec128_id,
                        Rvalue::Simd128(kfrc_body::Simd128Op::Splat8, vec![ff]),
                    ))
                } else {
                    None
                };
                let mut out = Vec::with_capacity(chunks);
                for (l, r) in lhs.into_iter().zip(rhs) {
                    let mut v = self.intrinsic_temp_id(
                        vec128_id,
                        Rvalue::Simd128(op, vec![l, r]),
                    );
                    if let Some(ones) = all_ones {
                        v = self.intrinsic_temp_id(
                            vec128_id,
                            Rvalue::Simd128(kfrc_body::Simd128Op::BitXor, vec![v, ones]),
                        );
                    }
                    out.push(v);
                }
                return self.simd_write_chunks_128(destination, result, &out);
            }
        }
        if matches!(name, "simd_imax" | "simd_imin") {
            if input.element != result.element {
                return Err("SIMD min/max has incompatible result lane type".to_owned());
            }
            let cmp_op = if name == "simd_imax" {
                BinaryOp::Gt
            } else {
                BinaryOp::Lt
            };
            let left = self.simd_read_lanes(args[0], input);
            let right = self.simd_read_lanes(args[1], input);
            let mut values = Vec::with_capacity(left.len());
            for (l, r) in left.into_iter().zip(right) {
                let cond = self.intrinsic_temp(
                    self.tcx.types.bool,
                    Rvalue::BinaryOp(cmp_op, l, r),
                );
                values.push(self.simd_choose(cond, result.element, l, r));
            }
            return self.simd_write_lanes(destination, result, &values);
        }
        if matches!(name, "simd_saturating_add" | "simd_saturating_sub") {
            if input.element != result.element {
                return Err("SIMD saturating op has incompatible result lane type".to_owned());
            }
            let op = if name == "simd_saturating_add" {
                kfrc_body::IntegerIntrinsic::SaturatingAdd
            } else {
                kfrc_body::IntegerIntrinsic::SaturatingSub
            };
            let left = self.simd_read_lanes(args[0], input);
            let right = self.simd_read_lanes(args[1], input);
            let mut values = Vec::with_capacity(left.len());
            for (l, r) in left.into_iter().zip(right) {
                values.push(self.intrinsic_temp(
                    result.element,
                    Rvalue::IntegerIntrinsic(op.clone(), vec![l, r]),
                ));
            }
            return self.simd_write_lanes(destination, result, &values);
        }
        let (op, comparison) = match name {
            "simd_and" => (BinaryOp::BitAnd, false),
            "simd_or" => (BinaryOp::BitOr, false),
            "simd_xor" => (BinaryOp::BitXor, false),
            "simd_add" => (BinaryOp::Add, false),
            "simd_sub" => (BinaryOp::Sub, false),
            "simd_mul" => (BinaryOp::Mul, false),
            "simd_shl" => (BinaryOp::Shl, false),
            "simd_shr" => (BinaryOp::Shr, false),
            "simd_eq" => (BinaryOp::Eq, true),
            "simd_ne" => (BinaryOp::Ne, true),
            "simd_lt" => (BinaryOp::Lt, true),
            "simd_le" => (BinaryOp::Le, true),
            "simd_gt" => (BinaryOp::Gt, true),
            "simd_ge" => (BinaryOp::Ge, true),
            _ => unreachable!(),
        };
        if (!comparison && input.element != result.element)
            || (comparison
                && (input.bits != result.bits
                    || !matches!(result.element.kind(), ty::Int(_) | ty::Uint(_))))
        {
            return Err("SIMD operation has incompatible result lane type".to_owned());
        }
        let left = self.simd_read_lanes(args[0], input);
        let right = self.simd_read_lanes(args[1], input);
        let mut values = Vec::with_capacity(left.len());
        for (left, right) in left.into_iter().zip(right) {
            let ty = if comparison {
                self.tcx.types.bool
            } else {
                input.element
            };
            let value = self.intrinsic_temp(ty, Rvalue::BinaryOp(op, left, right));
            values.push(if comparison {
                self.simd_bool_mask(value, result.element)
            } else {
                value
            });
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
        // Hardware F16C conversions (`f16x4 <-> f32x4`, `f16x8 <-> f32x8`) used by
        // `core::arch::x86::{_mm_cvtph_ps, _mm256_cvtph_ps}` in Rust 1.94.1!
        let is_f16_to_f32 = matches!(input.element.kind(), ty::Float(ty::FloatTy::F16))
            && matches!(result.element.kind(), ty::Float(ty::FloatTy::F32));
        let is_f32_to_f16 = matches!(input.element.kind(), ty::Float(ty::FloatTy::F32))
            && matches!(result.element.kind(), ty::Float(ty::FloatTy::F16));
        if (is_f16_to_f32 || is_f32_to_f16) && matches!(input.lanes, 4 | 8) {
            let u64_ty = self.tcx.types.u64;
            let u128_ty = self.tcx.types.u128;
            let u64_id = self.ty(u64_ty);
            let u128_id = self.ty(u128_ty);
            let vec128_id = self.simd_vec128_ty_id();
            let dst_id = self.ty(result.ty);
            if is_f16_to_f32 && input.lanes == 4 {
                let raw64 = self.intrinsic_temp(u64_ty, Rvalue::Cast(CastKind::Transmute, value, u64_id));
                let in128 = self.intrinsic_cast(raw64, u128_ty);
                let in_vec = self.intrinsic_temp_id(vec128_id, Rvalue::Cast(CastKind::Transmute, in128, vec128_id));
                let out128 = self.intrinsic_temp_id(
                    vec128_id,
                    Rvalue::Simd128(kfrc_body::Simd128Op::VcvtPh2Ps, vec![in_vec]),
                );
                self.builder.push_statement(StatementKind::Assign(
                    destination,
                    Rvalue::Cast(CastKind::Transmute, out128, dst_id),
                ));
                return Ok(());
            }
            if is_f16_to_f32 && input.lanes == 8 {
                let pair_ty = Ty::new_array(self.tcx, u64_ty, 2);
                let pair_id = self.ty(pair_ty);
                let pair = self.intrinsic_temp(pair_ty, Rvalue::Cast(CastKind::Transmute, value, pair_id));
                let Operand::Copy(pair_place) = pair else { unreachable!() };
                let lo_pl = self.simd_lane_place(pair_place, 2, 0);
                let lo64 = self.intrinsic_temp(u64_ty, Rvalue::Use(Operand::Copy(lo_pl)));
                let hi_pl = self.simd_lane_place(pair_place, 2, 1);
                let hi64 = self.intrinsic_temp(u64_ty, Rvalue::Use(Operand::Copy(hi_pl)));
                let lo_u128 = self.intrinsic_cast(lo64, u128_ty);
                let hi_u128 = self.intrinsic_cast(hi64, u128_ty);
                let lo_in = self.intrinsic_temp_id(vec128_id, Rvalue::Cast(CastKind::Transmute, lo_u128, vec128_id));
                let hi_in = self.intrinsic_temp_id(vec128_id, Rvalue::Cast(CastKind::Transmute, hi_u128, vec128_id));
                let lo_out = self.intrinsic_temp_id(
                    vec128_id,
                    Rvalue::Simd128(kfrc_body::Simd128Op::VcvtPh2Ps, vec![lo_in]),
                );
                let hi_out = self.intrinsic_temp_id(
                    vec128_id,
                    Rvalue::Simd128(kfrc_body::Simd128Op::VcvtPh2Ps, vec![hi_in]),
                );
                let arr_id = self.simd_vec128_array_ty_id(2);
                let arr = self.intrinsic_temp_id(
                    arr_id,
                    Rvalue::Aggregate(kfrc_body::AggregateKind::Array(vec128_id), vec![lo_out, hi_out]),
                );
                self.builder.push_statement(StatementKind::Assign(
                    destination,
                    Rvalue::Cast(CastKind::Transmute, arr, dst_id),
                ));
                return Ok(());
            }
            if is_f32_to_f16 && input.lanes == 4 {
                let in128 = self.intrinsic_temp_id(vec128_id, Rvalue::Cast(CastKind::Transmute, value, vec128_id));
                let out_vec = self.intrinsic_temp_id(
                    vec128_id,
                    Rvalue::Simd128(kfrc_body::Simd128Op::VcvtPs2Ph(0), vec![in128]),
                );
                let out128 = self.intrinsic_temp(u128_ty, Rvalue::Cast(CastKind::Transmute, out_vec, u128_id));
                let out64 = self.intrinsic_cast(out128, u64_ty);
                self.builder.push_statement(StatementKind::Assign(
                    destination,
                    Rvalue::Cast(CastKind::Transmute, out64, dst_id),
                ));
                return Ok(());
            }
            if is_f32_to_f16 && input.lanes == 8 {
                let arr_id = self.simd_vec128_array_ty_id(2);
                let arr = self.intrinsic_temp_id(arr_id, Rvalue::Cast(CastKind::Transmute, value, arr_id));
                let Operand::Copy(arr_place) = arr else { unreachable!() };
                let lo_pl = self.simd_lane_place(arr_place, 2, 0);
                let lo_in = self.intrinsic_temp_id(vec128_id, Rvalue::Use(Operand::Copy(lo_pl)));
                let hi_pl = self.simd_lane_place(arr_place, 2, 1);
                let hi_in = self.intrinsic_temp_id(vec128_id, Rvalue::Use(Operand::Copy(hi_pl)));
                let lo_vec = self.intrinsic_temp_id(
                    vec128_id,
                    Rvalue::Simd128(kfrc_body::Simd128Op::VcvtPs2Ph(0), vec![lo_in]),
                );
                let hi_vec = self.intrinsic_temp_id(
                    vec128_id,
                    Rvalue::Simd128(kfrc_body::Simd128Op::VcvtPs2Ph(0), vec![hi_in]),
                );
                let lo_out = self.intrinsic_temp(u128_ty, Rvalue::Cast(CastKind::Transmute, lo_vec, u128_id));
                let hi_out = self.intrinsic_temp(u128_ty, Rvalue::Cast(CastKind::Transmute, hi_vec, u128_id));
                let lo64 = self.intrinsic_cast(lo_out, u64_ty);
                let hi64 = self.intrinsic_cast(hi_out, u64_ty);
                let pair_ty = Ty::new_array(self.tcx, u64_ty, 2);
                let pair = self.intrinsic_temp(
                    pair_ty,
                    Rvalue::Aggregate(kfrc_body::AggregateKind::Array(u64_id), vec![lo64, hi64]),
                );
                self.builder.push_statement(StatementKind::Assign(
                    destination,
                    Rvalue::Cast(CastKind::Transmute, pair, dst_id),
                ));
                return Ok(());
            }
        }
        // Same-width integer sign-reinterpret (`i8x32 <-> u8x32`, `i8x16 <-> u8x16`,
        // `i64x8 <-> u64x8`, etc.) is a pure bitwise identity (`Transmute`)!
        if input.bits == result.bits
            && matches!(input.element.kind(), ty::Int(_) | ty::Uint(_))
            && matches!(result.element.kind(), ty::Int(_) | ty::Uint(_))
        {
            let dst_ty = self.ty(result.ty);
            self.builder.push_statement(StatementKind::Assign(
                destination,
                Rvalue::Cast(CastKind::Transmute, value, dst_ty),
            ));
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
