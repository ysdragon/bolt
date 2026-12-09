// Bolt Framework
// A blazing-fast HTTP framework for Ring

//! Interval job scheduling: tokio timers invoke Ring handlers on the VM thread

// ring_func! expands to public extern "C" items whose generated span cannot carry
// per-invocation attributes; the source-side `///` comments above each invocation
// document the same FFI entry points for readers.
#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]
// Ring's C ABI delivers all numbers as f64. Job ids and intervals are
// range-validated before casting, so the remaining casts are lossless.
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "Ring f64 ABI boundary: ids and intervals are validated before casting, and Ring numbers are f64"
)]

use parking_lot::Mutex;
use ring_lang_rs::{
    ring_api_getcpointer, ring_api_newlist, ring_check_cpointer, ring_check_number,
    ring_check_paracount, ring_check_string, ring_error, ring_get_number, ring_get_string,
    ring_list_adddouble, ring_list_addstring_str, ring_list_newlist, ring_ret_list,
    ring_ret_number,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use super::HttpServer;
use super::middleware::valid_handler_identifier;
use super::run::VmWork;
use crate::HTTP_SERVER_TYPE;

/// One scheduled interval job. The handler runs on the VM thread, so a
/// long job delays request handling the same way a long request
/// handler does.
struct Job {
    id: u64,
    name: Option<String>,
    interval_secs: u64,
    handler_name: String,
    runs: u64,
    last_error: Option<String>,
    cancel: Option<oneshot::Sender<()>>,
    started: bool,
}

/// Snapshot of one job for listing, without the cancel handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobInfo {
    /// Job id.
    pub id: u64,
    /// Job name, when the job was registered with one.
    pub name: Option<String>,
    /// Interval between runs, in seconds.
    pub interval_secs: u64,
    /// Number of times the handler has run.
    pub runs: u64,
    /// Error from the most recent run, cleared by a successful run.
    pub last_error: Option<String>,
}

/// Most jobs one server may register. Every job holds a registry
/// entry and, once the server listens, a timer task, so an
/// unbounded count (a loop of unnamed registrations, say) would
/// grow memory and task count without limit. The cap is far above
/// any hand-written schedule while keeping that growth bounded.
pub(crate) const MAX_JOBS: usize = 10_000;

/// Registry of scheduled jobs for one server.
///
/// Jobs registered before the server listens are stored without a
/// timer task; [`JobRegistry::attach`] spawns their tasks when the
/// server starts. Jobs registered while the server runs spawn their
/// task immediately through the stored runtime handle.
pub struct JobRegistry {
    jobs: Mutex<HashMap<u64, Job>>,
    next_id: AtomicU64,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    vm_deferred_tx: Mutex<Option<mpsc::Sender<VmWork>>>,
    /// Job handlers currently running on the VM thread, counted by
    /// `begin_run`/`end_run` so `cancel_all` can wait for them.
    in_flight: Mutex<usize>,
    in_flight_idle: parking_lot::Condvar,
    /// Whether timer tasks may enqueue ticks. A timer holds this
    /// lock across its non-blocking send, and cancellation closes
    /// it before stopping timers, so a tick that has not been
    /// sent when shutdown starts can never enter the old queue
    /// after shutdown returns.
    timer_gate: Mutex<bool>,
}

