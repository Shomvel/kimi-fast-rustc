//! Bounded cleanup of representation-generated scalar code. This runs only
//! after publishing L: undefined source executions may be refined, whereas
//! fixed loads, calls, and trapping operations remain on their control paths.
use super::*;
use crate::ComparePredicate as P;
use crate::transforms::{
    control::{conditions, simplify},
    scalar::instcombine,
};

#[path = "address_cse.rs"]
mod address_cse;

#[path = "call_constants.rs"]
mod call_constants;

#[path = "static_loads.rs"]
mod static_loads;

#[path = "range_tests.rs"]
mod range_tests;

#[path = "bitmask_tests.rs"]
mod bitmask_tests;

#[path = "constant_stores.rs"]
mod constant_stores;

#[cfg(test)]
#[path = "cleanup_tests.rs"]
mod tests;

fn bit_conditions(graph: &mut FunctionGraph) -> bool {
    let replacements: Vec<_> = graph
        .ids()
        .filter_map(|branch| {
            if graph.op(branch) != Opcode::If {
                return None;
            }
            let mut condition = graph.input(branch, 0);
            let ty = graph.rust_type(condition)?;
            if !matches!(graph.oracle.shape(ty), TypeShape::Bool) {
                return None;
            }
            // Bounds guards commonly arrive as !(limit <= len). Follow only
            // boolean inversions; a bounded query never walks arbitrary value
            // cones or invents signed-ordering facts.
            let mut inverted = false;
            for _ in 0..8 {
                if graph.op(condition) != Opcode::BitNot {
                    break;
                }
                condition = graph.resolve(graph.input(condition, 0));
                if !graph
                    .rust_type(condition)
                    .is_some_and(|ty| matches!(graph.oracle.shape(ty), TypeShape::Bool))
                {
                    return None;
                }
                inverted = !inverted;
            }
            if graph.op(condition) == Opcode::BitNot {
                return None;
            }
            // Only the branch observation is refined here, after L has been
            // published. Other users still observe the original value, and
            // fixed producers remain on their original control/effect path.
            if graph.op(condition) != Opcode::Const {
                let (min, max) =
                    crate::analysis::known_bits::of(graph, condition)?.unsigned_bounds();
                if min == max {
                    return Some((branch, ty, (min != 0) ^ inverted));
                }
            }
            if graph.op(condition) != Opcode::Compare {
                return None;
            }
            let a = crate::analysis::known_bits::of(graph, graph.input(condition, 0))?
                .unsigned_bounds();
            let b = crate::analysis::known_bits::of(graph, graph.input(condition, 1))?
                .unsigned_bounds();
            let answer = match P::from_payload(graph.payload(condition)) {
                P::UnsignedLess if a.1 < b.0 => true,
                P::UnsignedLess if a.0 >= b.1 => false,
                P::UnsignedLessEqual if a.1 <= b.0 => true,
                P::UnsignedLessEqual if a.0 > b.1 => false,
                P::UnsignedGreater if a.0 > b.1 => true,
                P::UnsignedGreater if a.1 <= b.0 => false,
                P::UnsignedGreaterEqual if a.0 >= b.1 => true,
                P::UnsignedGreaterEqual if a.1 < b.0 => false,
                P::Equal if a.1 < b.0 || b.1 < a.0 => false,
                P::NotEqual if a.1 < b.0 || b.1 < a.0 => true,
                _ => return None,
            };
            Some((branch, ty, answer ^ inverted))
        })
        .collect();
    let changed = !replacements.is_empty();
    for (branch, ty, answer) in replacements {
        let value = graph.add_constant(u128::from(answer), ty);
        graph.set_input(branch, 0, value);
    }
    changed
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CleanupStats {
    pub range_tests: usize,
    pub bitmasks: usize,
}

pub(super) fn run(graph: &mut FunctionGraph) -> Result<CleanupStats, LayoutError> {
    debug_assert_eq!(graph.level, GraphLevel::Layout);
    address_cse::run(graph);
    let mut cleanup_stats = CleanupStats::default();
    let mut changed_since_instcombine = false;
    let mut changed_since_address_cse = false;
    for _ in 0..2 {
        let static_changed = static_loads::run(graph) != 0;
        let mem_changed = private_memory::run(graph);
        call_constants::run(graph).map_err(|e| LayoutError::Malformed(e.to_string()))?;
        let ic = instcombine::run(graph);
        graph.resolve_edges();
        let bit_changed = bit_conditions(graph);
        let cond = conditions::run(graph).map_err(|e| LayoutError::Malformed(e.to_string()))?;
        let ranges = range_tests::run(graph);
        let bitmasks = bitmask_tests::run(graph);
        cleanup_stats.range_tests += ranges;
        cleanup_stats.bitmasks += bitmasks;
        let stats = simplify::run(graph).map_err(|e| LayoutError::Malformed(e.to_string()))?;
        changed_since_instcombine = bit_changed
            || cond.conditions_folded != 0
            || ranges != 0
            || bitmasks != 0
            || stats.branches_folded != 0
            || stats.predecessor_edges_removed != 0
            || stats.nodes_removed != 0
            || stats.phis_folded != 0;
        let iter_changed = static_changed
            || mem_changed
            || ic.constants_folded != 0
            || ic.identities_simplified != 0
            || changed_since_instcombine;
        if iter_changed {
            graph.compact();
        }
        changed_since_address_cse |= iter_changed;
        if stats.branches_folded == 0 && stats.predecessor_edges_removed == 0 {
            break;
        }
    }
    // SimplifyCFG can introduce boolean inversions when collapsing diamonds.
    // Fold those before publishing the final scalar graph, skipping when
    // nothing changed after the previous instcombine pass.
    let mut dirty = false;
    if changed_since_instcombine {
        let ic = instcombine::run(graph);
        graph.resolve_edges();
        dirty |= ic.constants_folded != 0 || ic.identities_simplified != 0;
        changed_since_address_cse |= dirty;
    }
    if changed_since_address_cse {
        dirty |= address_cse::run(graph);
    }
    dirty |= constant_stores::run(graph) != 0;
    if dirty {
        graph.compact();
    }
    Ok(cleanup_stats)
}

/// Lighter cleanup after L-level control threading, which splits regions and
/// pure expressions without introducing new stack slots or constant loads.
pub(super) fn run_after_control(graph: &mut FunctionGraph) -> Result<CleanupStats, LayoutError> {
    debug_assert_eq!(graph.level, GraphLevel::Layout);
    let mut cleanup_stats = CleanupStats::default();
    let mut changed_since_instcombine = false;
    let mut any_changed = false;
    for _ in 0..2 {
        let ic = instcombine::run(graph);
        graph.resolve_edges();
        let bit_changed = bit_conditions(graph);
        let cond = conditions::run(graph).map_err(|e| LayoutError::Malformed(e.to_string()))?;
        let ranges = range_tests::run(graph);
        let bitmasks = bitmask_tests::run(graph);
        cleanup_stats.range_tests += ranges;
        cleanup_stats.bitmasks += bitmasks;
        let stats = simplify::run(graph).map_err(|e| LayoutError::Malformed(e.to_string()))?;
        changed_since_instcombine = bit_changed
            || cond.conditions_folded != 0
            || ranges != 0
            || bitmasks != 0
            || stats.branches_folded != 0
            || stats.predecessor_edges_removed != 0
            || stats.nodes_removed != 0
            || stats.phis_folded != 0;
        let iter_changed =
            ic.constants_folded != 0 || ic.identities_simplified != 0 || changed_since_instcombine;
        if iter_changed {
            graph.compact();
        }
        any_changed |= iter_changed;
        if stats.branches_folded == 0 && stats.predecessor_edges_removed == 0 {
            break;
        }
    }
    let mut dirty = false;
    if changed_since_instcombine {
        let ic = instcombine::run(graph);
        graph.resolve_edges();
        dirty |= ic.constants_folded != 0 || ic.identities_simplified != 0;
        any_changed |= dirty;
    }
    if any_changed {
        dirty |= address_cse::run(graph);
    }
    if dirty {
        graph.compact();
    }
    Ok(cleanup_stats)
}

/// Final pass after control threading and loop peeling: fold remaining
/// `If -> Unreachable` branches and Region entries that commit to UB, then
/// clean up any exposed scalar simplifications and dead addresses.
pub(super) fn run_final_unreachable(graph: &mut FunctionGraph) -> Result<(), LayoutError> {
    let stats = simplify::run_final(graph).map_err(|e| LayoutError::Malformed(e.to_string()))?;
    if stats.branches_folded != 0
        || stats.predecessor_edges_removed != 0
        || stats.nodes_removed != 0
        || stats.phis_folded != 0
    {
        instcombine::run(graph);
        graph.resolve_edges();
        address_cse::run(graph);
        graph.compact();
    }
    Ok(())
}
