//! Pick an emission order after Wimmer has finished with its loop-contiguous RPO.

use kfrc_body::fx_hash::HashMap;

use crate::mir::{CondCode, MBlock, MInst};

mod score;

// If no lanes matched, a vector scan often just advances to its next chunk.
// Keep this common outer-loop edge adjacent rather than falling through into
// a nested loop that verifies candidate lanes.
fn mask_zero_taken(b: &MBlock) -> Option<bool> {
    let mut ops = b.insts.as_slice();
    if let [prefix @ .., MInst::Jmp { .. }] = ops {
        ops = prefix;
    }
    let [
        prefix @ ..,
        MInst::CmpRI { lhs, imm: 0, .. },
        MInst::Jcc { cc, .. },
    ] = ops
    else {
        return None;
    };
    let taken = match cc {
        CondCode::E => true,
        CondCode::Ne => false,
        _ => return None,
    };
    let mut tested = *lhs;
    for inst in prefix.iter().rev() {
        match *inst {
            MInst::Mov { dst, src }
            | MInst::Mov32 { dst, src }
            | MInst::Movsx {
                dst,
                src,
                src_bits: 32,
            } if dst == tested => tested = src,
            MInst::Simd128Xmm {
                bitmask_dst: Some(dst),
                ..
            }
            | MInst::SimdWideXmm {
                bitmask_dst: Some(dst),
                is_512: false,
                ..
            } if dst == tested => return Some(taken),
            _ => return None,
        }
    }
    None
}

/// Probability-weighted post-RA Ext-TSP chain placement with strict cold-tail
/// separation and bounded 2-opt refinement. Falls back to greedy depth placement
/// if `ext_tsp_layout` is disabled or the CFG exceeds `1024` blocks.
pub(super) fn place(blocks: &mut Vec<MBlock>) {
    let n = blocks.len();
    if n < 3 || !blocks.iter().any(|b| b.loop_depth != 0 || b.is_cold) {
        return;
    }
    let labels: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect();
    let next = |i: usize| {
        let mut options = [None; 2];
        let insts = &blocks[i].insts[..];
        match insts {
            [
                ..,
                MInst::Jcc { target: taken, .. },
                MInst::Jmp { target: otherwise },
            ] => options = [labels.get(otherwise).copied(), labels.get(taken).copied()],
            [.., MInst::Jmp { target }] => options[0] = labels.get(target).copied(),
            _ if blocks[i].falls_through() => {
                options[0] = (i + 1 < n).then_some(i + 1);
                if let Some(MInst::Jcc { target, .. }) = insts.last() {
                    options[1] = labels.get(target).copied();
                }
            }
            _ => {}
        }
        options
    };
    // Sink only a loop diamond's equality arm when it calls and rejoins the
    // other successor: the usual len == capacity path of grow_one. Other
    // calls (including a hot loop body which happens to call) stay put.
    let mut slow: Vec<_> = blocks.iter().map(|b| b.is_cold || b.is_diverging).collect();
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("call_sink") {
        for (x, b) in blocks.iter().enumerate().filter(|(_, b)| b.loop_depth != 0) {
            let cc = match &b.insts[..] {
                [.., MInst::Jcc { cc, .. }, MInst::Jmp { .. }] | [.., MInst::Jcc { cc, .. }] => *cc,
                _ => continue,
            };
            let [Some(ft), Some(taken)] = next(x) else {
                continue;
            };
            let (c, j) = match cc {
                CondCode::E => (taken, ft),
                CondCode::Ne => (ft, taken),
                _ => continue,
            };
            if c != 0
                && c != j
                && c != x
                && next(c) == [Some(j), None]
                && !slow[x]
                && !slow[j]
                && blocks[c].loop_depth == b.loop_depth
                && blocks[j].loop_depth == b.loop_depth
                && blocks[c]
                    .insts
                    .iter()
                    .any(|i| matches!(i, MInst::CallDirect { .. } | MInst::CallIndirect { .. }))
                && !blocks[c]
                    .insts
                    .iter()
                    .any(|i| matches!(i, MInst::Jcc { .. } | MInst::JumpTable { .. }))
            {
                slow[c] = true;
            }
        }
    }

    let detect_scan_latch = |i: usize, ft: Option<usize>, other: Option<usize>| -> Option<usize> {
        let (Some(a), Some(b)) = (ft, other) else {
            return None;
        };
        if slow[i]
            || blocks[i].loop_depth == 0
            || kfrc_cfg_ir::PassEnv::get().is_disabled("scan_latch")
        {
            return None;
        }
        let taken = mask_zero_taken(&blocks[i])?;
        let (zero, hit) = if taken { (b, a) } else { (a, b) };
        let is_latch = matches!(&blocks[zero].insts[..],
            [MInst::Lea { dst, mem }, MInst::Jmp { .. }]
                if *dst == mem.base && mem.index.is_none() && mem.disp != 0)
            && matches!(next(zero), [Some(head), None] if head <= i
            && (head == i || next(head).contains(&Some(i))))
            && zero > i
            && !slow[zero]
            && blocks[zero].loop_depth == blocks[i].loop_depth
            && blocks[hit].loop_depth >= blocks[i].loop_depth;
        is_latch.then_some(zero)
    };

    let order = if n <= 1024 && !kfrc_cfg_ir::PassEnv::get().is_disabled("ext_tsp_layout") {
        place_ext_tsp(blocks, &labels, &next, &slow, &detect_scan_latch)
    } else {
        place_greedy_legacy(blocks, &next, &slow, &detect_scan_latch)
    };

    if order.iter().copied().eq(0..n) {
        return;
    }

    // Preserve every implicit edge broken by placement. The ordinary final
    // branch fold can now invert Jcc/Jmp pairs against the new successor.
    for (at, &i) in order.iter().enumerate() {
        if blocks[i].falls_through() && i + 1 < n && order.get(at + 1) != Some(&(i + 1)) {
            let target = blocks[i + 1].label;
            blocks[i].insts.push(MInst::Jmp { target });
        }
    }
    let mut pool: Vec<_> = blocks.drain(..).map(Some).collect();
    blocks.extend(order.into_iter().map(|i| pool[i].take().unwrap()));
}

