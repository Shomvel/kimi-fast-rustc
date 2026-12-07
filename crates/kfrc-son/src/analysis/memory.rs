//! Whole-function allocation provenance and conservative escape facts.
//!
//! A root crossing a value Phi, aggregate packaging, an unknown call, a store
//! of its address or pointer-to-integer conversion escapes for the whole
//! function (W05/F46/F49/F50). No facts come from &T or &mut T alone.

use kfrc_body::fx_hash::{HashMap, HashSet};
use std::collections::VecDeque;

use crate::analysis::uses::{UseKind, Uses};
use crate::{FunctionGraph, GraphLevel, NodeId, Opcode, ValueType};
use kfrc_body::{TyId, TypeOracle, TypeShape};

#[path = "memory_locations.rs"]
mod locations;
pub use locations::{MemoryLocation, MemoryLocations};

pub struct MemoryFacts {
    roots: Vec<Option<NodeId>>,
    locals: HashMap<u32, NodeId>,
    identities: HashMap<NodeId, u32>,
    escaped: HashSet<u32>,
    /// Locals whose address may have escaped with write capability (RSU-2.4).
    /// Passing a local exclusively to `Frozen` or read-only non-capturing calls
    /// still sets `escaped` (preventing scalar slot promotion) but does not set
    /// `write_escaped`, allowing `forward` to reuse values across calls.
    write_escaped: HashSet<u32>,
    pub node_visits: usize,
    pub edge_visits: usize,
}

impl MemoryFacts {
    pub fn new(graph: &FunctionGraph) -> Self {
        let uses = Uses::new(graph);
        let mut facts = Self {
            roots: vec![None; graph.len()],
            locals: HashMap::default(),
            identities: HashMap::default(),
            escaped: HashSet::default(),
            write_escaped: HashSet::default(),
            node_visits: 0,
            edge_visits: 0,
        };
        let mut queue = VecDeque::new();
        for node in graph.ids() {
            facts.node_visits += 2; // Uses construction plus this provenance scan.
            facts.edge_visits +=
                graph.inputs(node).len() + usize::from(!graph.control(node).is_none());
            let local = match graph.op(node) {
                Opcode::LocalSlot => Some(graph.payload(node)),
                Opcode::StackSlot => graph.stack_slot_locals.get(&graph.payload(node)).copied(),
                _ => None,
            };
            if let Some(local) = local {
                if facts.locals.insert(local, node).is_some() {
                    facts.escaped.insert(local);
                    facts.write_escaped.insert(local);
                }
                facts.identities.insert(node, local);
            }
            if local.is_some() || graph.op(node) == Opcode::SymbolAddress {
                facts.roots[node.index()] = Some(node);
                queue.push_back(node);
            }
        }
        while let Some(node) = queue.pop_front() {
            let root = facts.roots[node.index()].expect("queued provenance root");
            for usage in uses.of(node) {
                facts.edge_visits += 1;
                let user = usage.user;
                let mut derived = false;
                let mut read_only_call_escape = false;
                let safe = match usage.kind() {
                    UseKind::Control => false,
                    UseKind::Operand(index) => {
                        if index == 0 && address_projection(graph, user) {
                            derived = true;
                            true
                        } else if index == 1 && graph.op(user) == Opcode::RequireDefined {
                            // This semantic requirement neither captures the
                            // address nor produces a derived pointer value.
                            true
                        } else if index >= 1 && graph.op(user) == Opcode::Call {
                            // RSU-2.4: a direct call taking this argument as
                            // proven ReadOnly/ReadNone + NoCapture, or taking
                            // the entire local slot as a sized `Frozen`
                            // reference (`T: Freeze`, excluding partial-field
                            // or unsized borrows per N5.7), cannot write or
                            // retain a writable alias to this local slot.
                            let arg = index - 1;
                            let payload = graph.payload(user);
                            let whole_slot_frozen = is_whole_root_cast(graph, node, root)
                                && matches!(
                                    graph.callee_permission(payload, arg),
                                    crate::ArgPermission::Frozen {
                                        dereferenceable: Some(bytes)
                                    } if bytes != 0
                                        && graph
                                            .rust_type(root)
                                            .and_then(|ty| graph.oracle.semantic().thin_pointee(ty))
                                            .and_then(|pointee| graph.oracle.size_align(pointee))
                                            .is_some_and(|layout| layout.size == bytes)
                                );
                            let readonly_nocapture = graph
                                .callee_attrs(payload)
                                .and_then(|attrs| attrs.arguments.get(arg))
                                .is_some_and(|arg_attrs| {
                                    arg_attrs.nocapture && arg_attrs.memory.cannot_write()
                                });
                            if whole_slot_frozen || readonly_nocapture {
                                read_only_call_escape = true;
                            }
                            false
                        } else {
                            (index == 1
                                && matches!(
                                    graph.op(user),
                                    Opcode::Load
                                        | Opcode::Store
                                        | Opcode::LoadValue
                                        | Opcode::StoreValue
                                        | Opcode::SetVariant
                                        | Opcode::SlotLive
                                        | Opcode::SlotDead
                                        | Opcode::CopyNonOverlapping
                                ))
                                || (index == 2 && graph.op(user) == Opcode::CopyNonOverlapping)
                        }
                    }
                };
                if derived && facts.roots[user.index()].is_none() {
                    facts.roots[user.index()] = Some(root);
                    queue.push_back(user);
                }
                if !safe && let Some(local) = facts.identities.get(&root) {
                    facts.escaped.insert(*local);
                    if !read_only_call_escape {
                        facts.write_escaped.insert(*local);
                    }
                }
            }
        }
        facts
    }

