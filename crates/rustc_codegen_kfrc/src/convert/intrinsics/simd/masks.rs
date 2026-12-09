//! SIMD mask reductions and bitmask/select operations.

use super::*;

impl<'tcx> Converter<'tcx> {
    pub(super) fn simd_reduce_int(
        &mut self,
        input: SimdType<'tcx>,
        value: Operand,
        op: BinaryOp,
        destination: Place,
    ) -> Result<(), String> {
        let lanes = self.simd_read_lanes(value, input);
        let mut iter = lanes.into_iter();
        let mut acc = iter
            .next()
            .ok_or_else(|| "simd_reduce requires at least 1 lane".to_owned())?;
        for lane in iter {
            acc = self.intrinsic_temp(input.element, Rvalue::BinaryOp(op, acc, lane));
        }
        self.builder
            .push_statement(StatementKind::Assign(destination, Rvalue::Use(acc)));
        Ok(())
    }

    pub(super) fn simd_bitmask(
        &mut self,
        input: SimdType<'tcx>,
        value: Operand,
        result_ty: Ty<'tcx>,
        destination: Place,
    ) -> Result<(), String> {
        let expected_bits = input.lanes.max(8).next_power_of_two();
        let expected_bytes = input.lanes.div_ceil(8);
        let byte_array = match result_ty.kind() {
            ty::Uint(_) if self.intrinsic_layout(result_ty)?.0 * 8 == expected_bits => false,
            ty::Array(element, length)
                if *element == self.tcx.types.u8
                    && length.try_to_target_usize(self.tcx) == Some(expected_bytes) =>
            {
                true
            }
            _ => return Err(format!("invalid SIMD bitmask result type `{result_ty}`")),
        };
        if !byte_array && expected_bits > 64 {
            return Err("SIMD integer bitmasks wider than 64 bits are not implemented".to_owned());
        }
        // Native SSE2 `vhigh_bits` (`pmovmskb`/`movmskps`/`movmskpd`) fast path
        // for 16-, 32-, and 64-byte vectors returning an integer mask.
        if !byte_array {
            if let Some(chunks) = Self::simd_chunks_128_count(input) {
                let op = match input.bits {
                    8 => Some(kfrc_body::Simd128Op::Bitmask8),
                    16 => Some(kfrc_body::Simd128Op::Bitmask16),
                    32 => Some(kfrc_body::Simd128Op::Bitmask32),
                    64 => Some(kfrc_body::Simd128Op::Bitmask64),
                    _ => None,
                };
                if let Some(op) = op {
                    // Native 256-bit AVX2 `vpmovmskb r32, ymm` fast path (`memchr` & `httparse`)!
                    if chunks == 2
                        && op == kfrc_body::Simd128Op::Bitmask8
                        && self.cfg_supports_simd_wide(256)
                    {
                        let mask32 = self.intrinsic_temp(
                            self.tcx.types.u32,
                            Rvalue::SimdWide {
                                bits: 256,
                                op: kfrc_body::Simd128Op::Bitmask8,
                                args: vec![value],
                            },
                        );
                        let res = self.intrinsic_cast(mask32, result_ty);
                        self.builder.push_statement(StatementKind::Assign(
                            destination,
                            Rvalue::Use(res),
                        ));
                        return Ok(());
                    }
                    let lanes_per_chunk = (128 / input.bits) as u128;
                    let chunk_vals = self.simd_read_chunks_128(value, input, chunks);
                    let mut acc: Option<Operand> = None;
                    for (i, chunk) in chunk_vals.into_iter().enumerate() {
                        let mask32 = self.intrinsic_temp(
                            self.tcx.types.u32,
                            Rvalue::Simd128(op, vec![chunk]),
                        );
                        let part = self.intrinsic_cast(mask32, result_ty);
                        let shifted = if i == 0 {
                            part
                        } else {
                            let shift =
                                self.intrinsic_constant(result_ty, (i as u128) * lanes_per_chunk);
                            self.intrinsic_temp(
                                result_ty,
                                Rvalue::BinaryOp(BinaryOp::Shl, part, shift),
                            )
                        };
                        acc = Some(match acc {
                            None => shifted,
                            Some(prev) => self.intrinsic_temp(
                                result_ty,
                                Rvalue::BinaryOp(BinaryOp::BitOr, prev, shifted),
                            ),
                        });
                    }
                    self.builder.push_statement(StatementKind::Assign(
                        destination,
                        Rvalue::Use(acc.unwrap()),
                    ));
                    return Ok(());
                }
            }
        }
        let (unsigned, _) = self.intrinsic_unsigned(input.element)?;
        let lanes = self.simd_read_lanes(value, input);
        let output_element = if byte_array {
            self.tcx.types.u8
        } else {
            result_ty
        };
        let count = if byte_array { expected_bytes } else { 1 };
        let mut outputs = (0..count)
            .map(|_| self.intrinsic_constant(output_element, 0))
            .collect::<Vec<_>>();
        for (index, lane) in lanes.into_iter().enumerate() {
            // LLVM uses each lane's high bit. Cast first so unsigned mask
            // lanes and signed mask lanes retain the same physical bits.
            let lane = self.intrinsic_cast(lane, unsigned);
            let shift = self.intrinsic_constant(unsigned, u128::from(input.bits - 1));
            let high = self.intrinsic_temp(unsigned, Rvalue::BinaryOp(BinaryOp::Shr, lane, shift));
            let high = self.intrinsic_cast(high, output_element);
            let output = if byte_array { index / 8 } else { 0 };
            let bit = if byte_array { index % 8 } else { index };
            let shift = self.intrinsic_constant(output_element, bit as u128);
            let high =
                self.intrinsic_temp(output_element, Rvalue::BinaryOp(BinaryOp::Shl, high, shift));
            outputs[output] = self.intrinsic_temp(
                output_element,
                Rvalue::BinaryOp(BinaryOp::BitOr, outputs[output], high),
            );
        }
        let value = if byte_array {
            let element = self.ty(output_element);
            Rvalue::Aggregate(kfrc_body::AggregateKind::Array(element), outputs)
        } else {
            Rvalue::Use(outputs[0])
        };
        self.builder
            .push_statement(StatementKind::Assign(destination, value));
        Ok(())
    }

