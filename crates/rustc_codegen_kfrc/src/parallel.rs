//! Persistent, jobserver-aware worker pool for owned backend jobs.
//!
//! The caller thread keeps its implicit jobserver token; each additional worker
//! owns a borrowed token until the pool is dropped. Reusing one pool across the
//! whole `codegen_crate` invocation eliminates per-wave thread and jobserver
//! helper creation while preserving `-j1` deadlock freedom and panic safety.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, mpsc};

enum Admission<Token> {
    Token(Token),
    Finished,
}

struct FinishAdmission<Token>(mpsc::Sender<Admission<Token>>);

impl<Token> Drop for FinishAdmission<Token> {
    fn drop(&mut self) {
        let _ = self.0.send(Admission::Finished);
    }
}

pub(crate) fn thread_limit() -> Result<usize, String> {
    let limit = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(16);
    match &crate::config::get().codegen_threads {
        None => Ok(limit),
        Some(Ok(value)) => value
            .to_str()
            .and_then(|s| s.parse::<std::num::NonZeroUsize>().ok())
            .map(|requested| requested.get().min(limit))
            .ok_or_else(|| "KFRC_CODEGEN_THREADS must be a positive integer".into()),
        Some(Err(())) => Err("KFRC_CODEGEN_THREADS must be a positive integer".into()),
    }
}

/// Leave capacity for downstream crates. An executable can use idle slots
/// when it reaches its first parallel batch, subject to normal token admission.
fn cargo_limit(limit: usize, is_executable: bool) -> usize {
    let cfg = crate::config::get();
    if cfg.codegen_threads.is_some() || !cfg.cargo_makeflags_has_jobserver || limit <= 4 {
        return limit;
    }
    let client = (is_executable && !cfg.in_server).then(rustc_data_structures::jobserver::client);
    shared_limit(limit, client.as_ref())
}

fn shared_limit(limit: usize, client: Option<&rustc_data_structures::jobserver::Client>) -> usize {
    let shared = (limit / 2).clamp(2, 4);
    // The caller already holds one slot. Ignore counts beyond our local
    // budget: rustc can substitute a private pool if inheritance failed.
    match client.and_then(|c| c.available().ok()) {
        Some(idle) if idle < limit => shared.max(idle + 1),
        _ => shared,
    }
}

fn server_limit(limit: usize, active_crates: usize, items: usize) -> usize {
    // A busy server normally keeps a pair of workers per crate, but never
    // override an explicit serial build or a single available CPU.
    let budget = (limit / active_crates).max(2).min(limit);
    match items {
        0..64 => budget.min(2),
        64..256 => budget.min(4),
        _ => budget,
    }
}

type EpochTask = Arc<dyn Fn() + Send + Sync>;

struct PoolState {
    epoch: u64,
    task: Option<EpochTask>,
    active_workers: usize,
    worker_panic: Option<Box<dyn std::any::Any + Send>>,
    shutdown: bool,
}

struct SharedPool {
    state: Mutex<PoolState>,
    work_ready: Condvar,
    epoch_done: Condvar,
}

impl SharedPool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PoolState {
                epoch: 0,
                task: None,
                active_workers: 0,
                worker_panic: None,
                shutdown: false,
            }),
            work_ready: Condvar::new(),
            epoch_done: Condvar::new(),
        })
    }

    fn worker_loop<Token>(&self, token: Token) {
        let _token = token;
        let mut last_epoch = 0u64;
        loop {
            let task = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if state.shutdown {
                        return;
                    }
                    if state.epoch > last_epoch
                        && let Some(task) = state.task.clone()
                    {
                        last_epoch = state.epoch;
                        state.active_workers += 1;
                        break task;
                    }
                    state = self
                        .work_ready
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task()));
            // Release all `Arc`s captured by `task` BEFORE decrementing
            // `active_workers` so `Arc::try_unwrap` on the caller side is
            // strictly ordered after every worker drop.
            drop(task);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(payload) = outcome
                && state.worker_panic.is_none()
            {
                state.worker_panic = Some(payload);
            }
            state.active_workers -= 1;
            if state.active_workers == 0 && state.task.is_none() {
                self.epoch_done.notify_all();
            }
        }
    }

    fn start_epoch(&self, task: EpochTask) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch += 1;
        state.task = Some(task);
        state.worker_panic = None;
        self.work_ready.notify_all();
    }

    fn finish_epoch(&self) -> Option<Box<dyn std::any::Any + Send>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.task = None;
        while state.active_workers > 0 {
            state = self
                .epoch_done
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.worker_panic.take()
    }
}

