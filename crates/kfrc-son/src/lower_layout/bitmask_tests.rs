//! Fold chains of small-window integer/`char` membership tests after publishing
//! L into a single bounds + bitmask test (or a single contiguous range test).
//!
//! All merged branches must reach the same merge region with identical Phi
//! values and effects, with no fixed operations or anchored values between
//! tests. Non-matching intermediate tests of the same value may be skipped only
//! when their value sets are strictly disjoint from every moved test.
use super::range_tests::{failure, next_branch, projections, same_merge_values};
use crate::analysis::uses::Uses;
use crate::{ComparePredicate as P, FunctionGraph, GraphLevel, NodeId, Opcode, ValueType};
use kfrc_body::fx_hash::HashSet;
use kfrc_body::{IntegerWidth, SizeAlign, TypeOracle, TypeShape};

const MAX_CHAIN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ValueSet {
    /// Minimum matched value in ranked order (raw for unsigned/`char`,
    /// sign-biased `raw ^ sign_bit` for signed integers).
    min: u64,
    /// Maximum matched value in ranked order (`min <= max`, `max - min < 64`).
    max: u64,
    /// Bit `k` is set iff ranked value `min + k` is in the set.
    mask: u64,
}

impl ValueSet {
    fn span_mask(span: u64) -> u64 {
        debug_assert!(span < 64);
        if span == 63 {
            u64::MAX
        } else {
            (1u64 << (span + 1)) - 1
        }
    }

    fn singleton(ranked: u64) -> Self {
        Self {
            min: ranked,
            max: ranked,
            mask: 1,
        }
    }

    fn interval(low: u64, high: u64) -> Option<Self> {
        let span = high.checked_sub(low)?;
        (span < 64).then(|| Self {
            min: low,
            max: high,
            mask: Self::span_mask(span),
        })
    }

    fn double_interval(low: u64, high_start: u64, span: u64) -> Option<Self> {
        let high_end = high_start.checked_add(span)?;
        let total_span = high_end.checked_sub(low)?;
        let shift = high_start.checked_sub(low)?;
        if total_span >= 64 || span >= 64 || shift >= 64 {
            return None;
        }
        let part = Self::span_mask(span);
        Some(Self {
            min: low,
            max: high_end,
            mask: part | (part << shift),
        })
    }

    fn disjoint(self, other: Self) -> bool {
        if self.max < other.min || other.max < self.min {
            return true;
        }
        let overlap_lo = self.min.max(other.min);
        let a = self.mask >> (overlap_lo - self.min);
        let b = other.mask >> (overlap_lo - other.min);
        (a & b) == 0
    }

    fn union(self, other: Self) -> Option<Self> {
        let min = self.min.min(other.min);
        let max = self.max.max(other.max);
        if max - min >= 64 {
            return None;
        }
        let mask = (self.mask << (self.min - min)) | (other.mask << (other.min - min));
        Some(Self { min, max, mask })
    }

    fn is_contiguous(self) -> bool {
        self.mask == Self::span_mask(self.max - self.min)
    }
}

#[derive(Clone, Copy)]
struct Test {
    value: NodeId,
    bits: u8,
    signed: bool,
    set: ValueSet,
}

struct ChainItem {
    branch: NodeId,
    hit_side: usize,
    set: ValueSet,
    target: Option<(NodeId, usize)>,
}

struct Plan {
    first: NodeId,
    first_hit: usize,
    retired: Vec<(NodeId, usize)>,
    value: NodeId,
    bits: u8,
    signed: bool,
    set: ValueSet,
}

pub(super) fn run(graph: &mut FunctionGraph) -> usize {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if graph.level != GraphLevel::Layout
        || !*ENABLED.get_or_init(|| std::env::var("KFRC_BITMASK_TESTS").as_deref() != Ok("0"))
    {
        return 0;
    }
    let branches: Vec<_> = graph.ids().filter(|&n| graph.op(n) == Opcode::If).collect();
    if branches.len() < 2 {
        return 0;
    }
    let mut uses = None;
    let mut claimed: HashSet<NodeId> = HashSet::default();
    let mut plans: Vec<Plan> = Vec::new();
    for root in branches {
        if claimed.contains(&root) {
            continue;
        }
        if extract_test(graph, root, 0).is_none() && extract_test(graph, root, 1).is_none() {
            continue;
        }
        let uses = uses.get_or_insert_with(|| Uses::new(graph));
        if let Some((plan, span)) = plan_from(graph, uses, root, &claimed) {
            claimed.extend(span);
            plans.push(plan);
        }
    }
    let mut count = 0;
    for plan in plans {
        if apply(graph, &plan) {
            count += 1;
        }
    }
    count
}

