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
    let fix_cold_prop = !kfrc_cfg_ir::PassEnv::get().is_disabled("ra_cold_inner_loop_freq");
    let mut mass = vec![0u64; blocks.len()];
    mass[0] = 1 << 16;
    for (i, b) in blocks.iter().enumerate() {
        let succs = ra.block_succs(i);
        let edge_weight = |j: usize| -> u64 {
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
        let incoming = if fix_cold_prop && (b.is_cold || b.is_diverging) {
            1
        } else {
            mass[i].max(1)
        };
        if total > 0 {
            for j in succs.iter().map(|&s| s as usize).filter(|&s| s > i) {
                mass[j] += (incoming * edge_weight(j) / total).max(1);
            }
        }
        mass[i] = if b.is_cold || b.is_diverging {
            1
        } else {
            incoming << (4 * b.loop_depth.min(4))
        };
    }
    ra.block_pgo = mass;
}
