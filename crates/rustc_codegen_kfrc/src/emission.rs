//! Reachability and CGU ownership are decisions over the whole crate. Every
//! function is compiled once; live machine/data relocations decide emission.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::sync::{Arc, Condvar, Mutex};

use crate::codegen::{self, CompileError, CrateGraphs, CrateProvider};
use crate::machine::CompiledFunction;
use crate::parallel::WorkPool;
use crate::program_data::{self, ProgramData};
use kfrc_body::fx_hash::HashSet;
use kfrc_body::{DataBinding, DataObject, EncodedFunction};
use kfrc_object::{ObjectFunction, SymbolBinding};
use kfrc_son::GraphProvider;

pub(crate) fn function_references(function: &EncodedFunction, needed: &mut BTreeSet<String>) {
    needed.extend(function.references().map(str::to_owned));
}

pub(crate) fn data_references(objects: &[DataObject], needed: &mut BTreeSet<String>) {
    needed.extend(objects.iter().flat_map(|object| {
        object
            .relocations
            .iter()
            .map(|relocation| relocation.target.clone())
    }));
}

pub(crate) struct CguJob {
    pub pending_functions: BTreeMap<String, SymbolBinding>,
    pub needed: BTreeSet<String>,
    pub data_objects: Vec<DataObject>,
}

#[derive(Default)]
pub(crate) struct CompiledCgu {
    pub functions: Vec<ObjectFunction>,
    pub data_objects: Vec<DataObject>,
    pub internal_omitted: usize,
}

fn failed(
    count: usize,
    owner: usize,
    error: CompileError,
) -> Vec<Result<CompiledCgu, CompileError>> {
    let mut result: Vec<_> = (0..count).map(|_| Ok(CompiledCgu::default())).collect();
    result[owner] = Err(error);
    result
}

fn function_owners(jobs: &[CguJob]) -> BTreeMap<String, (usize, SymbolBinding)> {
    let mut owners = BTreeMap::new();
    for (cgu, job) in jobs.iter().enumerate() {
        for (symbol, &binding) in &job.pending_functions {
            let entry = owners.entry(symbol.clone()).or_insert((cgu, binding));
            // The first CGU owns the sole definition. Preserve any public
            // declaration even if rustc also placed an internal copy elsewhere.
            let rank = |b: SymbolBinding| match b {
                SymbolBinding::Local => 0u8,
                SymbolBinding::Weak { hidden: true } => 1,
                SymbolBinding::Weak { hidden: false } => 2,
                SymbolBinding::Global { hidden: true } => 3,
                SymbolBinding::Global { hidden: false } => 4,
            };
            if rank(binding) > rank(entry.1) {
                entry.1 = binding;
            }
        }
    }
    owners
}

struct EmissionQueue {
    jobs: Vec<CguJob>,
    data: ProgramData,
    data_added: bool,
    live_data: HashSet<String>,
    enqueued: HashSet<String>,
    /// Max-heap prioritized by graph node count (LPT scheduling) so the largest
    /// functions launch first and smaller functions fill their parallel shadow.
    ready: BinaryHeap<(usize, Reverse<String>)>,
    in_flight: usize,
    compiled: BTreeMap<String, EncodedFunction>,
    error: Option<(usize, CompileError)>,
    aborted: bool,
}

impl EmissionQueue {
    fn discover(
        &mut self,
        owners: &BTreeMap<String, (usize, SymbolBinding)>,
        graphs: &CrateGraphs,
        initial: Vec<String>,
    ) {
        let provider = CrateProvider { all: graphs };
        let mut pending = initial;
        while let Some(symbol) = pending.pop() {
            if let Some(object) = self.data.objects.get(&symbol) {
                if self.live_data.insert(symbol) {
                    pending.extend(
                        object
                            .relocations
                            .iter()
                            .map(|relocation| relocation.target.clone()),
                    );
                }
            } else if owners.contains_key(&symbol) && self.enqueued.insert(symbol.clone()) {
                let weight = graphs.bodies.get(&symbol).map_or(0, |g| g.len());
                // Pre-enqueue heavy non-sole-call-site direct callees (and walk
                // through sole-call-site wrappers that will be inlined) so
                // large internal helpers launch in parallel at t = 0 instead of
                // waiting for their caller to finish Cranelift compilation.
                // `assemble` filters strictly to final machine relocations so
                // any call eliminated during lowering never enters `.text`.
                if let Some(body) = graphs.bodies.get(&symbol) {
                    let mut scan_bodies = vec![(body, 0usize)];
                    let mut scanned_sole = HashSet::default();
                    while let Some((cur, depth)) = scan_bodies.pop() {
                        for node in cur.ids() {
                            if cur.op(node) != kfrc_son::Opcode::Call {
                                continue;
                            }
                            let target = &cur.callees[cur.payload(node) as usize].symbol;
                            if !owners.contains_key(target) || self.enqueued.contains(target) {
                                continue;
                            }
                            // Only depth-0 calls qualify for sole-call-site
                            // inlining (`driver.rs` checks `depth == 0`). At
                            // depth >= 1, heavy callees will not be inlined via
                            // sole-call-site and can launch in parallel now.
                            if depth == 0 && provider.sole_call_site(target) {
                                if scanned_sole.insert(target.as_str())
                                    && let Some(sole_body) = graphs.bodies.get(target)
                                {
                                    scan_bodies.push((sole_body, depth + 1));
                                }
                                continue;
                            }
                            if graphs
                                .bodies
                                .get(target)
                                .is_some_and(|callee| callee.len() > 256)
                            {
                                pending.push(target.clone());
                            }
                        }
                    }
                }
                self.ready.push((weight, Reverse(symbol)));
            }
        }
    }
}

