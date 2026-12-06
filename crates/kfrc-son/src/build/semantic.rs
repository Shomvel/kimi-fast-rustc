//! Rust values retained before layout lowering.

use super::*;

mod compare;
mod constants;
mod maybe_uninit;
mod places;
mod values;

impl Builder<'_> {
    pub(super) fn semantic_scalar(&self, ty: TyId) -> bool {
        let types = self.graph.oracle.semantic();
        match types.shape(ty) {
            TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Int { .. }
            | TypeShape::Float { bits: 32 | 64 }
            | TypeShape::Unit
            | TypeShape::Never
            | TypeShape::FunctionItem { .. } => true,
            TypeShape::Reference { .. } | TypeShape::RawPointer { .. } => !types.is_product(ty),
            _ => false,
        }
    }

    pub(super) fn check_semantic_types(&self) -> Result<(), BuildError> {
        let types = self.body.types.semantic();
        let mut pending: Vec<_> = self.body.locals.iter().map(|local| local.ty).collect();
        let mut seen = kfrc_body::fx_hash::HashSet::default();
        while let Some(ty) = pending.pop() {
            if !seen.insert(ty) {
                continue;
            }
            if let Some(inner) = types.maybe_uninit_inner(ty) {
                pending.push(inner);
                continue;
            }
            if types.is_union(ty) || types.is_vector(ty) {
                return self.unsupported(format!(
                    "{} value is outside the semantic path: {}",
                    if types.is_union(ty) { "union" } else { "SIMD" },
                    self.body.types.describe(ty)
                ));
            }
            match types.shape(ty) {
                TypeShape::Bool
                | TypeShape::Char
                | TypeShape::Unit
                | TypeShape::Never
                | TypeShape::FunctionItem { .. } => {}
                TypeShape::Int { .. } | TypeShape::Float { bits: 32 | 64 } => {}
                TypeShape::Reference { .. } | TypeShape::RawPointer { .. } => {
                    if let Some(fields) = types.field_types(ty, None) {
                        pending.extend(fields);
                    }
                }
                TypeShape::Tuple(fields) => pending.extend(fields.iter().copied()),
                TypeShape::Array { element, .. } => {
                    pending.push(*element);
                }
                TypeShape::Adt { .. } if types.is_enum(ty) => {
                    let count = types
                        .variant_count(ty)
                        .ok_or_else(|| BuildError::Unsupported {
                            block: None,
                            what: "enum has no semantic variants".into(),
                        })?;
                    for variant in 0..count {
                        pending.extend(types.field_types(ty, Some(variant as u32)).ok_or_else(
                            || BuildError::Unsupported {
                                block: None,
                                what: "enum variant has no semantic fields".into(),
                            },
                        )?);
                    }
                }
                TypeShape::Adt { .. } => {
                    pending.extend(types.field_types(ty, None).ok_or_else(|| {
                        BuildError::Unsupported {
                            block: None,
                            what: format!(
                                "no semantic fields for {}",
                                self.body.types.describe(ty)
                            ),
                        }
                    })?);
                }
                _ => {
                    return self.unsupported(format!(
                        "unsupported semantic type {}",
                        self.body.types.describe(ty)
                    ));
                }
            }
        }
        Ok(())
    }

    fn semantic_fields(&self, ty: TyId, variant: Option<u32>) -> Result<Vec<TyId>, BuildError> {
        self.graph
            .oracle
            .semantic()
            .field_types(ty, variant)
            .ok_or_else(|| BuildError::Unsupported {
                block: self.current_block,
                what: format!(
                    "missing semantic fields for {}",
                    self.graph.oracle.describe(ty)
                ),
            })
    }

    pub(super) fn semantic_field(
        &mut self,
        source: NodeId,
        ty: TyId,
        variant: Option<u32>,
        index: u32,
    ) -> Result<NodeId, BuildError> {
        let field_ty = self
            .graph
            .oracle
            .semantic()
            .field_type(ty, variant, index)
            .ok_or_else(|| BuildError::Unsupported {
                block: self.current_block,
                what: format!(
                    "invalid logical field {variant:?}/{index} of {}",
                    self.graph.oracle.describe(ty)
                ),
            })?;
        let (opcode, payload) = match variant {
            Some(variant) => (
                Opcode::VariantField,
                self.graph.intern_variant_field(variant, index),
            ),
            None => (Opcode::Field, index),
        };
        Ok(self.graph.add_node(
            opcode,
            NodeId::NONE,
            &[source],
            payload,
            ValueType::Rust(field_ty),
        ))
    }

    pub(super) fn semantic_empty_value(&mut self, ty: TyId) -> Result<NodeId, BuildError> {
        crate::semantic_value::empty_value(&mut self.graph, ty).map_err(|what| {
            BuildError::Unsupported {
                block: self.current_block,
                what,
            }
        })
    }

    pub(super) fn semantic_operand(
        &mut self,
        operand: &Operand,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        match operand {
            Operand::Copy(place) => self.semantic_read_place(*place, block, control),
            Operand::Move(place) => {
                let value = self.semantic_read_place(*place, block, control)?;
                let ty = self.place_type(*place)?;
                let uninitialized = self.graph.add_node(
                    Opcode::Undefined,
                    NodeId::NONE,
                    &[],
                    0,
                    ValueType::Rust(ty),
                );
                self.semantic_write_place(*place, uninitialized, block, control)?;
                Ok(value)
            }
            Operand::Constant(id) => self.semantic_constant(*id, block, control),
        }
    }
}