    pub(super) fn simd_reduce_bool(
        &mut self,
        input: SimdType<'tcx>,
        value: Operand,
        all: bool,
        destination: Place,
    ) -> Result<(), String> {
        let lanes = self.simd_read_lanes(value, input);
        let mut result = self.intrinsic_constant(self.tcx.types.bool, u128::from(all));
        for lane in lanes {
            let nonzero = self.simd_nonzero(lane, input.element);
            result = self.intrinsic_temp(
                self.tcx.types.bool,
                Rvalue::BinaryOp(
                    if all {
                        BinaryOp::BitAnd
                    } else {
                        BinaryOp::BitOr
                    },
                    result,
                    nonzero,
                ),
            );
        }
        self.builder
            .push_statement(StatementKind::Assign(destination, Rvalue::Use(result)));
        Ok(())
    }

    pub(super) fn simd_select(
        &mut self,
        mask: SimdType<'tcx>,
        result: SimdType<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        if mask.lanes != result.lanes || !matches!(mask.element.kind(), ty::Int(_) | ty::Uint(_)) {
            return Err("SIMD select requires one integer mask lane per result lane".to_owned());
        }
        // Native 256/512-bit AVX2/AVX-512 & 128-bit SSE2 bitwise select
        // `(mask & a) | (!mask & b) == b ^ (mask & (a ^ b))` when mask and result have
        // matching lane widths and 16/32/64-byte total size.
        if mask.bits == result.bits {
            if let Some(chunks) = Self::simd_chunks_128_count(result) {
                let wide_bits = (chunks as u16) * 128;
                if matches!(chunks, 2 | 4) && self.cfg_supports_simd_wide(wide_bits) {
                    let diff = self.intrinsic_temp(
                        result.ty,
                        Rvalue::SimdWide {
                            bits: wide_bits,
                            op: kfrc_body::Simd128Op::BitXor,
                            args: vec![args[1], args[2]],
                        },
                    );
                    let masked = self.intrinsic_temp(
                        result.ty,
                        Rvalue::SimdWide {
                            bits: wide_bits,
                            op: kfrc_body::Simd128Op::BitAnd,
                            args: vec![args[0], diff],
                        },
                    );
                    self.builder.push_statement(StatementKind::Assign(
                        destination,
                        Rvalue::SimdWide {
                            bits: wide_bits,
                            op: kfrc_body::Simd128Op::BitXor,
                            args: vec![args[2], masked],
                        },
                    ));
                    return Ok(());
                }
                let vec128_id = self.simd_vec128_ty_id();
                let ms = self.simd_read_chunks_128(args[0], mask, chunks);
                let ls = self.simd_read_chunks_128(args[1], result, chunks);
                let rs = self.simd_read_chunks_128(args[2], result, chunks);
                let mut out = Vec::with_capacity(chunks);
                for ((m, l), r) in ms.into_iter().zip(ls).zip(rs) {
                    let diff = self.intrinsic_temp_id(
                        vec128_id,
                        Rvalue::Simd128(kfrc_body::Simd128Op::BitXor, vec![l, r]),
                    );
                    let masked = self.intrinsic_temp_id(
                        vec128_id,
                        Rvalue::Simd128(kfrc_body::Simd128Op::BitAnd, vec![m, diff]),
                    );
                    let chosen = self.intrinsic_temp_id(
                        vec128_id,
                        Rvalue::Simd128(kfrc_body::Simd128Op::BitXor, vec![r, masked]),
                    );
                    out.push(chosen);
                }
                return self.simd_write_chunks_128(destination, result, &out);
            }
        }
        let masks = self.simd_read_lanes(args[0], mask);
        let masks = masks
            .into_iter()
            .map(|lane| self.simd_nonzero(lane, mask.element))
            .collect::<Vec<_>>();
        self.simd_select_lanes(result, args, masks, destination)
    }

