//! Whole values crossing ABI or memory boundaries keep their representation.
//! Transport does not decode every variant, validate padding, or reconstruct
//! fields. Large enums that are BOTH inspected on a subset of fields and
//! transported whole use `hybrid_owned` (private snapshot + narrow inspect
//! demand) so whole-value stores/returns copy bytes directly instead of
//! branching over every variant.

use super::*;
use crate::analysis::uses::{UseKind, Uses};

fn whole_sink(
    graph: &FunctionGraph,
    user: NodeId,
    kind: UseKind,
    owned_phis: &HashSet<NodeId>,
) -> bool {
    matches!(
        (graph.op(user), kind),
        (Opcode::Return, UseKind::Operand(1))
            | (Opcode::StoreValue, UseKind::Operand(2))
            | (Opcode::Call, UseKind::Operand(1..))
            | (Opcode::CallIndirect, UseKind::Operand(2..))
    ) || (matches!(kind, UseKind::Operand(index) if index > 0) && owned_phis.contains(&user))
}

fn is_vector_aggregate(graph: &FunctionGraph, node: NodeId) -> bool {
    graph.op(node) == Opcode::Aggregate
        && matches!(
            graph.value_type(node),
            ValueType::Rust(ty) if graph.oracle.semantic().vector_layout(*ty).is_some()
        )
}

/// Whether `node` reaches only whole-value sinks (possibly wrapped inside
/// `MakeVariant`/`Aggregate` constructors that themselves reach only whole sinks).
fn only_whole_sinks(
    graph: &FunctionGraph,
    uses: &Uses,
    node: NodeId,
    owned_phis: &HashSet<NodeId>,
) -> bool {
    let mut stack = vec![node];
    let mut seen = HashSet::default();
    let mut budget = 64usize;
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        let cur_uses = uses.of(cur);
        if cur_uses.is_empty() {
            return false;
        }
        for use_ in cur_uses {
            if whole_sink(graph, use_.user, use_.kind(), owned_phis) {
                continue;
            }
            if matches!(
                graph.op(use_.user),
                Opcode::MakeVariant | Opcode::Aggregate
            ) && !is_vector_aggregate(graph, use_.user)
                && matches!(use_.kind(), UseKind::Operand(_))
                && budget > 0
            {
                budget -= 1;
                stack.push(use_.user);
                continue;
            }
            return false;
        }
    }
    true
}

/// Whether `node` (and any structural wrappers/extractors built from it) never
/// feeds a scalarized (non-`owned_phis`) `Phi`, `TransmuteValue`, `Opaque`, or
/// `InsertField`, so its whole-value representation can safely stay in a private
/// immutable `StackSlot` while only `inspect_demand` leaves are decoded.
fn safe_for_hybrid_owned(
    graph: &FunctionGraph,
    uses: &Uses,
    node: NodeId,
    owned_phis: &HashSet<NodeId>,
) -> bool {
    let mut stack = vec![node];
    let mut seen = HashSet::default();
    let mut budget = 128usize;
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        for use_ in uses.of(cur) {
            if whole_sink(graph, use_.user, use_.kind(), owned_phis) {
                continue;
            }
            match graph.op(use_.user) {
                Opcode::VariantSwitch
                | Opcode::VariantOf
                | Opcode::Discriminant
                | Opcode::VariantWitness => {}
                Opcode::VariantField | Opcode::Field
                    if use_.kind() == UseKind::Operand(0) && budget > 0 =>
                {
                    budget -= 1;
                    stack.push(use_.user);
                }
                Opcode::MakeVariant | Opcode::Aggregate
                    if !is_vector_aggregate(graph, use_.user)
                        && matches!(use_.kind(), UseKind::Operand(_))
                        && budget > 0 =>
                {
                    budget -= 1;
                    stack.push(use_.user);
                }
                _ => return false,
            }
        }
    }
    true
}

pub(super) fn is_large_enum(graph: &FunctionGraph, ty: TyId) -> bool {
    graph.oracle.semantic().is_enum(ty)
        && graph.oracle.size_align(ty).is_some_and(|l| l.size >= 24)
        && owned_transport::scalar_leaves(graph, ty).is_some_and(|leaves| leaves > 6)
}