fn plan_from(
    graph: &FunctionGraph,
    uses: &Uses,
    root: NodeId,
    claimed: &HashSet<NodeId>,
) -> Option<(Plan, Vec<NodeId>)> {
    let root_edges = projections(graph, uses, root)?;
    for root_hit in 0..2 {
        let Some(first) = extract_test(graph, root, root_hit) else {
            continue;
        };
        let Some((region, first_slot)) = failure(graph, uses, root_edges[root_hit]) else {
            continue;
        };
        let mut chain = vec![ChainItem {
            branch: root,
            hit_side: root_hit,
            set: first.set,
            target: Some((region, first_slot)),
        }];
        let mut seen = HashSet::default();
        seen.insert(root);
        let mut miss_edge = root_edges[1 - root_hit];
        while chain.len() < MAX_CHAIN {
            let Some(next) = next_branch(graph, uses, miss_edge) else {
                break;
            };
            if claimed.contains(&next) || !seen.insert(next) {
                break;
            }
            let Some(next_edges) = projections(graph, uses, next) else {
                break;
            };
            let matched = (0..2).find_map(|side| {
                let test = extract_test(graph, next, side)?;
                (test.value == first.value
                    && test.bits == first.bits
                    && test.signed == first.signed)
                    .then_some((side, test.set))
            });
            let Some((next_hit, set)) = matched else {
                break;
            };
            let target = failure(graph, uses, next_edges[next_hit]);
            chain.push(ChainItem {
                branch: next,
                hit_side: next_hit,
                set,
                target,
            });
            miss_edge = next_edges[1 - next_hit];
        }
        if chain.len() < 2 {
            continue;
        }
        let mut combined = first.set;
        let mut retired = Vec::new();
        let mut skipped: Vec<ValueSet> = Vec::new();
        let mut used_slots = vec![first_slot];
        let mut last_in_group = 0usize;
        for (idx, item) in chain.iter().enumerate().skip(1) {
            let same_target = item.target.is_some_and(|(other, slot)| {
                other == region
                    && !used_slots.contains(&slot)
                    && same_merge_values(graph, uses, region, first_slot, slot)
            });
            if same_target
                && skipped.iter().all(|s| s.disjoint(item.set))
                && let Some(merged) = combined.union(item.set)
            {
                combined = merged;
                used_slots.push(item.target.unwrap().1);
                retired.push((item.branch, item.hit_side));
                last_in_group = idx;
            } else {
                skipped.push(item.set);
            }
        }
        let group_size = 1 + retired.len();
        if group_size >= 3 || (group_size >= 2 && combined.is_contiguous()) {
            let span: Vec<NodeId> = chain[..=last_in_group]
                .iter()
                .map(|item| item.branch)
                .collect();
            return Some((
                Plan {
                    first: root,
                    first_hit: root_hit,
                    retired,
                    value: first.value,
                    bits: first.bits,
                    signed: first.signed,
                    set: combined,
                },
                span,
            ));
        }
    }
    None
}