fn place_greedy_legacy(
    blocks: &[MBlock],
    next: &impl Fn(usize) -> [Option<usize>; 2],
    slow: &[bool],
    detect_scan_latch: &impl Fn(usize, Option<usize>, Option<usize>) -> Option<usize>,
) -> Vec<usize> {
    let n = blocks.len();
    let mut order = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    for seed in std::iter::once(0)
        .chain((1..n).filter(|&i| !slow[i]))
        .chain((1..n).filter(|&i| slow[i]))
    {
        if placed[seed] {
            continue;
        }
        let mut i = seed;
        loop {
            order.push(i);
            placed[i] = true;
            let [ft, other] = next(i);
            let latch = detect_scan_latch(i, ft, other).filter(|&z| !placed[z]);
            let best = latch.or_else(|| {
                [other, ft]
                    .into_iter()
                    .flatten()
                    .filter(|&j| j > i && !placed[j] && slow[j] == slow[i])
                    .max_by_key(|&j| blocks[j].loop_depth)
            });
            match best {
                Some(j) => i = j,
                None => break,
            }
        }
    }
    order
}

/// Probability-weighted post-RA Ext-TSP chain placement.
/// Keeps entry block `0` pinned at index 0 and all `slow` (`is_cold || is_diverging || call_sink`)
/// blocks strictly after hot/warm blocks so cold tails never pollute the hot L1I footprint.
fn place_ext_tsp(
    blocks: &[MBlock],
    labels: &HashMap<u32, usize>,
    next: &impl Fn(usize) -> [Option<usize>; 2],
    slow: &[bool],
    detect_scan_latch: &impl Fn(usize, Option<usize>, Option<usize>) -> Option<usize>,
) -> Vec<usize> {
    let n = blocks.len();
    // Critical edge splitting can place the middle of a loop before
    // its header. A latch targets a dominator, not a smaller block ID.
    let loops = blocks.iter().any(|b| b.loop_depth != 0).then(|| {
        let succs = crate::flow::physical_successors(blocks, labels);
        let preds = crate::flow::predecessors(&succs);
        let tree = crate::flow::compute_idom(&preds, &succs);
        let depths = tree.loop_depths(&preds);
        (tree, depths, preds)
    });
    let depth = |i: usize| loops.as_ref().map_or(0, |(_, d, _)| d[i]);
    let backedge = |src: usize, dst: usize| {
        loops
            .as_ref()
            .is_some_and(|(tree, _, _)| tree.dominates(dst, src))
    };
    // When alternative conditional branches join at a step, rotating
    // the step saves a jump on all paths. Keep a straight-line predecessor
    // or an inner loop's exit connected instead of moving the jump there.
    let shared_latch = |src: usize, dst: usize| {
        let Some((_, depths, preds)) = &loops else { return false };
        preds[src].len() > 1
            && next(src) == [Some(dst), None]
            && !blocks[src].insts.iter().any(|i| matches!(i, MInst::Jcc { .. }))
            && preds[src].iter().all(|&p| {
                depths[p] == depths[src]
                    && matches!(next(p), [Some(a), Some(b)] if a != b && (a == src || b == src))
            })
    };
    let has_call_or_ret = |j: usize| {
        blocks[j].insts.iter().any(|inst| {
            matches!(
                inst,
                MInst::CallDirect { .. }
                    | MInst::CallIndirect { .. }
                    | MInst::Ret { .. }
                    | MInst::TailCallDirect { .. }
            )
        })
    };

    let mut edges: Vec<(usize, usize, i64)> = Vec::with_capacity(n * 2);
    for i in 0..n {
        let freq: i64 = if slow[i] {
            1
        } else {
            100i64 << (3 * depth(i).min(4))
        };
        let [ft, other] = next(i);
        match (ft, other) {
            (Some(a), Some(b)) if a != b => {
                let (wa, wb) = if let Some(zero) = detect_scan_latch(i, Some(a), Some(b)) {
                    if zero == a {
                        (90i64, 10i64)
                    } else {
                        (10i64, 90i64)
                    }
                } else {
                    let score_edge = |dst: usize, is_ft: bool| -> i64 {
                        if slow[dst] {
                            return 2;
                        }
                        let di = depth(i);
                        let dj = depth(dst);
                        if dj > di {
                            // Entering an inner loop: keep loop entry contiguous.
                            80
                        } else if dj < di {
                            // Loop exit: lower probability than staying in loop.
                            10
                        } else if backedge(i, dst) {
                            // Loop back-edge.
                            90
                        } else {
                            // Same loop depth: prefer non-call/non-ret continuation,
                            // with a modest bias toward the existing fallthrough to
                            // avoid gratuitous churn on balanced branches.
                            let mut s = if has_call_or_ret(dst) { 40 } else { 60 };
                            if is_ft {
                                s += 5;
                            }
                            s
                        }
                    };
                    (score_edge(a, true), score_edge(b, false))
                };
                let denom = (wa + wb).max(1);
                if a != i {
                    edges.push((i, a, (freq * wa / denom).max(1)));
                }
                if b != i {
                    edges.push((i, b, (freq * wb / denom).max(1)));
                }
            }
            (Some(a), _) | (_, Some(a)) if a != i => {
                let w = if slow[a] && !slow[i] { 2 } else { freq };
                edges.push((i, a, w.max(1)));
            }
            _ => {
                // Record JumpTable edges with low per-target weight for locality.
                if let Some(MInst::JumpTable { targets, .. }) = blocks[i].insts.last() {
                    let per = (freq / (targets.len().max(1) as i64)).max(1);
                    for lbl in targets {
                        if let Some(&dst) = labels.get(lbl)
                            && dst != i
                        {
                            edges.push((i, dst, per));
                        }
                    }
                }
            }
        }
    }

    // Build disjoint fallthrough chains greedily from hottest edges first.
    // Keep hot/warm and slow partitions strictly disjoint, pin entry `0` at head,
    // and normally allow preheaders to fall into headers.
    let mut merge_edges: Vec<(usize, usize, i64)> = edges
        .iter()
        .copied()
        .filter(|&(a, b, _)| {
            b != 0 && slow[a] == slow[b] && (!backedge(a, b) || shared_latch(a, b))
        })
        .collect();
    merge_edges.sort_by_key(|&(a, b, w)| (std::cmp::Reverse(w), a, b));

    let mut chains: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    let mut owner: Vec<usize> = (0..n).collect();
    for &(a, b, _) in &merge_edges {
        let (x, y) = (owner[a], owner[b]);
        if x == y || chains[x].last() != Some(&a) || chains[y].first() != Some(&b) {
            continue;
        }
        let tail = std::mem::take(&mut chains[y]);
        for &j in &tail {
            owner[j] = x;
        }
        chains[x].extend(tail);
    }
    chains.retain(|c| !c.is_empty());

    // Partition into hot/warm chains (entry chain first) and slow chains (at tail).
    let mut hot_chains: Vec<Vec<usize>> = Vec::new();
    let mut slow_chains: Vec<Vec<usize>> = Vec::new();
    for c in chains {
        if slow[c[0]] && c[0] != 0 {
            slow_chains.push(c);
        } else {
            hot_chains.push(c);
        }
    }
    hot_chains.sort_by_key(|c| (c[0] != 0, c[0]));
    slow_chains.sort_by_key(|c| c[0]);

    // Order remaining hot chains by affinity with the previously placed chain tail,
    // preserving RPO order on ties so loop nests remain cohesive.
    let hot_order = score::order_chains(&hot_chains, &edges, owner);

    let hot_len = hot_order.len();
    let mut order = hot_order;
    for c in slow_chains {
        order.extend(c);
    }

    // Bounded Ext-TSP 2-opt refinement strictly within the hot/warm prefix `[1..hot_len]`.
    if (3..=256).contains(&hot_len) && edges.len() <= 1024 {
        let size: Vec<i64> = blocks
            .iter()
            .map(|b| ((b.insts.len() as i64) + 1) * 4)
            .collect();
        score::refine(&mut order, hot_len, &size, &edges);
    }

    order
}

