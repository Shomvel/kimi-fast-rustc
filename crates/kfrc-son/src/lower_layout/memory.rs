//! Physical field offsets and ABI snapshots are introduced only at this seam.

use super::*;
use kfrc_body::FieldLayout;

impl LayoutLowering<'_> {
    pub(super) fn fields(
        &self,
        ty: TyId,
        variant: Option<u32>,
    ) -> Result<Vec<FieldLayout>, LayoutError> {
        if let TypeShape::Array { element, length } = self.graph.oracle.shape(ty) {
            let layout = self
                .graph
                .oracle
                .size_align(*element)
                .ok_or_else(|| LayoutError::Unsupported("unsized array element".into()))?;
            return (0..*length)
                .map(|index| {
                    Ok(FieldLayout {
                        ty: *element,
                        offset: index.checked_mul(layout.size).ok_or_else(|| {
                            LayoutError::Malformed("array offset overflow".into())
                        })?,
                    })
                })
                .collect();
        }
        let aggregate = self.graph.oracle.aggregates.get(&ty).ok_or_else(|| {
            LayoutError::Unsupported(format!(
                "missing field layout for {}",
                self.graph.oracle.describe(ty)
            ))
        })?;
        match variant {
            None => Ok(aggregate.fields.clone()),
            Some(index) => aggregate
                .variants
                .get(index as usize)
                .cloned()
                .ok_or_else(|| LayoutError::Malformed("variant layout index out of bounds".into())),
        }
    }

    pub(super) fn field_address(&mut self, base: NodeId, offset: u64, ty: TyId) -> NodeId {
        let index_ty = self.usize_type();
        let offset = self.graph.add_constant(u128::from(offset), index_ty);
        let pointer = self.pointer_type(ty);
        self.graph.add_node(
            Opcode::PtrOffset,
            NodeId::NONE,
            &[base, offset],
            0,
            ValueType::Rust(pointer),
        )
    }

    pub(super) fn load(
        &mut self,
        address: NodeId,
        ty: TyId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> NodeId {
        let load = self.graph.add_node(
            Opcode::Load,
            *control,
            &[*effect, address],
            self.partition,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(ty),
            ]),
        );
        *control = self.projection(load, 0, ValueType::Control);
        *effect = self.projection(load, 1, ValueType::Effect);
        self.stats.field_loads += 1;
        // RSU-6.2: bridge S-level typed scalar validity (`char`, `bool`,
        // `NonZero*`, constrained scalars) to L-level cleanup and switches.
        if !self.graph.oracle.semantic().is_union(ty)
            && self.graph.oracle.semantic().maybe_uninit_inner(ty).is_none()
        {
            let range = self.graph.oracle.scalar_valid_range(ty).or_else(|| {
                matches!(self.graph.oracle.shape(ty), TypeShape::Char)
                    .then(|| kfrc_body::ScalarValidRange::new(32, 0, 0x10ffff).unwrap())
            });
            if let Some(range) = range {
                self.graph
                    .enum_tag_load_ranges
                    .get_or_insert_with(Default::default)
                    .insert(load, range);
            }
        }
        self.projection(load, 2, ValueType::Rust(ty))
    }

    /// Read the tag of a typed (not representation-only) enum value. The
    /// enclosing nominal type supplies the validity, not the tag's primitive
    /// integer type. This also handles a niche tag sharing a payload lane.
    pub(super) fn load_enum_tag(
        &mut self,
        address: NodeId,
        enum_ty: TyId,
        tag: FieldLayout,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> NodeId {
        let pointer = self.field_address(address, tag.offset, tag.ty);
        let value = self.load(pointer, tag.ty, control, effect);
        if self.track_enum_tag_ranges
            && let TypeShape::Int { width, .. } = self.graph.oracle.shape(tag.ty)
            && let Some(validity) = self.graph.oracle.scalar_validity(enum_ty)
            && let Some((_, range)) = validity
                .lanes()
                .find(|&(offset, range)| offset == tag.offset && range.bits() == width.bits(64))
        {
            let load = self.graph.input(value, 0);
            self.graph
                .enum_tag_load_ranges
                .get_or_insert_with(Default::default)
                .insert(load, range);
        }
        value
    }

    pub(super) fn store(
        &mut self,
        address: NodeId,
        value: NodeId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) {
        let store = self.graph.add_node(
            Opcode::Store,
            *control,
            &[*effect, address, value],
            self.partition,
            ValueType::Tuple(vec![ValueType::Control, ValueType::Effect]),
        );
        *control = self.projection(store, 0, ValueType::Control);
        *effect = self.projection(store, 1, ValueType::Effect);
        self.stats.field_stores += 1;
    }

    pub(super) fn decode_fields(
        &mut self,
        address: NodeId,
        ty: TyId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> Result<Value, LayoutError> {
        self.decode_fields_demand(address, ty, control, effect, &Demand::All)
    }

    pub(super) fn decode_fields_demand(
        &mut self,
        address: NodeId,
        ty: TyId,
        control: &mut NodeId,
        effect: &mut NodeId,
        demand: &Demand,
    ) -> Result<Value, LayoutError> {
        let demand = self.demand_for_type(ty, demand.clone());
        if demand.is_none() {
            return Ok(self.omitted(ty));
        }
        if self.graph.oracle.semantic().is_opaque_union(ty) {
            return self.decode_opaque(address, ty, control, effect);
        }
        if let Some(chunks) = self.vector_chunk_count(ty) {
            return self.decode_vector_chunks(address, ty, chunks, control, effect);
        }
        if self.graph.oracle.semantic().is_enum(ty) {
            return self.decode_variant_demand(address, ty, control, effect, &demand);
        }
        if demand == Demand::All && self.array_transport.contains(&ty) {
            return self.snapshot_array(address, ty, control, effect);
        }
        let parts = if self.composite(ty) {
            let mut values = Vec::new();
            for (index, field) in self.fields(ty, None)?.into_iter().enumerate() {
                let child = demand.child(DemandKey::Field(index as u32));
                if child.is_none() {
                    values.push(self.omitted(field.ty));
                } else {
                    let address = self.field_address(address, field.offset, field.ty);
                    values.push(
                        self.decode_fields_demand(address, field.ty, control, effect, &child)?,
                    );
                }
            }
            Parts::Fields(values)
        } else {
            let layout = self
                .graph
                .oracle
                .size_align(ty)
                .ok_or_else(|| LayoutError::Unsupported("unsized ABI field".into()))?;
            let scalar = if layout.size == 0 {
                self.graph.add_constant(0, ty)
            } else {
                self.load(address, ty, control, effect)
            };
            Parts::Scalar(scalar)
        };
        Ok(Value { ty, parts })
    }

    pub(super) fn decode_boundary(&mut self, node: NodeId, ty: TyId) -> Result<Value, LayoutError> {
        let source = self.graph.input(node, 0);
        if !matches!(
            self.graph.op(source),
            Opcode::Start | Opcode::Call | Opcode::CallIndirect | Opcode::Opaque
        ) {
            return Err(LayoutError::Unsupported(
                "aggregate projection outside an ABI boundary".into(),
            ));
        }
        self.graph.set_value_type(node, ValueType::LayoutValue(ty));
        let old_control = self.projection(source, 0, ValueType::Control);
        let old_effect = self.projection(source, 1, ValueType::Effect);
        // Earlier parameter snapshots may already follow the start projection.
        // Allocate fresh projections right after `source`, emit this snapshot
        // from them, and forward the prior projections to the snapshot's exit
        // in O(1) instead of scanning the entire graph.
        let fresh_control = self.graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[source],
            0,
            ValueType::Control,
        );
        let fresh_effect = self.graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[source],
            1,
            ValueType::Effect,
        );
        let mut control = fresh_control;
        let mut effect = fresh_effect;
        let value = if self.whole_transport.contains(&node) {
            self.transport_boundary(node, ty, &mut control, &mut effect)?
        } else if self.encoded_values.contains(&node) {
            self.decode_encoded(node, ty, &mut control, &mut effect)?
        } else if let Some(inspect_demand) = self.hybrid_owned.get(&node).cloned() {
            let storage = if self.graph.op(source) == Opcode::Start {
                self.snapshot_owned(node, ty, &mut control, &mut effect)?
            } else {
                node
            };
            let transport_fields = self
                .boundary_transport
                .get(&node)
                .cloned()
                .unwrap_or_default();
            self.decode_variant_owned(
                storage,
                ty,
                &mut control,
                &mut effect,
                &self.demand(node),
                &inspect_demand,
                &transport_fields,
            )?
        } else if let Some(fields) = self.boundary_transport.get(&node).cloned() {
            self.decode_variant_with_transport(
                node,
                ty,
                &mut control,
                &mut effect,
                &self.demand(node),
                &fields,
            )?
        } else {
            self.decode_fields_demand(node, ty, &mut control, &mut effect, &self.demand(node))?
        };
        self.graph.replace(old_control, control);
        self.graph.replace(old_effect, effect);
        self.projections.register(self.graph, fresh_control);
        self.projections.register(self.graph, fresh_effect);
        self.values.insert(node, value.clone());
        Ok(value)
    }

    pub(super) fn encode_fields(
        &mut self,
        value: &Value,
        address: NodeId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> Result<(), LayoutError> {
        match &value.parts {
            Parts::Omitted => {
                return Err(LayoutError::Malformed(
                    "omitted value reached physical materialization".into(),
                ));
            }
            Parts::OpaqueStorage(source)
            | Parts::OwnedStorage(source)
            | Parts::Variant {
                storage: Some(source),
                ..
            } => {
                let size = self
                    .graph
                    .oracle
                    .size_align(value.ty)
                    .ok_or_else(|| LayoutError::Unsupported("unsized MaybeUninit".into()))?
                    .size;
                self.raw_copy(*source, address, size, control, effect);
            }
            Parts::Scalar(node) => {
                let layout = self
                    .graph
                    .oracle
                    .size_align(value.ty)
                    .ok_or_else(|| LayoutError::Unsupported("unsized value field".into()))?;
                if layout.size != 0 {
                    self.store(address, *node, control, effect);
                }
            }
            Parts::VectorChunks(chunks) => {
                self.encode_vector_chunks(chunks, address, control, effect);
            }
            Parts::Fields(values) => {
                let fields = self.fields(value.ty, None)?;
                if values.len() != fields.len() {
                    return Err(LayoutError::Malformed(
                        "value/layout field count mismatch".into(),
                    ));
                }
                for (value, field) in values.iter().zip(fields) {
                    if value.ty != field.ty {
                        return Err(LayoutError::Malformed(
                            "value/layout field type mismatch".into(),
                        ));
                    }
                    let address = self.field_address(address, field.offset, field.ty);
                    self.encode_fields(value, address, control, effect)?;
                }
            }
            Parts::Variant { .. } | Parts::KnownVariant { .. } => {
                self.encode_variant(value, address, control, effect)?
            }
            Parts::Repeat {
                element,
                count,
                overrides,
            } => {
                self.encode_repeat(element, *count, overrides, address, control, effect)?;
            }
            Parts::EncodedVariant(raw) => {
                self.encode_scalar_niche(value.ty, *raw, address, control, effect)?;
            }
            Parts::VariantTag(_) => {
                return Err(LayoutError::Malformed(
                    "tag-only enum escaped its discriminant consumers".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn materialize_before(
        &mut self,
        value: &Value,
        consumer: NodeId,
    ) -> Result<NodeId, LayoutError> {
        // Returning consumes the immutable snapshot synchronously. The ABI
        // reads this source (and copies to sret for indirect returns); it does
        // not expose it as mutable by-value argument storage to another call.
        let address = if self.graph.op(consumer) == Opcode::Return
            && let Parts::OwnedStorage(address)
            | Parts::Variant {
                storage: Some(address),
                ..
            } = value.parts
        {
            address
        } else {
            let layout = self
                .graph
                .oracle
                .size_align(value.ty)
                .ok_or_else(|| LayoutError::Unsupported("unsized ABI value".into()))?;
            let slot = self.graph.stack_slots.len() as u32;
            self.graph.stack_slots.push(layout);
            self.stats.abi_slots += 1;
            let pointer = self.pointer_type(value.ty);
            let address = self.graph.add_node(
                Opcode::StackSlot,
                NodeId::NONE,
                &[],
                slot,
                ValueType::Rust(pointer),
            );
            let mut control = self.graph.control(consumer);
            let mut effect = self.graph.input(consumer, 0);
            self.encode_fields(value, address, &mut control, &mut effect)?;
            self.graph.set_control(consumer, control);
            self.graph.set_input(consumer, 0, effect);
            address
        };
        let index_ty = self.usize_type();
        let zero = self.graph.add_constant(0, index_ty);
        Ok(self.graph.add_node(
            Opcode::PtrOffset,
            NodeId::NONE,
            &[address, zero],
            0,
            ValueType::LayoutValue(value.ty),
        ))
    }
}
