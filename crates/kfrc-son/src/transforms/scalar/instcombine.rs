//! Local integer folding and identities on the Rust graph.
//!
//! Rules retain the operand that can carry poison. Fixed operations remain on
//! their control/effect path. The pipeline owns graph compaction and
//! verification state.

use kfrc_body::{TyId, TypeOracle, TypeShape};

use crate::graph::{ComparePredicate, FunctionGraph, NodeId, Opcode};

mod bit_slices;
mod calls;
mod casts;
mod clamped_compare;
mod comparisons;
mod demanded;
mod narrow;
mod rules;
mod strength;

use rules::{Rule, enabled, record};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InstCombineStats {
    pub constants_folded: usize,
    pub identities_simplified: usize,
}

pub(crate) fn run(graph: &mut FunctionGraph) -> InstCombineStats {
    let mut stats = InstCombineStats::default();
    // Prefer full-value canonical forms before changing unobserved bits. For
    // example, known sign fill can make an OR after ASHR redundant; changing
    // ASHR to LSHR first would lose that fact and retain an extra OR.
    simplify(graph, &mut stats, rewrite_exact);
    let combined = combine_batch(graph, &mut stats);
    // One immutable use snapshot supplies the whole-value demand union. Local
    // per-use rules below require no global index and also serve splice seams.
    let merged = demanded::merge_uses(graph);
    stats.identities_simplified += merged;
    let per_use = simplify(graph, &mut stats, rewrite_demanded);
    if combined || merged != 0 || per_use {
        simplify(graph, &mut stats, rewrite_exact);
    }
    stats
}

/// Cost guards share one immutable use snapshot per sweep. New records wait
/// until the next sweep; local splice rewrites never build a global index.
fn combine_batch(graph: &mut FunctionGraph, stats: &mut InstCombineStats) -> bool {
    if !rules::any_enabled() {
        return false;
    }
    let multiplications = enabled(Rule::MulPowerOfTwo) || enabled(Rule::MulShiftFactor);
    let shifts = enabled(Rule::OppositeShifts);
    let truncations = enabled(Rule::TruncBinop);
    let mut any_changed = false;
    for _ in 0..3 {
        // Most graphs have no relevant nested expression. Avoid constructing
        // a whole-graph use index for unrelated casts and variable arithmetic.
        let nodes: Vec<_> = graph
            .ids()
            .filter(|&node| {
                if graph.resolve(node) != node {
                    return false;
                }
                match graph.op(node) {
                    Opcode::Mul if multiplications && graph.inputs(node).len() == 2 => {
                        graph.inputs(node).iter().any(|&input| {
                            let input = graph.resolve(input);
                            constant(graph, input)
                                .is_some_and(|bits| bits > 1 && bits.is_power_of_two())
                                || graph.op(input) == Opcode::ShiftLeft
                        })
                    }
                    Opcode::ShiftLeft | Opcode::ShiftRightLogical
                        if shifts && graph.inputs(node).len() == 2 =>
                    {
                        let inner = graph.resolve(graph.input(node, 0));
                        matches!(
                            (graph.op(node), graph.op(inner)),
                            (Opcode::ShiftLeft, Opcode::ShiftRightLogical)
                                | (Opcode::ShiftRightLogical, Opcode::ShiftLeft)
                        )
                    }
                    Opcode::IntCast if truncations && graph.inputs(node).len() == 1 => {
                        let inner = graph.resolve(graph.input(node, 0));
                        matches!(
                            graph.op(inner),
                            Opcode::BitAnd | Opcode::BitOr | Opcode::BitXor
                        )
                    }
                    _ => false,
                }
            })
            .collect();
        let mut changed = false;
        if !nodes.is_empty() {
            let uses = crate::analysis::uses::Uses::new(graph);
            for node in nodes {
                if graph.resolve(node) != node {
                    continue;
                }
                if let Some(replacement) = strength::combine(graph, node, &uses)
                    .or_else(|| narrow::combine(graph, node, &uses))
                {
                    graph.replace(node, replacement);
                    stats.identities_simplified += 1;
                    changed = true;
                }
            }
        }
        // Calls are changed in place only after the scalar sweep, using a
        // fresh snapshot for the transitive, all-use equality proof.
        let calls = calls::run(graph);
        stats.identities_simplified += calls;
        changed |= calls != 0;
        any_changed |= changed;
        if !changed {
            break;
        }
    }
    any_changed
}