struct ActivePool {
    shared: Arc<SharedPool>,
    finish_admission: Option<FinishAdmission<rustc_data_structures::jobserver::Acquired>>,
    admission: Option<std::thread::JoinHandle<()>>,
    // Dropped after admission joins so outstanding token requests are cancelled
    // cleanly even if no tokens were ever granted.
    _helper: rustc_data_structures::jobserver::HelperThread,
}

impl Drop for ActivePool {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.task = None;
            self.shared.work_ready.notify_all();
        }
        // Signal the admission thread to stop waiting on the jobserver channel.
        drop(self.finish_admission.take());
        if let Some(admission) = self.admission.take() {
            let _ = admission.join();
        }
    }
}

/// Persistent worker pool bound to a single `codegen_crate` invocation.
pub(crate) struct WorkPool {
    limit: usize,
    active: Option<ActivePool>,
}

impl WorkPool {
    pub(crate) fn for_crate(
        max_threads: usize,
        fn_count_est: usize,
        active_crates: usize,
        is_executable: bool,
    ) -> Self {
        let cfg = crate::config::get();
        let max_threads = cargo_limit(max_threads, is_executable);
        let effective_max = if cfg.in_server {
            server_limit(max_threads, active_crates, fn_count_est)
        } else if cfg.under_jobserver {
            if fn_count_est < 128 {
                max_threads.min(4)
            } else if fn_count_est < 512 {
                max_threads.min(6)
            } else {
                max_threads
            }
        } else {
            max_threads
        };
        let threads = fn_count_est.div_ceil(8).clamp(1, effective_max);
        Self::new(threads)
    }

    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    fn new(limit: usize) -> Self {
        let limit = limit.max(1);
        if limit <= 1 {
            return Self {
                limit: 1,
                active: None,
            };
        }
        Self::with_client(limit, rustc_data_structures::jobserver::client())
    }

    pub(crate) fn with_client(
        limit: usize,
        client: rustc_data_structures::jobserver::Client,
    ) -> Self {
        let limit = limit.max(1);
        let workers = limit.saturating_sub(1);
        if workers == 0 {
            return Self {
                limit: 1,
                active: None,
            };
        }
        let shared = SharedPool::new();
        let (send, tokens) = mpsc::channel();
        let finish = FinishAdmission(send.clone());
        // The helper supports inherited anonymous pipes as well as FIFO jobservers.
        // Acquiring on the caller could deadlock Cargo -j1: the caller must keep
        // processing jobs while no extra tokens are available.
        let helper = client
            .into_helper_thread(move |token| {
                if let Ok(token) = token {
                    let _ = send.send(Admission::Token(token));
                }
            })
            .expect("spawn kfrc jobserver helper");
        for _ in 0..workers {
            helper.request_token();
        }
        let admission_shared = shared.clone();
        let admission = std::thread::Builder::new()
            .name("kfrc-admission".into())
            .spawn(move || {
                let mut handles = Vec::new();
                while let Ok(Admission::Token(token)) = tokens.recv() {
                    if admission_shared
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shutdown
                    {
                        drop(token);
                        break;
                    }
                    let worker_shared = admission_shared.clone();
                    handles.push(
                        std::thread::Builder::new()
                            .name("kfrc-codegen".into())
                            .stack_size(8 * 1024 * 1024)
                            .spawn(move || worker_shared.worker_loop(token))
                            .expect("spawn kfrc codegen worker"),
                    );
                }
                for handle in handles {
                    let _ = handle.join();
                }
            })
            .expect("spawn kfrc token admission");
        Self {
            limit,
            active: Some(ActivePool {
                shared,
                finish_admission: Some(finish),
                admission: Some(admission),
                _helper: helper,
            }),
        }
    }

