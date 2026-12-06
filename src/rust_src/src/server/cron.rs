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
    vm_tx: Mutex<Option<mpsc::Sender<VmWork>>>,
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
            vm_tx: Mutex::new(None),
        }
    }

    /// Registers a job and returns its id. Registering a name that is
    /// already in use cancels the older job with that name first.
    pub fn register(
        self: &Arc<Self>,
        name: Option<String>,
        interval_secs: u64,
        handler_name: String,
    ) -> u64 {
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

        let runtime = self.runtime.lock().clone();
        let vm_tx = self.vm_tx.lock().clone();

        let mut jobs = self.jobs.lock();
        // Remove any older job with the same name before the new
        // timer starts, so a replaced handler can never tick after
        // replacement. Removal, spawn, and insert share one lock
        // hold so attach() cannot spawn a second timer for this job.
        if let Some(job_name) = &job.name {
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
        // Spawn the timer now when the server is already listening;
        // otherwise attach() spawns it when the server starts.
        if let (Some(handle), Some(vm_tx)) = (&runtime, &vm_tx) {
            spawn_job_task(self, &mut job, handle, vm_tx);
        }
        jobs.insert(id, job);
        id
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
        vm_tx: &mpsc::Sender<VmWork>,
    ) {
        *self.runtime.lock() = Some(handle.clone());
        *self.vm_tx.lock() = Some(vm_tx.clone());
        let mut jobs = self.jobs.lock();
        for job in jobs.values_mut() {
            if !job.started {
                spawn_job_task(self, job, handle, vm_tx);
            }
        }
    }

    /// Cancels every job task and clears the registry. Called when
    /// the server stops so no timer outlives the VM thread.
    pub fn cancel_all(&self) {
        *self.runtime.lock() = None;
        *self.vm_tx.lock() = None;
        let mut jobs = self.jobs.lock();
        for (_, mut job) in jobs.drain() {
            if let Some(cancel) = job.cancel.take() {
                let _ = cancel.send(());
            }
        }
    }
}

/// Spawns the timer task for one job and stores its cancel sender.
fn spawn_job_task(
    registry: &Arc<JobRegistry>,
    job: &mut Job,
    handle: &tokio::runtime::Handle,
    vm_tx: &mpsc::Sender<VmWork>,
) {
    let (cancel_tx, cancel_rx) = oneshot::channel();
    job.cancel = Some(cancel_tx);
    job.started = true;
    handle.spawn(run_job_timer(
        Arc::clone(registry),
        job.id,
        job.interval_secs,
        job.handler_name.clone(),
        vm_tx.clone(),
        cancel_rx,
    ));
}

/// Timer loop for one job: every interval, hand the handler to the VM
/// thread. A full or closed VM queue skips that tick and records the
/// error instead of blocking the timer.
async fn run_job_timer(
    registry: Arc<JobRegistry>,
    job_id: u64,
    interval_secs: u64,
    handler_name: String,
    vm_tx: mpsc::Sender<VmWork>,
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
                let (done_tx, _done_rx) = oneshot::channel();
                let work = VmWork::Job {
                    handler_name: handler_name.clone(),
                    job_id,
                    done_tx: Some(done_tx),
                };
                if let Err(err) = vm_tx.try_send(work) {
                    registry.record_error(job_id, format!("job run skipped: {err}"));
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
    let id = registry.register(None, seconds as u64, handler_name);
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
    let id = registry.register(Some(name), seconds as u64, handler_name);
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
        let first = registry.register(None, 60, "handler_a".to_string());
        let second = registry.register(None, 30, "handler_b".to_string());
        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn named_registration_replaces_existing_job() {
        let registry = Arc::new(JobRegistry::new());
        let old_id = registry.register(Some("cleanup".to_string()), 60, "old".to_string());
        let new_id = registry.register(Some("cleanup".to_string()), 30, "new".to_string());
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
    fn unnamed_jobs_do_not_replace_each_other() {
        let registry = Arc::new(JobRegistry::new());
        registry.register(None, 60, "a".to_string());
        registry.register(None, 60, "b".to_string());
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn cancel_by_id_reports_whether_job_existed() {
        let registry = Arc::new(JobRegistry::new());
        let id = registry.register(None, 60, "a".to_string());
        assert!(registry.cancel(id));
        assert!(!registry.contains(id));
        assert!(!registry.cancel(id));
        assert!(!registry.cancel(9999));
    }

    #[test]
    fn remove_by_name_reports_whether_job_existed() {
        let registry = Arc::new(JobRegistry::new());
        registry.register(Some("cleanup".to_string()), 60, "a".to_string());
        assert!(registry.remove_by_name("cleanup"));
        assert_eq!(registry.len(), 0);
        assert!(!registry.remove_by_name("cleanup"));
    }

    #[test]
    fn list_is_sorted_by_id_and_carries_run_state() {
        let registry = Arc::new(JobRegistry::new());
        let first = registry.register(Some("one".to_string()), 10, "a".to_string());
        let second = registry.register(None, 20, "b".to_string());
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
        let id = registry.register(None, 10, "a".to_string());
        registry.record_run(id, Some("boom".to_string()));
        registry.record_run(id, None);
        let jobs = registry.list();
        assert_eq!(jobs[0].runs, 2);
        assert_eq!(jobs[0].last_error, None);
    }

    #[test]
    fn record_error_does_not_count_as_a_run() {
        let registry = Arc::new(JobRegistry::new());
        let id = registry.register(None, 10, "a".to_string());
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
        registry.register(None, 10, "a".to_string());
        registry.register(Some("x".to_string()), 10, "b".to_string());
        registry.cancel_all();
        assert_eq!(registry.len(), 0);
        assert_eq!(registry.list().len(), 0);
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
    fn replaced_job_never_ticks_after_replacement() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let registry = Arc::new(JobRegistry::new());
        let (vm_tx, mut vm_rx) = mpsc::channel::<VmWork>(64);
        registry.attach(runtime.handle(), &vm_tx);

        let old_id = registry.register(Some("tick".to_string()), 2, "old_handler".to_string());
        // Replace before the old job's first interval elapses. The old
        // timer must be cancelled, not merely removed from the map.
        let new_id = registry.register(Some("tick".to_string()), 2, "new_handler".to_string());
        assert_ne!(old_id, new_id);
        assert!(!registry.contains(old_id));

        // Collect ticks for a little over one interval: every tick
        // must belong to the replacement job, never the replaced one.
        let deadline = std::time::Instant::now() + Duration::from_millis(3500);
        let mut new_ticks = 0usize;
        while std::time::Instant::now() < deadline {
            match vm_rx.try_recv() {
                Ok(VmWork::Job { job_id, .. }) => {
                    assert_eq!(
                        job_id, new_id,
                        "replaced job {old_id} ticked after replacement"
                    );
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
