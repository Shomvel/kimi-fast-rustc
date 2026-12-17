//! Constant-index SIMD shuffle and dynamic lane access.

use super::*;
use rustc_abi::Size;
use rustc_middle::mir::interpret::alloc_range;

use kfrc_body::Simd128Op::{self, *};

/// Source indices refer to whole inputs. A cross-input, mixed-half
/// unpack on SSE needs one extra shuffle of the right operand.
enum Shuffle {
    Unary(Simd128Op, usize),
    Binary(Simd128Op, usize, usize),
    Mixed(Simd128Op, usize, usize, u8),
}

fn halves(indices: &[u32]) -> Option<(usize, usize)> {
    let len = indices.len() / 2;
    if len == 0 || indices.len() != 2 * len {
        return None;
    }
    let select = |part: &[u32]| {
        let base = part[0] as usize;
        (base.is_multiple_of(len)
            && base / len < 4
            && part
                .iter()
                .enumerate()
                .all(|(i, &x)| x as usize == base + i))
        .then_some(base / len)
    };
    Some((select(&indices[..len])?, select(&indices[len..])?))
}

/// Match one 128-bit lane. A YMM operation must repeat the *same*
/// permutation in its upper lane. Whole-lane permutations have priority.
fn native_shuffle(bits: u64, indices: &[u32], wide: bool, align: bool) -> Option<Shuffle> {
    use Shuffle::*;
    let lanes = indices.len() as u32;
    let lane = if wide {
        if let Some((lo, hi)) = halves(indices) {
            return Some(Binary(Perm2x128((lo | hi << 4) as u8), 0, 1));
        }
        let (lo, hi) = indices.split_at(indices.len() / 2);
        if !lo
            .iter()
            .zip(hi)
            .all(|(&a, &b)| a.checked_add(lo.len() as u32) == Some(b))
        {
            return None;
        }
        lo
    } else {
        indices
    };

    // PALIGNR concatenates high:low before shifting by bytes.
    if bits == 8 && align {
        for src in 0..2 {
            let low = src * lanes;
            let high = lanes - low;
            if let Some(shift @ 0..=15) = lane[0].checked_sub(low)
                && lane.iter().enumerate().all(|(i, &x)| {
                    let k = i as u32 + shift;
                    x == if k < 16 { low + k } else { high + k - 16 }
                })
            {
                return Some(Binary(Palignr(shift as u8), 1 - src as usize, src as usize));
            }
        }
    }

    if bits == 32 {
        for src in 0..2 {
            let base = src * lanes;
            if lane.iter().all(|&x| (base..base + 4).contains(&x)) {
                let imm = lane
                    .iter()
                    .rev()
                    .fold(0, |acc, &x| (acc << 2) | (x - base) as u8);
                return Some(Unary(Pshufd(imm), src as usize));
            }
        }
    }

    // Recognize aligned 64-bit halves even for narrower SSE elements.
    // YMM admits just the per-lane u64 cases supported by the backend.
    let (lo, hi) = if wide {
        if bits != 64 {
            return None;
        }
        let q = |i: u32| match i {
            0 | 1 => Some(i as usize),
            4 | 5 => Some(i as usize - 2),
            _ => None,
        };
        (q(lane[0])?, q(lane[1])?)
    } else {
        halves(lane)?
    };
    let (a, b) = (lo / 2, hi / 2);
    let pair = |q: usize| if q % 2 == 0 { 0x4u8 } else { 0xe };
    if a == b {
        return Some(Unary(Pshufd(pair(lo) | pair(hi) << 4), a));
    }
    let op = if lo % 2 == 0 { PunpcklQdq } else { PunpckhQdq };
    if lo % 2 == hi % 2 {
        Some(Binary(op, a, b))
    } else if !wide {
        Some(Mixed(op, a, b, pair(hi) * 0x11))
    } else {
        None
    }
}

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
        if input.lanes == result.lanes {
            let bits = input.lanes.saturating_mul(input.bits);
            let wide = bits == 256 && self.cfg_supports_simd_wide(256);
            if wide || bits == 128 {
                let align =
                    wide || (input.bits == 8 && self.effective_target_features().has_ssse3());
                if let Some(plan) = native_shuffle(input.bits, &indices, wide, align) {
                    let (op, mut operands, rhs_shuffle) = match plan {
                        Shuffle::Unary(op, a) => (op, vec![args[a]], None),
                        Shuffle::Binary(op, a, b) => (op, vec![args[a], args[b]], None),
                        Shuffle::Mixed(op, a, b, imm) => (op, vec![args[a], args[b]], Some(imm)),
                    };
                    if wide {
                        self.builder.assign(
                            destination,
                            Rvalue::SimdWide {
                                bits: 256,
                                op,
                                args: operands,
                            },
                        );
                        return Ok(());
                    }
                    let ty = self.simd_vec128_ty_id();
                    for arg in &mut operands {
                        *arg = self.simd_read_chunks_128(*arg, 1)[0];
                    }
                    if let Some(imm) = rhs_shuffle {
                        operands[1] = self
                            .intrinsic_temp_id(ty, Rvalue::Simd128(Pshufd(imm), vec![operands[1]]));
                    }
                    let result_chunk = self.intrinsic_temp_id(ty, Rvalue::Simd128(op, operands));
                    return self.simd_write_chunks_128(destination, result, &[result_chunk]);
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
                let lane_off = if from_arg0 {
                    start
                } else {
                    start - input.lanes
                };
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
                            self.builder.assign(
                                destination,
                                Rvalue::SimdWide {
                                    bits,
                                    op: kfrc_body::Simd128Op::Extract128(chunk_idx as u8),
                                    args: vec![src_arg],
                                },
                            );
                            return Ok(());
                        }
                        let chunks = self.simd_read_chunks_128(src_arg, chunks_in);
                        return self.simd_write_chunks_128(
                            destination,
                            result,
                            &[chunks[chunk_idx]],
                        );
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
                    let word_val =
                        self.intrinsic_temp(u64_ty, Rvalue::Use(Operand::Copy(src_word_place)));
                    let dst_raw = self.intrinsic_temp(
                        Ty::new_mut_ptr(self.tcx, result.ty),
                        Rvalue::RawPointer(Mutability::Mut, destination),
                    );
                    let dst_word_place = self.intrinsic_deref(dst_raw, u64_ty);
                    self.builder.assign(dst_word_place, Rvalue::Use(word_val));
                    return Ok(());
                }
            }
        }
        // Pure bit-copy lane shuffle: reinterpret `f16` elements as `u16` so hardware F16C
        // helpers (`_mm_cvtph_ps`) never materialize unsupported scalar `f16` IR values (L20).
        let (read_input, write_result) =
            if matches!(input.element.kind(), ty::Float(ty::FloatTy::F16)) {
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
            self.builder.assign(lane, Rvalue::Use(value));
            self.builder
                .assign(destination, Rvalue::Use(Operand::Copy(snapshot)));
        } else {
            self.builder
                .assign(destination, Rvalue::Use(Operand::Copy(lane)));
        }
        Ok(())
    }
}
