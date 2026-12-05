//! Iterative Kosaraju traversal and DAG level grouping. Graph and adjacency
//! inventories are sorted; publishing callees before callers deterministically
//! lets every SCC in the same topological level run in parallel.
use kfrc_son::{FunctionGraph, Opcode};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Component {
    pub members: Vec<String>,
    pub recursive: bool,
}

/// Group reachable SCCs into bottom-up topological levels: every callee of a
/// component in level `d` resides strictly in levels `< d` (except intra-SCC
/// cycles inside a recursive component).
pub(super) fn levels(
    bodies: &BTreeMap<String, FunctionGraph>,
    reachable: &BTreeSet<String>,
) -> Vec<Vec<Component>> {
    let names: Vec<_> = reachable.iter().collect();
    let indices: BTreeMap<_, _> = names
        .iter()
        .enumerate()
        .map(|(index, symbol)| (symbol.as_str(), index))
        .collect();
    let mut edges = vec![Vec::new(); names.len()];
    let mut reverse = vec![Vec::new(); names.len()];
    for (index, symbol) in names.iter().enumerate() {
        let graph = &bodies[*symbol];
        for node in graph.ids().filter(|&node| graph.op(node) == Opcode::Call) {
            let target = &graph.callees[graph.payload(node) as usize].symbol;
            if let Some(&callee) = indices.get(target.as_str()) {
                edges[index].push(callee);
            }
        }
        edges[index].sort_unstable();
        edges[index].dedup();
        for &callee in &edges[index] {
            reverse[callee].push(index);
        }
    }
    let mut seen = vec![false; names.len()];
    let mut finished = Vec::with_capacity(names.len());
    for root in 0..names.len() {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut stack = vec![(root, 0)];
        while let Some((node, next)) = stack.last_mut() {
            if *next == edges[*node].len() {
                finished.push(*node);
                stack.pop();
                continue;
            }
            let child = edges[*node][*next];
            *next += 1;
            if !seen[child] {
                seen[child] = true;
                stack.push((child, 0));
            }
        }
    }
    seen.fill(false);
    let mut raw_components: Vec<(Vec<usize>, bool)> = Vec::new();
    for &root in finished.iter().rev() {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut pending = vec![root];
        let mut members = Vec::new();
        while let Some(node) = pending.pop() {
            members.push(node);
            for &parent in &reverse[node] {
                if !seen[parent] {
                    seen[parent] = true;
                    pending.push(parent);
                }
            }
        }
        members.sort_unstable();
        let recursive = members.len() > 1 || edges[root].contains(&root);
        raw_components.push((members, recursive));
    }
    raw_components.reverse();

    let mut comp_of = vec![0usize; names.len()];
    for (comp_idx, (members, _)) in raw_components.iter().enumerate() {
        for &node in members {
            comp_of[node] = comp_idx;
        }
    }
    let mut comp_level = vec![0usize; raw_components.len()];
    let mut max_level = 0usize;
    for (comp_idx, (members, _)) in raw_components.iter().enumerate() {
        let mut depth = 0usize;
        for &node in members {
            for &callee in &edges[node] {
                let callee_comp = comp_of[callee];
                if callee_comp != comp_idx {
                    depth = depth.max(comp_level[callee_comp] + 1);
                }
            }
        }
        comp_level[comp_idx] = depth;
        max_level = max_level.max(depth);
    }
    if raw_components.is_empty() {
        return Vec::new();
    }
    let mut grouped: Vec<Vec<Component>> = (0..=max_level).map(|_| Vec::new()).collect();
    for (comp_idx, (members, recursive)) in raw_components.into_iter().enumerate() {
        let level = comp_level[comp_idx];
        grouped[level].push(Component {
            members: members
                .into_iter()
                .map(|index| names[index].clone())
                .collect(),
            recursive,
        });
    }
    for level in &mut grouped {
        level.sort_by(|a, b| a.members.cmp(&b.members));
    }
    grouped
}

#[cfg(test)]
pub(super) fn postorder(
    bodies: &BTreeMap<String, FunctionGraph>,
    reachable: &BTreeSet<String>,
) -> Vec<Component> {
    levels(bodies, reachable).into_iter().flatten().collect()
}
