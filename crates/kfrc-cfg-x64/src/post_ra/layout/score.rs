//! Ext-TSP uses positive edge weights, grouped by source. Use that
//! ordering when choosing the next chain and evaluating local moves.
type Edge = (usize, usize, i64);

/// Chains are sorted by head, entry first. For each placed tail only
/// outgoing edges can beat the first available head. Repeated jump-table
/// targets contribute their combined weight.
pub(super) fn order_chains(
    chains: &[Vec<usize>],
    edges: &[Edge],
    mut owner: Vec<usize>,
) -> Vec<usize> {
    let n = owner.len();
    let mut result = Vec::with_capacity(n);
    if chains.len() <= 1 {
        if let Some(first) = chains.first() {
            result.extend_from_slice(first);
        }
        return result;
    }
    const ABSENT: usize = usize::MAX;
    owner.fill(ABSENT);
    for (i, c) in chains.iter().enumerate().skip(1) {
        owner[c[0]] = i;
    }
    let mut weights = vec![0; chains.len()];
    let mut first = 1;
    result.extend_from_slice(&chains[0]);
    for _ in 1..chains.len() {
        while owner[chains[first][0]] == ABSENT {
            first += 1;
        }
        let mut best = first;
        let tail = *result.last().unwrap();
        let start = edges.partition_point(|e| e.0 < tail);
        let outgoing = edges[start..].iter().take_while(|e| e.0 == tail);
        for &(_, dst, w) in outgoing.clone() {
            let ci = owner[dst];
            if ci != ABSENT {
                weights[ci] += w;
                if weights[ci] > weights[best] || (weights[ci] == weights[best] && ci < best) {
                    best = ci;
                }
            }
        }
        for &(_, dst, _) in outgoing {
            let ci = owner[dst];
            if ci != ABSENT {
                weights[ci] = 0;
            }
        }
        owner[chains[best][0]] = ABSENT;
        result.extend_from_slice(&chains[best]);
    }
    result
}

#[inline]
fn bonus(distance: i64) -> i64 {
    if distance == 0 {
        1024
    } else if distance > 0 {
        (256 - 2 * distance).max(0)
    } else {
        (128 + distance).max(0)
    }
}

/// Reversing a run preserves its total size. All other block offsets and
/// every edge with both ends outside the run retain their original score.
pub(super) fn refine(order: &mut [usize], hot_len: usize, size: &[i64], edges: &[Edge]) {
    let n = order.len();
    let mut offset = vec![0; n];
    let mut cursor = 0;
    for &b in order.iter() {
        offset[b] = cursor;
        cursor += size[b];
    }

    // Pack the incident edge indices into one buffer. Skip self edges:
    // their displacement is always minus the block size.
    let mut start = vec![0usize; n + 1];
    for &(a, b, _) in edges {
        if a != b {
            start[a] += 1;
            start[b] += 1;
        }
    }
    for i in 1..=n {
        start[i] += start[i - 1];
    }
    let mut indices = vec![0; start[n]];
    for (i, &(a, b, _)) in edges.iter().enumerate() {
        if a != b {
            for v in [a, b] {
                start[v] -= 1;
                indices[start[v]] = i;
            }
        }
    }
    let mut trials = 0;
    for _ in 0..2 {
        let mut improved = false;
        for i in 1..hot_len {
            for j in i + 1..(i + 8).min(hot_len) {
                if trials == 256 {
                    return;
                }
                trials += 1;
                let lo = offset[order[i]];
                let hi = offset[order[j]] + size[order[j]];
                let mut gain = 0;
                for &v in &order[i..=j] {
                    let before = offset[v];
                    let after = lo + hi - before - size[v];
                    for &idx in &indices[start[v]..start[v + 1]] {
                        let (a, b, w) = edges[idx];
                        let old = offset[b] - offset[a] - size[a];
                        let new = if a == v {
                            let target = if (lo..hi).contains(&offset[b]) {
                                lo + hi - offset[b] - size[b]
                            } else {
                                offset[b]
                            };
                            target - after - size[a]
                        } else {
                            // Count internal edges once, at their source.
                            if (lo..hi).contains(&offset[a]) {
                                continue;
                            }
                            after - offset[a] - size[a]
                        };
                        gain += w * (bonus(new) - bonus(old));
                    }
                }
                if gain > 0 {
                    order[i..=j].reverse();
                    let mut pos = lo;
                    for &v in &order[i..=j] {
                        offset[v] = pos;
                        pos += size[v];
                    }
                    improved = true;
                }
            }
        }
        if !improved {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Reverse;

    // Independent full-graph objective and exhaustive candidate scan.
    fn cost(seq: &[usize], sizes: &[i64], edges: &[Edge]) -> i64 {
        let mut offsets = vec![0; seq.len()];
        let mut pos = 0;
        for &v in seq {
            offsets[v] = pos;
            pos += sizes[v];
        }
        edges
            .iter()
            .map(|&(a, b, w)| {
                let d = offsets[b] - offsets[a] - sizes[a];
                w * match d {
                    0 => 1024,
                    1.. => (256 - d * 2).max(0),
                    _ => (128 + d).max(0),
                }
            })
            .sum()
    }

    fn reference(chains: &[Vec<usize>], edges: &[Edge]) -> Vec<usize> {
        let mut out = chains[0].clone();
        let mut left = chains[1..].to_vec();
        while !left.is_empty() {
            let tail = *out.last().unwrap();
            let i = (0..left.len())
                .max_by_key(|&i| {
                    let head = left[i][0];
                    let score: i64 = edges
                        .iter()
                        .filter(|e| (e.0, e.1) == (tail, head))
                        .map(|e| e.2)
                        .sum();
                    (score, Reverse(head))
                })
                .unwrap();
            out.extend(left.remove(i));
        }
        out
    }

    #[test]
    fn placement_matches_full_rescoring_including_cold_edges_and_repeated_targets() {
        let mut seed = 0x9835_2104_u32;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed as usize >> 8) % n
        };
        for n in (3..48).chain([64, 96, 129, 256]) {
            for _ in 0..if n < 64 { 12 } else { 2 } {
                let hot = 3 + rnd(n - 2);
                let mut chains = vec![vec![0]];
                for i in 1..hot {
                    if rnd(4) == 0 {
                        chains.push(vec![]);
                    }
                    chains.last_mut().unwrap().push(i);
                }
                let sizes: Vec<_> = (0..n).map(|_| 4 * (1 + rnd(28) as i64)).collect();
                let mut edges = Vec::new();
                for a in 0..n {
                    for _ in 0..rnd(5) {
                        let b = rnd(n);
                        let weight = 1 + rnd(10) as i64;
                        edges.push((a, b, weight));
                        if rnd(6) == 0 {
                            edges.push((a, b, weight));
                        }
                    }
                }
                let mut actual = order_chains(&chains, &edges, vec![0; n]);
                let mut want = reference(&chains, &edges);
                assert_eq!(actual, want);
                actual.extend(hot..n);
                want.extend(hot..n);
                refine(&mut actual, hot, &sizes, &edges);
                let mut best = cost(&want, &sizes, &edges);
                let mut budget = 256;
                'trials: for _ in 0..2 {
                    for i in 1..hot {
                        for j in i + 1..(i + 8).min(hot) {
                            if budget == 0 {
                                break 'trials;
                            }
                            budget -= 1;
                            want[i..=j].reverse();
                            let score = cost(&want, &sizes, &edges);
                            if score > best {
                                best = score;
                            } else {
                                want[i..=j].reverse();
                            }
                        }
                    }
                }
                assert_eq!(actual, want, "n={n} hot={hot}");
            }
        }
    }
}