impl std::fmt::Debug for JobRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobRegistry")
            .field("jobs", &self.jobs.lock().len())
            .finish_non_exhaustive()
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl JobRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            runtime: Mutex::new(None),
            vm_deferred_tx: Mutex::new(None),
            in_flight: Mutex::new(0),
            in_flight_idle: parking_lot::Condvar::new(),
            timer_gate: Mutex::new(true),
        }
    }

    /// Registers a job and returns its id, or `None` when the
    /// registry already holds [`MAX_JOBS`] jobs. Registering a name
    /// that is already in use cancels the older job with that name
    /// first, so a replacement never counts against the cap.
    pub fn register(
        self: &Arc<Self>,
        name: Option<String>,
        interval_secs: u64,
        handler_name: String,
    ) -> Option<u64> {
        let mut jobs = self.jobs.lock();
        // The runtime handles are read under the jobs lock, the
        // same lock cancel_timers and cancel_all hold while they
        // stop timers and reset started flags. Reading them before
        // the lock would let a registration snapshot live handles,
        // miss the cancellation that follows, and then insert a
        // job marked started whose timer points at the cancelled
        // channel: the next attach would skip it and its schedule
        // would be lost. Under the lock the two orders are both
        // safe: handles read before cancellation mean the job is
        // inserted first and cancellation stops its timer, and
        // handles read after mean no timer spawns here and the
        // next attach starts it.
        let runtime = self.runtime.lock().clone();
        let vm_deferred_tx = self.vm_deferred_tx.lock().clone();
        // Remove any older job with the same name before the new
        // timer starts, so a replaced handler can never tick after
        // replacement. Removal, spawn, and insert share one lock
        // hold so attach() cannot spawn a second timer for this job.
        if let Some(job_name) = &name {
            let replaced: Vec<u64> = jobs
                .values()
                .filter(|existing| existing.name.as_deref() == Some(job_name.as_str()))
                .map(|existing| existing.id)
                .collect();
            for old_id in replaced {
                if let Some(mut old) = jobs.remove(&old_id)
                    && let Some(cancel) = old.cancel.take()
                {
                    let _ = cancel.send(());
                }
            }
        }
        // The cap is checked after replacement removal: replacing a
        // job frees its slot first, so it succeeds even at the cap.
        // A rejected registration consumes no id.
        if jobs.len() >= MAX_JOBS {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut job = Job {
            id,
            name,
            interval_secs,
            handler_name,
            runs: 0,
            last_error: None,
            cancel: None,
            started: false,
        };
        // Spawn the timer now when the server is already listening;
        // otherwise attach() spawns it when the server starts.
        if let (Some(handle), Some(vm_deferred_tx)) = (&runtime, &vm_deferred_tx) {
            spawn_job_task(self, &mut job, handle, vm_deferred_tx);
        }
        jobs.insert(id, job);
        Some(id)
    }

    /// Cancels one job by id. Returns true when the job existed.
    pub fn cancel(&self, id: u64) -> bool {
        let mut jobs = self.jobs.lock();
        match jobs.remove(&id) {
            Some(mut job) => {
                if let Some(cancel) = job.cancel.take() {
                    let _ = cancel.send(());
                }
                true
            }
            None => false,
        }
    }

    /// Removes one job by name. Returns true when the job existed.
    pub fn remove_by_name(&self, name: &str) -> bool {
        let mut jobs = self.jobs.lock();
        let found = jobs
            .values()
            .find(|job| job.name.as_deref() == Some(name))
            .map(|job| job.id);
        match found {
            Some(id) => {
                if let Some(mut job) = jobs.remove(&id)
                    && let Some(cancel) = job.cancel.take()
                {
                    let _ = cancel.send(());
                }
                true
            }
            None => false,
        }
    }

    /// Lists all jobs, sorted by id.
    pub fn list(&self) -> Vec<JobInfo> {
        let jobs = self.jobs.lock();
        let mut infos: Vec<JobInfo> = jobs
            .values()
            .map(|job| JobInfo {
                id: job.id,
                name: job.name.clone(),
                interval_secs: job.interval_secs,
                runs: job.runs,
                last_error: job.last_error.clone(),
            })
            .collect();
        infos.sort_by_key(|info| info.id);
        infos
    }

    /// Returns true when a job with this id is registered.
    pub fn contains(&self, id: u64) -> bool {
        self.jobs.lock().contains_key(&id)
    }

    /// Marks a job run as started when the job is still registered.
    ///
    /// The VM thread calls this right before running a handler and
    /// pairs every `true` result with [`JobRegistry::end_run`]. The
    /// registration check and the in-flight increment share the
    /// jobs lock, so a run either counts as started before
    /// `cancel_all` drains the registry (and `cancel_all` waits for
    /// it) or sees the job gone and never starts. A plain
    /// `contains` check would leave a window where the check passes
    /// but the handler only starts after cancellation returned.
    pub(crate) fn begin_run(&self, id: u64) -> bool {
        let jobs = self.jobs.lock();
        if !jobs.contains_key(&id) {
            return false;
        }
        *self.in_flight.lock() += 1;
        true
    }

    /// Marks a run started by [`JobRegistry::begin_run`] as finished.
    pub(crate) fn end_run(&self) {
        let mut in_flight = self.in_flight.lock();
        *in_flight = in_flight.saturating_sub(1);
        if *in_flight == 0 {
            self.in_flight_idle.notify_all();
        }
    }

    /// Number of registered jobs.
    pub fn len(&self) -> usize {
        self.jobs.lock().len()
    }

    /// Returns true when no jobs are registered.
    pub fn is_empty(&self) -> bool {
        self.jobs.lock().is_empty()
    }

    /// Records one finished handler run. A successful run clears the
    /// stored error; a failed run replaces it.
    pub fn record_run(&self, id: u64, error: Option<String>) {
        if let Some(job) = self.jobs.lock().get_mut(&id) {
            job.runs += 1;
            job.last_error = error;
        }
    }

    /// Records an error that is not a handler run, such as a tick
    /// skipped because the VM queue was full.
    pub fn record_error(&self, id: u64, error: String) {
        if let Some(job) = self.jobs.lock().get_mut(&id) {
            job.last_error = Some(error);
        }
    }

    /// Stores the runtime handle and VM channel at listen time and
    /// spawns timer tasks for jobs registered before listen.
    pub(crate) fn attach(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
        vm_deferred_tx: &mpsc::Sender<VmWork>,
    ) {
        // Reopen the timer gate before any timer can tick: a
        // previous cancellation closed it, and timers spawned
        // below must be able to enqueue on the new channel.
        *self.timer_gate.lock() = true;
        *self.runtime.lock() = Some(handle.clone());
        *self.vm_deferred_tx.lock() = Some(vm_deferred_tx.clone());
        let mut jobs = self.jobs.lock();
        for job in jobs.values_mut() {
            if !job.started {
                spawn_job_task(self, job, handle, vm_deferred_tx);
            }
        }
    }

    /// Waits until no job handler is running on the VM thread.
    /// Callers must not hold the jobs lock: a running handler may
    /// call back into the registry, and it must be able to finish
    /// for the wait to end.
    fn wait_for_idle(&self) {
        let mut in_flight = self.in_flight.lock();
        while *in_flight > 0 {
            self.in_flight_idle.wait(&mut in_flight);
        }
    }

    /// Stops every timer task and waits for job handlers already
    /// running to finish, but keeps the job definitions registered.
    /// Used when a listen attempt fails: the timers must not outlive
    /// the VM thread, yet a retry on another port needs the same
    /// schedule. Each job is marked not started so the next
    /// [`JobRegistry::attach`] spawns a fresh timer for it. A tick
    /// already queued on the VM channel may still run once, because
    /// its job stays registered; no new ticks are queued after this
    /// returns.
    pub fn cancel_timers(&self) {
        // Close the timer gate first: a timer paused just before
        // its send must not enqueue into the old queue once this
        // cancellation has started. Sends already made are
        // covered by the in-flight wait below and by begin_run.
        *self.timer_gate.lock() = false;
        *self.runtime.lock() = None;
        *self.vm_deferred_tx.lock() = None;
        {
            let mut jobs = self.jobs.lock();
            for job in jobs.values_mut() {
                if let Some(cancel) = job.cancel.take() {
                    let _ = cancel.send(());
                }
                job.started = false;
            }
        }
        self.wait_for_idle();
    }

    /// Cancels every job task, clears the registry, and waits for
    /// job handlers already running on the VM thread to finish.
    /// Called when the server stops so no timer outlives the VM
    /// thread. After this returns, no job handler is running and
    /// none can start: queued ticks find their job unregistered in
    /// `begin_run` and are skipped.
    pub fn cancel_all(&self) {
        *self.timer_gate.lock() = false;
        *self.runtime.lock() = None;
        *self.vm_deferred_tx.lock() = None;
        {
            let mut jobs = self.jobs.lock();
            for (_, mut job) in jobs.drain() {
                if let Some(cancel) = job.cancel.take() {
                    let _ = cancel.send(());
                }
            }
        }
        self.wait_for_idle();
    }
}