pub(super) fn select(graph: &FunctionGraph, owned_phis: &HashSet<NodeId>) -> HashSet<NodeId> {
    let uses = Uses::new(graph);
    graph
        .ids()
        .filter(|&node| {
            if graph.op(node) != Opcode::Projection {
                return false;
            }
            let src_op = graph.op(graph.input(node, 0));
            let payload = graph.payload(node);
            let is_boundary = matches!(
                (src_op, payload),
                (Opcode::Start, 2..) | (Opcode::Call | Opcode::CallIndirect, 2)
            );
            let is_load = src_op == Opcode::LoadValue && payload == 2;
            if !is_boundary && !is_load {
                return false;
            }
            let Some(ty) = graph.rust_type(node) else {
                return false;
            };
            if !graph.oracle.semantic().is_product(ty)
                && !graph.oracle.semantic().is_enum(ty)
                && !matches!(graph.oracle.shape(ty), TypeShape::Array { .. })
                && !graph.oracle.semantic().is_opaque_union(ty)
            {
                return false;
            }
            if is_load {
                // Keep small scalar-friendly loads (<= 24B or <= 4 leaves) in
                // registers; snapshot large aggregates/enums to avoid field explosion.
                let large = graph.oracle.size_align(ty).is_some_and(|l| l.size >= 24)
                    && owned_transport::scalar_leaves(graph, ty).is_some_and(|leaves| leaves > 4);
                if !large {
                    return false;
                }
            }
            if matches!(graph.oracle.shape(ty), TypeShape::Array { .. }) {
                return !uses.of(node).is_empty()
                    && uses.of(node).iter().all(|use_| {
                        matches!(
                            (graph.op(use_.user), use_.kind()),
                            (Opcode::Return, UseKind::Operand(1))
                                | (Opcode::StoreValue, UseKind::Operand(2))
                                | (Opcode::Call, UseKind::Operand(1..))
                                | (Opcode::CallIndirect, UseKind::Operand(2..))
                        )
                    });
            }
            only_whole_sinks(graph, &uses, node, owned_phis)
        })
        .collect()
}

/// Select large-enum boundary/load values that are BOTH inspected on a subset of
/// fields AND transported whole, returning their narrow `inspect_demand`.
pub(super) fn select_hybrid_owned(
    graph: &FunctionGraph,
    demands: &HashMap<NodeId, Demand>,
    inspect_demands: &HashMap<NodeId, Demand>,
    whole_transport: &HashSet<NodeId>,
    owned_phis: &HashSet<NodeId>,
    encoded: &HashSet<NodeId>,
) -> HashMap<NodeId, Demand> {
    let uses = Uses::new(graph);
    let mut selected = HashMap::default();
    for node in graph.ids() {
        if whole_transport.contains(&node)
            || encoded.contains(&node)
            || graph.op(node) != Opcode::Projection
        {
            continue;
        }
        let src_op = graph.op(graph.input(node, 0));
        let payload = graph.payload(node);
        if !matches!(
            (src_op, payload),
            (Opcode::Start, 2..)
                | (Opcode::Call | Opcode::CallIndirect | Opcode::LoadValue, 2)
        ) {
            continue;
        }
        let Some(ty) = graph.rust_type(node) else {
            continue;
        };
        if !is_large_enum(graph, ty) {
            continue;
        }
        if demands.get(&node) != Some(&Demand::All) {
            continue;
        }
        let Some(inspect) = inspect_demands.get(&node) else {
            continue;
        };
        if inspect == &Demand::All || inspect.is_none() {
            continue;
        }
        if safe_for_hybrid_owned(graph, &uses, node, owned_phis) {
            selected.insert(node, inspect.clone());
        }
    }
    selected
}

impl LayoutLowering<'_> {
    pub(super) fn snapshot_owned(
        &mut self,
        source_addr: NodeId,
        ty: TyId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> Result<NodeId, LayoutError> {
        let destination = self.opaque_slot(ty)?;
        let size = self
            .graph
            .oracle
            .size_align(ty)
            .ok_or_else(|| LayoutError::Unsupported("unsized owned snapshot".into()))?
            .size;
        self.raw_copy(source_addr, destination, size, control, effect);
        Ok(destination)
    }

    pub(super) fn transport_boundary(
        &mut self,
        node: NodeId,
        ty: TyId,
        control: &mut NodeId,
        effect: &mut NodeId,
    ) -> Result<Value, LayoutError> {
        self.stats.whole_value_transports += 1;
        // A call result already belongs to this invocation. Parameters may
        // point at caller-owned storage: capture their bytes at entry before
        // any call can mutate memory reachable through another argument.
        let source = self.graph.input(node, 0);
        let address = if self.graph.op(source) == Opcode::Start {
            self.snapshot_owned(node, ty, control, effect)?
        } else {
            node
        };
        Ok(Value {
            ty,
            parts: Parts::OwnedStorage(address),
        })
    }
}