    pub fn root(&self, node: NodeId) -> Option<NodeId> {
        self.roots.get(node.index()).copied().flatten()
    }

    pub fn local_root(&self, local: u32) -> Option<NodeId> {
        self.locals.get(&local).copied()
    }

    pub fn local_identity(&self, root: NodeId) -> Option<u32> {
        self.identities.get(&root).copied()
    }

    pub fn is_unescaped_local(&self, local: u32) -> bool {
        self.locals.contains_key(&local) && !self.escaped.contains(&local)
    }

    pub fn is_non_write_escaped_local(&self, local: u32) -> bool {
        self.locals.contains_key(&local) && !self.write_escaped.contains(&local)
    }

    pub fn local_roots(&self) -> impl Iterator<Item = (u32, NodeId)> + '_ {
        self.locals.iter().map(|(&local, &node)| (local, node))
    }
}

fn is_whole_root_cast(graph: &FunctionGraph, mut node: NodeId, root: NodeId) -> bool {
    for _ in 0..8 {
        node = graph.resolve(node);
        if node == root {
            return true;
        }
        if graph.op(node) == Opcode::PointerCast {
            node = graph.input(node, 0);
        } else {
            return false;
        }
    }
    false
}

fn address_projection(graph: &FunctionGraph, node: NodeId) -> bool {
    matches!(
        graph.op(node),
        Opcode::FieldAddr | Opcode::VariantFieldAddr | Opcode::IndexAddr | Opcode::PointerCast
    ) || (graph.level == GraphLevel::Layout
        && matches!(graph.op(node), Opcode::PtrOffset | Opcode::IntCast)
        && matches!(graph.value_type(node), ValueType::Rust(ty) | ValueType::LayoutValue(ty)
                if matches!(graph.oracle.semantic().shape(*ty), TypeShape::Reference { .. } | TypeShape::RawPointer { .. } | TypeShape::PlaceAddress { .. })))
}

/// Provenance of an address derived from a `Start` parameter (direct reference,
/// `Box<T, Global>`, or direct reference/`Box` field of a value-passed struct/tuple).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParameterSource {
    /// Direct parameter `arg_index` (`Start` projection `arg_index + 2`).
    Direct(usize),
    /// Direct field `(arg_index, field_index)` of a value-passed aggregate parameter.
    Field(usize, u32),
}

/// Permission attached to a [`ParameterSource`].
pub fn parameter_permission(
    graph: &FunctionGraph,
    source: ParameterSource,
) -> crate::ArgPermission {
    match source {
        ParameterSource::Direct(index) => graph.arg_permission(index),
        ParameterSource::Field(index, field) => graph.arg_field_permission(index, field),
    }
}

/// Whether `Field(container, field_index)` extracts the sole non-ZST field of a
/// single-pointer transparent wrapper struct (e.g. `Box` -> `Unique` -> `NonNull` -> `*const T`).
fn is_single_pointer_wrapper_field(graph: &FunctionGraph, container: NodeId, field: u32) -> bool {
    let Some(ty) = graph.rust_type(container) else {
        return false;
    };
    if !matches!(graph.oracle.semantic().shape(ty), TypeShape::Adt { .. })
        || graph.oracle.semantic().is_enum(ty)
        || graph.oracle.semantic().is_union(ty)
    {
        return false;
    }
    let Some(fields) = graph.oracle.semantic().field_types(ty, None) else {
        return false;
    };
    let mut non_zst_index = None;
    for (idx, field_ty) in fields.into_iter().enumerate() {
        let is_zst = graph
            .oracle
            .size_align(field_ty)
            .is_some_and(|layout| layout.size == 0);
        if !is_zst {
            if non_zst_index.is_some() {
                return false;
            }
            non_zst_index = Some(idx as u32);
        }
    }
    non_zst_index == Some(field)
}

