//! Constant-index SIMD shuffle and dynamic lane access.

use super::*;
use rustc_abi::Size;
use rustc_middle::mir::interpret::alloc_range;

impl<'tcx> Converter<'tcx> {
    pub(super) fn simd_shuffle(
        &mut self,
        instance: Instance<'tcx>,
        input: SimdType<'tcx>,
        result: SimdType<'tcx>,
        args: &[Operand],
        mir_args: &[rustc_span::source_map::Spanned<mir::Operand<'tcx>>],
        destination: Place,
    ) -> Result<(), String> {
        if input.element != result.element {
            return Err("SIMD shuffle changes its lane type".to_owned());
        }
        let indices = if args.len() == 3 {
            let operand = &mir_args
                .get(2)
                .ok_or("SIMD shuffle has no index operand")?
                .node;
            self.shuffle_indices(operand)?
        } else {
            let value = self.monomorphize(instance.args.const_at(2));
            value
                .try_to_branch()
                .ok_or("SIMD shuffle const generic is not an array")?
                .iter()
                .map(|index| {
                    index
                        .try_to_leaf()
                        .map(|index| index.to_u32())
                        .ok_or_else(|| {
                            "SIMD shuffle const generic has a nonscalar index".to_owned()
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        if indices.len() as u64 != result.lanes {
            return Err("SIMD shuffle index count disagrees with result lanes".to_owned());
        }
        // Native AVX2 `vperm2i128` / `vpalignr` and SSSE3 `palignr` fast paths for `simd_shuffle`!
        if input.lanes == result.lanes {
            let total_bits = input.lanes.saturating_mul(u64::from(input.bits));
            if total_bits == 256 && self.cfg_supports_simd_wide(256) {
                let half = (input.lanes / 2) as usize;
                // 1. 256-bit 128-bit-lane permutation (`vperm2i128` / `_mm256_permute2x128_si256`):
                let lane_sel = |slice: &[u32]| -> Option<u8> {
                    if slice.len() != half || half == 0 {
                        return None;
                    }
                    let base = slice[0] as usize;
                    if base % half != 0 || base / half >= 4 {
                        return None;
                    }
                    if slice
                        .iter()
                        .enumerate()
                        .all(|(i, &idx)| idx as usize == base + i)
                    {
                        Some((base / half) as u8)
                    } else {
                        None
                    }
                };
                if let (Some(lo_sel), Some(hi_sel)) =
                    (lane_sel(&indices[..half]), lane_sel(&indices[half..]))
                {
                    let imm8 = lo_sel | (hi_sel << 4);
                    self.builder.push_statement(StatementKind::Assign(
                        destination,
                        Rvalue::SimdWide {
                            bits: 256,
                            op: kfrc_body::Simd128Op::Perm2x128(imm8),
                            args: vec![args[0], args[1]],
                        },
                    ));
                    return Ok(());
                }
                // 2. 256-bit per-128-bit-lane byte alignment (`vpalignr` / `_mm256_alignr_epi8`):
                if input.bits == 8 && indices.len() == 32 {
                    for (lo_base, hi_base, hi_arg, lo_arg) in [
                        (0u32, 32u32, args[1], args[0]),
                        (32u32, 0u32, args[0], args[1]),
                    ] {
                        if indices[0] >= lo_base && indices[0] < lo_base + 16 {
                            let s = indices[0] - lo_base;
                            let matches_half = |off: usize| {
                                (0..16u32).all(|i| {
                                    let expected = if i + s < 16 {
                                        lo_base + off as u32 + i + s
                                    } else {
                                        hi_base + off as u32 + i + s - 16
                                    };
                                    indices[off + i as usize] == expected
                                })
                            };
                            if matches_half(0) && matches_half(16) {
                                self.builder.push_statement(StatementKind::Assign(
                                    destination,
                                    Rvalue::SimdWide {
                                        bits: 256,
                                        op: kfrc_body::Simd128Op::Palignr(s as u8),
                                        args: vec![hi_arg, lo_arg],
                                    },
                                ));
                                return Ok(());
                            }
                        }
                    }
                }
            } else if total_bits == 128 && input.bits == 8 && indices.len() == 16 {
                let has_ssse3 = self.effective_target_features().has_ssse3();
                if has_ssse3 {
                    for (lo_base, hi_base, hi_arg, lo_arg) in [
                        (0u32, 16u32, args[1], args[0]),
                        (16u32, 0u32, args[0], args[1]),
                    ] {
                        if indices[0] >= lo_base && indices[0] < lo_base + 16 {
                            let s = indices[0] - lo_base;
                            if (0..16u32).all(|i| {
                                let expected = if i + s < 16 {
                                    lo_base + i + s
                                } else {
                                    hi_base + i + s - 16
                                };
                                indices[i as usize] == expected
                            }) {
                                let vec128_id = self.simd_vec128_ty_id();
                                let hi_c = self.simd_read_chunks_128(hi_arg, input, 1);
                                let lo_c = self.simd_read_chunks_128(lo_arg, input, 1);
                                let res = self.intrinsic_temp_id(
                                    vec128_id,
                                    Rvalue::Simd128(
                                        kfrc_body::Simd128Op::Palignr(s as u8),
                                        vec![hi_c[0], lo_c[0]],
                                    ),
                                );
                                return self.simd_write_chunks_128(destination, result, &[res]);
                            }
                        }
                    }
                }
            }
        }
        // Pure bit-copy lane shuffle: reinterpret `f16` elements as `u16` so hardware F16C
        // helpers (`_mm_cvtph_ps`) never materialize unsupported scalar `f16` IR values (L20).
        let (read_input, write_result) = if matches!(input.element.kind(), ty::Float(ty::FloatTy::F16))
        {
            let mut ri = input;
            let mut wr = result;
            ri.element = self.tcx.types.u16;
            wr.element = self.tcx.types.u16;
            (ri, wr)
        } else {
            (input, result)
        };
        let mut joined = self.simd_read_lanes(args[0], read_input);
        joined.extend(self.simd_read_lanes(args[1], read_input));
        let mut values = Vec::with_capacity(indices.len());
        for index in indices {
            values.push(*joined.get(index as usize).ok_or_else(|| {
                format!(
                    "SIMD shuffle index {index} exceeds {} lanes",
                    input.lanes * 2
                )
            })?);
        }
        self.simd_write_lanes(destination, write_result, &values)
    }

    fn shuffle_indices(&self, operand: &mir::Operand<'tcx>) -> Result<Vec<u32>, String> {
        let mir::Operand::Constant(constant) = operand else {
            return Err("SIMD shuffle index operand is not a MIR constant".to_owned());
        };
        let constant_value = self.monomorphize(constant.const_);
        let index_type = self.simd_type(constant_value.ty())?;
        if index_type.element != self.tcx.types.u32 {
            return Err("SIMD shuffle indices must have u32 lanes".to_owned());
        }
        let value = constant_value
            .eval(self.tcx, TypingEnv::fully_monomorphized(), constant.span)
            .map_err(|_| "SIMD shuffle index constant failed CTFE".to_owned())?;
        if let mir::ConstValue::Scalar(rustc_middle::mir::interpret::Scalar::Int(scalar)) = value {
            let bits = scalar.to_bits(scalar.size());
            let mut indices = Vec::with_capacity(index_type.lanes as usize);
            for index in 0..index_type.lanes {
                indices.push(((bits >> (index * 32)) & 0xffff_ffff) as u32);
            }
            return Ok(indices);
        }
        let mir::ConstValue::Indirect { alloc_id, offset } = value else {
            return Err("SIMD shuffle index vector has no CTFE allocation".to_owned());
        };
        let allocation = self.tcx.global_alloc(alloc_id).unwrap_memory().inner();
        let size = Size::from_bytes(4);
        let end = offset
            .bytes()
            .checked_add(
                index_type
                    .lanes
                    .checked_mul(size.bytes())
                    .ok_or("SIMD shuffle index byte length overflow")?,
            )
            .ok_or("SIMD shuffle index allocation offset overflow")?;
        if end > allocation.size().bytes() {
            return Err("SIMD shuffle indices extend beyond their CTFE allocation".to_owned());
        }
        let mut indices = Vec::with_capacity(index_type.lanes as usize);
        for index in 0..index_type.lanes {
            // CTFE validates initialization/provenance and reads target endian.
            // Padding after the final physical SIMD lane is ignored.
            let scalar = allocation
                .read_scalar(&self.tcx, alloc_range(offset + size * index, size), false)
                .map_err(|error| format!("invalid SIMD shuffle index allocation: {error:?}"))?;
            indices.push(
                scalar
                    .try_to_scalar_int()
                    .map_err(|_| "SIMD shuffle index has pointer provenance".to_owned())?
                    .to_u32(),
            );
        }
        Ok(indices)
    }

    pub(super) fn simd_lane_access(
        &mut self,
        vector: SimdType<'tcx>,
        args: &[Operand],
        insert: bool,
        destination: Place,
    ) -> Result<(), String> {
        let snapshot = self.intrinsic_temp(vector.ty, Rvalue::Use(args[0]));
        let Operand::Copy(snapshot) = snapshot else {
            unreachable!()
        };
        let array = self.simd_array_view(snapshot, vector);
        let index = self.intrinsic_cast(args[1], self.tcx.types.usize);
        let Operand::Copy(index) = index else {
            unreachable!()
        };
        let mut projection = self.builder.projection(array.projection).to_vec();
        projection.push(ProjectionElem::Index(index.local));
        let lane = Place {
            local: array.local,
            projection: self.builder.add_projection(projection),
        };
        if insert {
            let value = self.intrinsic_temp(vector.element, Rvalue::Use(args[2]));
            self.builder
                .push_statement(StatementKind::Assign(lane, Rvalue::Use(value)));
            self.builder.push_statement(StatementKind::Assign(
                destination,
                Rvalue::Use(Operand::Copy(snapshot)),
            ));
        } else {
            self.builder.push_statement(StatementKind::Assign(
                destination,
                Rvalue::Use(Operand::Copy(lane)),
            ));
        }
        Ok(())
    }
}
