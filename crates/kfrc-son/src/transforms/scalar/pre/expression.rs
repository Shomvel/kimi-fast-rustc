use crate::{FunctionGraph, NodeId, Opcode, ValueType};
use kfrc_body::{TypeOracle, TypeShape};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Expression {
    opcode: Opcode,
    ty: ValueType,
    payload: u32,
    inputs: Vec<NodeId>,
}

impl Expression {
    pub fn of(graph: &FunctionGraph, source: NodeId, inputs: &[NodeId]) -> Self {
        let mut inputs: Vec<_> = inputs.iter().map(|&node| graph.resolve(node)).collect();
        if matches!(
            graph.op(source),
            Opcode::Add | Opcode::Mul | Opcode::BitAnd | Opcode::BitOr | Opcode::BitXor
        ) {
            inputs.sort_unstable();
        }
        Self {
            opcode: graph.op(source),
            ty: graph.value_type(source).clone(),
            payload: graph.payload(source),
            inputs,
        }
    }
}

pub(super) fn scalar(graph: &FunctionGraph, node: NodeId) -> bool {
    graph
        .rust_type(node)
        .is_some_and(|ty| match graph.oracle.shape(ty) {
            TypeShape::Bool | TypeShape::Char => true,
            TypeShape::Int { width, .. } => width.bits(64) <= 64,
            _ => false,
        })
}

/// Every listed operation is strict in its scalar inputs and has no eager UB
/// (total integer intrinsics with `may_produce_poison == false` included, RSU-5.2).
pub(super) fn scalar_op(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Add
            | Opcode::Sub
            | Opcode::Mul
            | Opcode::BitAnd
            | Opcode::BitOr
            | Opcode::BitXor
            | Opcode::ShiftLeft
            | Opcode::ShiftRightArithmetic
            | Opcode::ShiftRightLogical
            | Opcode::Negate
            | Opcode::BitNot
            | Opcode::Compare
            | Opcode::IntCast
            | Opcode::BitCount
            | Opcode::ByteSwap
            | Opcode::BitReverse
            | Opcode::FunnelShift
            | Opcode::SaturatingAdd
            | Opcode::SaturatingSub
    )
}

pub(super) fn eligible(graph: &FunctionGraph, node: NodeId) -> bool {
    let op = graph.op(node);
    let payload_ok = if op == Opcode::Compare {
        true
    } else if op.integer_intrinsic_arity().is_some() {
        !crate::intrinsic::IntegerIntrinsicPayload::may_produce_poison(op, graph.payload(node))
    } else {
        graph.payload(node) == 0
    };
    scalar_op(op)
        && scalar(graph, node)
        && graph.control(node).is_none()
        && payload_ok
        && graph
            .inputs(node)
            .iter()
            .all(|&input| scalar(graph, graph.resolve(input)))
}