fn apply(graph: &mut FunctionGraph, plan: &Plan) -> bool {
    let source_ty = graph.rust_type(plan.value).unwrap();
    let span = plan.set.max - plan.set.min;
    let work_bits: u8 = if plan.bits <= 32 && span < 32 { 32 } else { 64 };
    let work_width = if work_bits == 32 {
        IntegerWidth::W32
    } else {
        IntegerWidth::W64
    };
    let work_bytes = u64::from(work_bits / 8);
    let work_ty = graph.oracle.intern(
        TypeShape::Int {
            width: work_width,
            signed: false,
        },
        Some(SizeAlign {
            size: work_bytes,
            align: work_bytes,
        }),
    );
    if graph.oracle.scalar_validity(work_ty).is_some() {
        return false;
    }

    // Cast `plan.value` to unsigned `work_ty` preserving the comparison's
    // signedness during any widening extension.
    let mut value = plan.value;
    match *graph.oracle.shape(source_ty) {
        TypeShape::Char => {
            value = graph.add_node(
                Opcode::IntCast,
                NodeId::NONE,
                &[value],
                0,
                ValueType::Rust(work_ty),
            );
        }
        TypeShape::Int { width, signed } => {
            let src_bits = width.bits(64);
            if src_bits < work_bits && signed != plan.signed {
                let retyped = graph.oracle.intern(
                    TypeShape::Int {
                        width,
                        signed: plan.signed,
                    },
                    Some(SizeAlign {
                        size: u64::from(src_bits / 8),
                        align: u64::from(src_bits / 8),
                    }),
                );
                if graph.oracle.scalar_validity(retyped).is_some() {
                    return false;
                }
                value = graph.add_node(
                    Opcode::IntCast,
                    NodeId::NONE,
                    &[value],
                    0,
                    ValueType::Rust(retyped),
                );
            }
            if source_ty != work_ty {
                value = graph.add_node(
                    Opcode::IntCast,
                    NodeId::NONE,
                    &[value],
                    0,
                    ValueType::Rust(work_ty),
                );
            }
        }
        _ => return false,
    }

    let mut low = plan.set.min ^ if plan.signed { 1u64 << (plan.bits - 1) } else { 0 };
    if plan.signed && plan.bits < work_bits && (low & (1u64 << (plan.bits - 1))) != 0 {
        low |= u64::MAX << plan.bits;
    }
    low &= u64::MAX >> (64 - work_bits);

    let offset = if low == 0 {
        value
    } else {
        let low_const = graph.add_constant(u128::from(low), work_ty);
        graph.add_node(
            Opcode::Sub,
            NodeId::NONE,
            &[value, low_const],
            0,
            ValueType::Rust(work_ty),
        )
    };

    let boolean = graph.value_type(graph.input(plan.first, 0)).clone();
    let span_const = graph.add_constant(u128::from(span), work_ty);
    let condition = if plan.set.is_contiguous() {
        let predicate = if plan.first_hit == 0 {
            P::UnsignedLessEqual
        } else {
            P::UnsignedGreater
        };
        graph.add_node(
            Opcode::Compare,
            NodeId::NONE,
            &[offset, span_const],
            predicate as u32,
            boolean,
        )
    } else {
        let mask_const = graph.add_constant(u128::from(plan.set.mask), work_ty);
        let shifted = graph.add_node(
            Opcode::ShiftRightLogical,
            NodeId::NONE,
            &[mask_const, offset],
            0,
            ValueType::Rust(work_ty),
        );
        let one = graph.add_constant(1, work_ty);
        let bit = graph.add_node(
            Opcode::BitAnd,
            NodeId::NONE,
            &[shifted, one],
            0,
            ValueType::Rust(work_ty),
        );
        let zero = graph.add_constant(0, work_ty);
        if plan.first_hit == 0 {
            let in_range = graph.add_node(
                Opcode::Compare,
                NodeId::NONE,
                &[offset, span_const],
                P::UnsignedLessEqual as u32,
                boolean.clone(),
            );
            let bit_set = graph.add_node(
                Opcode::Compare,
                NodeId::NONE,
                &[bit, zero],
                P::NotEqual as u32,
                boolean.clone(),
            );
            graph.add_node(
                Opcode::BitAnd,
                NodeId::NONE,
                &[in_range, bit_set],
                0,
                boolean,
            )
        } else {
            // !(offset <= span && bit != 0) == (offset > span) || (bit == 0)
            let out_of_range = graph.add_node(
                Opcode::Compare,
                NodeId::NONE,
                &[offset, span_const],
                P::UnsignedGreater as u32,
                boolean.clone(),
            );
            let bit_clear = graph.add_node(
                Opcode::Compare,
                NodeId::NONE,
                &[bit, zero],
                P::Equal as u32,
                boolean.clone(),
            );
            graph.add_node(
                Opcode::BitOr,
                NodeId::NONE,
                &[out_of_range, bit_clear],
                0,
                boolean,
            )
        }
    };

    graph.set_input(plan.first, 0, condition);
    for &(branch, hit_side) in &plan.retired {
        let cond_ty = graph.rust_type(graph.input(branch, 0)).unwrap();
        // Force the retired branch onto its miss side (`1 - hit_side`).
        let miss = graph.add_constant(u128::from(hit_side == 1), cond_ty);
        graph.set_input(branch, 0, miss);
    }
    true
}

