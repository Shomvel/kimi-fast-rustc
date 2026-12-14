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
                // 3. 256-bit per-128b-lane 32-bit shuffle (`vpshufd`):
                if input.bits == 32 && indices.len() == 8 {
                    for (base, src_arg) in [(0u32, args[0]), (8u32, args[1])] {
                        if (0..4).all(|i| {
                            indices[i] >= base
                                && indices[i] < base + 4
                                && indices[i + 4] == indices[i] + 4
                        }) {
                            let imm8 = ((indices[0] - base) as u8)
                                | (((indices[1] - base) as u8) << 2)
                                | (((indices[2] - base) as u8) << 4)
                                | (((indices[3] - base) as u8) << 6);
                            self.builder.push_statement(StatementKind::Assign(
                                destination,
                                Rvalue::SimdWide {
                                    bits: 256,
                                    op: kfrc_body::Simd128Op::Pshufd(imm8),
                                    args: vec![src_arg],
                                },
                            ));
                            return Ok(());
                        }
                    }
                }
                // 4. 256-bit per-128b-lane 64-bit interleave (`vpunpcklqdq`/`vpunpckhqdq`) and `vpshufd`:
                if input.bits == 64 && indices.len() == 4 {
                    let unpack = match [indices[0], indices[1], indices[2], indices[3]] {
                        [0, 4, 2, 6] => Some((kfrc_body::Simd128Op::PunpcklQdq, args[0], args[1])),
                        [4, 0, 6, 2] => Some((kfrc_body::Simd128Op::PunpcklQdq, args[1], args[0])),
                        [1, 5, 3, 7] => Some((kfrc_body::Simd128Op::PunpckhQdq, args[0], args[1])),
                        [5, 1, 7, 3] => Some((kfrc_body::Simd128Op::PunpckhQdq, args[1], args[0])),
                        _ => None,
                    };
                    if let Some((op, a, b)) = unpack {
                        self.builder.push_statement(StatementKind::Assign(
                            destination,
                            Rvalue::SimdWide {
                                bits: 256,
                                op,
                                args: vec![a, b],
                            },
                        ));
                        return Ok(());
                    }
                    for (base, src_arg) in [(0u32, args[0]), (4u32, args[1])] {
                        if indices[0] >= base
                            && indices[0] < base + 2
                            && indices[1] >= base
                            && indices[1] < base + 2
                            && indices[2] == indices[0] + 2
                            && indices[3] == indices[1] + 2
                        {
                            let q0 = (indices[0] - base) as u8;
                            let q1 = (indices[1] - base) as u8;
                            let imm8 = (q0 * 2)
                                | ((q0 * 2 + 1) << 2)
                                | ((q1 * 2) << 4)
                                | ((q1 * 2 + 1) << 6);
                            self.builder.push_statement(StatementKind::Assign(
                                destination,
                                Rvalue::SimdWide {
                                    bits: 256,
                                    op: kfrc_body::Simd128Op::Pshufd(imm8),
                                    args: vec![src_arg],
                                },
                            ));
                            return Ok(());
                        }
                    }
                }
            } else if total_bits == 128 {
                if input.bits == 32 && indices.len() == 4 {
                    for (base, src_arg) in [(0u32, args[0]), (4u32, args[1])] {
                        if indices.iter().all(|&idx| idx >= base && idx < base + 4) {
                            let imm8 = ((indices[0] - base) as u8)
                                | (((indices[1] - base) as u8) << 2)
                                | (((indices[2] - base) as u8) << 4)
                                | (((indices[3] - base) as u8) << 6);
                            let vec128_id = self.simd_vec128_ty_id();
                            let src_c = self.simd_read_chunks_128(src_arg, input, 1);
                            let res = self.intrinsic_temp_id(
                                vec128_id,
                                Rvalue::Simd128(
                                    kfrc_body::Simd128Op::Pshufd(imm8),
                                    vec![src_c[0]],
                                ),
                            );
                            return self.simd_write_chunks_128(destination, result, &[res]);
                        }
                    }
                } else if input.bits == 64 && indices.len() == 2 {
                    let unpack = match [indices[0], indices[1]] {
                        [0, 2] => Some((kfrc_body::Simd128Op::PunpcklQdq, args[0], args[1])),
                        [2, 0] => Some((kfrc_body::Simd128Op::PunpcklQdq, args[1], args[0])),
                        [1, 3] => Some((kfrc_body::Simd128Op::PunpckhQdq, args[0], args[1])),
                        [3, 1] => Some((kfrc_body::Simd128Op::PunpckhQdq, args[1], args[0])),
                        _ => None,
                    };
                    if let Some((op, a, b)) = unpack {
                        let vec128_id = self.simd_vec128_ty_id();
                        let a_c = self.simd_read_chunks_128(a, input, 1);
                        let b_c = self.simd_read_chunks_128(b, input, 1);
                        let res = self.intrinsic_temp_id(
                            vec128_id,
                            Rvalue::Simd128(op, vec![a_c[0], b_c[0]]),
                        );
                        return self.simd_write_chunks_128(destination, result, &[res]);
                    }
                    for (base, src_arg) in [(0u32, args[0]), (2u32, args[1])] {
                        if indices[0] >= base
                            && indices[0] < base + 2
                            && indices[1] >= base
                            && indices[1] < base + 2
                        {
                            let q0 = (indices[0] - base) as u8;
                            let q1 = (indices[1] - base) as u8;
                            let imm8 = (q0 * 2)
                                | ((q0 * 2 + 1) << 2)
                                | ((q1 * 2) << 4)
                                | ((q1 * 2 + 1) << 6);
                            let vec128_id = self.simd_vec128_ty_id();
                            let src_c = self.simd_read_chunks_128(src_arg, input, 1);
                            let res = self.intrinsic_temp_id(
                                vec128_id,
                                Rvalue::Simd128(
                                    kfrc_body::Simd128Op::Pshufd(imm8),
                                    vec![src_c[0]],
                                ),
                            );
                            return self.simd_write_chunks_128(destination, result, &[res]);
                        }
                    }
                } else if input.bits == 8 && indices.len() == 16 {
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
                // General 128-bit 64-bit-half shuffle fast path across ANY lane width (`8/16/32/64`,
                // e.g. `sha256::x86_sha::compress` `_mm_blend_epi16` on `i16x8` `[0,1,2,3, 12,13,14,15]`):
                let half_lanes = (input.lanes / 2) as usize;
                if half_lanes > 0 && indices.len() == half_lanes * 2 {
                    let match_half = |slice: &[u32]| -> Option<(usize, u8)> {
                        let base = slice[0] as usize;
                        if base % half_lanes != 0 {
                            return None;
                        }
                        let q = base / half_lanes;
                        if q >= 4 {
                            return None;
                        }
                        if slice
                            .iter()
                            .enumerate()
                            .all(|(i, &idx)| idx as usize == base + i)
                        {
                            Some((q / 2, (q % 2) as u8))
                        } else {
                            None
                        }
                    };
                    if let (Some((lo_arg, lo_h)), Some((hi_arg, hi_h))) = (
                        match_half(&indices[..half_lanes]),
                        match_half(&indices[half_lanes..]),
                    ) {
                        let vec128_id = self.simd_vec128_ty_id();
                        let res = if lo_arg == hi_arg {
                            let src_c = self.simd_read_chunks_128(args[lo_arg], input, 1);
                            let imm8 = (lo_h * 2)
                                | ((lo_h * 2 + 1) << 2)
                                | ((hi_h * 2) << 4)
                                | ((hi_h * 2 + 1) << 6);
                            self.intrinsic_temp_id(
                                vec128_id,
                                Rvalue::Simd128(
                                    kfrc_body::Simd128Op::Pshufd(imm8),
                                    vec![src_c[0]],
                                ),
                            )
                        } else {
                            let a_c = self.simd_read_chunks_128(args[lo_arg], input, 1);
                            let b_c = self.simd_read_chunks_128(args[hi_arg], input, 1);
                            match (lo_h, hi_h) {
                                (0, 0) => self.intrinsic_temp_id(
                                    vec128_id,
                                    Rvalue::Simd128(
                                        kfrc_body::Simd128Op::PunpcklQdq,
                                        vec![a_c[0], b_c[0]],
                                    ),
                                ),
                                (1, 1) => self.intrinsic_temp_id(
                                    vec128_id,
                                    Rvalue::Simd128(
                                        kfrc_body::Simd128Op::PunpckhQdq,
                                        vec![a_c[0], b_c[0]],
                                    ),
                                ),
                                (0, 1) => {
                                    let b_hi = self.intrinsic_temp_id(
                                        vec128_id,
                                        Rvalue::Simd128(
                                            kfrc_body::Simd128Op::Pshufd(0xEE),
                                            vec![b_c[0]],
                                        ),
                                    );
                                    self.intrinsic_temp_id(
                                        vec128_id,
                                        Rvalue::Simd128(
                                            kfrc_body::Simd128Op::PunpcklQdq,
                                            vec![a_c[0], b_hi],
                                        ),
                                    )
                                }
                                _ => {
                                    let b_lo = self.intrinsic_temp_id(
                                        vec128_id,
                                        Rvalue::Simd128(
                                            kfrc_body::Simd128Op::Pshufd(0x44),
                                            vec![b_c[0]],
                                        ),
                                    );
                                    self.intrinsic_temp_id(
                                        vec128_id,
                                        Rvalue::Simd128(
                                            kfrc_body::Simd128Op::PunpckhQdq,
                                            vec![a_c[0], b_lo],
                                        ),
                                    )
                                }
                            }
                        };
                        return self.simd_write_chunks_128(destination, result, &[res]);
                    }
                }
            }
        }
        // P5: Contiguous sub-vector slice fast path (e.g. `half` `_mm_cvtph_ps` `f16x8 -> f16x4`
        // with `indices == [0, 1, 2, 3]` or `[4, 5, 6, 7]`): copy directly via a single aligned
        // 8-byte `u64` or 16-byte Bank-1 `Vec128` chunk instead of scalar lane-by-lane STLF copies.
        if !indices.is_empty() {
            let start = u64::from(indices[0]);
            let is_contig = indices
                .iter()
                .enumerate()
                .all(|(i, &idx)| u64::from(idx) == start + i as u64);
            let elem_bytes = u64::from(input.bits) / 8;
            let input_bytes = input.lanes.saturating_mul(elem_bytes);
            let result_bytes = result.lanes.saturating_mul(elem_bytes);
            let from_arg0 = is_contig && start + result.lanes <= input.lanes;
            let from_arg1 = is_contig
                && start >= input.lanes
                && start + result.lanes <= input.lanes.saturating_mul(2);
            if from_arg0 || from_arg1 {
                let src_arg = if from_arg0 { args[0] } else { args[1] };
                let lane_off = if from_arg0 { start } else { start - input.lanes };
                let byte_off = lane_off.saturating_mul(elem_bytes);
                if result_bytes == 16
                    && byte_off % 16 == 0
                    && let Some(chunks_in) = Self::simd_chunks_128_count(input)
                {
                    let chunk_idx = (byte_off / 16) as usize;
                    if chunk_idx < chunks_in {
                        // A whole 128-bit lane can be read from the original
                        // register. Keep the source width for ISA checks and
                        // register allocation; only the result is narrow.
                        let bits = (chunks_in * 128) as u16;
                        if self.cfg_supports_simd_wide(bits)
                            && !kfrc_cfg::PassEnv::get().is_disabled("simd_lane_view")
                        {
                            self.builder.push_statement(StatementKind::Assign(
                                destination,
                                Rvalue::SimdWide {
                                    bits,
                                    op: kfrc_body::Simd128Op::Extract128(chunk_idx as u8),
                                    args: vec![src_arg],
                                },
                            ));
                            return Ok(());
                        }
                        let chunks = self.simd_read_chunks_128(src_arg, input, chunks_in);
                        return self.simd_write_chunks_128(destination, result, &[chunks[chunk_idx]]);
                    }
                } else if result_bytes == 8
                    && input_bytes >= 8
                    && input_bytes % 8 == 0
                    && byte_off % 8 == 0
                {
                    let n_u64 = input_bytes / 8;
                    let word_idx = byte_off / 8;
                    let snapshot = self.intrinsic_temp(input.ty, Rvalue::Use(src_arg));
                    let Operand::Copy(snapshot_place) = snapshot else {
                        unreachable!()
                    };
                    let u64_ty = self.tcx.types.u64;
                    let src_raw = self.intrinsic_temp(
                        Ty::new_mut_ptr(self.tcx, input.ty),
                        Rvalue::RawPointer(Mutability::Mut, snapshot_place),
                    );
                    let src_arr_ty = Ty::new_array(self.tcx, u64_ty, n_u64);
                    let src_arr_ptr_ty = Ty::new_mut_ptr(self.tcx, src_arr_ty);
                    let src_arr_ptr_id = self.ty(src_arr_ptr_ty);
                    let src_arr_ptr = self.intrinsic_temp(
                        src_arr_ptr_ty,
                        Rvalue::Cast(CastKind::PtrToPtr, src_raw, src_arr_ptr_id),
                    );
                    let Operand::Copy(src_arr_ptr_place) = src_arr_ptr else {
                        unreachable!()
                    };
                    let src_word_place = Place {
                        local: src_arr_ptr_place.local,
                        projection: self.builder.add_projection(vec![
                            ProjectionElem::Deref,
                            ProjectionElem::ConstantIndex {
                                offset: word_idx,
                                min_length: n_u64,
                                from_end: false,
                            },
                        ]),
                    };
                    let word_val = self.intrinsic_temp(u64_ty, Rvalue::Use(Operand::Copy(src_word_place)));
                    let dst_raw = self.intrinsic_temp(
                        Ty::new_mut_ptr(self.tcx, result.ty),
                        Rvalue::RawPointer(Mutability::Mut, destination),
                    );
                    let dst_u64_ptr_ty = Ty::new_mut_ptr(self.tcx, u64_ty);
                    let dst_u64_ptr_id = self.ty(dst_u64_ptr_ty);
                    let dst_u64_ptr = self.intrinsic_temp(
                        dst_u64_ptr_ty,
                        Rvalue::Cast(CastKind::PtrToPtr, dst_raw, dst_u64_ptr_id),
                    );
                    let Operand::Copy(dst_u64_ptr_place) = dst_u64_ptr else {
                        unreachable!()
                    };
                    let dst_word_place = Place {
                        local: dst_u64_ptr_place.local,
                        projection: self.builder.add_projection(vec![ProjectionElem::Deref]),
                    };
                    self.builder
                        .push_statement(StatementKind::Assign(dst_word_place, Rvalue::Use(word_val)));
                    return Ok(());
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
