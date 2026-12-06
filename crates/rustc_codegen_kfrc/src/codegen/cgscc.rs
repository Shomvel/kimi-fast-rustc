//! Prepare one crate-wide callee body before pricing its callers. Symbol
//! ownership and visibility are assigned after optimization, during emission.
mod report;
mod schedule;

use super::{CompileError, CrateGraphs, CrateProvider};
use crate::{emission, inline_cost, parallel::WorkPool};
use kfrc_body::fx_hash::HashMap;
use kfrc_son::{FunctionGraph, GraphProvider, InlineBudget, InlineSkip, InlineStats, Opcode};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

// The preparation work limit (`inline_cost::Limits::preparation_work`) counts
// compiler-work units, not emitted nodes or CPU instructions. Admission stops
// when this account is spent; a bounded inliner invocation is charged in full
// before another operation starts. Ordinary inline profitability is unchanged.
//
#[cfg(test)]
const MAX_WORK: usize = inline_cost::DEFAULT_PREPARATION_WORK;

impl CrateGraphs {
    pub(crate) fn prepare_callees(
        &mut self,
        jobs: &[emission::CguJob],
        adapters: &BTreeMap<String, crate::machine::CompiledFunction>,
        pool: &WorkPool,
    ) -> Result<(), CompileError> {
        self.inlining_complete.clear();
        let cfg = crate::config::get();
        if !cfg.cgscc {
            // Keep the accepted preparation and emission path byte-for-byte
            // available for ablation; do not run both preparation strategies.
            return self.simplify_wrappers();
        }
        if !cfg.optimize || !cfg.inline {
            return Ok(());
        }
        let mut roots = BTreeSet::new();
        for job in jobs {
            roots.extend(job.needed.iter().cloned());
            emission::data_references(&job.data_objects, &mut roots);
        }
        for (function, objects) in adapters.values() {
            emission::function_references(function, &mut roots);
            emission::data_references(objects, &mut roots);
        }
        let limits = inline_cost::limits().map_err(|message| CompileError {
            symbol: "crate".into(),
            message,
        })?;
        run(self, &roots, limits, pool).map(|_| ())
    }
}

fn reachable(graphs: &CrateGraphs, roots: &BTreeSet<String>) -> BTreeSet<String> {
    let mut pending = roots.clone();
    graphs.data.expand_references(&mut pending);
    let mut seen = BTreeSet::new();
    while let Some(symbol) = pending.pop_first() {
        if !graphs.bodies.contains_key(&symbol) || !seen.insert(symbol.clone()) {
            continue;
        }
        if let Some(references) = graphs.references.get(&symbol) {
            pending.extend(
                references
                    .iter()
                    .filter(|name| !seen.contains(*name))
                    .cloned(),
            );
        }
    }
    seen
}

// Completed acyclic visits expose their final body. Incomplete visits retain
// the source so a caller can still simplify it using its argument facts.
// Unvisited and recursive sources remain on the ordinary emission path.
struct PreparedGraphs<'a> {
    graphs: &'a CrateGraphs,
    ready: &'a BTreeSet<String>,
    sole_call_sites: &'a BTreeSet<String>,
}

impl GraphProvider for PreparedGraphs<'_> {
    fn graph(&self, symbol: &str) -> Option<&FunctionGraph> {
        (self.ready.contains(symbol) && !self.graphs.no_inline.contains(symbol))
            .then(|| self.graphs.bodies.get(symbol))
            .flatten()
    }

    fn always_inline(&self, symbol: &str) -> bool {
        self.graphs.always_inline.contains(symbol)
    }

    fn sole_call_site(&self, symbol: &str) -> bool {
        self.ready.contains(symbol) && self.sole_call_sites.contains(symbol)
    }
}

trait CgsccProvider: GraphProvider {
    fn has_unready_body(&self, symbol: &str) -> bool;
    fn is_ready_eligible(&self, symbol: &str) -> bool;
}