    pub(super) fn simd_select_bitmask(
        &mut self,
        mask_ty: Ty<'tcx>,
        result: SimdType<'tcx>,
        args: &[Operand],
        destination: Place,
    ) -> Result<(), String> {
        let expected_bits = result.lanes.max(8).next_power_of_two();
        let expected_bytes = result.lanes.div_ceil(8);
        let mask_lanes = match mask_ty.kind() {
            ty::Uint(_) if self.intrinsic_layout(mask_ty)?.0 * 8 == expected_bits => {
                if expected_bits > 64 {
                    return Err("SIMD select integer bitmask exceeds 64 bits".to_owned());
                }
                let mask = self.intrinsic_temp(mask_ty, Rvalue::Use(args[0]));
                vec![mask; result.lanes as usize]
            }
            ty::Array(element, length)
                if *element == self.tcx.types.u8
                    && length.try_to_target_usize(self.tcx) == Some(expected_bytes) =>
            {
                let snapshot = self.intrinsic_temp(mask_ty, Rvalue::Use(args[0]));
                let Operand::Copy(array) = snapshot else {
                    unreachable!()
                };
                let mut values = Vec::with_capacity(result.lanes as usize);
                for index in 0..result.lanes {
                    let place = self.simd_lane_place(array, expected_bytes, index / 8);
                    values.push(
                        self.intrinsic_temp(self.tcx.types.u8, Rvalue::Use(Operand::Copy(place))),
                    );
                }
                values
            }
            _ => return Err(format!("invalid SIMD select bitmask type `{mask_ty}`")),
        };
        let byte_array = matches!(mask_ty.kind(), ty::Array(..));
        let lane_ty = if byte_array {
            self.tcx.types.u8
        } else {
            mask_ty
        };
        let mut masks = Vec::with_capacity(mask_lanes.len());
        for (index, value) in mask_lanes.into_iter().enumerate() {
            let bit_index = if byte_array { index % 8 } else { index };
            let shift = self.intrinsic_constant(lane_ty, bit_index as u128);
            let bit = self.intrinsic_temp(lane_ty, Rvalue::BinaryOp(BinaryOp::Shr, value, shift));
            let one = self.intrinsic_constant(lane_ty, 1);
            let bit = self.intrinsic_temp(lane_ty, Rvalue::BinaryOp(BinaryOp::BitAnd, bit, one));
            masks.push(self.simd_nonzero(bit, lane_ty));
        }
        self.simd_select_lanes(result, args, masks, destination)
    }

    fn simd_select_lanes(
        &mut self,
        result: SimdType<'tcx>,
        args: &[Operand],
        masks: Vec<Operand>,
        destination: Place,
    ) -> Result<(), String> {
        let left = self.simd_read_lanes(args[1], result);
        let right = self.simd_read_lanes(args[2], result);
        let values = masks
            .into_iter()
            .zip(left.into_iter().zip(right))
            .map(|(mask, (left, right))| self.simd_choose(mask, result.element, left, right))
            .collect::<Vec<_>>();
        self.simd_write_lanes(destination, result, &values)
    }
}