pub(crate) fn compile(
    mut jobs: Vec<CguJob>,
    pool: &WorkPool,
    graphs: Arc<CrateGraphs>,
    adapters: Arc<BTreeMap<String, CompiledFunction>>,
) -> Vec<Result<CompiledCgu, CompileError>> {
    let owners = Arc::new(function_owners(&jobs));
    let mut data = graphs.data.clone();
    let mut initial_pending = BTreeSet::new();
    for (cgu, job) in jobs.iter_mut().enumerate() {
        for object in std::mem::take(&mut job.data_objects) {
            if !object.unnamed_address || object.binding != DataBinding::Local {
                job.needed.insert(object.symbol.clone());
            }
            if let Err(error) = data.insert(object, cgu) {
                return failed(jobs.len(), cgu, error);
            }
        }
        initial_pending.extend(job.needed.iter().cloned());
    }
    let cgu_count = jobs.len();
    let mut queue = EmissionQueue {
        jobs,
        data,
        data_added: false,
        live_data: HashSet::default(),
        enqueued: HashSet::default(),
        ready: BinaryHeap::new(),
        in_flight: 0,
        compiled: BTreeMap::new(),
        error: None,
        aborted: false,
    };
    queue.discover(&owners, &graphs, initial_pending.into_iter().collect());

    let shared = Arc::new((Mutex::new(queue), Condvar::new()));
    let worker_shared = shared.clone();
    let worker_owners = owners.clone();
    let worker_graphs = graphs.clone();
    let worker_adapters = adapters.clone();

    // Single dynamic worklist across the persistent pool: newly discovered
    // internal callees are queued immediately without wave barriers or
    // worker-pool restarts.
    pool.run_epoch(Arc::new(move || {
        let (lock, cv) = &*worker_shared;
        loop {
            let symbol = {
                let mut q = lock.lock().unwrap();
                loop {
                    if q.aborted || q.error.is_some() {
                        return;
                    }
                    if let Some((_, Reverse(symbol))) = q.ready.pop() {
                        q.in_flight += 1;
                        break symbol;
                    }
                    if q.in_flight == 0 {
                        cv.notify_all();
                        return;
                    }
                    q = cv.wait(q).unwrap();
                }
            };
            struct InFlightGuard<'a>(&'a Mutex<EmissionQueue>, &'a Condvar, bool);
            impl Drop for InFlightGuard<'_> {
                fn drop(&mut self) {
                    if !self.2 {
                        let mut q = self.0.lock().unwrap_or_else(|e| e.into_inner());
                        q.in_flight = q.in_flight.saturating_sub(1);
                        q.aborted = true;
                        self.1.notify_all();
                    }
                }
            }
            let mut guard = InFlightGuard(lock, cv, false);
            let provider = CrateProvider {
                all: &worker_graphs,
            };
            let result = if let Some(adapter) = worker_adapters.get(&symbol) {
                Ok(adapter.clone())
            } else {
                let start = provider.emission_graph(&symbol);
                codegen::compile_function(start.graph.clone(), &provider, start.inlining_complete)
            };
            let owner = worker_owners[&symbol].0;
            let mut q = lock.lock().unwrap();
            q.in_flight -= 1;
            guard.2 = true;
            if q.error.is_some() {
                if q.in_flight == 0 {
                    cv.notify_all();
                }
                continue;
            }
            match result {
                Err(error) => {
                    q.error = Some((owner, error));
                    cv.notify_all();
                }
                Ok((function, objects)) => {
                    let mut newly_discovered = Vec::new();
                    for object in objects {
                        q.data_added = true;
                        if object.binding != DataBinding::Local {
                            q.jobs[owner].needed.insert(object.symbol.clone());
                            newly_discovered.push(object.symbol.clone());
                        }
                        if let Err(error) = q.data.insert(object, owner) {
                            q.error = Some((owner, error));
                            cv.notify_all();
                            break;
                        }
                    }
                    if q.error.is_some() {
                        continue;
                    }
                    newly_discovered.extend(function.references().map(str::to_owned));
                    q.compiled.insert(symbol, function);
                    let before = q.ready.len();
                    q.discover(&worker_owners, &worker_graphs, newly_discovered);
                    if q.ready.len() > before || q.in_flight == 0 {
                        cv.notify_all();
                    }
                }
            }
        }
    }));

    let (lock, _) = Arc::try_unwrap(shared)
        .ok()
        .expect("all emission workers finished epoch");
    let queue = lock.into_inner().unwrap();
    if let Some((owner, error)) = queue.error {
        return failed(cgu_count, owner, error);
    }
    let EmissionQueue {
        mut jobs,
        mut data,
        data_added,
        mut compiled,
        ..
    } = queue;
    let owners = Arc::try_unwrap(owners).expect("owners no longer shared");
    // Layout-generated constants join the same pool. Rewrite the final code's
    // symbolic relocations before writing objects; machine bytes do not change.
    if data_added {
        let aliases = data.canonicalize();
        for function in compiled.values_mut() {
            program_data::rewrite_code(function, &aliases);
        }
        for job in &mut jobs {
            program_data::rewrite_names(&mut job.needed, &aliases);
        }
    }
    assemble(jobs, owners, compiled, data)
        .into_iter()
        .map(Ok)
        .collect()
}