fn simplify(
    graph: &mut FunctionGraph,
    stats: &mut InstCombineStats,
    rewrite: fn(&mut FunctionGraph, NodeId) -> Option<(NodeId, bool)>,
) -> bool {
    let mut any_changed = false;
    // Forwarding resolves immediately, so one sweep handles straight-line
    // expressions. A few further sweeps catch inputs built after their users
    // without an unbounded fixed-point loop on cyclic SSA graphs.
    for _ in 0..4 {
        let mut changed = false;
        let nodes: Vec<_> = graph.ids().collect();
        for node in nodes {
            if let Some((replacement, constant)) = rewrite(graph, node) {
                graph.replace(node, replacement);
                if constant {
                    stats.constants_folded += 1;
                } else {
                    stats.identities_simplified += 1;
                }
                changed = true;
                any_changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    any_changed
}

#[derive(Clone, Copy)]
struct Integer {
    bits: u8,
    signed: bool,
}

/// One scalar rewrite for a seeded worklist. The caller propagates users and
/// keeps NodeIds stable; witness-sensitive rules consult current proof edges.
pub(super) fn rewrite(graph: &mut FunctionGraph, node: NodeId) -> Option<(NodeId, bool)> {
    rewrite_exact(graph, node).or_else(|| rewrite_demanded(graph, node))
}

fn rewrite_demanded(graph: &mut FunctionGraph, node: NodeId) -> Option<(NodeId, bool)> {
    demanded::combine(graph, node).map(|replacement| (replacement, false))
}

fn rewrite_exact(graph: &mut FunctionGraph, node: NodeId) -> Option<(NodeId, bool)> {
    let ty = graph.rust_type(node)?;
    let Some(result) = integer(graph, ty) else {
        return rewrite_u128(graph, node, ty);
    };
    if let Some(bits) = fold(graph, node) {
        Some((
            graph.add_constant(u128::from(result.normalize(bits)), ty),
            true,
        ))
    } else {
        identity(graph, node, ty, result)
            .or_else(|| clamped_compare::combine(graph, node))
            .or_else(|| comparisons::combine(graph, node))
            .or_else(|| casts::combine(graph, node, ty, result))
            .or_else(|| combine(graph, node, ty, result))
            .or_else(|| bit_slices::combine(graph, node, ty, result))
            .or_else(|| redundant_mask(graph, node, ty, result))
            .map(|replacement| (replacement, false))
    }
}

/// Canonicalize the associative, commutative integer operations. Reassociation
/// retains the possibly-poisoned operand and never duplicates its computation.
/// The shared inner value is left intact for any other consumers.
fn combine(graph: &mut FunctionGraph, node: NodeId, ty: TyId, scalar: Integer) -> Option<NodeId> {
    use Opcode::*;
    let op = graph.op(node);
    if !matches!(op, Add | Mul | BitAnd | BitOr | BitXor)
        || !matches!(
            graph.oracle.shape(ty),
            TypeShape::Int { .. } | TypeShape::Bool
        )
        || graph.payload(node) != 0
        || !graph.control(node).is_none()
    {
        return None;
    }
    let left = graph.resolve(graph.input(node, 0));
    let right = graph.resolve(graph.input(node, 1));
    let a = constant(graph, left);
    let b = constant(graph, right);
    let outer = match (a, b) {
        (None, Some(bits)) => Some((left, bits)),
        (Some(bits), None) => Some((right, bits)),
        _ => None,
    };
    if let Some((inner, outer_bits)) = outer
        && graph.op(inner) == op
        && graph.payload(inner) == 0
        && graph.control(inner).is_none()
        && graph.rust_type(inner) == Some(ty)
    {
        let x = graph.resolve(graph.input(inner, 0));
        let y = graph.resolve(graph.input(inner, 1));
        let pair = match (constant(graph, x), constant(graph, y)) {
            (None, Some(bits)) => Some((x, bits)),
            (Some(bits), None) => Some((y, bits)),
            _ => None,
        };
        if let Some((value, inner_bits)) = pair {
            let bits = scalar.normalize(match op {
                Add => inner_bits.wrapping_add(outer_bits),
                Mul => inner_bits.wrapping_mul(outer_bits),
                BitAnd => inner_bits & outer_bits,
                BitOr => inner_bits | outer_bits,
                BitXor => inner_bits ^ outer_bits,
                _ => unreachable!(),
            });
            let constant = graph.add_constant(u128::from(bits), ty);
            return Some(graph.add_node(
                op,
                NodeId::NONE,
                &[value, constant],
                0,
                graph.value_type(node).clone(),
            ));
        }
    }
    // Constants go on the right for instruction selection. General commutative
    // matching belongs in GVN's key: reordering unrelated values here can
    // perturb tied-register allocation without removing any computation.
    let swap = a.is_some() && b.is_none();
    swap.then(|| {
        graph.add_node(
            op,
            NodeId::NONE,
            &[right, left],
            0,
            graph.value_type(node).clone(),
        )
    })
}

/// A redundant mask may be removed even if its input is poison: keep the
/// original input, including its flags, control dependencies and observation.
fn redundant_mask(
    graph: &FunctionGraph,
    node: NodeId,
    ty: TyId,
    scalar: Integer,
) -> Option<NodeId> {
    if !matches!(graph.op(node), Opcode::BitAnd | Opcode::BitOr)
        || graph.payload(node) != 0
        || !graph.control(node).is_none()
    {
        return None;
    }
    let left = graph.resolve(graph.input(node, 0));
    let right = graph.resolve(graph.input(node, 1));
    let (value, mask) = if let Some(mask) = constant(graph, right) {
        (left, mask)
    } else {
        (right, constant(graph, left)?)
    };
    if graph.rust_type(value) != Some(ty) {
        return None;
    }
    let known = crate::analysis::known_bits::of(graph, value)?;
    let redundant = match graph.op(node) {
        Opcode::BitAnd => (!mask & scalar.mask()) & !known.zero == 0,
        Opcode::BitOr => mask & !known.one == 0,
        _ => unreachable!(),
    };
    redundant.then_some(value)
}

impl Integer {
    fn mask(self) -> u64 {
        u64::MAX >> (64 - self.bits)
    }
    fn normalize(self, value: u64) -> u64 {
        value & self.mask()
    }
    fn signed(self, value: u64) -> i64 {
        let shift = 64 - self.bits;
        ((self.normalize(value) << shift) as i64) >> shift
    }
}

fn integer(graph: &FunctionGraph, ty: TyId) -> Option<Integer> {
    match graph.oracle.shape(ty) {
        TypeShape::Bool => Some(Integer {
            bits: 1,
            signed: false,
        }),
        TypeShape::Char => Some(Integer {
            bits: 32,
            signed: false,
        }),
        TypeShape::Int { width, signed } if width.bits(64) <= 64 => Some(Integer {
            bits: width.bits(64),
            signed: *signed,
        }),
        _ => None,
    }
}

pub(crate) fn constant(graph: &FunctionGraph, node: NodeId) -> Option<u64> {
    let node = graph.resolve(node);
    if graph.op(node) != Opcode::Const {
        return None;
    }
    let scalar = integer(graph, graph.rust_type(node)?)?;
    Some(scalar.normalize(graph.constant_value(node) as u64))
}

fn const_any_int(graph: &FunctionGraph, node: NodeId) -> Option<(u128, u8, bool)> {
    let node = graph.resolve(node);
    if graph.op(node) != Opcode::Const {
        return None;
    }
    let ty = graph.rust_type(node)?;
    let (bits, signed) = match graph.oracle.shape(ty) {
        TypeShape::Bool => (1, false),
        TypeShape::Char => (32, false),
        TypeShape::Int { width, signed } => (width.bits(64), *signed),
        _ => return None,
    };
    let mask = if bits == 128 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    };
    Some((graph.constant_value(node) & mask, bits, signed))
}

fn sign_extend_u128(value: u128, bits: u8) -> u128 {
    if bits >= 128 {
        value
    } else {
        let shift = 128 - u32::from(bits);
        (((value << shift) as i128) >> shift) as u128
    }
}

/// Constant folding and poison-preserving identities for 128-bit integers
/// (including lowered 128-bit SIMD vector packs such as `_mm_set_epi64x`).
fn rewrite_u128(graph: &mut FunctionGraph, node: NodeId, ty: TyId) -> Option<(NodeId, bool)> {
    let TypeShape::Int {
        width: kfrc_body::IntegerWidth::W128,
        ..
    } = graph.oracle.shape(ty)
    else {
        return None;
    };
    if !graph.control(node).is_none() {
        return None;
    }
    use Opcode::*;
    let op = graph.op(node);
    let payload = graph.payload(node);
    let inputs = graph.inputs(node);
    match op {
        IntCast if payload == 0 && inputs.len() == 1 => {
            let (val, src_bits, src_signed) = const_any_int(graph, inputs[0])?;
            let folded = if src_signed {
                sign_extend_u128(val, src_bits)
            } else {
                val
            };
            Some((graph.add_constant(folded, ty), true))
        }
        BitNot if payload == 0 && inputs.len() == 1 => {
            let (a, _, _) = const_any_int(graph, inputs[0])?;
            Some((graph.add_constant(!a, ty), true))
        }
        Negate if payload == 0 && inputs.len() == 1 => {
            let (a, _, _) = const_any_int(graph, inputs[0])?;
            Some((graph.add_constant(a.wrapping_neg(), ty), true))
        }
        BitOr | BitAnd | BitXor | Add | Sub | Mul | ShiftLeft | ShiftRightLogical
        | ShiftRightArithmetic
            if inputs.len() == 2 =>
        {
            let left = graph.resolve(inputs[0]);
            let right = graph.resolve(inputs[1]);
            let a = const_any_int(graph, left).map(|(v, _, _)| v);
            let b = const_any_int(graph, right).map(|(v, _, _)| v);
            let disjoint = crate::ArithmeticFlags::DISJOINT;
            let in_range = crate::ArithmeticFlags::AMOUNT_IN_RANGE;
            if let (Some(av), Some(bv)) = (a, b) {
                let folded = match op {
                    BitOr if payload == 0 || (payload == disjoint && (av & bv) == 0) => {
                        Some(av | bv)
                    }
                    BitAnd if payload == 0 => Some(av & bv),
                    BitXor if payload == 0 => Some(av ^ bv),
                    Add if payload == 0 => Some(av.wrapping_add(bv)),
                    Sub if payload == 0 => Some(av.wrapping_sub(bv)),
                    Mul if payload == 0 => Some(av.wrapping_mul(bv)),
                    ShiftLeft if payload == 0 || (payload == in_range && bv < 128) => {
                        Some(av.wrapping_shl((bv & 127) as u32))
                    }
                    ShiftRightLogical if payload == 0 || (payload == in_range && bv < 128) => {
                        Some(av.wrapping_shr((bv & 127) as u32))
                    }
                    ShiftRightArithmetic if payload == 0 || (payload == in_range && bv < 128) => {
                        Some(((av as i128).wrapping_shr((bv & 127) as u32)) as u128)
                    }
                    _ => None,
                };
                if let Some(val) = folded {
                    return Some((graph.add_constant(val, ty), true));
                }
            }
            // Poison-preserving identities: keep the non-constant operand intact.
            let replacement = match op {
                BitOr if (payload == 0 || payload == disjoint) && b == Some(0) => left,
                BitOr if (payload == 0 || payload == disjoint) && a == Some(0) => right,
                Add | BitXor if payload == 0 && b == Some(0) => left,
                Add | BitXor if payload == 0 && a == Some(0) => right,
                Sub if payload == 0 && b == Some(0) => left,
                ShiftLeft | ShiftRightLogical | ShiftRightArithmetic
                    if (payload == 0 || payload == in_range) && b == Some(0) =>
                {
                    left
                }
                Mul if payload == 0 && b == Some(1) => left,
                Mul if payload == 0 && a == Some(1) => right,
                BitAnd if payload == 0 && b == Some(u128::MAX) => left,
                BitAnd if payload == 0 && a == Some(u128::MAX) => right,
                _ => return None,
            };
            (graph.rust_type(replacement) == Some(ty)).then_some((replacement, false))
        }
        _ => None,
    }
}

fn fold(graph: &FunctionGraph, node: NodeId) -> Option<u64> {
    evaluate(graph, node, |input| constant(graph, input))
}

pub(crate) fn supports_evaluation(op: Opcode) -> bool {
    use Opcode::*;
    op.integer_intrinsic_arity().is_some()
        || (op == MulOverflow && fold_mul_overflow_enabled())
        || matches!(
            op,
            Add | Sub
                | Mul
                | BitAnd
                | BitOr
                | BitXor
                | ShiftLeft
                | ShiftRightArithmetic
                | ShiftRightLogical
                | Negate
                | BitNot
                | IntCast
                | Compare
        )
}

fn fold_mul_overflow_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("KFRC_FOLD_MUL_OVERFLOW").as_deref() != Ok("0"))
}

