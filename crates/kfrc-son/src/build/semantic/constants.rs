//! Semantic constant decoding for Body → S-graph construction.
//!
//! Scalar- and address-encoded aggregate constants (single-field wrappers,
//! zero-sized fields, niche/direct enums, tuples, arrays, wide pointers, and
//! `MaybeUninit`) are decoded into pure value constructors (`Aggregate`,
//! `MakeVariant`, `Repeat`, `WidePtr`, `Const`, `SymbolAddress`, `Undefined`,
//! `TransmuteValue`) without weakening verifier contracts or stripping pointer
//! provenance.

use super::*;
use kfrc_body::{ConstantId, FieldLayout, Mutability, TagEncoding};

impl Builder<'_> {
    pub(super) fn semantic_constant(
        &mut self,
        id: ConstantId,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        let constant = self.body.constant(id).clone();
        match constant.kind {
            ConstantKind::ZeroSized | ConstantKind::Function(_) => {
                self.semantic_empty_value(constant.ty)
            }
            ConstantKind::Scalar(bits) => self.semantic_scalar_constant(constant.ty, bits),
            ConstantKind::Address { symbol, addend } => {
                self.semantic_address_constant(constant.ty, &symbol, addend, block, control)
            }
        }
    }

    fn semantic_scalar_constant(&mut self, ty: TyId, bits: u128) -> Result<NodeId, BuildError> {
        match self.graph.oracle.shape(ty) {
            TypeShape::Never => return self.unsupported("uninhabited constant of Never"),
            TypeShape::Float { bits } if !matches!(bits, 32 | 64) => {
                return self.unsupported(format!(
                    "unsupported semantic type {}",
                    self.graph.oracle.describe(ty)
                ));
            }
            TypeShape::Unit => {
                return if bits == 0 {
                    Ok(self.graph.add_constant(0, ty))
                } else {
                    self.unsupported("non-zero unit constant")
                };
            }
            _ => {}
        }
        if self.semantic_scalar(ty) {
            return Ok(self.graph.add_constant(bits, ty));
        }
        let Some(layout) = self.graph.oracle.size_align(ty) else {
            return self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            );
        };
        if layout.size > 16 || (layout.size < 16 && (bits >> (layout.size * 8)) != 0) {
            return self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            );
        }
        if self.can_decode_scalar_aggregate(ty, bits, 0, true) {
            self.emit_decoded_scalar_aggregate(ty, bits, 0)
        } else {
            // Preserve invalid/opaque bit patterns (e.g. MaybeUninit or
            // niche-violating representations) as ConstRepr rather than forging
            // invalid semantic leaves.
            Ok(self.graph.add_repr_constant(bits, ty))
        }
    }

    fn semantic_address_constant(
        &mut self,
        ty: TyId,
        symbol: &str,
        addend: i64,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        if matches!(
            self.graph.oracle.shape(ty),
            TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
        ) && self.semantic_scalar(ty)
            && self.graph.oracle.semantic().thin_pointee(ty).is_some()
        {
            return Ok(self.intern_symbol_address(symbol, addend, ty));
        }
        let Some(layout) = self.graph.oracle.size_align(ty) else {
            return self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            );
        };
        if layout.size != 8 || self.graph.oracle.semantic().is_vector(ty) {
            return self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            );
        }
        if self
            .graph
            .oracle
            .semantic()
            .maybe_uninit_inner(ty)
            .is_some()
        {
            let ptr_ty = self.erased_thin_pointer_type();
            let address = self.intern_symbol_address(symbol, addend, ptr_ty);
            return Ok(self.semantic_transmute(address, ty, block, control));
        }
        if self.graph.oracle.semantic().is_union(ty) {
            return self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            );
        }
        if self.graph.oracle.semantic().is_enum(ty) {
            let Some(enum_layout) = self.graph.oracle.enums.get(&ty).cloned() else {
                return self.unsupported(
                    "representation-encoded aggregate constant requires semantic constant decoding",
                );
            };
            let active = match enum_layout.encoding {
                TagEncoding::Single { variant, .. } => variant,
                TagEncoding::Niche {
                    untagged_variant, ..
                } if enum_layout.tag.is_some_and(|tag| {
                    tag.offset == 0
                        && self
                            .graph
                            .oracle
                            .size_align(tag.ty)
                            .is_some_and(|tag_layout| tag_layout.size == 8)
                }) =>
                {
                    untagged_variant
                }
                _ => {
                    return self.unsupported(
                        "representation-encoded aggregate constant requires semantic constant decoding",
                    );
                }
            };
            if self
                .graph
                .oracle
                .semantic()
                .inhabited_variants(ty)
                .is_some_and(|variants| !variants.contains(&active))
            {
                return self.unsupported(
                    "representation-encoded aggregate constant requires semantic constant decoding",
                );
            }
            let Some(fields) = self
                .graph
                .oracle
                .aggregates
                .get(&ty)
                .and_then(|aggregate| aggregate.variants.get(active as usize))
                .cloned()
            else {
                return self.unsupported(
                    "representation-encoded aggregate constant requires semantic constant decoding",
                );
            };
            let values =
                self.decode_address_fields(&fields, symbol, addend, block, control)?;
            return Ok(self.graph.add_node(
                Opcode::MakeVariant,
                NodeId::NONE,
                &values,
                active,
                ValueType::Rust(ty),
            ));
        }
        match self.graph.oracle.shape(ty).clone() {
            TypeShape::Array { element, length: 1 } => {
                if self
                    .graph
                    .oracle
                    .size_align(element)
                    .is_none_or(|elem| elem.size != 8)
                {
                    return self.unsupported(
                        "representation-encoded aggregate constant requires semantic constant decoding",
                    );
                }
                let value =
                    self.semantic_address_constant(element, symbol, addend, block, control)?;
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &[value],
                    0,
                    ValueType::Rust(ty),
                ))
            }
            TypeShape::Tuple(_) | TypeShape::Adt { .. } => {
                let Some(fields) = self.product_field_layouts(ty) else {
                    return self.unsupported(
                        "representation-encoded aggregate constant requires semantic constant decoding",
                    );
                };
                let values =
                    self.decode_address_fields(&fields, symbol, addend, block, control)?;
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            _ => self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            ),
        }
    }

    fn decode_address_fields(
        &mut self,
        fields: &[FieldLayout],
        symbol: &str,
        addend: i64,
        block: usize,
        control: &mut NodeId,
    ) -> Result<Vec<NodeId>, BuildError> {
        let mut active_field = None;
        for (index, field) in fields.iter().enumerate() {
            let Some(layout) = self.graph.oracle.size_align(field.ty) else {
                return self.unsupported(
                    "representation-encoded aggregate constant requires semantic constant decoding",
                );
            };
            if layout.size == 0 {
                continue;
            }
            if active_field.is_some() || field.offset != 0 || layout.size != 8 {
                return self.unsupported(
                    "representation-encoded aggregate constant requires semantic constant decoding",
                );
            }
            active_field = Some(index);
        }
        let Some(active_index) = active_field else {
            return self.unsupported(
                "representation-encoded aggregate constant requires semantic constant decoding",
            );
        };
        let mut values = Vec::with_capacity(fields.len());
        for (index, field) in fields.iter().enumerate() {
            if index == active_index {
                values.push(self.semantic_address_constant(
                    field.ty, symbol, addend, block, control,
                )?);
            } else {
                values.push(self.semantic_empty_value(field.ty)?);
            }
        }
        Ok(values)
    }

    fn intern_symbol_address(&mut self, symbol: &str, addend: i64, ty: TyId) -> NodeId {
        let index = self
            .graph
            .symbols
            .iter()
            .position(|(existing_symbol, existing_addend)| {
                existing_symbol == symbol && *existing_addend == addend
            })
            .unwrap_or_else(|| {
                self.graph.symbols.push((symbol.to_owned(), addend));
                self.graph.symbols.len() - 1
            });
        self.graph.add_node(
            Opcode::SymbolAddress,
            NodeId::NONE,
            &[],
            index as u32,
            ValueType::Rust(ty),
        )
    }

    fn erased_thin_pointer_type(&mut self) -> TyId {
        let unit = self
            .graph
            .oracle
            .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        self.graph.oracle.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: unit,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        )
    }

    fn product_field_layouts(&self, ty: TyId) -> Option<Vec<FieldLayout>> {
        if let Some(aggregate) = self.graph.oracle.aggregates.get(&ty) {
            let expected = self.graph.oracle.semantic().field_count(ty, None)?;
            if aggregate.fields.len() as u64 == expected {
                return Some(aggregate.fields.clone());
            }
        }
        if let TypeShape::Tuple(fields) = self.graph.oracle.shape(ty) {
            let ty_size = self.graph.oracle.size_align(ty)?.size;
            let mut non_zero = 0usize;
            let mut layouts = Vec::with_capacity(fields.len());
            for &field_ty in fields {
                let size = self.graph.oracle.size_align(field_ty)?.size;
                if size != 0 {
                    non_zero += 1;
                    if non_zero > 1 || size != ty_size {
                        return None;
                    }
                }
                layouts.push(FieldLayout {
                    ty: field_ty,
                    offset: 0,
                });
            }
            return Some(layouts);
        }
        None
    }

    fn can_build_empty_value(&self, ty: TyId) -> bool {
        let semantic = self.graph.oracle.semantic();
        if semantic.maybe_uninit_inner(ty).is_some() {
            return true;
        }
        if semantic.is_union(ty) || semantic.is_vector(ty) {
            return false;
        }
        match semantic.shape(ty) {
            TypeShape::Unit | TypeShape::FunctionItem { .. } => true,
            TypeShape::Array { element, length } => {
                *length == 0 || self.can_build_empty_value(*element)
            }
            TypeShape::Tuple(_) | TypeShape::Adt { .. } => {
                let variant = if semantic.is_enum(ty) {
                    match semantic.inhabited_variants(ty) {
                        Some([variant]) => Some(*variant),
                        None if semantic.variant_count(ty) == Some(1) => Some(0),
                        _ => return false,
                    }
                } else {
                    None
                };
                let Some(fields) = semantic.field_types(ty, variant) else {
                    return false;
                };
                fields
                    .into_iter()
                    .all(|field| self.can_build_empty_value(field))
            }
            _ => false,
        }
    }

    fn can_decode_scalar_aggregate(
        &self,
        ty: TyId,
        bits: u128,
        offset: u64,
        top_level: bool,
    ) -> bool {
        let Some(layout) = self.graph.oracle.size_align(ty) else {
            return false;
        };
        if layout.size > 16 || offset.checked_add(layout.size).is_none_or(|end| end > 16) {
            return false;
        }
        let semantic = self.graph.oracle.semantic();
        if semantic.maybe_uninit_inner(ty).is_some() {
            // Keep top-level non-empty MaybeUninit as ConstRepr, while allowing
            // nested MaybeUninit fields to decode to ConstRepr/Undefined.
            return !top_level || layout.size == 0;
        }
        if semantic.is_union(ty) || semantic.is_vector(ty) {
            return false;
        }
        if layout.size == 0 {
            return self.can_build_empty_value(ty);
        }
        if let Some(range) = self.graph.oracle.scalar_valid_range(ty) {
            if u64::from(range.bits()) != layout.size * 8 {
                return false;
            }
            let Some(extracted) = extract_bits(bits, offset, layout.size) else {
                return false;
            };
            if !range.contains(extracted) {
                return false;
            }
        }
        if semantic.is_enum(ty) {
            let Some(active) = self.decode_enum_variant(ty, bits, offset) else {
                return false;
            };
            let Some(fields) = self
                .graph
                .oracle
                .aggregates
                .get(&ty)
                .and_then(|aggregate| aggregate.variants.get(active as usize))
            else {
                return false;
            };
            return fields.iter().all(|field| {
                self.can_decode_scalar_aggregate(field.ty, bits, offset + field.offset, false)
            });
        }
        match semantic.shape(ty) {
            TypeShape::Unit | TypeShape::FunctionItem { .. } => false,
            TypeShape::Bool => extract_bits(bits, offset, 1).is_some_and(|v| v <= 1),
            TypeShape::Char => extract_bits(bits, offset, 4)
                .and_then(|v| u32::try_from(v).ok())
                .and_then(char::from_u32)
                .is_some(),
            TypeShape::Int { width, .. } => layout.size == u64::from(width.bits(64)) / 8,
            TypeShape::Float { bits: 32 } => layout.size == 4,
            TypeShape::Float { bits: 64 } => layout.size == 8,
            TypeShape::Reference { .. } | TypeShape::RawPointer { .. } => {
                if !semantic.is_product(ty) {
                    layout.size == 8 && semantic.thin_pointee(ty).is_some()
                } else {
                    let Some(fields) = self.product_field_layouts(ty) else {
                        return false;
                    };
                    fields.len() == 2
                        && fields.iter().all(|field| {
                            self.can_decode_scalar_aggregate(
                                field.ty,
                                bits,
                                offset + field.offset,
                                false,
                            )
                        })
                }
            }
            TypeShape::Array { element, length } => {
                if *length == 0 {
                    return true;
                }
                let Some(elem_layout) = self.graph.oracle.size_align(*element) else {
                    return false;
                };
                if elem_layout.size == 0 {
                    return self.can_build_empty_value(*element);
                }
                if length.checked_mul(elem_layout.size) != Some(layout.size) {
                    return false;
                }
                (0..*length).all(|index| {
                    self.can_decode_scalar_aggregate(
                        *element,
                        bits,
                        offset + index * elem_layout.size,
                        false,
                    )
                })
            }
            TypeShape::Tuple(_) | TypeShape::Adt { .. } => {
                let Some(fields) = self.product_field_layouts(ty) else {
                    return false;
                };
                fields.iter().all(|field| {
                    self.can_decode_scalar_aggregate(field.ty, bits, offset + field.offset, false)
                })
            }
            _ => false,
        }
    }

    fn emit_decoded_scalar_aggregate(
        &mut self,
        ty: TyId,
        bits: u128,
        offset: u64,
    ) -> Result<NodeId, BuildError> {
        let layout = self
            .graph
            .oracle
            .size_align(ty)
            .expect("validated layout");
        if self
            .graph
            .oracle
            .semantic()
            .maybe_uninit_inner(ty)
            .is_some()
        {
            if layout.size == 0 {
                return Ok(self.graph.add_node(
                    Opcode::Undefined,
                    NodeId::NONE,
                    &[],
                    0,
                    ValueType::Rust(ty),
                ));
            }
            let extracted = extract_bits(bits, offset, layout.size).expect("validated slice");
            return Ok(self.graph.add_repr_constant(extracted, ty));
        }
        if layout.size == 0 {
            return self.semantic_empty_value(ty);
        }
        if self.graph.oracle.semantic().is_enum(ty) {
            let active = self
                .decode_enum_variant(ty, bits, offset)
                .expect("validated enum variant");
            let fields = self
                .graph
                .oracle
                .aggregates
                .get(&ty)
                .and_then(|aggregate| aggregate.variants.get(active as usize))
                .expect("validated enum fields")
                .clone();
            let mut values = Vec::with_capacity(fields.len());
            for field in fields {
                values.push(self.emit_decoded_scalar_aggregate(
                    field.ty,
                    bits,
                    offset + field.offset,
                )?);
            }
            return Ok(self.graph.add_node(
                Opcode::MakeVariant,
                NodeId::NONE,
                &values,
                active,
                ValueType::Rust(ty),
            ));
        }
        match self.graph.oracle.shape(ty).clone() {
            TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Int { .. }
            | TypeShape::Float { bits: 32 | 64 } => {
                let extracted = extract_bits(bits, offset, layout.size).expect("validated scalar");
                Ok(self.graph.add_constant(extracted, ty))
            }
            TypeShape::Reference { .. } | TypeShape::RawPointer { .. } => {
                if !self.graph.oracle.semantic().is_product(ty) {
                    let extracted =
                        extract_bits(bits, offset, layout.size).expect("validated pointer");
                    Ok(self.graph.add_constant(extracted, ty))
                } else {
                    let fields = self.product_field_layouts(ty).expect("validated wide ptr");
                    let mut values = Vec::with_capacity(2);
                    for field in fields {
                        values.push(self.emit_decoded_scalar_aggregate(
                            field.ty,
                            bits,
                            offset + field.offset,
                        )?);
                    }
                    Ok(self.graph.add_node(
                        Opcode::WidePtr,
                        NodeId::NONE,
                        &values,
                        0,
                        ValueType::Rust(ty),
                    ))
                }
            }
            TypeShape::Array { element, length } => {
                let elem_size = self
                    .graph
                    .oracle
                    .size_align(element)
                    .expect("validated array element")
                    .size;
                if length == 0 || elem_size == 0 {
                    return self.semantic_empty_value(ty);
                }
                let mut values = Vec::with_capacity(length as usize);
                for index in 0..length {
                    values.push(self.emit_decoded_scalar_aggregate(
                        element,
                        bits,
                        offset + index * elem_size,
                    )?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            TypeShape::Tuple(_) | TypeShape::Adt { .. } => {
                let fields = self.product_field_layouts(ty).expect("validated aggregate");
                let mut values = Vec::with_capacity(fields.len());
                for field in fields {
                    values.push(self.emit_decoded_scalar_aggregate(
                        field.ty,
                        bits,
                        offset + field.offset,
                    )?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            _ => unreachable!("validated semantic scalar aggregate shape"),
        }
    }

    fn decode_enum_variant(&self, ty: TyId, bits: u128, offset: u64) -> Option<u32> {
        let layout = self.graph.oracle.enums.get(&ty)?;
        let active = match &layout.encoding {
            TagEncoding::Empty => return None,
            TagEncoding::Single { variant, .. } => *variant,
            TagEncoding::Direct { discriminants } => {
                let tag = layout.tag?;
                let tag_size = self.graph.oracle.size_align(tag.ty)?.size;
                let tag_bits = extract_bits(bits, offset.checked_add(tag.offset)?, tag_size)?;
                let mask = width_mask(tag_size)?;
                discriminants
                    .iter()
                    .position(|value| (*value & mask) == tag_bits)? as u32
            }
            TagEncoding::Niche {
                untagged_variant,
                niche_variants,
                niche_start,
            } => {
                let tag = layout.tag?;
                let tag_size = self.graph.oracle.size_align(tag.ty)?.size;
                let tag_bits = extract_bits(bits, offset.checked_add(tag.offset)?, tag_size)?;
                let mask = width_mask(tag_size)?;
                let relative = tag_bits.wrapping_sub(*niche_start) & mask;
                if relative <= u128::from(*niche_variants.end() - *niche_variants.start()) {
                    *niche_variants.start() + relative as u32
                } else {
                    *untagged_variant
                }
            }
        };
        if self
            .graph
            .oracle
            .semantic()
            .inhabited_variants(ty)
            .is_some_and(|variants| !variants.contains(&active))
        {
            return None;
        }
        Some(active)
    }
}

fn width_mask(size: u64) -> Option<u128> {
    match size {
        0 => Some(0),
        1..=15 => Some((1u128 << (size * 8)) - 1),
        16 => Some(u128::MAX),
        _ => None,
    }
}

fn extract_bits(bits: u128, offset: u64, size: u64) -> Option<u128> {
    if size == 0 {
        return Some(0);
    }
    if size > 16 || offset.checked_add(size).is_none_or(|end| end > 16) {
        return None;
    }
    let mask = width_mask(size)?;
    Some((bits >> (offset * 8)) & mask)
}