fn assemble(
    jobs: Vec<CguJob>,
    owners: BTreeMap<String, (usize, SymbolBinding)>,
    compiled: BTreeMap<String, EncodedFunction>,
    data: ProgramData,
) -> Vec<CompiledCgu> {
    // Reachability closure strictly from root `jobs[*].needed` through final
    // compiled machine/data relocations so speculatively pre-enqueued helpers
    // whose calls disappeared during lowering are cleanly omitted.
    let mut live_functions = HashSet::default();
    let mut pending: Vec<BTreeSet<String>> = jobs
        .iter()
        .map(|job| job.needed.clone())
        .collect();
    let mut functions_promoted = BTreeSet::new();
    let mut data_promoted = BTreeSet::new();
    let mut placed: Vec<BTreeSet<String>> = vec![BTreeSet::new(); jobs.len()];
    loop {
        let mut changed = false;
        for cgu in 0..jobs.len() {
            while let Some(symbol) = pending[cgu].pop_first() {
                changed = true;
                if let Some(object) = data.objects.get(&symbol) {
                    let owner = if program_data::anonymous(object) {
                        cgu
                    } else {
                        data.owners[&symbol]
                    };
                    if owner != cgu {
                        data_promoted.insert(symbol.clone());
                        pending[owner].insert(symbol);
                    } else if placed[cgu].insert(symbol) {
                        pending[cgu].extend(
                            object
                                .relocations
                                .iter()
                                .map(|relocation| relocation.target.clone()),
                        );
                    }
                } else if let Some(&(owner, _)) = owners.get(&symbol) {
                    if owner != cgu {
                        functions_promoted.insert(symbol.clone());
                    }
                    if live_functions.insert(symbol.clone())
                        && let Some(function) = compiled.get(&symbol)
                    {
                        function_references(function, &mut pending[owner]);
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut result: Vec<_> = jobs
        .iter()
        .map(|job| CompiledCgu {
            internal_omitted: job.pending_functions.len(),
            ..Default::default()
        })
        .collect();
    for (symbol, function) in compiled {
        if !live_functions.contains(&symbol) {
            continue;
        }
        let (owner, mut binding) = owners[&symbol];
        if binding == SymbolBinding::Local && functions_promoted.contains(&symbol) {
            binding = SymbolBinding::Weak { hidden: true };
        }
        result[owner]
            .functions
            .push(ObjectFunction { function, binding });
        result[owner].internal_omitted -= 1;
    }
    for (cgu, symbols) in placed.into_iter().enumerate() {
        for symbol in symbols {
            let mut object = data.objects[&symbol].clone();
            if object.binding == DataBinding::Local && data_promoted.contains(&symbol) {
                object.binding = DataBinding::Weak { hidden: true };
            }
            result[cgu].data_objects.push(object);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(names: &[&str], roots: &[&str]) -> CguJob {
        CguJob {
            pending_functions: names
                .iter()
                .map(|s| (s.to_string(), SymbolBinding::Local))
                .collect(),
            needed: roots.iter().map(|s| s.to_string()).collect(),
            data_objects: Vec::new(),
        }
    }

    /// A function whose code calls each of `callees`.
    fn function(symbol: &str, callees: &[&str]) -> EncodedFunction {
        EncodedFunction {
            symbol: symbol.into(),
            bytes: vec![0; 5 * callees.len()],
            align: 16,
            relocations: callees
                .iter()
                .enumerate()
                .map(|(index, callee)| kfrc_body::CodeRelocation {
                    offset: 5 * index as u64 + 1,
                    target: (*callee).into(),
                    addend: -4,
                    kind: kfrc_body::CodeRelocationKind::Call,
                })
                .collect(),
        }
    }

    #[test]
    fn relocation_closure_preserves_walk_order_cycles_and_omissions() {
        let a = function("a", &["b"]);
        let b = function("b", &["a"]);
        let table = DataObject {
            symbol: "table".into(),
            bytes: vec![0; 8],
            align: 8,
            relocations: vec![kfrc_body::DataRelocation {
                offset: 0,
                target: "c".into(),
                addend: 0,
            }],
            ..Default::default()
        };
        let adapters = Arc::new(BTreeMap::from([
            ("a".into(), (a, vec![table.clone()])),
            ("b".into(), (b, Vec::new())),
            ("c".into(), (function("c", &[]), Vec::new())),
            ("z".into(), (function("z", &[]), Vec::new())),
        ]));
        // The erased function has no compilable body. Eagerly compiling all
        // source functions, or confusing source symbols with roots, fails here.
        let pool = WorkPool::new(1);
        let result = compile(
            vec![job(&["a", "b", "c", "dead", "z"], &["a", "z"])],
            &pool,
            Arc::new(CrateGraphs::default()),
            adapters,
        )
        .pop()
        .unwrap()
        .unwrap_or_else(|e| panic!("{}: {}", e.symbol, e.message));
        assert_eq!(
            result
                .functions
                .iter()
                .map(|f| f.function.symbol.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "z"]
        );
        assert!(result.data_objects.is_empty());
        assert_eq!(result.internal_omitted, 2);
    }

    #[test]
    fn cross_cgu_dependencies_have_one_hidden_owner_and_dead_data_is_omitted() {
        let mut root = function("root", &["private", "table"]);
        root.relocations[1].kind = kfrc_body::CodeRelocationKind::PcRelative;
        let table = DataObject {
            symbol: "table".into(),
            bytes: vec![0; 8],
            align: 8,
            relocations: vec![kfrc_body::DataRelocation {
                offset: 0,
                target: "callback".into(),
                addend: 0,
            }],
            ..Default::default()
        };
        let adapters = Arc::new(BTreeMap::from([
            ("root".into(), (root, vec![table])),
            ("private".into(), (function("private", &[]), Vec::new())),
            ("callback".into(), (function("callback", &[]), Vec::new())),
        ]));
        let mut jobs = vec![
            job(&["private", "callback"], &[]),
            job(&["root", "private"], &["root"]),
        ];
        jobs[0].data_objects.push(DataObject {
            symbol: "table".into(),
            bytes: vec![0; 8],
            align: 8,
            relocations: vec![kfrc_body::DataRelocation {
                offset: 0,
                target: "callback".into(),
                addend: 0,
            }],
            ..Default::default()
        });
        let pool = WorkPool::new(1);
        let result: Vec<_> = compile(jobs, &pool, Arc::new(CrateGraphs::default()), adapters)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            result[0]
                .functions
                .iter()
                .map(|f| f.function.symbol.as_str())
                .collect::<Vec<_>>(),
            ["callback", "private"]
        );
        assert_eq!(
            result[1]
                .functions
                .iter()
                .map(|f| f.function.symbol.as_str())
                .collect::<Vec<_>>(),
            ["root"]
        );
        let private = result[0]
            .functions
            .iter()
            .find(|f| f.function.symbol == "private")
            .unwrap();
        assert_eq!(private.binding, SymbolBinding::Weak { hidden: true });
        assert_eq!(
            result[0].data_objects[0].binding,
            DataBinding::Weak { hidden: true }
        );
        assert!(result[1].data_objects.is_empty());
    }
}