pub(crate) fn evaluate(
    graph: &FunctionGraph,
    node: NodeId,
    constant: impl Fn(NodeId) -> Option<u64>,
) -> Option<u64> {
    let result = integer(graph, graph.rust_type(node)?)?;
    use Opcode::*;
    let op = graph.op(node);
    if op.integer_intrinsic_arity().is_some() {
        let inputs = graph.inputs(node);
        let source = integer(graph, graph.rust_type(inputs[0])?)?;
        let values = inputs
            .iter()
            .map(|&input| constant(input))
            .collect::<Option<Vec<_>>>()?;
        let (value, poison) = crate::intrinsic::evaluate(
            op,
            graph.payload(node),
            source.bits,
            source.signed,
            &values,
        );
        return (!poison).then_some(value);
    }
    if !supports_evaluation(op) {
        return None;
    }
    let inputs = graph.inputs(node);
    let source = integer(graph, graph.rust_type(graph.resolve(*inputs.first()?))?)?;
    let a = constant(inputs[0])?;
    let b = if inputs.len() == 2 {
        constant(inputs[1])?
    } else {
        0
    };
    let shift = (b % u64::from(source.bits)) as u32;
    if crate::ArithmeticFlags::allowed(op).is_some()
        && crate::ArithmeticFlags(graph.payload(node)).violated(op, source.bits, a, b)
    {
        // Retain the operation: replacing poison by a constant would hide the
        // source contract violation from the interpreter and later proofs.
        return None;
    }
    Some(result.normalize(match op {
        Add => a.wrapping_add(b),
        Sub => a.wrapping_sub(b),
        Mul => a.wrapping_mul(b),
        // Both operands must be constants in the caller's lattice. Never
        // fold zero times an unknown value: that could discard source poison.
        MulOverflow if source.signed => {
            let product = i128::from(source.signed(a)) * i128::from(source.signed(b));
            let min = -(1i128 << (source.bits - 1));
            let max = (1i128 << (source.bits - 1)) - 1;
            u64::from(product < min || product > max)
        }
        MulOverflow => {
            let product = u128::from(a) * u128::from(b);
            u64::from(product > (1u128 << source.bits) - 1)
        }
        BitAnd => a & b,
        BitOr => a | b,
        BitXor => a ^ b,
        ShiftLeft => a.wrapping_shl(shift),
        ShiftRightLogical => a.wrapping_shr(shift),
        ShiftRightArithmetic => (source.signed(a) >> shift) as u64,
        Negate => a.wrapping_neg(),
        BitNot => !a,
        IntCast => {
            if source.signed {
                source.signed(a) as u64
            } else {
                a
            }
        }
        Compare => u64::from(match ComparePredicate::from_payload(graph.payload(node)) {
            ComparePredicate::Equal => a == b,
            ComparePredicate::NotEqual => a != b,
            ComparePredicate::SignedLess => source.signed(a) < source.signed(b),
            ComparePredicate::SignedLessEqual => source.signed(a) <= source.signed(b),
            ComparePredicate::SignedGreater => source.signed(a) > source.signed(b),
            ComparePredicate::SignedGreaterEqual => source.signed(a) >= source.signed(b),
            ComparePredicate::UnsignedLess => a < b,
            ComparePredicate::UnsignedLessEqual => a <= b,
            ComparePredicate::UnsignedGreater => a > b,
            ComparePredicate::UnsignedGreaterEqual => a >= b,
        }),
        _ => unreachable!(),
    }))
}

