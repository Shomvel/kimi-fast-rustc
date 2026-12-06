//! MaybeUninit is a byte container, never a product or an alias for its T.
use super::*;

impl Builder<'_> {
    pub(in super::super) fn semantic_transmute(
        &mut self,
        value: NodeId,
        target: TyId,
        block: usize,
        control: &mut NodeId,
    ) -> NodeId {
        let effect = self.read_variable(self.effect, block);
        let cast = self.graph.add_node(
            Opcode::TransmuteValue,
            *control,
            &[effect, value],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(target),
            ]),
        );
        *control = self.projection(cast, 0, ValueType::Control);
        let effect = self.projection(cast, 1, ValueType::Effect);
        self.write_variable(self.effect, block, effect);
        self.projection(cast, 2, ValueType::Rust(target))
    }

    fn fresh_temp_slot(&mut self, ty: TyId) -> NodeId {
        let id = self.next_temp_slot;
        self.next_temp_slot += 1;
        let pointer_ty = self.pointer_type(ty);
        self.graph.add_node(
            Opcode::LocalSlot,
            NodeId::NONE,
            &[],
            id,
            ValueType::Rust(pointer_ty),
        )
    }

    pub(in super::super) fn union_pack(
        &mut self,
        value: NodeId,
        wrapper: TyId,
        field: TyId,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        let wrapper_size = self
            .graph
            .oracle
            .size_align(wrapper)
            .ok_or_else(|| BuildError::Unsupported {
                block: self.current_block,
                what: "unsized union".into(),
            })?
            .size;
        let field_size = self
            .graph
            .oracle
            .size_align(field)
            .ok_or_else(|| BuildError::Unsupported {
                block: self.current_block,
                what: "unsized union field".into(),
            })?
            .size;
        if field_size == 0 {
            // A zero-sized union field initializes no bytes. Fixed evaluation of
            // its operand has already happened before this container is made.
            Ok(self.graph.add_node(
                Opcode::Undefined,
                NodeId::NONE,
                &[],
                0,
                ValueType::Rust(wrapper),
            ))
        } else if field_size == wrapper_size {
            Ok(self.semantic_transmute(value, wrapper, block, control))
        } else {
            let slot = self.fresh_temp_slot(wrapper);
            let field_ptr_ty = self.pointer_type(field);
            let field_ptr = self.pointer_cast(slot, field_ptr_ty);
            self.store(field_ptr, value, block, control);
            Ok(self.load(slot, wrapper, block, control))
        }
    }

    pub(in super::super) fn union_field(
        &mut self,
        value: NodeId,
        wrapper: TyId,
        field: TyId,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        let wrapper_size = self
            .graph
            .oracle
            .size_align(wrapper)
            .ok_or_else(|| BuildError::Unsupported {
                block: self.current_block,
                what: "unsized union".into(),
            })?
            .size;
        let field_size = self
            .graph
            .oracle
            .size_align(field)
            .ok_or_else(|| BuildError::Unsupported {
                block: self.current_block,
                what: "unsized union field".into(),
            })?
            .size;
        if field_size == 0 {
            self.semantic_empty_value(field)
        } else if field_size == wrapper_size {
            // Extracting a union field is a typed decoding boundary. Invalid bool,
            // enum tags, or uninitialized payloads cannot masquerade as T.
            Ok(self.semantic_transmute(value, field, block, control))
        } else {
            let slot = self.fresh_temp_slot(wrapper);
            self.store(slot, value, block, control);
            let field_ptr_ty = self.pointer_type(field);
            let field_ptr = self.pointer_cast(slot, field_ptr_ty);
            Ok(self.load(field_ptr, field, block, control))
        }
    }
}