    /// Execute one shared parallel closure across the caller and all admitted
    /// persistent workers. Blocks until every worker finishes the epoch.
    pub(crate) fn run_epoch(&self, task: EpochTask) {
        let Some(active) = &self.active else {
            task();
            return;
        };
        active.shared.start_epoch(task.clone());
        let caller_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task()));
        drop(task);
        let worker_panic = active.shared.finish_epoch();
        if let Err(payload) = caller_outcome {
            std::panic::resume_unwind(payload);
        }
        if let Some(payload) = worker_panic {
            std::panic::resume_unwind(payload);
        }
    }

    /// Map a fixed batch of owned jobs in parallel, preserving input order.
    pub(crate) fn map<T: Send + 'static, U: Send + 'static>(
        &self,
        jobs: Vec<T>,
        run: impl Fn(T) -> U + Send + Sync + 'static,
    ) -> Vec<U> {
        if self.limit <= 1 || jobs.len() <= 1 {
            return jobs.into_iter().map(run).collect();
        }
        let count = jobs.len();
        let queue = Arc::new(Mutex::new(jobs.into_iter().enumerate()));
        let results: Arc<Mutex<Vec<(usize, U)>>> = Arc::new(Mutex::new(Vec::with_capacity(count)));
        let run = Arc::new(run);
        let task_queue = queue.clone();
        let task_results = results.clone();
        self.run_epoch(Arc::new(move || {
            let mut local = Vec::new();
            loop {
                let next = task_queue.lock().unwrap().next();
                let Some((index, job)) = next else { break };
                local.push((index, run(job)));
            }
            if !local.is_empty() {
                task_results.lock().unwrap().extend(local);
            }
        }));
        let mut results = Arc::try_unwrap(results)
            .ok()
            .expect("all workers finished epoch")
            .into_inner()
            .unwrap();
        results.sort_unstable_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, value)| value).collect()
    }

    /// Start a streaming producer-consumer stage: the caller pushes jobs as
    /// they are produced (e.g. from serial MIR extraction), and admitted
    /// workers begin processing them immediately.
    pub(crate) fn start_stream<T: Send + 'static, U: Send + 'static>(
        &self,
        run: impl Fn(T) -> U + Send + Sync + 'static,
    ) -> Stream<'_, T, U> {
        if self.limit <= 1 {
            return Stream(StreamInner::Serial {
                run: Box::new(run),
                results: Vec::new(),
            });
        }
        let state = Arc::new(StreamState {
            queue: Mutex::new(StreamQueue {
                pending: VecDeque::new(),
                closed: false,
                aborted: false,
            }),
            ready: Condvar::new(),
            results: Mutex::new(Vec::new()),
            run: Arc::new(run),
        });
        let worker_state = state.clone();
        if let Some(active) = &self.active {
            active.shared.start_epoch(Arc::new(move || {
                worker_state.worker_drain();
            }));
        }
        Stream(StreamInner::Parallel {
            pool: self,
            state,
            next_index: 0,
            finished: false,
        })
    }
}

struct StreamQueue<T> {
    pending: VecDeque<(usize, T)>,
    closed: bool,
    aborted: bool,
}

struct StreamState<T, U> {
    queue: Mutex<StreamQueue<T>>,
    ready: Condvar,
    results: Mutex<Vec<(usize, U)>>,
    run: Arc<dyn Fn(T) -> U + Send + Sync>,
}

