//! Static counts for functions without measured block counts.
use super::{MBlock, RaFunc};

/// Distribute entry mass along forward edges of the allocator's RPO. Back
/// edges are represented once by multiplying the per-entry count by 16 per
/// loop level; iterating cycles to convergence would both duplicate that
/// effect and make compile time depend on the shape of the loop.
pub(super) fn estimate(ra: &mut RaFunc, blocks: &[MBlock]) {
    if !ra.block_pgo.is_empty() || !blocks.iter().any(|b| b.loop_depth != 0) {
        return;
    }
    let mut mass = vec![0u64; blocks.len()];
    let mut warm_reachable = vec![false; blocks.len()];
    mass[0] = 1 << 16;
    warm_reachable[0] = !blocks[0].is_cold && !blocks[0].is_diverging;
    // Floor warm non-cold blocks so long parser `if/else-if` chains do not
    // decay exponentially and invert loop-vs-entry eviction tiers.
    let warm_floor = mass[0] >> 3;
    for (i, b) in blocks.iter().enumerate() {
        let succs = ra.block_succs(i);
        let edge_weight = |j: usize| {
            if blocks[j].is_cold || blocks[j].is_diverging {
                1
            } else {
                10_000
            }
        };
        let total: u64 = succs
            .iter()
            .map(|&s| s as usize)
            .filter(|&s| s > i)
            .map(edge_weight)
            .sum();
        let incoming = mass[i].max(1);
        let base = if b.is_cold || b.is_diverging {
            1
        } else if warm_reachable[i] {
            incoming.max(warm_floor)
        } else {
            incoming
        };
        for j in succs.iter().map(|&s| s as usize).filter(|&s| s > i) {
            mass[j] += (base * edge_weight(j) / total).max(1);
            if warm_reachable[i] && !blocks[j].is_cold && !blocks[j].is_diverging {
                warm_reachable[j] = true;
            }
        }
        mass[i] = if b.is_cold || b.is_diverging {
            1
        } else {
            base << (4 * b.loop_depth.min(4))
        };
    }
    ra.block_pgo = mass;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::MBlock;

    #[test]
    fn deep_warm_branch_chain_in_loop_stays_hotter_than_entry_while_cold_stays_cold() {
        // 0 (entry, depth 0) -> 1..=16 (warm branch chain at depth 1) + 17 (cold error block) -> 18 (cold succ)
        let n = 19usize;
        let mut blocks = Vec::with_capacity(n);
        let mut ra = RaFunc::default();
        for i in 0..n {
            blocks.push(MBlock {
                label: i as u32,
                loop_depth: if (1..=16).contains(&i) { 1 } else { 0 },
                is_cold: i == 17,
                is_diverging: false,
                insts: Vec::new(),
            });
            ra.begin_block();
            if i == 0 {
                ra.add_succ(1);
                ra.add_succ(17);
            } else if i < 16 {
                ra.add_succ((i + 1) as u32);
                ra.add_succ(16);
            } else if i == 16 {
                ra.add_succ(1);
            } else if i == 17 {
                ra.add_succ(18);
            }
        }
        estimate(&mut ra, &blocks);
        assert!(
            ra.block_pgo[15] > ra.block_pgo[0],
            "deep warm loop block must stay hotter than depth-0 entry ({} vs {})",
            ra.block_pgo[15],
            ra.block_pgo[0]
        );
        assert_eq!(ra.block_pgo[17], 1, "cold block must stay mass 1");
        assert!(
            ra.block_pgo[18] <= 16,
            "successor reachable only from cold block must not be promoted (got {})",
            ra.block_pgo[18]
        );
    }
}