impl CgsccProvider for PreparedGraphs<'_> {
    fn has_unready_body(&self, symbol: &str) -> bool {
        self.graphs.bodies.contains_key(symbol)
            && !self.graphs.no_inline.contains(symbol)
            && !self.ready.contains(symbol)
    }

    fn is_ready_eligible(&self, symbol: &str) -> bool {
        self.ready.contains(symbol) && !self.graphs.no_inline.contains(symbol)
    }
}

/// Lock-free read view for Kahn-scheduled parallel CGSCC workers.
///
/// Every callee SCC of a dispatched component writes its `published[idx]` and
/// sets `ready[idx]` BEFORE acquiring the scheduler mutex to decrement the
/// caller's remaining dependency counter; the caller pops its own index after
/// locking that same mutex, establishing a release-acquire happens-before edge.
struct ParallelCgsccStore {
    sym_to_idx: HashMap<String, usize>,
    sources: Vec<FunctionGraph>,
    published: Vec<OnceLock<FunctionGraph>>,
    ready: Vec<AtomicBool>,
    no_inline: BTreeSet<String>,
    always_inline: BTreeSet<String>,
    sole_call_sites: BTreeSet<String>,
    all_body_symbols: BTreeSet<String>,
}

impl GraphProvider for ParallelCgsccStore {
    fn graph(&self, symbol: &str) -> Option<&FunctionGraph> {
        if self.no_inline.contains(symbol) {
            return None;
        }
        let &idx = self.sym_to_idx.get(symbol)?;
        if !self.ready[idx].load(Ordering::Acquire) {
            return None;
        }
        Some(self.published[idx].get().unwrap_or(&self.sources[idx]))
    }

    fn always_inline(&self, symbol: &str) -> bool {
        self.always_inline.contains(symbol)
    }

    fn sole_call_site(&self, symbol: &str) -> bool {
        self.sole_call_sites.contains(symbol)
            && self
                .sym_to_idx
                .get(symbol)
                .is_some_and(|&idx| self.ready[idx].load(Ordering::Acquire))
    }
}

impl CgsccProvider for ParallelCgsccStore {
    fn has_unready_body(&self, symbol: &str) -> bool {
        if self.no_inline.contains(symbol) || !self.all_body_symbols.contains(symbol) {
            return false;
        }
        match self.sym_to_idx.get(symbol) {
            Some(&idx) => !self.ready[idx].load(Ordering::Acquire),
            None => true,
        }
    }

    fn is_ready_eligible(&self, symbol: &str) -> bool {
        if self.no_inline.contains(symbol) {
            return false;
        }
        self.sym_to_idx
            .get(symbol)
            .is_some_and(|&idx| self.ready[idx].load(Ordering::Acquire))
    }
}

struct Work {
    limit: usize,
    used: usize,
}

impl Work {
    fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.used)
    }

    fn reserve(&mut self, nodes: usize) -> bool {
        if nodes > self.remaining() {
            return false;
        }
        self.account(nodes);
        true
    }

    fn account(&mut self, nodes: usize) {
        self.used = self.used.saturating_add(nodes);
    }
}

struct Attempt {
    graph: Option<FunctionGraph>,
    identity_calls: usize,
    inlined: InlineStats,
    clamped_budget: bool,
    had_unready_callee: bool,
    skipped_for_sole_check: Vec<String>,
}

struct PendingComplete {
    symbol: String,
    clamped_budget: bool,
    had_unready_callee: bool,
    skipped_for_sole_check: Vec<String>,
}

fn has_ready_or_unready_callees<P: CgsccProvider>(
    source: &FunctionGraph,
    provider: &P,
) -> (bool, bool) {
    let mut has_ready = false;
    let mut has_unready = false;
    for node in source.ids() {
        if source.op(node) != Opcode::Call {
            continue;
        }
        let callee = &source.callees[source.payload(node) as usize].symbol;
        if provider.is_ready_eligible(callee) {
            has_ready = true;
            break;
        }
        if provider.has_unready_body(callee) {
            has_unready = true;
        }
    }
    (has_ready, has_unready)
}

