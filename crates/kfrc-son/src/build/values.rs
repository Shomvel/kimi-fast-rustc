//! Scalar operations on Rust values, shared by all graph construction.

use super::*;
use crate::ArithmeticFlags;

impl Builder<'_> {
    pub(super) fn is_signed(&self, ty: TyId) -> bool {
        matches!(
            self.graph.oracle.shape(ty),
            TypeShape::Int { signed: true, .. }
        )
    }

    pub(super) fn is_float(&self, ty: TyId) -> bool {
        matches!(
            self.graph.oracle.shape(ty),
            TypeShape::Float { bits: 32 | 64 }
        )
    }

    pub(super) fn rvalue(
        &mut self,
        rvalue: &Rvalue,
        ty: TyId,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        match rvalue {
            Rvalue::Use(operand) => self.operand(operand, block, control),
            Rvalue::Opaque(operand) => self.opaque(operand, ty, block, control),
            Rvalue::IntegerIntrinsic(intrinsic, operands) => {
                let (opcode, payload) = crate::IntegerIntrinsicPayload::from_body(intrinsic);
                if operands.len() != opcode.integer_intrinsic_arity().unwrap() {
                    return self.unsupported("integer intrinsic operand arity");
                }
                let inputs = operands
                    .iter()
                    .map(|operand| self.operand(operand, block, control))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(self
                    .graph
                    .add_node(opcode, NodeId::NONE, &inputs, payload, ValueType::Rust(ty)))
            }
            Rvalue::FloatIntrinsic(intrinsic, operands) => {
                let op = crate::FloatIntrinsicOp::from_body(*intrinsic);
                if operands.len() != op.arity() {
                    return self.unsupported("float intrinsic operand arity");
                }
                let inputs = operands
                    .iter()
                    .map(|operand| self.operand(operand, block, control))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(self.graph.add_node(
                    Opcode::FloatIntrinsic,
                    NodeId::NONE,
                    &inputs,
                    op as u32,
                    ValueType::Rust(ty),
                ))
            }
            Rvalue::SimdWide { .. } => self.unsupported("simd wide requires cfg backend"),
            Rvalue::Simd128(op, operands) => {
                if operands.len() != op.arity() {
                    return self.unsupported("simd128 operand arity");
                }
                let inputs = operands
                    .iter()
                    .map(|operand| self.operand(operand, block, control))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(self.graph.add_node(
                    Opcode::Simd128,
                    NodeId::NONE,
                    &inputs,
                    op.to_payload(),
                    ValueType::Rust(ty),
                ))
            }
            Rvalue::BinaryOp(op, lhs, rhs) => {
                let lhs_ty = self.operand_type(lhs);
                if self.is_float(lhs_ty) {
                    let left = self.operand(lhs, block, control)?;
                    let right = self.operand(rhs, block, control)?;
                    match op {
                        BinaryOp::Add | BinaryOp::AddUnchecked => {
                            return Ok(self.graph.add_node(
                                Opcode::FloatAdd,
                                NodeId::NONE,
                                &[left, right],
                                0,
                                ValueType::Rust(ty),
                            ));
                        }
                        BinaryOp::Sub | BinaryOp::SubUnchecked => {
                            return Ok(self.graph.add_node(
                                Opcode::FloatSub,
                                NodeId::NONE,
                                &[left, right],
                                0,
                                ValueType::Rust(ty),
                            ));
                        }
                        BinaryOp::Mul | BinaryOp::MulUnchecked => {
                            return Ok(self.graph.add_node(
                                Opcode::FloatMul,
                                NodeId::NONE,
                                &[left, right],
                                0,
                                ValueType::Rust(ty),
                            ));
                        }
                        BinaryOp::Div => {
                            return Ok(self.graph.add_node(
                                Opcode::FloatDiv,
                                NodeId::NONE,
                                &[left, right],
                                0,
                                ValueType::Rust(ty),
                            ));
                        }
                        BinaryOp::Rem => {
                            return Ok(self.graph.add_node(
                                Opcode::FloatRem,
                                NodeId::NONE,
                                &[left, right],
                                0,
                                ValueType::Rust(ty),
                            ));
                        }
                        BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge => {
                            let pred = match op {
                                BinaryOp::Eq => crate::FloatPredicate::Equal,
                                BinaryOp::Ne => crate::FloatPredicate::NotEqual,
                                BinaryOp::Lt => crate::FloatPredicate::Less,
                                BinaryOp::Le => crate::FloatPredicate::LessEqual,
                                BinaryOp::Gt => crate::FloatPredicate::Greater,
                                BinaryOp::Ge => crate::FloatPredicate::GreaterEqual,
                                _ => unreachable!(),
                            };
                            return Ok(self.graph.add_node(
                                Opcode::FloatCompare,
                                NodeId::NONE,
                                &[left, right],
                                pred as u32,
                                ValueType::Rust(ty),
                            ));
                        }
                        _ => {
                            return self
                                .unsupported(format!("floating-point binary operator {op:?}"));
                        }
                    }
                }
                let signed = self.is_signed(lhs_ty);
                let left = self.operand(lhs, block, control)?;
                let right = self.operand(rhs, block, control)?;
                let opcode = match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked => Opcode::Add,
                    BinaryOp::Sub | BinaryOp::SubUnchecked => Opcode::Sub,
                    BinaryOp::Mul | BinaryOp::MulUnchecked => Opcode::Mul,
                    BinaryOp::Div | BinaryOp::DivExact if signed => Opcode::DivSigned,
                    BinaryOp::Div | BinaryOp::DivExact => Opcode::DivUnsigned,
                    BinaryOp::Rem if signed => Opcode::RemSigned,
                    BinaryOp::Rem => Opcode::RemUnsigned,
                    BinaryOp::BitAnd => Opcode::BitAnd,
                    BinaryOp::BitOr | BinaryOp::BitOrDisjoint => Opcode::BitOr,
                    BinaryOp::BitXor => Opcode::BitXor,
                    BinaryOp::Shl | BinaryOp::ShlUnchecked => Opcode::ShiftLeft,
                    BinaryOp::Shr | BinaryOp::ShrUnchecked if signed => {
                        Opcode::ShiftRightArithmetic
                    }
                    BinaryOp::Shr | BinaryOp::ShrUnchecked => Opcode::ShiftRightLogical,
                    BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge => {
                        let predicate = compare_predicate(*op, signed);
                        return Ok(self.graph.add_node(
                            Opcode::Compare,
                            NodeId::NONE,
                            &[left, right],
                            predicate as u32,
                            ValueType::Rust(ty),
                        ));
                    }
                    BinaryOp::AddWithOverflow
                    | BinaryOp::SubWithOverflow
                    | BinaryOp::MulWithOverflow => {
                        return self.unsupported(format!("{op:?} (overflow checks produce a (value, bool) pair; build with -Coverflow-checks=off for P0)"));
                    }
                    BinaryOp::Cmp | BinaryOp::Offset => {
                        return self.unsupported(format!("binary operator {op:?}"));
                    }
                };
                let flags = match op {
                    BinaryOp::AddUnchecked | BinaryOp::SubUnchecked | BinaryOp::MulUnchecked => {
                        if signed {
                            ArithmeticFlags::NSW
                        } else {
                            ArithmeticFlags::NUW
                        }
                    }
                    BinaryOp::ShlUnchecked | BinaryOp::ShrUnchecked => {
                        ArithmeticFlags::AMOUNT_IN_RANGE
                    }
                    BinaryOp::DivExact => ArithmeticFlags::EXACT,
                    BinaryOp::BitOrDisjoint => ArithmeticFlags::DISJOINT,
                    _ => 0,
                };
                // Division may trap: fix it on the control skeleton.
                let fixed_control = if opcode.is_fixed() {
                    *control
                } else {
                    NodeId::NONE
                };
                Ok(self.graph.add_node(
                    opcode,
                    fixed_control,
                    &[left, right],
                    flags,
                    ValueType::Rust(ty),
                ))
            }
            Rvalue::UnaryOp(op, operand) => {
                let op_ty = self.operand_type(operand);
                let value = self.operand(operand, block, control)?;
                let opcode = match op {
                    UnaryOp::Not => Opcode::BitNot,
                    UnaryOp::Neg if self.is_float(op_ty) => Opcode::FloatNeg,
                    UnaryOp::Neg => Opcode::Negate,
                    UnaryOp::PtrMetadata => {
                        return self.unsupported("PtrMetadata must use the structured-value path");
                    }
                };
                Ok(self
                    .graph
                    .add_node(opcode, NodeId::NONE, &[value], 0, ValueType::Rust(ty)))
            }
            Rvalue::Cast(CastKind::IntToInt, operand, target) => {
                let value = self.operand(operand, block, control)?;
                Ok(self.graph.add_node(
                    Opcode::IntCast,
                    NodeId::NONE,
                    &[value],
                    0,
                    ValueType::Rust(*target),
                ))
            }
            Rvalue::Cast(
                CastKind::IntToFloat | CastKind::FloatToInt | CastKind::FloatToFloat,
                operand,
                target,
            ) => {
                let value = self.operand(operand, block, control)?;
                Ok(self.graph.add_node(
                    Opcode::FloatCast,
                    NodeId::NONE,
                    &[value],
                    0,
                    ValueType::Rust(*target),
                ))
            }
            Rvalue::Cast(CastKind::PtrToPtr, operand, target) => {
                let value = self.operand(operand, block, control)?;
                Ok(self.pointer_cast(value, *target))
            }
            Rvalue::Unsupported(what) => self.unsupported(what.clone()),
            _ => self.unsupported(format!("unhandled semantic rvalue {rvalue:?}")),
        }
    }
    pub(super) fn opaque(
        &mut self,
        operand: &Operand,
        ty: TyId,
        block: usize,
        control: &mut NodeId,
    ) -> Result<NodeId, BuildError> {
        let value = self.operand(operand, block, control)?;
        let effect = self.read_variable(self.effect, block);
        let barrier = self.graph.add_node(
            Opcode::Opaque,
            *control,
            &[effect, value],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(ty),
            ]),
        );
        *control = self.projection(barrier, 0, ValueType::Control);
        let effect = self.projection(barrier, 1, ValueType::Effect);
        self.write_variable(self.effect, block, effect);
        Ok(self.projection(barrier, 2, ValueType::Rust(ty)))
    }
}