/// If `address` is provably derived solely from a single `Start` parameter or
/// recorded shallow aggregate field, returns its [`ParameterSource`]. Never
/// crosses memory loads, call results, or integer-to-pointer casts (RSU-2.2 / RSU-4).
pub fn parameter_source(graph: &FunctionGraph, address: NodeId) -> Option<ParameterSource> {
    let mut on_stack = HashSet::default();
    let mut budget = 32usize;
    let mut found = None;
    if trace_parameter_source(graph, address, &mut on_stack, &mut budget, &mut found) {
        found
    } else {
        None
    }
}

/// If `address` is provably derived solely from a single direct `Start`
/// parameter `arg_index`, returns `Some(arg_index)`.
pub fn parameter_root(graph: &FunctionGraph, address: NodeId) -> Option<usize> {
    match parameter_source(graph, address) {
        Some(ParameterSource::Direct(index)) => Some(index),
        _ => None,
    }
}

fn trace_parameter_source(
    graph: &FunctionGraph,
    node: NodeId,
    on_stack: &mut HashSet<NodeId>,
    budget: &mut usize,
    found: &mut Option<ParameterSource>,
) -> bool {
    let mut node = graph.resolve(node);
    loop {
        if node.is_none() || *budget == 0 {
            return false;
        }
        *budget -= 1;
        match graph.op(node) {
            Opcode::Projection if graph.resolve(graph.input(node, 0)) == graph.start => {
                let payload = graph.payload(node) as usize;
                if payload < 2 {
                    return false;
                }
                let src = ParameterSource::Direct(payload - 2);
                match *found {
                    None => {
                        *found = Some(src);
                        return true;
                    }
                    Some(prev) => return prev == src,
                }
            }
            Opcode::PointerCast
            | Opcode::FieldAddr
            | Opcode::VariantFieldAddr
            | Opcode::IndexAddr
            | Opcode::WidePtr => node = graph.resolve(graph.input(node, 0)),
            Opcode::Field => {
                let base = graph.resolve(graph.input(node, 0));
                let field_idx = graph.payload(node);
                // Direct field of a Start aggregate parameter with a recorded field permission.
                if graph.op(base) == Opcode::Projection
                    && graph.resolve(graph.input(base, 0)) == graph.start
                    && graph.payload(base) >= 2
                {
                    let param = graph.payload(base) as usize - 2;
                    if graph.arg_field_permission(param, field_idx) != crate::ArgPermission::None {
                        let src = ParameterSource::Field(param, field_idx);
                        match *found {
                            None => {
                                *found = Some(src);
                                return true;
                            }
                            Some(prev) => return prev == src,
                        }
                    }
                }
                // Data pointer (field 0) of a wide reference or single-pointer wrapper (`Box`/`Unique`/`NonNull`).
                let is_wide_ref_data = field_idx == 0
                    && matches!(
                        graph.value_type(base),
                        ValueType::Rust(ty)
                            if matches!(
                                graph.oracle.semantic().shape(*ty),
                                TypeShape::Reference { .. }
                            )
                    );
                if is_wide_ref_data || is_single_pointer_wrapper_field(graph, base, field_idx) {
                    node = base;
                } else {
                    return false;
                }
            }
            Opcode::Phi if !matches!(graph.value_type(node), ValueType::Effect) => {
                if !on_stack.insert(node) {
                    return true;
                }
                let inputs: Vec<_> = graph.inputs(node)[1..].to_vec();
                let ok = inputs
                    .into_iter()
                    .all(|input| trace_parameter_source(graph, input, on_stack, budget, found));
                on_stack.remove(&node);
                return ok;
            }
            _ => return false,
        }
    }
}

/// Whether `address` is derived solely from immutable non-TLS static data
/// (excluding `static mut` and `UnsafeCell`/`Atomic*`, which rustc CTFE marks
/// `writable = true`, satisfying RSU-2.3 / N2.3).
pub fn is_immutable_static_address(graph: &FunctionGraph, address: NodeId) -> bool {
    let mut on_stack = HashSet::default();
    let mut budget = 32usize;
    immutable_static_based(graph, address, &mut on_stack, &mut budget)
}