fn prepare<P: CgsccProvider>(
    source: &FunctionGraph,
    provider: &P,
    work: &mut Work,
    policy: kfrc_son::InlineCostPolicy,
    limits: &inline_cost::Limits,
) -> Result<Attempt, CompileError> {
    let fail = |stage: &str, error: String| CompileError {
        symbol: source.symbol.clone(),
        message: format!("bottom-up {stage}: {error}"),
    };
    let mut attempt = Attempt {
        graph: None,
        identity_calls: 0,
        inlined: InlineStats::default(),
        clamped_budget: false,
        had_unready_callee: false,
        skipped_for_sole_check: Vec::new(),
    };
    if !work.reserve(source.len()) {
        return Ok(attempt);
    }
    let mut graph = source.clone();
    let identities = kfrc_son::fold_identity_calls(&mut graph, provider, None)
        .map_err(|error| fail("identity", error.to_string()))?;
    attempt.identity_calls += identities.calls_folded;
    let mut dirty_nodes = identities.dirty_nodes;
    let mut argument_slots = identities.argument_slots;
    work.account(identities.summary_nodes_visited);
    if identities.calls_folded != 0 {
        work.account(source.len());
    }
    if work.remaining() == 0 {
        return Ok(attempt);
    }
    let before_inline = graph.len();
    let clamped_budget = work.remaining() < limits.invocation_nodes;
    attempt.inlined = kfrc_son::inline_calls_with_cost(
        &mut graph,
        provider,
        InlineBudget {
            max_nodes: limits.invocation_nodes.min(work.remaining()),
            record_decisions: inline_cost::should_record_decisions(policy),
            ..limits.budget
        },
        policy,
        inline_cost::model(policy),
    )
    .map_err(|error| fail("inlining", error.to_string()))?;
    work.account(attempt.inlined.nodes_visited);
    work.account(attempt.inlined.cost_nodes_visited);
    work.account(attempt.inlined.specialization_nodes_cloned);
    work.account(attempt.inlined.nodes_added);
    work.account(attempt.inlined.preparation.nodes_visited);
    work.account(attempt.inlined.preparation.cleanup_nodes_indexed);
    work.account(attempt.inlined.preparation.cleanup_node_visits);
    work.account(attempt.inlined.loop_constant_work);
    if attempt.inlined.calls_inlined != 0 {
        work.account(before_inline);
        dirty_nodes.extend_from_slice(&attempt.inlined.dirty_nodes);
        argument_slots.extend_from_slice(&attempt.inlined.argument_slots);
    }
    // Keep existing cost/preparation diagnostics, even for discarded scratch.
    inline_cost::report(&source.symbol, &attempt.inlined, policy);
    let new_calls: Vec<_> = (before_inline..graph.len())
        .map(|index| kfrc_son::NodeId(index as u32))
        .filter(|node| !graph.is_dead(*node) && graph.op(*node) == Opcode::Call)
        .collect();
    if !new_calls.is_empty() && work.remaining() != 0 {
        let nested = kfrc_son::fold_identity_calls(&mut graph, provider, Some(&new_calls))
            .map_err(|error| fail("nested identity", error.to_string()))?;
        attempt.identity_calls += nested.calls_folded;
        work.account(nested.summary_nodes_visited);
        if nested.calls_folded != 0 {
            work.account(graph.len());
            dirty_nodes.extend(nested.dirty_nodes);
            argument_slots.extend(nested.argument_slots);
        }
    }
    if attempt.identity_calls + attempt.inlined.calls_inlined != 0 {
        // Initial S preparation already simplified the unchanged interior.
        // Simplify only the spliced seams and affected local slots.
        if !work.reserve(graph.len()) {
            return Ok(attempt);
        }
        kfrc_son::optimize_specialized_seams(&mut graph, &dirty_nodes, &argument_slots)
            .map_err(|error| fail("simplification", error.to_string()))?;
    }
    attempt.clamped_budget = clamped_budget
        && attempt
            .inlined
            .skipped
            .iter()
            .any(|(_, reason)| *reason == InlineSkip::Budget);
    attempt.had_unready_callee = graph.ids().any(|node| {
        graph.op(node) == Opcode::Call
            && provider.has_unready_body(&graph.callees[graph.payload(node) as usize].symbol)
    });
    for (callee, reason) in &attempt.inlined.skipped {
        if matches!(
            reason,
            InlineSkip::Size | InlineSkip::Cost | InlineSkip::UnknownCost
        ) {
            attempt.skipped_for_sole_check.push(callee.clone());
        }
    }
    attempt.skipped_for_sole_check.sort_unstable();
    attempt.skipped_for_sole_check.dedup();
    attempt.graph = Some(graph);
    Ok(attempt)
}