fn scalar_info(graph: &FunctionGraph, node: NodeId) -> Option<(u8, bool)> {
    let ty = graph.rust_type(node)?;
    match *graph.oracle.shape(ty) {
        TypeShape::Int { width, signed } if graph.oracle.scalar_validity(ty).is_none() => {
            let bits = width.bits(64);
            matches!(bits, 8 | 16 | 32 | 64).then_some((bits, signed))
        }
        TypeShape::Char => Some((32, false)),
        _ => None,
    }
}

/// Unwrap zero-extending `IntCast`s (`u8/u16 -> u32/u64`, `char -> u32/u64`)
/// when the entire matched value set fits within the narrower source type.
fn unwrap_unsigned_cast(graph: &FunctionGraph, mut value: NodeId, max_val: u64) -> (NodeId, u8) {
    let (mut bits, _) = scalar_info(graph, value).unwrap();
    for _ in 0..2 {
        if graph.op(value) != Opcode::IntCast
            || graph.payload(value) != 0
            || !graph.control(value).is_none()
        {
            break;
        }
        let inner = graph.resolve(graph.input(value, 0));
        let Some((inner_bits, inner_signed)) = scalar_info(graph, inner) else {
            break;
        };
        if inner_signed || inner_bits > bits {
            break;
        }
        let inner_max = u64::MAX >> (64 - inner_bits);
        if max_val > inner_max {
            break;
        }
        value = inner;
        bits = inner_bits;
    }
    (value, bits)
}

fn extract_test(graph: &FunctionGraph, branch: NodeId, hit_side: usize) -> Option<Test> {
    let mut node = graph.resolve(graph.input(branch, 0));
    let mut truth = hit_side == 0;
    for _ in 0..8 {
        if !graph.control(node).is_none()
            || !graph
                .rust_type(node)
                .is_some_and(|ty| matches!(graph.oracle.shape(ty), TypeShape::Bool))
        {
            return None;
        }
        if graph.op(node) != Opcode::BitNot {
            break;
        }
        truth = !truth;
        node = graph.resolve(graph.input(node, 0));
    }
    if graph.op(node) != Opcode::Compare || !graph.control(node).is_none() {
        return None;
    }
    let mut pred = P::from_payload(graph.payload(node));
    let mut lhs = graph.resolve(graph.input(node, 0));
    let mut rhs = graph.resolve(graph.input(node, 1));
    if graph.op(lhs) == Opcode::Const {
        std::mem::swap(&mut lhs, &mut rhs);
        pred = swap_predicate(pred);
    }
    if graph.op(rhs) != Opcode::Const || graph.rust_type(lhs) != graph.rust_type(rhs) {
        return None;
    }
    let (bits, signed) = scalar_info(graph, lhs)?;
    let type_mask = u64::MAX >> (64 - bits);
    let c = u64::try_from(graph.constant_value(rhs)).ok()?;
    if c > type_mask {
        return None;
    }
    if !truth {
        pred = invert_predicate(pred);
    }

    match pred {
        P::Equal => {
            if !signed {
                let (value, inner_bits) = unwrap_unsigned_cast(graph, lhs, c);
                Some(Test {
                    value,
                    bits: inner_bits,
                    signed: false,
                    set: ValueSet::singleton(c),
                })
            } else {
                let ranked = c ^ (1u64 << (bits - 1));
                Some(Test {
                    value: lhs,
                    bits,
                    signed: true,
                    set: ValueSet::singleton(ranked),
                })
            }
        }
        P::UnsignedLessEqual if c < 64 => {
            if let Some(test) = extract_sub_interval(graph, lhs, bits, signed, type_mask, c) {
                return Some(test);
            }
            if !signed {
                let (value, inner_bits) = unwrap_unsigned_cast(graph, lhs, c);
                return Some(Test {
                    value,
                    bits: inner_bits,
                    signed: false,
                    set: ValueSet::interval(0, c)?,
                });
            }
            None
        }
        P::UnsignedLess if c > 0 && c <= 64 => {
            let hi = c - 1;
            if let Some(test) = extract_sub_interval(graph, lhs, bits, signed, type_mask, hi) {
                return Some(test);
            }
            if !signed {
                let (value, inner_bits) = unwrap_unsigned_cast(graph, lhs, hi);
                return Some(Test {
                    value,
                    bits: inner_bits,
                    signed: false,
                    set: ValueSet::interval(0, hi)?,
                });
            }
            None
        }
        _ => None,
    }
}