fn immutable_static_based(
    graph: &FunctionGraph,
    node: NodeId,
    on_stack: &mut HashSet<NodeId>,
    budget: &mut usize,
) -> bool {
    let mut node = graph.resolve(node);
    loop {
        if node.is_none() || *budget == 0 {
            return false;
        }
        *budget -= 1;
        match graph.op(node) {
            Opcode::SymbolAddress => {
                return graph
                    .symbols
                    .get(graph.payload(node) as usize)
                    .and_then(|(sym, _)| graph.data_object(sym))
                    .is_some_and(|obj| !obj.writable && !obj.thread_local);
            }
            Opcode::PointerCast
            | Opcode::FieldAddr
            | Opcode::VariantFieldAddr
            | Opcode::IndexAddr
            | Opcode::WidePtr => node = graph.resolve(graph.input(node, 0)),
            Opcode::Field
                if graph.payload(node) == 0
                    && matches!(
                        graph.value_type(graph.resolve(graph.input(node, 0))),
                        ValueType::Rust(ty) if matches!(
                            graph.oracle.semantic().shape(*ty),
                            TypeShape::Reference { .. }
                        )
                    ) =>
            {
                node = graph.resolve(graph.input(node, 0))
            }
            Opcode::Phi if !matches!(graph.value_type(node), ValueType::Effect) => {
                if !on_stack.insert(node) {
                    return true;
                }
                let inputs: Vec<_> = graph.inputs(node)[1..].to_vec();
                let ok = inputs
                    .into_iter()
                    .all(|input| immutable_static_based(graph, input, on_stack, budget));
                on_stack.remove(&node);
                return ok;
            }
            _ => return false,
        }
    }
}

/// Whether `address` is based on a `Frozen` parameter (RS5.2 parameter root).
///
/// The query walks back through address arithmetic, retyping, the data
/// pointer of a wide reference and value Phis whose every input qualifies.
/// A pointer loaded from memory, returned by a call or converted from an
/// integer is not based on the parameter, so `&&T` gives its inner pointer no
/// permission. rustc-O marks such parameters `noalias readonly` (D1): no
/// access during this execution writes memory reached through them.
pub fn is_frozen_parameter_address(graph: &FunctionGraph, address: NodeId) -> bool {
    let has_frozen = graph
        .arg_permissions
        .iter()
        .any(|permission| permission.is_frozen())
        || graph
            .arg_field_permissions
            .values()
            .any(|permission| permission.is_frozen());
    if !has_frozen {
        return false;
    }
    let mut on_stack = HashSet::default();
    let mut budget = 32usize;
    frozen_parameter_based(graph, address, &mut on_stack, &mut budget)
}

fn frozen_parameter_based(
    graph: &FunctionGraph,
    node: NodeId,
    on_stack: &mut HashSet<NodeId>,
    budget: &mut usize,
) -> bool {
    let mut node = graph.resolve(node);
    loop {
        if node.is_none() || *budget == 0 {
            return false;
        }
        *budget -= 1;
        match graph.op(node) {
            Opcode::Projection if graph.resolve(graph.input(node, 0)) == graph.start => {
                let payload = graph.payload(node) as usize;
                return payload >= 2 && graph.arg_permission(payload - 2).is_frozen();
            }
            Opcode::PointerCast
            | Opcode::FieldAddr
            | Opcode::VariantFieldAddr
            | Opcode::IndexAddr
            | Opcode::WidePtr => node = graph.resolve(graph.input(node, 0)),
            Opcode::Field => {
                let base = graph.resolve(graph.input(node, 0));
                let field_idx = graph.payload(node);
                // RSU-4.2: direct Frozen field inside a value-passed aggregate parameter.
                if graph.op(base) == Opcode::Projection
                    && graph.resolve(graph.input(base, 0)) == graph.start
                    && graph.payload(base) >= 2
                {
                    let param = graph.payload(base) as usize - 2;
                    if graph.arg_field_permission(param, field_idx).is_frozen() {
                        return true;
                    }
                }
                // The data pointer of a wide reference shares its provenance.
                if field_idx == 0
                    && matches!(
                        graph.value_type(base),
                        ValueType::Rust(ty) if matches!(
                            graph.oracle.semantic().shape(*ty),
                            TypeShape::Reference { .. }
                        )
                    )
                {
                    node = base;
                } else {
                    return false;
                }
            }
            // A Phi on the current path stands for the values it merges: if
            // every other input is parameter-based, so is every iteration.
            Opcode::Phi if !matches!(graph.value_type(node), ValueType::Effect) => {
                if !on_stack.insert(node) {
                    return true;
                }
                let inputs: Vec<_> = graph.inputs(node)[1..].to_vec();
                let based = inputs
                    .into_iter()
                    .all(|input| frozen_parameter_based(graph, input, on_stack, budget));
                on_stack.remove(&node);
                return based;
            }
            _ => return false,
        }
    }
}