#[cfg(test)]
fn emission_needs_retry(
    graph: &FunctionGraph,
    provider: &PreparedGraphs<'_>,
    inlined: &InlineStats,
) -> bool {
    inlined.skipped.iter().any(|(_, reason)| {
        matches!(
            reason,
            InlineSkip::Budget
                | InlineSkip::Size
                | InlineSkip::Cost
                | InlineSkip::UnknownCost
                | InlineSkip::DataConflict
                | InlineSkip::PrivateReference
        )
    }) || graph.ids().any(|node| {
        graph.op(node) == Opcode::Call
            && provider.has_unready_body(&graph.callees[graph.payload(node) as usize].symbol)
    })
}

fn run(
    graphs: &mut CrateGraphs,
    roots: &BTreeSet<String>,
    limits: inline_cost::Limits,
    pool: &WorkPool,
) -> Result<report::Summary, CompileError> {
    let policy = inline_cost::policy().map_err(|message| CompileError {
        symbol: "crate".into(),
        message,
    })?;
    let reachable_set = reachable(graphs, roots);
    let reachable_nodes: usize = reachable_set
        .iter()
        .map(|symbol| graphs.bodies[symbol].len())
        .sum();
    let limit = limits.preparation_account(reachable_nodes);
    run_with_reachable(graphs, roots, &reachable_set, limit, policy, &limits, pool)
}

#[cfg(test)]
fn run_with_configuration(
    graphs: &mut CrateGraphs,
    roots: &BTreeSet<String>,
    limit: usize,
    policy: kfrc_son::InlineCostPolicy,
    limits: &inline_cost::Limits,
) -> Result<report::Summary, CompileError> {
    let reachable_set = reachable(graphs, roots);
    let pool = WorkPool::new(1);
    run_with_reachable(graphs, roots, &reachable_set, limit, policy, limits, &pool)
}

fn commit_attempt(
    graphs: &mut CrateGraphs,
    ready: &mut BTreeSet<String>,
    summary: &mut report::Summary,
    pending_complete: &mut Vec<PendingComplete>,
    symbol: String,
    mut row: report::Row,
    attempt: Attempt,
) -> Result<(), CompileError> {
    row.identity_calls_folded = attempt.identity_calls;
    row.calls_inlined = attempt.inlined.calls_inlined;
    row.record_skips(&attempt.inlined);
    let Some(candidate) = attempt.graph else {
        row.outcome = "work_budget";
        summary.record(row);
        return Ok(());
    };
    row.candidate(&candidate);
    let source = &graphs.bodies[&symbol];
    if candidate.symbol != source.symbol || candidate.abi != source.abi {
        return Err(CompileError {
            symbol,
            message: "bottom-up preparation changed its function boundary".into(),
        });
    }
    let changed = attempt.identity_calls + attempt.inlined.calls_inlined != 0;
    if changed {
        row.outcome = "published";
        row.final_nodes = row.candidate_nodes;
        row.final_calls = row.candidate_calls;
        graphs.bodies.insert(symbol.clone(), candidate);
    }
    ready.insert(symbol.clone());
    let immediately_complete = !attempt.clamped_budget
        && !attempt.had_unready_callee
        && attempt.skipped_for_sole_check.is_empty();
    row.emission_inline_complete = immediately_complete;
    if immediately_complete {
        graphs.inlining_complete.insert(symbol);
    } else {
        pending_complete.push(PendingComplete {
            symbol,
            clamped_budget: attempt.clamped_budget,
            had_unready_callee: attempt.had_unready_callee,
            skipped_for_sole_check: attempt.skipped_for_sole_check,
        });
    }
    summary.record(row);
    Ok(())
}