fn extract_sub_interval(
    graph: &FunctionGraph,
    offset: NodeId,
    bits: u8,
    signed: bool,
    type_mask: u64,
    span: u64,
) -> Option<Test> {
    if graph.op(offset) != Opcode::Sub
        || graph.payload(offset) != 0
        || !graph.control(offset).is_none()
    {
        return None;
    }
    let inner = graph.resolve(graph.input(offset, 0));
    let low_node = graph.resolve(graph.input(offset, 1));
    if graph.op(low_node) != Opcode::Const
        || graph.rust_type(inner) != graph.rust_type(offset)
        || graph.rust_type(low_node) != graph.rust_type(offset)
    {
        return None;
    }
    let low = u64::try_from(graph.constant_value(low_node)).ok()?;
    if low > type_mask {
        return None;
    }

    // Check for range-union shape: `((x & !clear) - low) <= span`.
    if !signed
        && graph.op(inner) == Opcode::BitAnd
        && graph.payload(inner) == 0
        && graph.control(inner).is_none()
    {
        let mut a = graph.resolve(graph.input(inner, 0));
        let mut b = graph.resolve(graph.input(inner, 1));
        if graph.op(a) == Opcode::Const {
            std::mem::swap(&mut a, &mut b);
        }
        if graph.op(b) == Opcode::Const && graph.rust_type(a) == graph.rust_type(offset) {
            let keep = u64::try_from(graph.constant_value(b)).ok()?;
            if keep <= type_mask {
                let clear = (!keep) & type_mask;
                if clear.is_power_of_two()
                    && span < clear
                    && (low & clear) == 0
                    && low.checked_add(span).is_some_and(|e| (e & clear) == 0)
                {
                    let high_start = low | clear;
                    let high_end = high_start.checked_add(span)?;
                    if high_end <= type_mask
                        && let Some(set) = ValueSet::double_interval(low, high_start, span)
                    {
                        let (value, inner_bits) = unwrap_unsigned_cast(graph, a, high_end);
                        return Some(Test {
                            value,
                            bits: inner_bits,
                            signed: false,
                            set,
                        });
                    }
                }
            }
        }
    }

    if !signed {
        let high = low.checked_add(span)?;
        if high > type_mask {
            return None;
        }
        let (value, inner_bits) = unwrap_unsigned_cast(graph, inner, high);
        Some(Test {
            value,
            bits: inner_bits,
            signed: false,
            set: ValueSet::interval(low, high)?,
        })
    } else {
        let low_ranked = low ^ (1u64 << (bits - 1));
        let high_ranked = low_ranked.checked_add(span)?;
        if high_ranked > type_mask {
            return None;
        }
        Some(Test {
            value: inner,
            bits,
            signed: true,
            set: ValueSet::interval(low_ranked, high_ranked)?,
        })
    }
}

fn swap_predicate(pred: P) -> P {
    match pred {
        P::Equal => P::Equal,
        P::NotEqual => P::NotEqual,
        P::SignedLess => P::SignedGreater,
        P::SignedLessEqual => P::SignedGreaterEqual,
        P::SignedGreater => P::SignedLess,
        P::SignedGreaterEqual => P::SignedLessEqual,
        P::UnsignedLess => P::UnsignedGreater,
        P::UnsignedLessEqual => P::UnsignedGreaterEqual,
        P::UnsignedGreater => P::UnsignedLess,
        P::UnsignedGreaterEqual => P::UnsignedLessEqual,
    }
}

fn invert_predicate(pred: P) -> P {
    match pred {
        P::Equal => P::NotEqual,
        P::NotEqual => P::Equal,
        P::SignedLess => P::SignedGreaterEqual,
        P::SignedLessEqual => P::SignedGreater,
        P::SignedGreater => P::SignedLessEqual,
        P::SignedGreaterEqual => P::SignedLess,
        P::UnsignedLess => P::UnsignedGreaterEqual,
        P::UnsignedLessEqual => P::UnsignedGreater,
        P::UnsignedGreater => P::UnsignedLessEqual,
        P::UnsignedGreaterEqual => P::UnsignedLess,
    }
}

#[cfg(test)]
#[path = "bitmask_tests_tests.rs"]
mod tests;
