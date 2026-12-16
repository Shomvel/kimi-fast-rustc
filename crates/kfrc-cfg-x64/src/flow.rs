//! Machine CFG analysis shared by SSA construction and physical block placement.

use crate::mir::{MBlock, MInst};
use kfrc_body::fx_hash::HashMap;

/// Physical blocks can contain internal conditional jumps, including
/// comparison chains ending in a jump table.
pub(crate) fn physical_successors(
    blocks: &[MBlock],
    labels: &HashMap<u32, usize>,
) -> Vec<Vec<usize>> {
    blocks
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let mut edges = Vec::new();
            if b.falls_through() && i + 1 < blocks.len() {
                edges.push(i + 1);
            }
            for inst in &b.insts {
                match inst {
                    MInst::Jcc { target, .. } | MInst::Jmp { target } => {
                        edges.extend(labels.get(target).copied());
                    }
                    MInst::JumpTable { targets, .. } => {
                        edges.extend(targets.iter().filter_map(|t| labels.get(t).copied()));
                    }
                    _ => {}
                }
            }
            edges
        })
        .collect()
}

pub(crate) struct Dominators {
    pub(crate) idom: Vec<usize>,
    rpo_num: Vec<usize>,
}

impl Dominators {
    pub(crate) fn dominates(&self, target: usize, mut block: usize) -> bool {
        if self.idom[block] == usize::MAX {
            return false;
        }
        // Every strict dominator precedes its children in reverse postorder.
        while self.rpo_num[block] > self.rpo_num[target] {
            block = self.idom[block];
        }
        target == block
    }

    /// Count natural loops, not latches. Reverse walks from all latches
    /// stop at their common header and share a single visited set.
    pub(crate) fn loop_depths(&self, preds: &[Vec<usize>]) -> Vec<u16> {
        let mut depth = vec![0u16; preds.len()];
        let mut seen = vec![usize::MAX; preds.len()];
        let mut stack = Vec::new();
        for (head, incoming) in preds.iter().enumerate() {
            stack.extend(
                incoming
                    .iter()
                    .copied()
                    .filter(|&p| self.dominates(head, p)),
            );
            if stack.is_empty() {
                continue;
            }
            seen[head] = head;
            depth[head] += 1;
            while let Some(b) = stack.pop() {
                if seen[b] == head || self.idom[b] == usize::MAX {
                    continue;
                }
                seen[b] = head;
                depth[b] += 1;
                stack.extend_from_slice(&preds[b]);
            }
        }
        depth
    }
}

pub(crate) fn predecessors(succs: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); succs.len()];
    for (from, edges) in succs.iter().enumerate() {
        for &to in edges {
            // Sources are visited in order. A jump table or a conditional
            // branch to its own fallthrough may repeat the same edge.
            if preds[to].last() != Some(&from) {
                preds[to].push(from);
            }
        }
    }
    preds
}

/// Standard Cooper-Harvey-Kennedy iterative dominator tree over `0..n_blocks`.
pub(crate) fn compute_idom(preds: &[Vec<usize>], succs: &[Vec<usize>]) -> Dominators {
    let n_blocks = succs.len();
    if n_blocks == 0 {
        return Dominators {
            idom: vec![],
            rpo_num: vec![],
        };
    }
    // Compute RPO order from block 0.
    let mut visited = vec![false; n_blocks];
    let mut postorder = Vec::with_capacity(n_blocks);
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    visited[0] = true;
    while let Some((b, si)) = stack.pop() {
        if si < succs[b].len() {
            stack.push((b, si + 1));
            let s = succs[b][si];
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        } else {
            postorder.push(b);
        }
    }
    postorder.reverse();
    let rpo = postorder;
    let mut rpo_num = vec![usize::MAX; n_blocks];
    for (pos, &b) in rpo.iter().enumerate() {
        rpo_num[b] = pos;
    }

    let mut idom = vec![usize::MAX; n_blocks];
    idom[0] = 0;
    let intersect = |mut b1: usize, mut b2: usize, idom: &[usize]| -> usize {
        while b1 != b2 {
            while rpo_num[b1] > rpo_num[b2] {
                b1 = idom[b1];
            }
            while rpo_num[b2] > rpo_num[b1] {
                b2 = idom[b2];
            }
        }
        b1
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    if new_idom == usize::MAX {
                        new_idom = p;
                    } else {
                        new_idom = intersect(p, new_idom, &idom);
                    }
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }
    Dominators { idom, rpo_num }
}