fn resolve_pending_complete(graphs: &mut CrateGraphs, pending: Vec<PendingComplete>) {
    if pending.is_empty() {
        return;
    }
    // After CGSCC finishes and call-site counts are refreshed, any function
    // whose only remaining skips are non-sole-call-site Cost/Size rejections
    // against already-ready callees cannot inline anything new during emission.
    let mut newly_complete = Vec::new();
    {
        let provider = CrateProvider { all: graphs };
        for entry in pending {
            if entry.clamped_budget || entry.had_unready_callee {
                continue;
            }
            if !entry
                .skipped_for_sole_check
                .iter()
                .any(|callee| provider.sole_call_site(callee))
            {
                newly_complete.push(entry.symbol);
            }
        }
    }
    graphs.inlining_complete.extend(newly_complete);
}

fn initial_sole_call_sites(graphs: &CrateGraphs, reachable: &BTreeSet<String>) -> BTreeSet<String> {
    graphs
        .internal
        .iter()
        .filter(|symbol| {
            !graphs.address_taken.contains(*symbol)
                && graphs.call_sites.get(*symbol).is_some_and(|callers| {
                    callers
                        .iter()
                        .filter(|(caller, _)| reachable.contains(*caller))
                        .map(|(_, count)| *count)
                        .sum::<usize>()
                        == 1
                })
        })
        .cloned()
        .collect()
}

fn prune_dead_call_sites(graphs: &mut CrateGraphs, roots: &BTreeSet<String>) {
    let live = reachable(graphs, roots);
    for callers in graphs.call_sites.values_mut() {
        callers.retain(|caller, _| live.contains(caller));
    }
}

fn run_serial(
    graphs: &mut CrateGraphs,
    roots: &BTreeSet<String>,
    reachable: &BTreeSet<String>,
    dag: &schedule::Dag,
    limit: usize,
    policy: kfrc_son::InlineCostPolicy,
    limits: &inline_cost::Limits,
) -> Result<report::Summary, CompileError> {
    let sole_call_sites = initial_sole_call_sites(graphs, reachable);
    let mut summary = report::Summary::new(
        graphs.bodies.len(),
        reachable.len(),
        dag.components.len(),
        limit,
    );
    let mut work = Work { limit, used: 0 };
    let mut ready = BTreeSet::new();
    let mut pending_complete = Vec::new();
    for component in &dag.components {
        for symbol in &component.members {
            let source = &graphs.bodies[symbol];
            let mut row = summary.row(source);
            if component.recursive {
                row.outcome = "recursive";
                summary.record(row);
                continue;
            }
            if !row.has_source_calls {
                ready.insert(symbol.clone());
                graphs.inlining_complete.insert(symbol.clone());
                row.emission_inline_complete = true;
                summary.record(row);
                continue;
            }
            let (has_ready, has_unready) = {
                let provider = PreparedGraphs {
                    graphs,
                    ready: &ready,
                    sole_call_sites: &sole_call_sites,
                };
                has_ready_or_unready_callees(source, &provider)
            };
            if !has_ready {
                ready.insert(symbol.clone());
                row.emission_inline_complete = !has_unready;
                if row.emission_inline_complete {
                    graphs.inlining_complete.insert(symbol.clone());
                }
                summary.record(row);
                continue;
            }
            let attempt = {
                let provider = PreparedGraphs {
                    graphs,
                    ready: &ready,
                    sole_call_sites: &sole_call_sites,
                };
                prepare(source, &provider, &mut work, policy, limits)?
            };
            commit_attempt(
                graphs,
                &mut ready,
                &mut summary,
                &mut pending_complete,
                symbol.clone(),
                row,
                attempt,
            )?;
        }
    }
    if summary.published != 0 {
        graphs.collect_references();
        prune_dead_call_sites(graphs, roots);
    }
    resolve_pending_complete(graphs, pending_complete);
    summary.work_used = work.used;
    summary.emit();
    Ok(summary)
}