fn identity(graph: &FunctionGraph, node: NodeId, ty: TyId, scalar: Integer) -> Option<NodeId> {
    use Opcode::*;
    if graph.op(node) == BitNot {
        let inner = graph.resolve(graph.input(node, 0));
        if graph.op(inner) == BitNot {
            let original = graph.resolve(graph.input(inner, 0));
            return (graph.rust_type(original) == Some(ty)).then_some(original);
        }
    }
    let inputs = graph.inputs(node);
    if matches!(graph.op(node), ByteSwap | BitReverse) {
        let inner = graph.resolve(inputs[0]);
        if graph.op(inner) == graph.op(node) {
            return Some(graph.resolve(graph.input(inner, 0)));
        }
        if graph.op(node) == ByteSwap && scalar.bits == 8 {
            return Some(inner);
        }
    }
    if graph.op(node) == FunnelShift {
        let hi = graph.resolve(inputs[0]);
        let lo = graph.resolve(inputs[1]);
        // An arbitrary unused funnel half may be poison, so only rotate(x,x)
        // may discard one data operand. Do not erase an invalid amount promise.
        if hi == lo
            && let Some(amount) = constant(graph, inputs[2])
        {
            let in_range =
                graph.payload(node) & crate::IntegerIntrinsicPayload::AMOUNT_IN_RANGE != 0;
            if amount % u64::from(scalar.bits) == 0
                && (!in_range || amount < u64::from(scalar.bits))
            {
                return Some(hi);
            }
        }
        return None;
    }
    if inputs.len() != 2 {
        return None;
    }
    let left = graph.resolve(inputs[0]);
    let right = graph.resolve(inputs[1]);
    let right_constant = constant(graph, right);
    let left_constant = constant(graph, left);
    // These identities retain exactly the possibly-poisoned input. Rules such
    // as x*0 -> 0 and x^x -> 0 would incorrectly erase poison in the reference
    // semantics, so they are deliberately absent.
    let replacement = match graph.op(node) {
        Add | BitOr | BitXor if right_constant == Some(0) => left,
        Add | BitOr | BitXor if left_constant == Some(0) => right,
        Sub | ShiftLeft | ShiftRightArithmetic | ShiftRightLogical if right_constant == Some(0) => {
            left
        }
        Mul if right_constant == Some(1) => left,
        Mul if left_constant == Some(1) => right,
        BitAnd if right_constant == Some(scalar.mask()) => left,
        BitAnd if left_constant == Some(scalar.mask()) => right,
        _ => return None,
    };
    (graph.rust_type(replacement) == Some(ty)).then_some(replacement)
}