/// Spawns the timer task for one job and stores its cancel sender.
fn spawn_job_task(
    registry: &Arc<JobRegistry>,
    job: &mut Job,
    handle: &tokio::runtime::Handle,
    vm_deferred_tx: &mpsc::Sender<VmWork>,
) {
    let (cancel_tx, cancel_rx) = oneshot::channel();
    job.cancel = Some(cancel_tx);
    job.started = true;
    handle.spawn(run_job_timer(
        Arc::clone(registry),
        job.id,
        job.interval_secs,
        job.handler_name.clone(),
        vm_deferred_tx.clone(),
        cancel_rx,
    ));
}

/// Timer loop for one job: every interval, hand the handler to the VM
/// thread and wait for that run to finish before the next tick can
/// fire. A full or closed VM queue skips that tick and records the
/// error instead of blocking the timer.
async fn run_job_timer(
    registry: Arc<JobRegistry>,
    job_id: u64,
    interval_secs: u64,
    handler_name: String,
    vm_deferred_tx: mpsc::Sender<VmWork>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first tick of a tokio interval fires at once; consume it so
    // the first run happens after one full interval.
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let (done_tx, done_rx) = oneshot::channel();
                let work = VmWork::Job {
                    handler_name: handler_name.clone(),
                    job_id,
                    done_tx: Some(done_tx),
                };
                // Send under the timer gate: cancellation closes
                // the gate before stopping timers, so a tick that
                // reaches this point after shutdown started drops
                // here instead of entering the old queue. The
                // send is non-blocking, so holding the lock across
                // it cannot stall cancellation.
                let send_result = {
                    let gate = registry.timer_gate.lock();
                    if *gate {
                        Some(vm_deferred_tx.try_send(work))
                    } else {
                        None
                    }
                };
                match send_result {
                    None => break,
                    Some(Ok(())) => {
                        super::run::notify_vm_work();
                        // Wait for the VM to finish this run before
                        // the next tick can queue another one.
                        // Without the wait, a handler slower than
                        // the interval queues a tick per interval
                        // into the VM backlog without bound. The
                        // ticker already skips missed ticks, so
                        // waiting here keeps at most one queued
                        // tick per job.
                        tokio::select! {
                            done = done_rx => {
                                if done.is_err() {
                                    // The VM dropped the work
                                    // without completing it, which
                                    // happens when it shuts down.
                                    break;
                                }
                            }
                            _ = &mut cancel_rx => break,
                        }
                    }
                    Some(Err(err)) => {
                        registry.record_error(job_id, format!("job run skipped: {err}"));
                    }
                }
            }
            _ = &mut cancel_rx => break,
        }
    }
}