enum KahnOutcome {
    Recursive,
    NoCalls,
    NoReadyCallee { has_unready: bool },
    Prepared { attempt: Attempt, used: usize },
}

struct KahnQueue {
    remaining_deps: Vec<usize>,
    /// Max-heap prioritized by source graph node count (LPT scheduling).
    ready_heap: BinaryHeap<(usize, Reverse<usize>)>,
    in_flight: usize,
    outcomes: Vec<Option<KahnOutcome>>,
    error: Option<CompileError>,
    aborted: bool,
}

fn run_with_reachable(
    graphs: &mut CrateGraphs,
    roots: &BTreeSet<String>,
    reachable: &BTreeSet<String>,
    limit: usize,
    policy: kfrc_son::InlineCostPolicy,
    limits: &inline_cost::Limits,
    pool: &WorkPool,
) -> Result<report::Summary, CompileError> {
    let dag = schedule::dag(&graphs.bodies, reachable);
    if pool.threads() <= 1 || dag.components.len() <= 1 || limit < limits.invocation_nodes {
        return run_serial(graphs, roots, reachable, &dag, limit, policy, limits);
    }

    // Move reachable bodies into the lock-free Kahn store; non-reachable bodies
    // remain untouched in `graphs.bodies`.
    let sole_call_sites = initial_sole_call_sites(graphs, reachable);
    let all_body_symbols: BTreeSet<String> = graphs.bodies.keys().cloned().collect();
    let mut sym_to_idx = HashMap::default();
    let mut sources = Vec::with_capacity(reachable.len());
    let mut comp_member_idx: Vec<Vec<usize>> = Vec::with_capacity(dag.components.len());
    for component in &dag.components {
        let mut indices = Vec::with_capacity(component.members.len());
        for symbol in &component.members {
            let idx = sources.len();
            sym_to_idx.insert(symbol.clone(), idx);
            let body = graphs
                .bodies
                .remove(symbol)
                .expect("reachable symbol exists");
            sources.push(body);
            indices.push(idx);
        }
        comp_member_idx.push(indices);
    }
    let published: Vec<OnceLock<FunctionGraph>> = (0..sources.len()).map(|_| OnceLock::new()).collect();
    let ready_flags: Vec<AtomicBool> = (0..sources.len()).map(|_| AtomicBool::new(false)).collect();
    let comp_weights: Vec<usize> = comp_member_idx
        .iter()
        .map(|indices| indices.iter().map(|&idx| sources[idx].len()).sum())
        .collect();
    let comp_recursive: Vec<bool> = dag.components.iter().map(|c| c.recursive).collect();

    let mut ready_heap = BinaryHeap::new();
    for (comp_idx, &dep_count) in dag.deps.iter().enumerate() {
        if dep_count == 0 {
            ready_heap.push((comp_weights[comp_idx], Reverse(comp_idx)));
        }
    }

    let store = Arc::new(ParallelCgsccStore {
        sym_to_idx,
        sources,
        published,
        ready: ready_flags,
        no_inline: graphs.no_inline.clone(),
        always_inline: graphs.always_inline.clone(),
        sole_call_sites,
        all_body_symbols,
    });
    let queue = Arc::new((
        Mutex::new(KahnQueue {
            remaining_deps: dag.deps.clone(),
            ready_heap,
            in_flight: 0,
            outcomes: (0..dag.components.len()).map(|_| None).collect(),
            error: None,
            aborted: false,
        }),
        Condvar::new(),
    ));
    let callers_arc = Arc::new(dag.callers.clone());
    let member_idx_arc = Arc::new(comp_member_idx);
    let weights_arc = Arc::new(comp_weights);
    let recursive_arc = Arc::new(comp_recursive);
    let limits_copy = *limits;

    let worker_store = store.clone();
    let worker_queue = queue.clone();
    let worker_callers = callers_arc.clone();
    let worker_members = member_idx_arc.clone();
    let worker_weights = weights_arc.clone();
    let worker_recursive = recursive_arc.clone();

    pool.run_epoch(Arc::new(move || {
        let (lock, cv) = &*worker_queue;
        loop {
            let comp_idx = {
                let mut q = lock.lock().unwrap();
                loop {
                    if q.aborted || q.error.is_some() {
                        return;
                    }
                    if let Some((_, Reverse(comp_idx))) = q.ready_heap.pop() {
                        q.in_flight += 1;
                        break comp_idx;
                    }
                    if q.in_flight == 0 {
                        cv.notify_all();
                        return;
                    }
                    q = cv.wait(q).unwrap();
                }
            };
            struct Guard<'a>(&'a Mutex<KahnQueue>, &'a Condvar, bool);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    if !self.2 {
                        let mut q = self.0.lock().unwrap_or_else(|e| e.into_inner());
                        q.in_flight = q.in_flight.saturating_sub(1);
                        q.aborted = true;
                        self.1.notify_all();
                    }
                }
            }
            let mut guard = Guard(lock, cv, false);
            let outcome: Result<KahnOutcome, CompileError> = if worker_recursive[comp_idx] {
                Ok(KahnOutcome::Recursive)
            } else {
                let idx = worker_members[comp_idx][0];
                let source = &worker_store.sources[idx];
                let has_calls = source.ids().any(|node| source.op(node) == Opcode::Call);
                if !has_calls {
                    worker_store.ready[idx].store(true, Ordering::Release);
                    Ok(KahnOutcome::NoCalls)
                } else {
                    let (has_ready, has_unready) =
                        has_ready_or_unready_callees(source, &*worker_store);
                    if !has_ready {
                        worker_store.ready[idx].store(true, Ordering::Release);
                        Ok(KahnOutcome::NoReadyCallee { has_unready })
                    } else {
                        let mut local_work = Work { limit, used: 0 };
                        match prepare(source, &*worker_store, &mut local_work, policy, &limits_copy)
                        {
                            Ok(mut attempt) => {
                                let changed =
                                    attempt.identity_calls + attempt.inlined.calls_inlined != 0;
                                if attempt.graph.is_some() {
                                    if changed {
                                        let candidate = attempt.graph.take().unwrap();
                                        let _ = worker_store.published[idx].set(candidate);
                                    }
                                    worker_store.ready[idx].store(true, Ordering::Release);
                                }
                                Ok(KahnOutcome::Prepared {
                                    attempt,
                                    used: local_work.used,
                                })
                            }
                            Err(err) => Err(err),
                        }
                    }
                }
            };
            let mut q = lock.lock().unwrap();
            q.in_flight -= 1;
            guard.2 = true;
            if q.error.is_some() {
                if q.in_flight == 0 {
                    cv.notify_all();
                }
                continue;
            }
            match outcome {
                Err(err) => {
                    q.error = Some(err);
                    cv.notify_all();
                }
                Ok(ok) => {
                    q.outcomes[comp_idx] = Some(ok);
                    let mut pushed = false;
                    for &caller in &worker_callers[comp_idx] {
                        q.remaining_deps[caller] -= 1;
                        if q.remaining_deps[caller] == 0 {
                            q.ready_heap.push((worker_weights[caller], Reverse(caller)));
                            pushed = true;
                        }
                    }
                    if pushed || q.in_flight == 0 {
                        cv.notify_all();
                    }
                }
            }
        }
    }));

    let (lock, _) = Arc::try_unwrap(queue)
        .ok()
        .expect("all CGSCC workers finished Kahn epoch");
    let kahn = lock.into_inner().unwrap();
    let store = Arc::try_unwrap(store)
        .ok()
        .expect("all CGSCC workers released store");
    let member_idx = Arc::try_unwrap(member_idx_arc)
        .ok()
        .expect("all CGSCC workers released member indices");
    let ParallelCgsccStore {
        sources,
        mut published,
        ..
    } = store;

    // Restore original bodies into `graphs.bodies` first (O(N) moves, zero clones).
    for body in sources {
        graphs.bodies.insert(body.symbol.clone(), body);
    }
    if let Some(error) = kahn.error {
        return Err(error);
    }

    // Verify total work fits within the crate budget without changing any
    // component's budget view; if a tight synthetic limit was exceeded, rerun
    // deterministically in serial order from the restored original bodies.
    let total_used: usize = kahn
        .outcomes
        .iter()
        .filter_map(|o| match o.as_ref() {
            Some(KahnOutcome::Prepared { used, .. }) => Some(*used),
            _ => None,
        })
        .sum();
    if total_used > limit {
        return run_serial(graphs, roots, reachable, &dag, limit, policy, limits);
    }

    // Commit outcomes in deterministic bottom-up topological order.
    let mut summary = report::Summary::new(
        graphs.bodies.len(),
        reachable.len(),
        dag.components.len(),
        limit,
    );
    let mut work = Work { limit, used: 0 };
    let mut ready = BTreeSet::new();
    let mut pending_complete = Vec::new();
    for (comp_idx, (component, outcome)) in dag
        .components
        .iter()
        .zip(kahn.outcomes.into_iter())
        .enumerate()
    {
        match outcome.expect("every DAG component executed") {
            KahnOutcome::Recursive => {
                for symbol in &component.members {
                    let mut row = summary.row(&graphs.bodies[symbol]);
                    row.outcome = "recursive";
                    summary.record(row);
                }
            }
            KahnOutcome::NoCalls => {
                let symbol = &component.members[0];
                let mut row = summary.row(&graphs.bodies[symbol]);
                ready.insert(symbol.clone());
                graphs.inlining_complete.insert(symbol.clone());
                row.emission_inline_complete = true;
                summary.record(row);
            }
            KahnOutcome::NoReadyCallee { has_unready } => {
                let symbol = &component.members[0];
                let mut row = summary.row(&graphs.bodies[symbol]);
                ready.insert(symbol.clone());
                row.emission_inline_complete = !has_unready;
                if row.emission_inline_complete {
                    graphs.inlining_complete.insert(symbol.clone());
                }
                summary.record(row);
            }
            KahnOutcome::Prepared { mut attempt, used } => {
                let symbol = &component.members[0];
                let idx = member_idx[comp_idx][0];
                let row = summary.row(&graphs.bodies[symbol]);
                if let Some(published_graph) = published[idx].take() {
                    attempt.graph = Some(published_graph);
                }
                work.account(used);
                commit_attempt(
                    graphs,
                    &mut ready,
                    &mut summary,
                    &mut pending_complete,
                    symbol.clone(),
                    row,
                    attempt,
                )?;
            }
        }
    }
    if summary.published != 0 {
        graphs.collect_references();
        prune_dead_call_sites(graphs, roots);
    }
    resolve_pending_complete(graphs, pending_complete);
    summary.work_used = work.used;
    summary.emit();
    Ok(summary)
}

#[cfg(test)]
mod tests;