#[cfg(test)]
#[path = "instcombine/overflow_tests.rs"]
mod overflow_tests;

#[cfg(test)]
mod u128_tests {
    use super::run;
    use crate::ArithmeticFlags;
    use crate::graph::{FunctionGraph, GraphLevel, NodeId, Opcode, ValueType};
    use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};

    #[test]
    fn u128_constant_folding_and_identities_preserve_poison() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let u128_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W128,
                signed: false,
            },
            Some(SizeAlign {
                size: 16,
                align: 16,
            }),
        );
        let mut graph = FunctionGraph::new(
            "u128_pack",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        graph.level = GraphLevel::Layout;
        graph.start = graph.add_node(
            Opcode::Start,
            NodeId::NONE,
            &[],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(u128_ty),
            ]),
        );
        let ctrl = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            0,
            ValueType::Control,
        );
        let mem = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            1,
            ValueType::Effect,
        );
        let arg = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            2,
            ValueType::Rust(u128_ty),
        );
        // Simulate `_mm_set_epi64x(0x01c6e41596, 0x0154442bd4)` + `| 0` identity.
        let hi64 = graph.add_constant(0x01c6_e415_96, u64_ty);
        let lo64 = graph.add_constant(0x0154_442b_d4, u64_ty);
        let hi128 = graph.add_node(
            Opcode::IntCast,
            NodeId::NONE,
            &[hi64],
            0,
            ValueType::Rust(u128_ty),
        );
        let lo128 = graph.add_node(
            Opcode::IntCast,
            NodeId::NONE,
            &[lo64],
            0,
            ValueType::Rust(u128_ty),
        );
        let sh64 = graph.add_constant(64, u128_ty);
        let shifted = graph.add_node(
            Opcode::ShiftLeft,
            NodeId::NONE,
            &[hi128, sh64],
            ArithmeticFlags::AMOUNT_IN_RANGE,
            ValueType::Rust(u128_ty),
        );
        let packed = graph.add_node(
            Opcode::BitOr,
            NodeId::NONE,
            &[shifted, lo128],
            ArithmeticFlags::DISJOINT,
            ValueType::Rust(u128_ty),
        );
        let zero = graph.add_constant(0, u128_ty);
        let arg_or_zero = graph.add_node(
            Opcode::BitOr,
            NodeId::NONE,
            &[arg, zero],
            ArithmeticFlags::DISJOINT,
            ValueType::Rust(u128_ty),
        );
        // Poisonous disjoint OR (overlapping bits) must NOT fold.
        let bad_disjoint = graph.add_node(
            Opcode::BitOr,
            NodeId::NONE,
            &[lo128, lo128],
            ArithmeticFlags::DISJOINT,
            ValueType::Rust(u128_ty),
        );
        let xored = graph.add_node(
            Opcode::BitXor,
            NodeId::NONE,
            &[packed, arg_or_zero],
            0,
            ValueType::Rust(u128_ty),
        );
        let _ret = graph.add_node(
            Opcode::Return,
            ctrl,
            &[mem, xored],
            0,
            ValueType::Control,
        );

        let stats = run(&mut graph);
        assert!(stats.constants_folded >= 4);
        let expected = (0x01c6_e415_96u128 << 64) | 0x0154_442b_d4u128;
        let resolved_packed = graph.resolve(packed);
        assert_eq!(graph.op(resolved_packed), Opcode::Const);
        assert_eq!(graph.constant_value(resolved_packed), expected);
        assert_eq!(graph.resolve(arg_or_zero), arg);
        assert_eq!(graph.op(graph.resolve(bad_disjoint)), Opcode::BitOr);
    }
}