/// Validates a Ring `f64` interval: a positive integer number of
/// seconds. The upper bound keeps the `Duration` conversion sane.
pub(crate) fn valid_job_interval(value: f64) -> bool {
    value.is_finite() && value >= 1.0 && value <= f64::from(u32::MAX) && value.fract() == 0.0
}

/// Validates a Ring `f64` job id: a positive integer. Job ids are
/// `u64`, so unlike the interval check this accepts values above
/// `u32::MAX`. The upper bound is the largest integer an `f64` can
/// hold exactly (2^53 - 1); ids round-trip through Ring as `f64`,
/// so a larger value cannot name a real job.
pub(crate) fn valid_job_id(value: f64) -> bool {
    value.is_finite() && value >= 1.0 && value <= 9_007_199_254_740_991.0 && value.fract() == 0.0
}

// ========================================
// Cron Ring Functions
// ========================================

/// bolt_cron_every(server, seconds, handler_name) -> job id
bolt_func!(bolt_cron_every, |p| {
    ring_check_paracount!(p, 3);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);
    ring_check_string!(p, 3);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let seconds = ring_get_number!(p, 2);
    if !valid_job_interval(seconds) {
        ring_error!(
            p,
            "cron: interval must be a positive integer number of seconds"
        );
        return;
    }
    let handler_name = ring_get_string!(p, 3).to_string();
    if !valid_handler_identifier(&handler_name) {
        ring_error!(
            p,
            "cron: handler name must be a non-empty identifier (letter/underscore first, then alphanumerics/underscores)"
        );
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    let registry = unsafe { Arc::clone(&(*ptr.cast::<HttpServer>()).job_registry) };
    let Some(id) = registry.register(None, seconds as u64, handler_name) else {
        ring_error!(
            p,
            &format!("cron: too many jobs registered (limit {MAX_JOBS})")
        );
        return;
    };
    ring_ret_number!(p, id as f64);
});

/// bolt_cron_named(server, name, seconds, handler_name) -> job id
bolt_func!(bolt_cron_named, |p| {
    ring_check_paracount!(p, 4);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_number!(p, 3);
    ring_check_string!(p, 4);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let name = ring_get_string!(p, 2).to_string();
    if name.is_empty() {
        ring_error!(p, "cron: job name must not be empty");
        return;
    }
    let seconds = ring_get_number!(p, 3);
    if !valid_job_interval(seconds) {
        ring_error!(
            p,
            "cron: interval must be a positive integer number of seconds"
        );
        return;
    }
    let handler_name = ring_get_string!(p, 4).to_string();
    if !valid_handler_identifier(&handler_name) {
        ring_error!(
            p,
            "cron: handler name must be a non-empty identifier (letter/underscore first, then alphanumerics/underscores)"
        );
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    let registry = unsafe { Arc::clone(&(*ptr.cast::<HttpServer>()).job_registry) };
    let Some(id) = registry.register(Some(name), seconds as u64, handler_name) else {
        ring_error!(
            p,
            &format!("cron: too many jobs registered (limit {MAX_JOBS})")
        );
        return;
    };
    ring_ret_number!(p, id as f64);
});

/// bolt_cron_cancel(server, id) -> 1 when a job was cancelled, else 0
bolt_func!(bolt_cron_cancel, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let id_value = ring_get_number!(p, 2);
    let cancelled = if valid_job_id(id_value) {
        // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
        let registry = unsafe { Arc::clone(&(*ptr.cast::<HttpServer>()).job_registry) };
        registry.cancel(id_value as u64)
    } else {
        false
    };
    ring_ret_number!(p, if cancelled { 1.0 } else { 0.0 });
});