impl<T, U> StreamState<T, U> {
    fn worker_drain(&self) {
        struct AbortGuard<'a, T, U>(&'a StreamState<T, U>, bool);
        impl<T, U> Drop for AbortGuard<'_, T, U> {
            fn drop(&mut self) {
                if !self.1 {
                    let mut q = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.aborted = true;
                    self.0.ready.notify_all();
                }
            }
        }
        let mut guard = AbortGuard(self, false);
        let mut local = Vec::new();
        loop {
            let item = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if q.aborted {
                        guard.1 = true;
                        return;
                    }
                    if let Some(item) = q.pending.pop_front() {
                        break Some(item);
                    }
                    if q.closed {
                        break None;
                    }
                    q = self.ready.wait(q).unwrap();
                }
            };
            let Some((index, job)) = item else { break };
            local.push((index, (self.run)(job)));
        }
        if !local.is_empty() {
            self.results.lock().unwrap().extend(local);
        }
        guard.1 = true;
    }

    fn caller_drain(&self) {
        let mut local = Vec::new();
        loop {
            let item = {
                let mut q = self.queue.lock().unwrap();
                if q.aborted {
                    break;
                }
                q.pending.pop_front()
            };
            let Some((index, job)) = item else { break };
            local.push((index, (self.run)(job)));
        }
        if !local.is_empty() {
            self.results.lock().unwrap().extend(local);
        }
    }
}

pub(crate) struct Stream<'a, T: Send + 'static, U: Send + 'static>(StreamInner<'a, T, U>);

enum StreamInner<'a, T: Send + 'static, U: Send + 'static> {
    Serial {
        run: Box<dyn Fn(T) -> U>,
        results: Vec<U>,
    },
    Parallel {
        pool: &'a WorkPool,
        state: Arc<StreamState<T, U>>,
        next_index: usize,
        finished: bool,
    },
}

impl<T: Send + 'static, U: Send + 'static> Stream<'_, T, U> {
    pub(crate) fn push(&mut self, job: T) {
        match &mut self.0 {
            StreamInner::Serial { run, results } => results.push(run(job)),
            StreamInner::Parallel {
                state, next_index, ..
            } => {
                let index = *next_index;
                *next_index += 1;
                let mut q = state.queue.lock().unwrap();
                q.pending.push_back((index, job));
                state.ready.notify_one();
            }
        }
    }

    pub(crate) fn finish(mut self) -> Vec<U> {
        match &mut self.0 {
            StreamInner::Serial { results, .. } => std::mem::take(results),
            StreamInner::Parallel {
                pool,
                state,
                finished,
                ..
            } => {
                *finished = true;
                {
                    let mut q = state.queue.lock().unwrap();
                    q.closed = true;
                    state.ready.notify_all();
                }
                let caller_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    state.caller_drain();
                }));
                if caller_outcome.is_err() {
                    let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.aborted = true;
                    state.ready.notify_all();
                }
                let worker_panic = pool
                    .active
                    .as_ref()
                    .and_then(|active| active.shared.finish_epoch());
                if let Err(payload) = caller_outcome {
                    std::panic::resume_unwind(payload);
                }
                if let Some(payload) = worker_panic {
                    std::panic::resume_unwind(payload);
                }
                let mut results = std::mem::take(&mut *state.results.lock().unwrap());
                results.sort_unstable_by_key(|(index, _)| *index);
                results.into_iter().map(|(_, value)| value).collect()
            }
        }
    }
}

