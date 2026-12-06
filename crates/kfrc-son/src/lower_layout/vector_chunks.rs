//! SIMD integer vectors (16, 32, or 64 bytes) stay packed as 1, 2, or 4 `u128`
//! SSA chunks instead of exploding into 16/32/64 scalar byte leaves.
//!
//! This avoids store-to-load forwarding stalls and makes representation-preserving
//! transmutes (`__m256i <-> i8x32`, `__m128i <-> u128`, `i8x32 <-> [u128; 2]`)
//! zero-cost pure SSA identities.

use super::*;

impl LayoutLowering<'_> {
    /// Returns the number of 16-byte `u128` chunks (1, 2, or 4) when `ty` is an
    /// integer-element SIMD vector of 16, 32, or 64 bytes.
    pub(super) fn vector_chunk_count(&self, ty: TyId) -> Option<usize> {
        let vec = self.graph.oracle.semantic().vector_layout(ty)?;
        if !matches!(self.graph.oracle.shape(vec.element), TypeShape::Int { .. }) {
            return None;
        }
        let size = self.graph.oracle.size_align(ty)?.size;
        match size {
            16 => Some(1),
            32 => Some(2),
            64 => Some(4),
            _ => None,
        }
    }

    pub(super) fn u128_type(&mut self) -> TyId {
        self.graph.oracle.intern(
            TypeShape::Int {
                width: IntegerWidth::W128,
                signed: false,
            },
            Some(SizeAlign {
                size: 16,
                align: 16,
            }),
        )
    }

    fn unsigned_int_type(&mut self, bytes: u64) -> Option<TyId> {
        let width = match bytes {
            1 => IntegerWidth::W8,
            2 => IntegerWidth::W16,
            4 => IntegerWidth::W32,
            8 => IntegerWidth::W64,
            16 => IntegerWidth::W128,
            _ => return None,
        };
        Some(self.graph.oracle.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(SizeAlign {
                size: bytes,
                align: bytes.min(16),
            }),
        ))
    }

    fn zero_extend_to_u128(&mut self, node: NodeId, ty: TyId, bytes: u64) -> Result<NodeId, LayoutError> {
        let u128_ty = self.u128_type();
        if ty == u128_ty {
            return Ok(node);
        }
        let unsigned_src = match self.graph.oracle.shape(ty) {
            TypeShape::Int { signed: true, .. } if bytes < 16 => {
                let uty = self
                    .unsigned_int_type(bytes)
                    .ok_or_else(|| LayoutError::Malformed("unsupported vector lane width".into()))?;
                self.graph.add_node(
                    Opcode::IntCast,
                    NodeId::NONE,
                    &[node],
                    0,
                    ValueType::Rust(uty),
                )
            }
            TypeShape::Int { .. } | TypeShape::Bool | TypeShape::Char => node,
            _ => {
                return Err(LayoutError::Unsupported(format!(
                    "non-integer leaf in chunked vector: {}",
                    self.graph.oracle.describe(ty)
                )));
            }
        };
        Ok(self.graph.add_node(
            Opcode::IntCast,
            NodeId::NONE,
            &[unsigned_src],
            0,
            ValueType::Rust(u128_ty),
        ))
    }

    pub(super) fn decode_vector_chunks(
        &mut self,
        address: NodeId,
        ty: TyId,
        chunks: usize,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> Result<Value, LayoutError> {
        let u128_ty = self.u128_type();
        let mut values = Vec::with_capacity(chunks);
        for i in 0..chunks {
            let chunk_addr = self.field_address(address, (i as u64) * 16, u128_ty);
            values.push(self.load(chunk_addr, u128_ty, control, effect));
        }
        Ok(Value {
            ty,
            parts: Parts::VectorChunks(values),
        })
    }

    pub(super) fn encode_vector_chunks(
        &mut self,
        chunks: &[NodeId],
        address: NodeId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) {
        let u128_ty = self.u128_type();
        for (i, &chunk) in chunks.iter().enumerate() {
            let chunk_addr = self.field_address(address, (i as u64) * 16, u128_ty);
            self.store(chunk_addr, chunk, control, effect);
        }
    }

    pub(super) fn can_pack_vector_value(value: &Value) -> bool {
        match &value.parts {
            Parts::Omitted | Parts::Scalar(_) | Parts::VectorChunks(_) => true,
            Parts::Fields(values) => values.iter().all(Self::can_pack_vector_value),
            Parts::Repeat {
                element, overrides, ..
            } => {
                Self::can_pack_vector_value(element)
                    && overrides.values().all(Self::can_pack_vector_value)
            }
            _ => false,
        }
    }

    pub(super) fn pack_vector_aggregate(
        &mut self,
        ty: TyId,
        chunk_count: usize,
        inputs: &[Value],
    ) -> Result<Value, LayoutError> {
        let u128_ty = self.u128_type();
        let mut acc: Vec<Option<NodeId>> = vec![None; chunk_count];
        let fields = self.fields(ty, None)?;
        if fields.len() != inputs.len() {
            return Err(LayoutError::Malformed(
                "vector Aggregate field count mismatch".into(),
            ));
        }
        for (value, field) in inputs.iter().zip(fields) {
            self.pack_value_into_chunks(value, field.offset, &mut acc)?;
        }
        let chunks = acc
            .into_iter()
            .map(|c| c.unwrap_or_else(|| self.graph.add_constant(0, u128_ty)))
            .collect();
        Ok(Value {
            ty,
            parts: Parts::VectorChunks(chunks),
        })
    }

    fn pack_value_into_chunks(
        &mut self,
        value: &Value,
        offset: u64,
        acc: &mut [Option<NodeId>],
    ) -> Result<(), LayoutError> {
        match &value.parts {
            Parts::Omitted => Ok(()),
            Parts::Scalar(node) => {
                let size = self
                    .graph
                    .oracle
                    .size_align(value.ty)
                    .ok_or_else(|| LayoutError::Unsupported("unsized vector field".into()))?
                    .size;
                if size == 0 {
                    return Ok(());
                }
                let chunk_idx = (offset / 16) as usize;
                let byte_in_chunk = offset % 16;
                if chunk_idx >= acc.len() || byte_in_chunk + size > 16 {
                    return Err(LayoutError::Malformed(
                        "vector field crosses 16-byte chunk boundary".into(),
                    ));
                }
                let u128_ty = self.u128_type();
                let mut bits = self.zero_extend_to_u128(*node, value.ty, size)?;
                if byte_in_chunk != 0 {
                    let shift = self.graph.add_constant(u128::from(byte_in_chunk * 8), u128_ty);
                    bits = self.graph.add_node(
                        Opcode::ShiftLeft,
                        NodeId::NONE,
                        &[bits, shift],
                        0,
                        ValueType::Rust(u128_ty),
                    );
                }
                acc[chunk_idx] = Some(match acc[chunk_idx] {
                    None => bits,
                    Some(prev) => self.graph.add_node(
                        Opcode::BitOr,
                        NodeId::NONE,
                        &[prev, bits],
                        0,
                        ValueType::Rust(u128_ty),
                    ),
                });
                Ok(())
            }
            Parts::Fields(values) => {
                let fields = self.fields(value.ty, None)?;
                if fields.len() != values.len() {
                    return Err(LayoutError::Malformed(
                        "nested vector field count mismatch".into(),
                    ));
                }
                for (child, field) in values.iter().zip(fields) {
                    self.pack_value_into_chunks(child, offset + field.offset, acc)?;
                }
                Ok(())
            }
            Parts::Repeat {
                element,
                count,
                overrides,
            } => {
                let stride = self
                    .graph
                    .oracle
                    .size_align(element.ty)
                    .ok_or_else(|| LayoutError::Unsupported("unsized Repeat element".into()))?
                    .size;
                for index in 0..*count {
                    let item = u32::try_from(index)
                        .ok()
                        .and_then(|i| overrides.get(&i))
                        .unwrap_or(element);
                    self.pack_value_into_chunks(item, offset + index * stride, acc)?;
                }
                Ok(())
            }
            Parts::VectorChunks(chunks) => {
                let start = (offset / 16) as usize;
                if offset % 16 != 0 || start + chunks.len() > acc.len() {
                    return Err(LayoutError::Malformed(
                        "nested vector chunk misaligned".into(),
                    ));
                }
                for (i, &c) in chunks.iter().enumerate() {
                    acc[start + i] = Some(c);
                }
                Ok(())
            }
            _ => Err(LayoutError::Unsupported(
                "non-scalar part inside chunked vector aggregate".into(),
            )),
        }
    }

    pub(super) fn extract_vector_field(
        &mut self,
        base_ty: TyId,
        chunks: &[NodeId],
        index: u32,
    ) -> Result<Value, LayoutError> {
        let fields = self.fields(base_ty, None)?;
        let field = fields
            .get(index as usize)
            .ok_or_else(|| LayoutError::Malformed("vector field index out of bounds".into()))?;
        self.extract_value_from_chunks(field.ty, chunks, field.offset)
    }

    fn extract_value_from_chunks(
        &mut self,
        ty: TyId,
        chunks: &[NodeId],
        offset: u64,
    ) -> Result<Value, LayoutError> {
        if let Some(sub_chunks) = self.vector_chunk_count(ty) {
            let start = (offset / 16) as usize;
            if offset % 16 == 0 && start + sub_chunks <= chunks.len() {
                return Ok(Value {
                    ty,
                    parts: Parts::VectorChunks(chunks[start..start + sub_chunks].to_vec()),
                });
            }
        }
        if self.composite(ty) {
            let fields = self.fields(ty, None)?;
            let mut values = Vec::with_capacity(fields.len());
            for field in fields {
                values.push(self.extract_value_from_chunks(
                    field.ty,
                    chunks,
                    offset + field.offset,
                )?);
            }
            return Ok(Value {
                ty,
                parts: Parts::Fields(values),
            });
        }
        let size = self
            .graph
            .oracle
            .size_align(ty)
            .ok_or_else(|| LayoutError::Unsupported("unsized vector field".into()))?
            .size;
        if size == 0 {
            return Ok(Value {
                ty,
                parts: Parts::Scalar(self.graph.add_constant(0, ty)),
            });
        }
        let chunk_idx = (offset / 16) as usize;
        let byte_in_chunk = offset % 16;
        if chunk_idx >= chunks.len() || byte_in_chunk + size > 16 {
            return Err(LayoutError::Malformed(
                "vector field extraction crosses 16-byte boundary".into(),
            ));
        }
        let u128_ty = self.u128_type();
        let mut word = chunks[chunk_idx];
        if byte_in_chunk != 0 {
            let shift = self.graph.add_constant(u128::from(byte_in_chunk * 8), u128_ty);
            word = self.graph.add_node(
                Opcode::ShiftRightLogical,
                NodeId::NONE,
                &[word, shift],
                0,
                ValueType::Rust(u128_ty),
            );
        }
        let extracted = if ty == u128_ty {
            word
        } else {
            self.graph.add_node(
                Opcode::IntCast,
                NodeId::NONE,
                &[word],
                0,
                ValueType::Rust(ty),
            )
        };
        Ok(Value {
            ty,
            parts: Parts::Scalar(extracted),
        })
    }

    pub(super) fn insert_vector_field(
        &mut self,
        base_ty: TyId,
        mut chunks: Vec<NodeId>,
        index: u32,
        replacement: Value,
    ) -> Result<Value, LayoutError> {
        let fields = self.fields(base_ty, None)?;
        let field = fields
            .get(index as usize)
            .ok_or_else(|| LayoutError::Malformed("vector InsertField index out of bounds".into()))?;
        self.update_chunks_from_value(&replacement, field.offset, &mut chunks)?;
        Ok(Value {
            ty: base_ty,
            parts: Parts::VectorChunks(chunks),
        })
    }

    fn update_chunks_from_value(
        &mut self,
        value: &Value,
        offset: u64,
        chunks: &mut [NodeId],
    ) -> Result<(), LayoutError> {
        match &value.parts {
            Parts::Omitted => Ok(()),
            Parts::Scalar(node) => {
                let size = self
                    .graph
                    .oracle
                    .size_align(value.ty)
                    .ok_or_else(|| LayoutError::Unsupported("unsized vector field".into()))?
                    .size;
                if size == 0 {
                    return Ok(());
                }
                let chunk_idx = (offset / 16) as usize;
                let byte_in_chunk = offset % 16;
                if chunk_idx >= chunks.len() || byte_in_chunk + size > 16 {
                    return Err(LayoutError::Malformed(
                        "vector field update crosses 16-byte boundary".into(),
                    ));
                }
                let u128_ty = self.u128_type();
                let mut bits = self.zero_extend_to_u128(*node, value.ty, size)?;
                if size == 16 && byte_in_chunk == 0 {
                    chunks[chunk_idx] = bits;
                    return Ok(());
                }
                let bit_shift = byte_in_chunk * 8;
                let raw_mask = (1u128 << (size * 8)) - 1;
                let clear_mask = !(raw_mask << bit_shift);
                let mask_node = self.graph.add_constant(clear_mask, u128_ty);
                let cleared = self.graph.add_node(
                    Opcode::BitAnd,
                    NodeId::NONE,
                    &[chunks[chunk_idx], mask_node],
                    0,
                    ValueType::Rust(u128_ty),
                );
                if bit_shift != 0 {
                    let shift = self.graph.add_constant(u128::from(bit_shift), u128_ty);
                    bits = self.graph.add_node(
                        Opcode::ShiftLeft,
                        NodeId::NONE,
                        &[bits, shift],
                        0,
                        ValueType::Rust(u128_ty),
                    );
                }
                chunks[chunk_idx] = self.graph.add_node(
                    Opcode::BitOr,
                    NodeId::NONE,
                    &[cleared, bits],
                    0,
                    ValueType::Rust(u128_ty),
                );
                Ok(())
            }
            Parts::Fields(values) => {
                let fields = self.fields(value.ty, None)?;
                for (child, field) in values.iter().zip(fields) {
                    self.update_chunks_from_value(child, offset + field.offset, chunks)?;
                }
                Ok(())
            }
            Parts::Repeat {
                element,
                count,
                overrides,
            } => {
                let stride = self
                    .graph
                    .oracle
                    .size_align(element.ty)
                    .ok_or_else(|| LayoutError::Unsupported("unsized Repeat element".into()))?
                    .size;
                for index in 0..*count {
                    let item = u32::try_from(index)
                        .ok()
                        .and_then(|i| overrides.get(&i))
                        .unwrap_or(element);
                    self.update_chunks_from_value(item, offset + index * stride, chunks)?;
                }
                Ok(())
            }
            Parts::VectorChunks(src) => {
                let start = (offset / 16) as usize;
                if offset % 16 != 0 || start + src.len() > chunks.len() {
                    return Err(LayoutError::Malformed(
                        "vector chunk update misaligned".into(),
                    ));
                }
                chunks[start..start + src.len()].copy_from_slice(src);
                Ok(())
            }
            _ => Err(LayoutError::Unsupported(
                "non-scalar part in vector InsertField".into(),
            )),
        }
    }

    fn is_unrestricted_i128(&self, ty: TyId) -> bool {
        matches!(
            self.graph.oracle.shape(ty),
            TypeShape::Int {
                width: IntegerWidth::W128,
                ..
            }
        ) && self.graph.oracle.scalar_validity(ty).is_none()
            && !self.graph.oracle.semantic().is_vector(ty)
    }

    fn is_u128_array(&self, ty: TyId) -> Option<(TyId, usize)> {
        let TypeShape::Array { element, length } = *self.graph.oracle.shape(ty) else {
            return None;
        };
        if !matches!(
            self.graph.oracle.shape(element),
            TypeShape::Int {
                width: IntegerWidth::W128,
                signed: false
            }
        ) || self.graph.oracle.scalar_validity(element).is_some()
            || self.graph.oracle.scalar_validity(ty).is_some()
        {
            return None;
        }
        let len = usize::try_from(length).ok()?;
        matches!(len, 1 | 2 | 4).then_some((element, len))
    }

    /// Zero-cost SSA transmutes for chunked SIMD vectors:
    /// - vector <-> vector of same chunk count (`__m256i <-> i8x32`, etc.)
    /// - 16-byte vector <-> `u128`/`i128`
    /// - N*16-byte vector <-> `[u128; N]`
    pub(super) fn transmute_vector_chunks(
        &mut self,
        source: &Value,
        target_ty: TyId,
    ) -> Result<Option<Value>, LayoutError> {
        let u128_ty = self.u128_type();
        if let Parts::VectorChunks(chunks) = &source.parts {
            if self.vector_chunk_count(target_ty) == Some(chunks.len()) {
                return Ok(Some(Value {
                    ty: target_ty,
                    parts: Parts::VectorChunks(chunks.clone()),
                }));
            }
            if chunks.len() == 1 && self.is_unrestricted_i128(target_ty) {
                let scalar = if target_ty == u128_ty {
                    chunks[0]
                } else {
                    self.graph.add_node(
                        Opcode::IntCast,
                        NodeId::NONE,
                        &[chunks[0]],
                        0,
                        ValueType::Rust(target_ty),
                    )
                };
                return Ok(Some(Value {
                    ty: target_ty,
                    parts: Parts::Scalar(scalar),
                }));
            }
            if let Some((elem_ty, len)) = self.is_u128_array(target_ty)
                && len == chunks.len()
            {
                let fields = chunks
                    .iter()
                    .map(|&c| {
                        let s = if elem_ty == u128_ty {
                            c
                        } else {
                            self.graph.add_node(
                                Opcode::IntCast,
                                NodeId::NONE,
                                &[c],
                                0,
                                ValueType::Rust(elem_ty),
                            )
                        };
                        Value {
                            ty: elem_ty,
                            parts: Parts::Scalar(s),
                        }
                    })
                    .collect();
                return Ok(Some(Value {
                    ty: target_ty,
                    parts: Parts::Fields(fields),
                }));
            }
        }
        if let Some(target_chunks) = self.vector_chunk_count(target_ty) {
            if target_chunks == 1
                && self.is_unrestricted_i128(source.ty)
                && let Parts::Scalar(s) = source.parts
            {
                let c0 = if source.ty == u128_ty {
                    s
                } else {
                    self.graph.add_node(
                        Opcode::IntCast,
                        NodeId::NONE,
                        &[s],
                        0,
                        ValueType::Rust(u128_ty),
                    )
                };
                return Ok(Some(Value {
                    ty: target_ty,
                    parts: Parts::VectorChunks(vec![c0]),
                }));
            }
            if let Some((_, len)) = self.is_u128_array(source.ty)
                && len == target_chunks
            {
                let extracted: Option<Vec<NodeId>> = match &source.parts {
                    Parts::Fields(fields) if fields.len() == len => fields
                        .iter()
                        .map(|f| match f.parts {
                            Parts::Scalar(s) => Some(s),
                            _ => None,
                        })
                        .collect(),
                    Parts::Repeat {
                        element,
                        count,
                        overrides,
                    } if *count as usize == len => (0..len)
                        .map(|i| {
                            let item = overrides.get(&(i as u32)).unwrap_or(element);
                            match item.parts {
                                Parts::Scalar(s) => Some(s),
                                _ => None,
                            }
                        })
                        .collect(),
                    _ => None,
                };
                if let Some(raw_chunks) = extracted {
                    let chunks = raw_chunks
                        .into_iter()
                        .map(|s| {
                            if self.graph.value_type(s) == &ValueType::Rust(u128_ty) {
                                s
                            } else {
                                self.graph.add_node(
                                    Opcode::IntCast,
                                    NodeId::NONE,
                                    &[s],
                                    0,
                                    ValueType::Rust(u128_ty),
                                )
                            }
                        })
                        .collect();
                    return Ok(Some(Value {
                        ty: target_ty,
                        parts: Parts::VectorChunks(chunks),
                    }));
                }
            }
        }
        Ok(None)
    }
}