/// Placement can expose a split loop edge only after redundant jumps
/// to the next block have disappeared. Invert the condition to jump to
/// the final destination, preserving labels referenced by other edges.
pub(super) fn fold_split_latches(blocks: &mut Vec<MBlock>) {
    let exits = !kfrc_cfg_ir::PassEnv::get().is_disabled("direct_split_exit");
    let mut remove = HashMap::default();
    for (i, w) in blocks.windows(3).enumerate() {
        if w[0].loop_depth != 0
            && !w[0].is_diverging
            && matches!(w[0].insts.last(), Some(MInst::Jcc {target,..}) if *target == w[2].label)
            && let [MInst::Jmp { target }] = w[1].insts[..]
            && (target == w[0].label || (exits && target != w[2].label))
        {
            remove.insert(w[1].label, (i, target));
        }
    }
    if remove.is_empty() {
        return;
    }
    for b in blocks.iter() {
        for inst in &b.insts {
            match inst {
                MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                    remove.remove(target);
                }
                MInst::JumpTable { targets, .. } => {
                    for t in targets {
                        remove.remove(t);
                    }
                }
                _ => {}
            }
        }
    }
    for &(i, dest) in remove.values() {
        let b = &mut blocks[i];
        if let Some(MInst::Jcc { cc, target }) = b.insts.last_mut() {
            *cc = cc.invert();
            *target = dest;
        }
    }
    blocks.retain(|b| !remove.contains_key(&b.label));
}