impl<T: Send + 'static, U: Send + 'static> Drop for Stream<'_, T, U> {
    fn drop(&mut self) {
        if let StreamInner::Parallel {
            pool,
            state,
            finished,
            ..
        } = &mut self.0
            && !*finished
        {
            {
                let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.aborted = true;
                q.closed = true;
                state.ready.notify_all();
            }
            if let Some(active) = &pool.active {
                let _ = active.shared.finish_epoch();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn map_with_tokens<T: Send + 'static, U: Send + 'static, Token: Send + 'static>(
        jobs: Vec<T>,
        tokens: mpsc::Receiver<Admission<Token>>,
        finish: mpsc::Sender<Admission<Token>>,
        run: impl Fn(T) -> U + Send + Sync + 'static,
    ) -> Vec<U> {
        let shared = SharedPool::new();
        let admission_shared = shared.clone();
        let admission = std::thread::Builder::new()
            .name("kfrc-test-admission".into())
            .spawn(move || {
                let mut handles = Vec::new();
                while let Ok(Admission::Token(token)) = tokens.recv() {
                    if admission_shared
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shutdown
                    {
                        drop(token);
                        break;
                    }
                    let worker_shared = admission_shared.clone();
                    handles.push(
                        std::thread::Builder::new()
                            .name("kfrc-test-worker".into())
                            .spawn(move || worker_shared.worker_loop(token))
                            .unwrap(),
                    );
                }
                for handle in handles {
                    let _ = handle.join();
                }
            })
            .unwrap();
        let finish_guard = FinishAdmission(finish);
        let count = jobs.len();
        let queue = Arc::new(Mutex::new(jobs.into_iter().enumerate()));
        let results: Arc<Mutex<Vec<(usize, U)>>> = Arc::new(Mutex::new(Vec::with_capacity(count)));
        let run = Arc::new(run);
        let task_queue = queue.clone();
        let task_results = results.clone();
        let task: EpochTask = Arc::new(move || {
            let mut local = Vec::new();
            loop {
                let next = task_queue.lock().unwrap().next();
                let Some((index, job)) = next else { break };
                local.push((index, run(job)));
            }
            if !local.is_empty() {
                task_results.lock().unwrap().extend(local);
            }
        });
        shared.start_epoch(task.clone());
        let caller_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task()));
        drop(task);
        let worker_panic = shared.finish_epoch();
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            shared.work_ready.notify_all();
        }
        drop(finish_guard);
        let _ = admission.join();
        if let Err(payload) = caller_outcome {
            std::panic::resume_unwind(payload);
        }
        if let Some(payload) = worker_panic {
            std::panic::resume_unwind(payload);
        }
        let mut results = Arc::try_unwrap(results).ok().unwrap().into_inner().unwrap();
        results.sort_unstable_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, value)| value).collect()
    }

    #[test]
    fn server_respects_serial_limit_even_with_multiple_crates() {
        for items in [9, 64, 256] {
            assert_eq!(server_limit(1, 1, items), 1);
            assert_eq!(server_limit(1, 3, items), 1);
        }
        assert_eq!(server_limit(8, 2, 256), 4);
        assert_eq!(server_limit(8, 8, 256), 2);
    }

    #[test]
    fn idle_capacity_is_a_hint_not_a_reservation() {
        use rustc_data_structures::jobserver::Client;

        let client = Client::new(7).unwrap();
        assert_eq!(shared_limit(8, None), 4);
        assert_eq!(shared_limit(8, Some(&client)), 8);
        assert_eq!(client.available().unwrap(), 7);
        let _other_compiler = client.acquire().unwrap();
        assert_eq!(shared_limit(8, Some(&client)), 7);
        assert_eq!(shared_limit(8, Some(&Client::new(0).unwrap())), 4);
        assert_eq!(shared_limit(8, Some(&Client::new(8).unwrap())), 4);
        assert_eq!(shared_limit(8, Some(&Client::new(32).unwrap())), 4);
    }

    #[test]
    fn empty_jobserver_finishes_on_caller_without_waiting() {
        let client = rustc_data_structures::jobserver::Client::new(0).unwrap();
        let caller = std::thread::current().id();
        let pool = WorkPool::with_client(8, client);
        let results = pool.map((0..20).collect(), move |job| {
            assert_eq!(std::thread::current().id(), caller);
            job
        });
        assert_eq!(results, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn one_extra_token_allows_only_one_extra_active_worker() {
        let client = rustc_data_structures::jobserver::Client::new(1).unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        {
            let pool = WorkPool::with_client(8, client.clone());
            let active = active.clone();
            let maximum = maximum.clone();
            pool.map((0..100).collect(), move |_| {
                let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(1));
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(client.available().unwrap(), 1);
    }

    #[test]
    fn serial_and_parallel_preserve_order_and_process_each_job_once() {
        for workers in [0, 1, 3] {
            let visits: Arc<Vec<_>> = Arc::new((0..100).map(|_| AtomicUsize::new(0)).collect());
            let (send, tokens) = mpsc::channel();
            for _ in 0..workers {
                send.send(Admission::Token(())).unwrap();
            }
            let visits_task = visits.clone();
            let results = map_with_tokens((0..100).collect(), tokens, send, move |job| {
                visits_task[job].fetch_add(1, Ordering::Relaxed);
                if job % 3 == 0 {
                    std::thread::yield_now();
                }
                job * 2
            });
            assert_eq!(results, (0..100).map(|n| n * 2).collect::<Vec<_>>());
            assert!(visits.iter().all(|n| n.load(Ordering::Relaxed) == 1));
        }
    }

    #[test]
    fn panic_joins_workers_and_releases_all_tokens() {
        struct Token(Arc<AtomicUsize>);
        impl Drop for Token {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let released = Arc::new(AtomicUsize::new(0));
        let (send, tokens) = mpsc::channel();
        for _ in 0..3 {
            send.send(Admission::Token(Token(released.clone())))
                .unwrap();
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map_with_tokens(vec![0, 1, 2, 3], tokens, send, |job| {
                assert_ne!(job, 1);
            })
        }));
        assert!(result.is_err());
        assert_eq!(released.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn caller_panic_cancels_admission_without_an_available_token() {
        let client = rustc_data_structures::jobserver::Client::new(0).unwrap();
        let result = std::panic::catch_unwind(|| {
            let pool = WorkPool::with_client(8, client.clone());
            pool.map(vec![0, 1], |_| panic!("caller failed"));
        });
        assert!(result.is_err());
        assert_eq!(client.available().unwrap(), 0);
    }

    #[test]
    fn a_late_token_starts_a_worker_before_the_caller_finishes_its_job() {
        let (send, tokens) = mpsc::channel();
        let finish = send.clone();
        let (started, first_job) = mpsc::channel();
        let (second, second_job) = mpsc::channel();
        let second_job = Arc::new(Mutex::new(second_job));
        std::thread::scope(|scope| {
            scope.spawn(move || {
                first_job
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                send.send(Admission::Token(())).unwrap();
            });
            let results = map_with_tokens(vec![0, 1], tokens, finish, move |job| {
                if job == 0 {
                    started.send(()).unwrap();
                    second_job
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                } else {
                    second.send(()).unwrap();
                }
                job
            });
            assert_eq!(results, [0, 1]);
        });
    }

    #[test]
    fn persistent_pool_reuses_workers_across_epochs_and_streams() {
        let client = rustc_data_structures::jobserver::Client::new(3).unwrap();
        {
            let pool = WorkPool::with_client(4, client.clone());
            let first = pool.map((0..50).collect(), |x| x + 1);
            let second = pool.map((0..50).collect(), |x| x * 3);
            assert_eq!(first, (1..51).collect::<Vec<_>>());
            assert_eq!(second, (0..50).map(|x| x * 3).collect::<Vec<_>>());
            let mut stream = pool.start_stream(|x: usize| x * x);
            for x in 0..40 {
                stream.push(x);
            }
            let streamed = stream.finish();
            assert_eq!(streamed, (0..40).map(|x| x * x).collect::<Vec<_>>());
        }
        assert_eq!(client.available().unwrap(), 3);
    }
}
