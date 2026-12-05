//! Iterative Kosaraju traversal and DAG level grouping. Graph and adjacency
//! inventories are sorted; publishing callees before callers deterministically
//! lets every SCC in the same topological level run in parallel.
use kfrc_son::{FunctionGraph, Opcode};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Component {
    pub members: Vec<String>,
    pub recursive: bool,
}

/// Condensed bottom-up SCC DAG. Components are ordered deterministically by
/// `(topological_level, sorted_members)` so every non-recursive callee resides
/// at a strictly smaller index than its callers.
pub(super) struct Dag {
    pub components: Vec<Component>,
    /// Number of distinct callee components each component depends on.
    pub deps: Vec<usize>,
    /// Distinct caller components waiting on each component.
    pub callers: Vec<Vec<usize>>,
}

/// Build the condensed SCC DAG for `reachable` in deterministic bottom-up order.
pub(super) fn dag(
    bodies: &BTreeMap<String, FunctionGraph>,
    reachable: &BTreeSet<String>,
) -> Dag {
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

    let comp_count = raw_components.len();
    if comp_count == 0 {
        return Dag {
            components: Vec::new(),
            deps: Vec::new(),
            callers: Vec::new(),
        };
    }
    let mut comp_of = vec![0usize; names.len()];
    for (comp_idx, (members, _)) in raw_components.iter().enumerate() {
        for &node in members {
            comp_of[node] = comp_idx;
        }
    }
    let mut comp_level = vec![0usize; comp_count];
    let mut raw_callees: Vec<Vec<usize>> = vec![Vec::new(); comp_count];
    for (comp_idx, (members, _)) in raw_components.iter().enumerate() {
        let mut depth = 0usize;
        for &node in members {
            for &callee in &edges[node] {
                let callee_comp = comp_of[callee];
                if callee_comp != comp_idx {
                    depth = depth.max(comp_level[callee_comp] + 1);
                    raw_callees[comp_idx].push(callee_comp);
                }
            }
        }
        raw_callees[comp_idx].sort_unstable();
        raw_callees[comp_idx].dedup();
        comp_level[comp_idx] = depth;
    }

    // Order components deterministically by `(level, sorted member names)`.
    let mut order: Vec<usize> = (0..comp_count).collect();
    order.sort_by(|&a, &b| {
        comp_level[a]
            .cmp(&comp_level[b])
            .then_with(|| raw_components[a].0.cmp(&raw_components[b].0))
    });
    let mut new_index = vec![0usize; comp_count];
    for (pos, &old) in order.iter().enumerate() {
        new_index[old] = pos;
    }

    let mut components = Vec::with_capacity(comp_count);
    let mut deps = vec![0usize; comp_count];
    let mut callers = vec![Vec::new(); comp_count];
    for (pos, &old) in order.iter().enumerate() {
        let (ref members, recursive) = raw_components[old];
        components.push(Component {
            members: members.iter().map(|&index| names[index].clone()).collect(),
            recursive,
        });
        deps[pos] = raw_callees[old].len();
        for &old_callee in &raw_callees[old] {
            callers[new_index[old_callee]].push(pos);
        }
    }
    for list in &mut callers {
        list.sort_unstable();
    }
    Dag {
        components,
        deps,
        callers,
    }
}

#[cfg(test)]
pub(super) fn postorder(
    bodies: &BTreeMap<String, FunctionGraph>,
    reachable: &BTreeSet<String>,
) -> Vec<Component> {
    dag(bodies, reachable).components
}