/// bolt_cron_remove(server, name) -> 1 when a job was removed, else 0
bolt_func!(bolt_cron_remove, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let name = ring_get_string!(p, 2).to_string();
    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    let registry = unsafe { Arc::clone(&(*ptr.cast::<HttpServer>()).job_registry) };
    let removed = registry.remove_by_name(&name);
    ring_ret_number!(p, if removed { 1.0 } else { 0.0 });
});

/// bolt_cron_list(server) -> list of job lists with :id, :name,
/// :interval, :runs and :lastError entries
bolt_func!(bolt_cron_list, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    let registry = unsafe { Arc::clone(&(*ptr.cast::<HttpServer>()).job_registry) };
    let infos = registry.list();

    let list = ring_api_newlist(p);
    for info in &infos {
        let job_list = ring_list_newlist(list);

        let pair = ring_list_newlist(job_list);
        ring_list_addstring_str(pair, "id");
        ring_list_adddouble(pair, info.id as f64);

        let pair = ring_list_newlist(job_list);
        ring_list_addstring_str(pair, "name");
        ring_list_addstring_str(pair, info.name.as_deref().unwrap_or(""));

        let pair = ring_list_newlist(job_list);
        ring_list_addstring_str(pair, "interval");
        ring_list_adddouble(pair, info.interval_secs as f64);

        let pair = ring_list_newlist(job_list);
        ring_list_addstring_str(pair, "runs");
        ring_list_adddouble(pair, info.runs as f64);

        let pair = ring_list_newlist(job_list);
        ring_list_addstring_str(pair, "lastError");
        ring_list_addstring_str(pair, info.last_error.as_deref().unwrap_or(""));
    }
    ring_ret_list!(p, list);
});

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn register_assigns_increasing_ids() {
        let registry = Arc::new(JobRegistry::new());
        let first = registry
            .register(None, 60, "handler_a".to_string())
            .expect("under the job cap");
        let second = registry
            .register(None, 30, "handler_b".to_string())
            .expect("under the job cap");
        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn named_registration_replaces_existing_job() {
        let registry = Arc::new(JobRegistry::new());
        let old_id = registry
            .register(Some("cleanup".to_string()), 60, "old".to_string())
            .expect("under the job cap");
        let new_id = registry
            .register(Some("cleanup".to_string()), 30, "new".to_string())
            .expect("under the job cap");
        assert_ne!(old_id, new_id);
        assert!(!registry.contains(old_id));
        assert!(registry.contains(new_id));
        let jobs = registry.list();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, new_id);
        assert_eq!(jobs[0].name.as_deref(), Some("cleanup"));
        assert_eq!(jobs[0].interval_secs, 30);
    }

    #[test]
    fn register_refuses_jobs_past_the_cap() {
        let registry = Arc::new(JobRegistry::new());
        let named = registry
            .register(Some("named".to_string()), 60, "a".to_string())
            .expect("under the job cap");
        for _ in 1..MAX_JOBS {
            registry
                .register(None, 60, "a".to_string())
                .expect("under the job cap");
        }
        assert_eq!(registry.len(), MAX_JOBS);
        // Past the cap, a new job is refused...
        assert_eq!(registry.register(None, 60, "a".to_string()), None);
        assert_eq!(
            registry.register(Some("other".to_string()), 60, "a".to_string()),
            None
        );
        assert_eq!(registry.len(), MAX_JOBS);
        // ...but replacing a named job frees its slot first, so the
        // replacement still registers at the cap.
        let replacement = registry
            .register(Some("named".to_string()), 30, "b".to_string())
            .expect("replacement bypasses the cap");
        assert_ne!(replacement, named);
        assert!(!registry.contains(named));
        assert_eq!(registry.len(), MAX_JOBS);
        // Cancelling one job frees a slot for the next registration.
        assert!(registry.cancel(replacement));
        assert!(registry.register(None, 60, "a".to_string()).is_some());
    }

    #[test]
    fn unnamed_jobs_do_not_replace_each_other() {
        let registry = Arc::new(JobRegistry::new());
        registry
            .register(None, 60, "a".to_string())
            .expect("under the job cap");
        registry
            .register(None, 60, "b".to_string())
            .expect("under the job cap");
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn cancel_by_id_reports_whether_job_existed() {
        let registry = Arc::new(JobRegistry::new());
        let id = registry
            .register(None, 60, "a".to_string())
            .expect("under the job cap");
        assert!(registry.cancel(id));
        assert!(!registry.contains(id));
        assert!(!registry.cancel(id));
        assert!(!registry.cancel(9999));
    }

    #[test]
    fn remove_by_name_reports_whether_job_existed() {
        let registry = Arc::new(JobRegistry::new());
        registry
            .register(Some("cleanup".to_string()), 60, "a".to_string())
            .expect("under the job cap");
        assert!(registry.remove_by_name("cleanup"));
        assert_eq!(registry.len(), 0);
        assert!(!registry.remove_by_name("cleanup"));
    }

    #[test]
    fn list_is_sorted_by_id_and_carries_run_state() {
        let registry = Arc::new(JobRegistry::new());
        let first = registry
            .register(Some("one".to_string()), 10, "a".to_string())
            .expect("under the job cap");
        let second = registry
            .register(None, 20, "b".to_string())
            .expect("under the job cap");
        registry.record_run(first, None);
        registry.record_run(first, Some("boom".to_string()));
        registry.record_run(second, None);

        let jobs = registry.list();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, first);
        assert_eq!(jobs[0].name.as_deref(), Some("one"));
        assert_eq!(jobs[0].interval_secs, 10);
        assert_eq!(jobs[0].runs, 2);
        assert_eq!(jobs[0].last_error.as_deref(), Some("boom"));
        assert_eq!(jobs[1].id, second);
        assert_eq!(jobs[1].name, None);
        assert_eq!(jobs[1].runs, 1);
        assert_eq!(jobs[1].last_error, None);
    }

    #[test]
    fn successful_run_clears_last_error() {
        let registry = Arc::new(JobRegistry::new());
        let id = registry
            .register(None, 10, "a".to_string())
            .expect("under the job cap");
        registry.record_run(id, Some("boom".to_string()));
        registry.record_run(id, None);
        let jobs = registry.list();
        assert_eq!(jobs[0].runs, 2);
        assert_eq!(jobs[0].last_error, None);
    }

    #[test]
    fn record_error_does_not_count_as_a_run() {
        let registry = Arc::new(JobRegistry::new());
        let id = registry
            .register(None, 10, "a".to_string())
            .expect("under the job cap");
        registry.record_error(id, "queue full".to_string());
        let jobs = registry.list();
        assert_eq!(jobs[0].runs, 0);
        assert_eq!(jobs[0].last_error.as_deref(), Some("queue full"));
    }

    #[test]
    fn record_run_for_unknown_job_is_ignored() {
        let registry = Arc::new(JobRegistry::new());
        registry.record_run(42, None);
        registry.record_error(42, "nope".to_string());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn cancel_all_empties_the_registry() {
        let registry = Arc::new(JobRegistry::new());
        registry
            .register(None, 10, "a".to_string())
            .expect("under the job cap");
        registry
            .register(Some("x".to_string()), 10, "b".to_string())
            .expect("under the job cap");
        registry.cancel_all();
        assert_eq!(registry.len(), 0);
        assert_eq!(registry.list().len(), 0);
    }

    #[test]
    fn cancel_timers_keeps_job_definitions() {
        // A failed listen stops timers without deleting jobs, so a
        // retry on another port still has its schedule.
        let registry = Arc::new(JobRegistry::new());
        let first = registry
            .register(None, 10, "a".to_string())
            .expect("under the job cap");
        let second = registry
            .register(Some("x".to_string()), 20, "b".to_string())
            .expect("under the job cap");
        registry.record_run(first, None);
        registry.cancel_timers();
        assert_eq!(registry.len(), 2);
        let jobs = registry.list();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, first);
        assert_eq!(jobs[0].runs, 1);
        assert_eq!(jobs[1].id, second);
        assert_eq!(jobs[1].name.as_deref(), Some("x"));
        // Definitions survive, so cancelling for real still works.
        registry.cancel_all();
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn register_after_cancel_timers_waits_for_next_attach() {
        // A registration that lands after timers were cancelled
        // must not spawn a timer against the cancelled handles:
        // it stays not started until the next attach spawns one.
        // The racing interleaving itself is timing dependent, so
        // this pins the serialized outcome both orders must reach.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let registry = Arc::new(JobRegistry::new());
        let (vm_deferred_tx, _vm_rx) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &vm_deferred_tx);
        registry.cancel_timers();

        let id = registry
            .register(None, 60, "late".to_string())
            .expect("under the job cap");
        {
            let jobs = registry.jobs.lock();
            let job = jobs.get(&id).expect("registered job");
            assert!(!job.started, "no timer may spawn after cancellation");
            assert!(job.cancel.is_none(), "no cancel handle without a timer");
        }

        let (retry_sender, _retry_receiver) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &retry_sender);
        {
            let jobs = registry.jobs.lock();
            let job = jobs.get(&id).expect("registered job");
            assert!(job.started, "attach must start the waiting job");
            assert!(job.cancel.is_some(), "attach must store a cancel handle");
        }
        registry.cancel_all();
    }

    #[test]
    fn closed_timer_gate_blocks_enqueue() {
        // A timer that reaches its send after cancellation closed
        // the gate must drop the tick instead of entering the old
        // queue, even though its interval elapsed.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let registry = Arc::new(JobRegistry::new());
        *registry.timer_gate.lock() = false;
        let (vm_deferred_tx, mut vm_rx) = mpsc::channel::<VmWork>(64);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let timer = runtime.spawn(run_job_timer(
            Arc::clone(&registry),
            1,
            1,
            "gated".to_string(),
            vm_deferred_tx,
            cancel_rx,
        ));
        // Wait for the timer task itself to finish, bounded. With
        // the gate closed the timer exits on its first tick instead
        // of sending, so task completion proves the tick reached
        // the gate check. A fixed sleep could assert before the
        // tick fired and pass without exercising the gate at all.
        // If the gate let the tick through, the timer would queue
        // it and wait for a completion that never arrives, so this
        // wait would time out instead of completing.
        let joined =
            runtime.block_on(async { tokio::time::timeout(Duration::from_secs(10), timer).await });
        assert!(
            matches!(joined, Ok(Ok(()))),
            "gated timer did not exit cleanly after its tick reached the closed gate: {joined:?}"
        );
        assert!(
            matches!(
                vm_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
            ),
            "gated timer enqueued a tick"
        );
        drop(cancel_tx);
    }

    #[test]
    fn cancel_timers_waits_for_a_started_run() {
        let registry = Arc::new(JobRegistry::new());
        let id = registry
            .register(None, 10, "a".to_string())
            .expect("under the job cap");
        assert!(registry.begin_run(id), "registered job may start");

        let canceller = Arc::clone(&registry);
        let handle = std::thread::spawn(move || canceller.cancel_timers());
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !handle.is_finished(),
            "cancel_timers returned while a run was still in flight"
        );
        registry.end_run();
        handle.join().expect("cancel_timers thread");
        // The definition stays registered after timers stop.
        assert_eq!(registry.len(), 1);
        assert!(registry.contains(id));
    }

    #[test]
    fn cancel_timers_allows_reattach_to_tick_again() {
        // Failed listen then successful listen: timers stopped by
        // the failure must start again on the next attach.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let registry = Arc::new(JobRegistry::new());
        let (vm_deferred_tx, mut vm_rx) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &vm_deferred_tx);
        let id = registry
            .register(None, 1, "tick".to_string())
            .expect("under the job cap");
        registry.cancel_timers();
        assert_eq!(registry.len(), 1, "job definition kept for retry");

        let (retry_sender, mut retry_receiver) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &retry_sender);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut ticked = false;
        while std::time::Instant::now() < deadline {
            match retry_receiver.try_recv() {
                Ok(VmWork::Job {
                    job_id, done_tx, ..
                }) => {
                    assert_eq!(job_id, id);
                    if let Some(tx) = done_tx {
                        let _ = tx.send(());
                    }
                    ticked = true;
                    break;
                }
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        assert!(ticked, "job never ticked after reattach");
        // The first channel must stay quiet: its timer was stopped.
        assert!(
            matches!(
                vm_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
            ),
            "stopped timer ticked on the old channel"
        );
        registry.cancel_all();
    }

    #[test]
    fn cancel_all_waits_for_a_started_run() {
        // Cancellation is linearizable: once cancel_all returns, no
        // job handler is still running and none can start. A run
        // that started before cancellation finishes first.
        let registry = Arc::new(JobRegistry::new());
        let id = registry
            .register(None, 10, "a".to_string())
            .expect("under the job cap");
        assert!(registry.begin_run(id), "registered job may start");
        assert!(!registry.begin_run(9999), "unknown job may not start");

        let canceller = Arc::clone(&registry);
        let handle = std::thread::spawn(move || canceller.cancel_all());
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !handle.is_finished(),
            "cancel_all returned while a run was still in flight"
        );
        registry.end_run();
        handle.join().expect("cancel_all thread");
        assert_eq!(registry.len(), 0);
        assert!(
            !registry.begin_run(id),
            "no run may start after cancel_all returned"
        );
    }

    #[test]
    fn valid_job_interval_accepts_positive_integers_only() {
        assert!(valid_job_interval(1.0));
        assert!(valid_job_interval(60.0));
        assert!(valid_job_interval(86_400.0));
        assert!(!valid_job_interval(0.0));
        assert!(!valid_job_interval(-5.0));
        assert!(!valid_job_interval(1.5));
        assert!(!valid_job_interval(f64::NAN));
        assert!(!valid_job_interval(f64::INFINITY));
        assert!(!valid_job_interval(f64::from(u32::MAX) + 1.0));
    }

    #[test]
    fn valid_job_id_accepts_positive_integers_beyond_u32() {
        assert!(valid_job_id(1.0));
        assert!(valid_job_id(42.0));
        // Job ids are u64, so the check must not stop at u32::MAX the
        // way the interval check does.
        assert!(valid_job_id(f64::from(u32::MAX) + 1.0));
        assert!(valid_job_id(9_007_199_254_740_991.0)); // 2^53 - 1
        assert!(!valid_job_id(0.0));
        assert!(!valid_job_id(-1.0));
        assert!(!valid_job_id(2.5));
        assert!(!valid_job_id(f64::NAN));
        assert!(!valid_job_id(f64::INFINITY));
        assert!(!valid_job_id(1.0e30));
    }

    #[test]
    fn slow_run_does_not_queue_further_ticks() {
        // A handler slower than the interval must not pile up one
        // queued tick per interval: the timer waits for the VM to
        // finish the run before the next tick can fire.
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let registry = Arc::new(JobRegistry::new());
        let (vm_deferred_tx, mut vm_rx) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &vm_deferred_tx);
        let id = registry
            .register(None, 1, "slow".to_string())
            .expect("under the job cap");

        // Take the first tick and hold its completion sender,
        // simulating a handler still running on the VM thread.
        let first_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let first_done = loop {
            match vm_rx.try_recv() {
                Ok(VmWork::Job {
                    job_id, done_tx, ..
                }) => {
                    assert_eq!(job_id, id);
                    break done_tx.expect("job work carries a completion sender");
                }
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < first_deadline,
                        "first tick never arrived"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("vm channel closed before the first tick")
                }
            }
        };

        // Several intervals pass with the run unfinished: no
        // further tick may queue behind it.
        let deadline = std::time::Instant::now() + Duration::from_millis(2500);
        while std::time::Instant::now() < deadline {
            match vm_rx.try_recv() {
                Ok(VmWork::Job { .. }) => {
                    panic!("tick queued while the previous run was unfinished")
                }
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("vm channel closed while a run was unfinished")
                }
            }
        }

        // Completing the run lets the next tick through.
        first_done
            .send(())
            .expect("timer still waiting for the run");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut ticked = false;
        while std::time::Instant::now() < deadline {
            match vm_rx.try_recv() {
                Ok(VmWork::Job {
                    job_id, done_tx, ..
                }) => {
                    assert_eq!(job_id, id);
                    if let Some(tx) = done_tx {
                        let _ = tx.send(());
                    }
                    ticked = true;
                    break;
                }
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        assert!(ticked, "job never ticked after its run completed");
        registry.cancel_all();
    }

    #[test]
    fn replaced_job_never_ticks_after_replacement() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let registry = Arc::new(JobRegistry::new());
        let (vm_deferred_tx, mut vm_rx) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &vm_deferred_tx);

        let old_id = registry
            .register(Some("tick".to_string()), 2, "old_handler".to_string())
            .expect("under the job cap");
        // Replace before the old job's first interval elapses. The old
        // timer must be cancelled, not merely removed from the map.
        let new_id = registry
            .register(Some("tick".to_string()), 2, "new_handler".to_string())
            .expect("under the job cap");
        assert_ne!(old_id, new_id);
        assert!(!registry.contains(old_id));

        // Collect ticks for a little over one interval: every tick
        // must belong to the replacement job, never the replaced one.
        let deadline = std::time::Instant::now() + Duration::from_millis(3500);
        let mut new_ticks = 0usize;
        while std::time::Instant::now() < deadline {
            match vm_rx.try_recv() {
                Ok(VmWork::Job {
                    job_id, done_tx, ..
                }) => {
                    assert_eq!(
                        job_id, new_id,
                        "replaced job {old_id} ticked after replacement"
                    );
                    // Complete the run the way the VM thread does,
                    // so the timer may tick again.
                    if let Some(done_tx) = done_tx {
                        let _ = done_tx.send(());
                    }
                    new_ticks += 1;
                }
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        assert!(new_ticks >= 1, "replacement job never ticked");
        registry.cancel_all();
    }
}
