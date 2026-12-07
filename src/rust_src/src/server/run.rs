// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Server lifecycle, VM thread, and actix wiring

// ring_func! expands to public extern "C" items whose generated span cannot carry
// per-invocation attributes; the source-side `///` comments above each invocation
// document the same FFI entry points for readers.
#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]
// The crate has no log/tracing dependency; startup diagnostics and Ring-facing
// errors go to stderr/stdout from the C ABI boundary.
#![expect(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "Ring C ABI entry points emit diagnostics directly; no logging facade is a dependency"
)]
// Ring's C ABI delivers all numbers as f64. Setters range-validate where the
// domain requires it (rate limits, JWT TTL, SSE cap, timeouts); the remaining
// casts are lossless widening or saturating f64→int conversions whose
// semantics are part of the established C ABI contract.
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Ring f64 ABI boundary: domain values are range-checked at setters; other casts are widening or documented saturating conversions"
)]

use actix_cors::Cors;
use actix_web::{
    App, HttpServer as ActixHttpServer,
    http::header,
    middleware::{Compress, Condition},
    web,
};
use dashmap::DashMap;
use moka::sync::Cache;
use parking_lot::Mutex;
use ring_lang_rs::{
    ring_api_getcpointer, ring_check_cpointer, ring_check_number, ring_check_paracount, ring_error,
    ring_get_number, ring_ret_cpointer, ring_ret_number, ring_ret_string, ring_vm_runcode_str,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::Arc;
use std::time::Duration;

use super::{
    AppState, BoltCacheExpiry, CorsConfig, HttpServer, JobRegistry, MAX_LIMITER_KEYS,
    PendingResponse, RequestContext, ResponseBody, RouteDefinition, RouteMeta, ServerLifecycle,
    SseEvent, SseRouteDefinition, StaticRoute, TlsConfig, VmPtr, WS_EVENT_TIMEOUT, WsEventContext,
    WsOutMessage, WsRouteDefinition, build_route_app, build_route_metas, docs_ip_guard,
    is_session_cookie, parse_proxy_networks, set_plain_text_error_headers, signal_ws_abort,
    valid_port,
};
use crate::HTTP_SERVER_TYPE;
use ipnetwork::IpNetwork;

/// VM thread work item: either an HTTP request or a WebSocket event
#[expect(
    clippy::large_enum_variant,
    reason = "both variants are sent through the same channel; boxing would add an allocation per request"
)]
pub(crate) enum VmWork {
    Http {
        ctx: RequestContext,
        /// Precomputed route metadata (middleware names, handler name, …).
        meta: Arc<RouteMeta>,
        response_tx: tokio::sync::oneshot::Sender<Option<PendingResponse>>,
    },
    WsEvent {
        handler_name: String,
        ctx: WsEventContext,
        done_tx: Option<tokio::sync::oneshot::Sender<WsDispatchOutcome>>,
    },
    /// Scheduled interval job tick: run the named handler on the VM
    /// thread and record the outcome in the job registry.
    Job {
        handler_name: String,
        job_id: u64,
        done_tx: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// Deterministic teardown signal: the VM thread exits its
    /// loop so `run_server` can join it before returning to the Ring main thread.
    Shutdown,
}

// VmWork is Send by inference: every field (RequestContext, RouteMeta,
// oneshot senders, strings) is already Send, so no manual impl is needed.
// This compile-time check keeps that true if a field changes.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<VmWork>();
    assert_send::<WsDispatchOutcome>();
};

/// Outcome of one WebSocket event dispatch on the VM thread, sent
/// back through the event's completion channel.
///
/// The handshake side accepts the upgrade only on `Completed`.
/// Before middleware can skip the connect handler (abort, a
/// response, or an error) and the handler itself can fail (VM
/// error, self-abort, panic), and a bare completion signal cannot
/// tell those apart from a handler that ran cleanly, so the
/// dispatch reports which one happened instead. A dispatch that
/// answered with a response reports the response, so the handshake
/// can refuse with the middleware or handler's own status instead
/// of a fixed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WsDispatchOutcome {
    /// The connect handler ran with no VM error. A handler that
    /// aborts its own event still completes: the abort only
    /// skips after-middleware for that event, and the connection
    /// upgrades as before.
    Completed,
    /// The connect handler never ran: before middleware aborted
    /// the event without answering it. A before-middleware VM
    /// error is not skipped, it is failed: only a clean abort
    /// refuses with 403, a middleware error refuses with 503.
    Skipped,
    /// The handler ran but a callback raised a VM error, or the
    /// VM panicked, or a before-middleware callback raised before
    /// the handler ran.
    Failed,
    /// The dispatch produced a response instead of upgrading: a
    /// before-middleware or handler rejection such as forbidden.
    /// The handshake refuses with this status, body, and headers.
    /// The body keeps its original shape: a file body is carried
    /// as a path, not read into bytes, so the handshake can serve
    /// the file the same way the HTTP response builder does.
    Answered {
        status: u16,
        body: ResponseBody,
        headers: HashMap<String, String>,
    },
}

/// A response produced during a WebSocket event dispatch, kept so
/// the handshake can answer with it instead of upgrading.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnsweredResponse {
    status: u16,
    body: ResponseBody,
    headers: HashMap<String, String>,
}

/// End state of one WebSocket event dispatch, as seen by the
/// connect outcome decision: whether the handler ran at all,
/// whether any callback in the dispatch raised a VM error, and
/// any response the dispatch produced instead of upgrading.
struct WsDispatchState {
    handler_ran: bool,
    errored: bool,
    answered: Option<AnsweredResponse>,
}

/// Take the response a WebSocket event dispatch staged, if it is a
/// real answer rather than header or cookie metadata staged alone.
/// A response built only from header or cookie touches carries
/// `only_headers` and must not refuse the upgrade: handlers that
/// merely set a header or cookie still connect. The staged body
/// keeps its shape and the staged headers travel with it: a file
/// body used to be replaced here with empty bytes, so a connect
/// handler that answered with a file looked like a successful
/// empty rejection instead of the file it sent.
fn take_answered_response(current: &mut Option<PendingResponse>) -> Option<AnsweredResponse> {
    let response = current.take()?;
    if response.only_headers {
        return None;
    }
    Some(AnsweredResponse {
        status: response.status,
        body: response.body,
        headers: response.headers,
    })
}

/// Map the end state of one WebSocket event dispatch to its
/// outcome. Kept apart from the dispatch closure so the mapping
/// is unit-testable without a VM. The abort flag does not enter
/// the decision: a handler self-abort only skips after-middleware
/// for the event, so the connect still upgrades. A VM error
/// discards any staged response, so a
/// failing dispatch never answers with a partial response the
/// failing callback staged.
fn ws_connect_outcome(state: WsDispatchState) -> WsDispatchOutcome {
    if state.errored {
        WsDispatchOutcome::Failed
    } else if let Some(answered) = state.answered {
        WsDispatchOutcome::Answered {
            status: answered.status,
            body: answered.body,
            headers: answered.headers,
        }
    } else if !state.handler_ran {
        WsDispatchOutcome::Skipped
    } else {
        WsDispatchOutcome::Completed
    }
}

/// Upper bound for Actix's request-read timeout. The handler timeout is
/// separately configurable, but letting the read timeout grow to a year
/// allows slowloris connections to pin workers indefinitely.
const MAX_CLIENT_REQUEST_TIMEOUT_MS: u64 = 60_000;

/// Capacity of the VM work channel, and the most items one VM loop
/// iteration may receive before dispatching. Each receive frees a
/// channel slot that actix workers can refill at once, so an
/// unbounded drain under load would grow the batch without ever
/// dispatching it. Capping receives at the channel capacity bounds
/// one batch to what the channel can hold.
const VM_DRAIN_CAP: usize = 256;

/// Most WebSocket and job items held in `ws_backlog` between VM loop
/// iterations. One iteration dispatches only a few backlog items,
/// so without this bound sustained WebSocket input would move
/// items out of the bounded deferred channel into an unbounded
/// queue and bypass its backpressure. At the bound the deferred
/// drain stops and items stay in the deferred channel, where
/// senders see that channel fill instead. HTTP work travels on its
/// own channel, so a full backlog can never delay collecting it.
const WS_BACKLOG_CAP: usize = 256;

/// Longest the idle VM thread blocks waiting for work before it
/// re-checks the channels anyway. Senders wake it immediately on
/// enqueue (see `notify_vm_work`), so this timeout is only a safety
/// net: it bounds the delay if a sender ever misses its wakeup, and
/// it bounds how long a closed channel goes unnoticed when the last
/// sender drops without sending. At 100ms the idle thread wakes at
/// most 10 times per second with no work, instead of polling every
/// millisecond.
const VM_IDLE_WAIT: Duration = Duration::from_millis(100);

/// Total time the VM thread may spend delivering already-queued
/// deferred work after a shutdown signal. Matches the WebSocket
/// event deadline: connect and disconnect waiters give up after
/// that long, so delivering later would run callbacks nobody is
/// waiting for (and the dispatch path skips events whose waiter
/// already left). The deadline is checked between dispatches, so
/// one handler that never returns still blocks shutdown, exactly
/// like a handler already running when shutdown starts.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Most deferred items the shutdown drain dispatches. One full
/// backlog plus one full deferred channel is everything that can
/// be queued at the moment shutdown starts; anything beyond that
/// arrived during the drain itself and is left behind so a busy
/// queue cannot stretch shutdown past the drain deadline by count
/// alone.
const SHUTDOWN_DRAIN_CAP: usize = WS_BACKLOG_CAP + VM_DRAIN_CAP;

/// Short grace the shutdown drain waits for deferred work that is
/// still being enqueued as shutdown starts (a WebSocket reader
/// task queueing its disconnect event while sockets close). Once
/// the backlog and the deferred channel both read empty, the drain
/// waits this long for a late enqueue before giving up, so an idle
/// shutdown pays at most this much extra time.
const SHUTDOWN_DRAIN_GRACE: Duration = Duration::from_millis(50);

/// Wakeup shared by every sender of VM work and the VM thread.
///
/// The VM thread is a plain OS thread, not an async task, so it
/// cannot await a tokio `Notify`. This condvar pair is the blocking
/// equivalent: senders set the flag and notify after a successful
/// enqueue, and the VM thread blocks on it instead of polling both
/// channels every millisecond. The flag is checked under the lock,
/// so a notify that lands between the channel check and the wait
/// is never lost.
///
/// Process-global, like `SERVER_STARTED` and the VM thread slot:
/// the architecture has exactly one VM thread per process, and a
/// later listen reuses the same wakeup after the previous VM thread
/// was joined.
struct VmWakeup {
    pending: Mutex<bool>,
    condvar: parking_lot::Condvar,
}

impl VmWakeup {
    const fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            condvar: parking_lot::Condvar::new(),
        }
    }

    /// Mark work as pending and wake the VM thread. Cheap enough to
    /// call after every successful enqueue.
    fn notify(&self) {
        *self.pending.lock() = true;
        self.condvar.notify_all();
    }

    /// Clear the pending flag without waiting. The shutdown drain
    /// calls this first: work already notified is already in the
    /// channel or the backlog, so nothing is lost, and a notify
    /// after the clear sets the flag again.
    fn clear(&self) {
        *self.pending.lock() = false;
    }

    /// Block until work is marked pending or `timeout` passes, then
    /// clear the flag. Returns at once when the flag is already set.
    fn wait(&self, timeout: Duration) {
        let mut pending = self.pending.lock();
        if !*pending {
            self.condvar.wait_for(&mut pending, timeout);
        }
        *pending = false;
    }
}

static VM_WAKEUP: VmWakeup = VmWakeup::new();

/// Wake the VM thread after enqueueing work for it. Every producer
/// of `VmWork` calls this after a successful send so the idle VM
/// thread reacts at once instead of on its next timed re-check.
pub(crate) fn notify_vm_work() {
    VM_WAKEUP.notify();
}

/// Collect one batch of VM work from the two bounded channels: HTTP
/// items form the batch, WebSocket and job items wait in
/// `ws_backlog` for their per-iteration budget. The HTTP channel is
/// drained every iteration regardless of backlog state, so deferred
/// work can never queue ahead of HTTP requests. When both channels
/// are empty and the backlog is empty, this blocks on `wakeup`
/// (senders notify after every enqueue, since a blocking receive
/// can only wait on one channel) until work arrives, a shutdown
/// signal lands, or both channels close. The wait carries a timeout
/// fallback so a missed wakeup or a sender dropping without
/// notifying is noticed within `VM_IDLE_WAIT`. Returns `None` when
/// both channels are closed and nothing was collected. The boolean
/// reports a shutdown signal: draining stops there, the caller
/// still dispatches what was collected, and then exits its loop.
fn collect_vm_work(
    http_rx: &mut tokio::sync::mpsc::Receiver<VmWork>,
    deferred_rx: &mut tokio::sync::mpsc::Receiver<VmWork>,
    ws_backlog: &mut VecDeque<VmWork>,
    wakeup: &VmWakeup,
) -> Option<(Vec<VmWork>, bool)> {
    collect_vm_work_with_idle_wait(
        http_rx,
        deferred_rx,
        ws_backlog,
        wakeup,
        VM_IDLE_WAIT,
        &mut || {},
    )
}

/// Same as `collect_vm_work` with an explicit idle wait. The wait
/// is only a fallback for a missed wakeup, so tests pass a wait far
/// longer than their assertion deadline: a notify failure must make
/// the test time out instead of passing on the fallback poll.
/// `on_idle_wait` runs each time the collector enters the idle
/// wait, after both queues were observed empty, so a test can wait
/// for that signal before enqueueing instead of guessing with a
/// sleep: work queued before the collector starts would be found
/// by the first channel read and would pass without the wakeup
/// ever being exercised.
fn collect_vm_work_with_idle_wait(
    http_rx: &mut tokio::sync::mpsc::Receiver<VmWork>,
    deferred_rx: &mut tokio::sync::mpsc::Receiver<VmWork>,
    ws_backlog: &mut VecDeque<VmWork>,
    wakeup: &VmWakeup,
    idle_wait: Duration,
    on_idle_wait: &mut impl FnMut(),
) -> Option<(Vec<VmWork>, bool)> {
    use tokio::sync::mpsc::error::TryRecvError;

    let mut http_batch: Vec<VmWork> = Vec::new();
    let mut shutdown = false;
    let mut http_closed = false;
    let mut deferred_closed = false;

    loop {
        // HTTP first, every iteration, up to the batch cap. A
        // shutdown signal stops all further draining.
        while http_batch.len() < VM_DRAIN_CAP && !shutdown {
            match http_rx.try_recv() {
                Ok(VmWork::Shutdown) => shutdown = true,
                Ok(http @ VmWork::Http { .. }) => http_batch.push(http),
                // Deferred kinds never travel on this channel in
                // practice; route them to the backlog if one does.
                Ok(other) => {
                    if ws_backlog.len() < WS_BACKLOG_CAP {
                        ws_backlog.push_back(other);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    http_closed = true;
                    break;
                }
            }
        }

        // Deferred work fills the backlog only up to its bound;
        // the rest stays in the deferred channel as backpressure.
        while ws_backlog.len() < WS_BACKLOG_CAP && !shutdown {
            match deferred_rx.try_recv() {
                Ok(VmWork::Shutdown) => shutdown = true,
                Ok(http @ VmWork::Http { .. }) => {
                    if http_batch.len() < VM_DRAIN_CAP {
                        http_batch.push(http);
                    }
                }
                Ok(other) => ws_backlog.push_back(other),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    deferred_closed = true;
                    break;
                }
            }
        }

        if shutdown || !http_batch.is_empty() || !ws_backlog.is_empty() {
            return Some((http_batch, shutdown));
        }
        if http_closed && deferred_closed {
            return None;
        }
        // Nothing to do yet: block until a sender notifies or the
        // fallback timeout passes, then check both channels again.
        // A blocking receive can only wait on a single channel, and
        // work may arrive on either one.
        on_idle_wait();
        wakeup.wait(idle_wait);
    }
}

/// Deliver deferred work that was already accepted when shutdown
/// started, instead of abandoning everything past the normal
/// per-iteration budget. Dispatches from `ws_backlog` first, then
/// keeps pulling the deferred channel, until the queue is empty,
/// `cap` items were dispatched, or `deadline` passes, whichever
/// comes first. The deadline and cap are checked between
/// dispatches: a handler that never returns blocks the drain the
/// same way it blocks normal dispatch, so shutdown stays bounded
/// by one in-flight handler, never by the queue length. When the
/// queue reads empty, the drain waits out one grace window for
/// work still being enqueued as shutdown starts (a WebSocket
/// reader task queueing its disconnect event while sockets close);
/// the window is measured from the first empty read, so a wakeup
/// that carries no deferred work does not cut it short, and the
/// queue is checked again after every wakeup. The bounds travel
/// as one `DrainLimits` value so the drain keeps seven or fewer
/// parameters: `grace` is the one window, capped by `deadline`;
/// production passes the short shutdown grace, while tests pass a
/// long window so the enqueue step after the grace signal cannot
/// race the window end under load. A closed channel ends the
/// drain at once because nothing more can arrive.
/// `on_grace_wait` runs each time the drain enters the grace wait.
#[derive(Debug, Clone, Copy)]
struct DrainLimits {
    deadline: std::time::Instant,
    grace: Duration,
    cap: usize,
}

fn drain_deferred_on_shutdown(
    deferred_rx: &mut tokio::sync::mpsc::Receiver<VmWork>,
    ws_backlog: &mut VecDeque<VmWork>,
    wakeup: &VmWakeup,
    limits: DrainLimits,
    dispatch: &mut impl FnMut(VmWork),
    on_grace_wait: &mut impl FnMut(),
) -> usize {
    use tokio::sync::mpsc::error::TryRecvError;

    // Drop a flag left set by the last collect: it returns early
    // with work present without waiting, so the flag can still be
    // set here and the grace wait below would return at once,
    // dropping a late enqueue. Work already notified is already
    // queued, and a later notify sets the flag again.
    wakeup.clear();
    let mut dispatched = 0;
    // End of the one grace window, fixed at the first empty read.
    // A wakeup that carries no deferred work must not end the
    // window: the wait below runs again for the time that is left.
    let mut grace_end: Option<std::time::Instant> = None;
    loop {
        // Refill the backlog from the deferred channel. A second
        // shutdown signal carries no work; skip it.
        let mut disconnected = false;
        while ws_backlog.len() < WS_BACKLOG_CAP {
            match deferred_rx.try_recv() {
                Ok(VmWork::Shutdown) => {}
                Ok(work) => ws_backlog.push_back(work),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }

        if dispatched >= limits.cap || std::time::Instant::now() >= limits.deadline {
            break;
        }
        if let Some(work) = ws_backlog.pop_front() {
            dispatch(work);
            dispatched += 1;
            continue;
        }

        // Queue is empty. A closed channel can deliver nothing
        // more, so the drain ends at once. An open one waits out
        // the rest of the grace window for enqueues that race the
        // shutdown, checking the queue again after every wakeup.
        if disconnected {
            break;
        }
        let now = std::time::Instant::now();
        if now >= limits.deadline {
            break;
        }
        let end = *grace_end.get_or_insert_with(|| now + limits.grace.min(limits.deadline - now));
        if now >= end {
            break;
        }
        on_grace_wait();
        wakeup.wait(end - now);
    }
    dispatched
}

fn client_request_timeout_ms(request_timeout_ms: u64) -> u64 {
    request_timeout_ms.min(MAX_CLIENT_REQUEST_TIMEOUT_MS)
}

// ========================================
// Core Server Ring Functions
// ========================================

/// bolt_new() → HttpServer
bolt_func!(bolt_new, |p| {
    ring_check_paracount!(p, 0);

    let server = Box::new(HttpServer::new(p));
    let ptr = Box::into_raw(server);

    ring_ret_cpointer!(p, ptr, HTTP_SERVER_TYPE);
});

/// True only when the server is fully idle: not listening and not
/// mid-teardown. Freeing in any other state would drop state the
/// listener or the VM thread join still touches.
fn lifecycle_allows_free(state: ServerLifecycle) -> bool {
    matches!(state, ServerLifecycle::Idle)
}

/// Lifecycle after a stop request. Only a running server moves to
/// `Stopping`: that state means teardown is in flight and only
/// `run_server` clears it back to `Idle` after the VM thread join.
/// Moving an idle server to `Stopping` would strand it there
/// forever (no teardown is coming to clear it), and both
/// `bolt_listen` and `bolt_free` require `Idle`, so a stop call
/// before the first listen or after listen returned must leave
/// the state untouched. A stop during `Stopping` is a no-op.
fn lifecycle_after_stop_request(state: ServerLifecycle) -> ServerLifecycle {
    match state {
        ServerLifecycle::Running => ServerLifecycle::Stopping,
        other => other,
    }
}

/// Ask a server to stop: clear the running flag, move the
/// lifecycle toward teardown when a listen is active, and signal
/// the listener. Safe to call when idle: nothing is listening, so
/// the signal has no receivers and the lifecycle stays `Idle`,
/// leaving the server free to listen or be freed afterwards.
fn request_stop(server: &HttpServer) {
    *server.running.lock() = false;
    // Shutdown is only requested here; teardown completes in
    // run_server after the VM thread join, which clears this.
    let mut lifecycle = server.lifecycle.lock();
    *lifecycle = lifecycle_after_stop_request(*lifecycle);
    drop(lifecycle);
    let _ = server.server_shutdown_tx.send(());
}

/// Tell every live WebSocket reader to stop, then wait until the
/// readers have finished producing their disconnect events (each
/// reader removes its client record and its abort signal record
/// only after that step) or `deadline` passes. The abort signal
/// ends a reader even when no message arrives, and it never skips
/// the disconnect step, so signalling first makes the wait end
/// promptly instead of hanging on socket-close timing. With no
/// clients the wait returns at once. Runs before the shutdown
/// signal reaches the VM thread, so the VM is still dispatching
/// while readers enqueue.
///
/// Both maps are watched, not just the client map: a client closed
/// through the close API loses its client record before its reader
/// produces the disconnect event, so the client map alone can go
/// empty while that reader is still producing. The abort signal
/// record stays until reader cleanup finishes, so it covers that
/// path too. A record in either map with no reader behind it can
/// only delay the wait until the deadline, never past it.
///
/// The abort records are collected and signalled again on every
/// pass, not once up front: a handshake accepted before shutdown
/// can still reach its insert after the wait starts, because the
/// actix server is only dropped when the shutdown select wins and
/// no step joins the workers before this wait runs, so a snapshot
/// taken at entry can miss a client admitted during the wait. That
/// client would otherwise sit unsignalled until the deadline while
/// the loop condition already sees its record. Each client is
/// signalled exactly once: the broadcast channel holds one message,
/// so signalling the same client every pass would evict the
/// unread signal and leave its reader with a lagged error instead
/// of the stop message. A signal that finds no subscriber yet is
/// retried on the next pass.
async fn wait_for_ws_disconnects(
    abort_signals: &Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>>,
    clients: &Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>>,
    deadline: std::time::Instant,
) {
    let mut signalled: HashSet<String> = HashSet::new();
    loop {
        let client_ids: Vec<String> = abort_signals
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for client_id in &client_ids {
            if !signalled.contains(client_id) && signal_ws_abort(abort_signals, client_id) {
                signalled.insert(client_id.clone());
            }
        }
        if clients.is_empty() && abort_signals.is_empty() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Releases the boxed `HttpServer`. Only valid after `bolt_listen`
/// has returned; the handle is unusable afterwards. Call exactly once.
fn bolt_free_impl(ptr: *mut HttpServer) {
    if !ptr.is_null() {
        // SAFETY: ptr came from Box::into_raw in bolt_new; this is the single
        // matching reclamation (documented call-once contract).
        unsafe {
            drop(Box::from_raw(ptr));
        }
    }
}

/// bolt_free(server) → number (1) — release the server object after stop.
bolt_func!(bolt_free, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_ret_number!(p, 1.0);
        return;
    }

    // Refuse to free a server that is running or still tearing
    // down: that would be use-after-free. The lifecycle state, not
    // the running flag, decides: the flag clears when shutdown is
    // requested, but teardown and the VM thread join finish later.
    // SAFETY: ptr is a live HttpServer cpointer (null-checked above); this
    // read runs on the Ring VM thread like every ring_func body.
    let lifecycle = unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        *server.lifecycle.lock()
    };
    if !lifecycle_allows_free(lifecycle) {
        if matches!(lifecycle, ServerLifecycle::Stopping) {
            ring_error!(
                p,
                "bolt_free: server is still stopping; wait for listen to return"
            );
        } else {
            ring_error!(p, "bolt_free: server is still running; stop it first");
        }
        return;
    }

    bolt_free_impl(ptr.cast::<HttpServer>());
    ring_ret_number!(p, 1.0);
});

/// bolt_listen(server, port) → starts server (blocks!)
bolt_func!(bolt_listen, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let port_f = ring_get_number!(p, 2);
    // Reject out-of-range/non-integral ports instead of wrapping
    // (70000 used to wrap to 4464).
    if !valid_port(port_f) {
        ring_error!(p, "port must be an integer between 1 and 65535");
        return;
    }
    let port = port_f as u16;

    // A listen started from a callback on the VM thread would try to
    // join the very thread it runs on. Reject any listen while a VM
    // thread owns the VM, even on a different idle server object,
    // before the per-server check below.
    if listen_in_progress() {
        ring_error!(p, "bolt_listen: a server is already running");
        return;
    }

    // A second bolt_listen while one is active would spawn another VM
    // thread sharing the same VM. Reject it explicitly.
    // Read through a shared ref so no &mut alias is live across ring_error!
    // (Ring may re-enter user bytecode synchronously).
    // SAFETY: `ptr` is a validated, non-null HttpServer cpointer and the read
    // happens on the single Ring VM thread with no live mutable alias.
    let already_running = unsafe { *(*ptr.cast::<HttpServer>()).running.lock() };
    // SAFETY: same validated cpointer and thread as above.
    let lifecycle = unsafe { *(*ptr.cast::<HttpServer>()).lifecycle.lock() };
    if already_running || !matches!(lifecycle, ServerLifecycle::Idle) {
        ring_error!(p, "bolt_listen: server is already running");
        return;
    }

    // Define the default ringvm_errorhandler BEFORE
    // taking the &mut alias below. ring_vm_runcode_str executes Ring
    // code, which must never run while a mutable alias to the server is
    // live (it could re-enter Bolt with the same pointer).
    // SAFETY: shared read on the VM thread with no live &mut alias.
    let has_error_handler = unsafe { (*ptr.cast::<HttpServer>()).error_handler.is_some() };
    if !has_error_handler {
        ring_vm_runcode_str(
            p.cast::<ring_lang_rs::ffi::VM>(),
            "func ringvm_errorhandler\nringvm_passerror()\n",
        );
    }

    // Snapshot every value the server task needs while the mutable
    // borrow is live, then drop the borrow before the runtime starts.
    // Ring callbacks on the VM thread read the server through the raw
    // pointer, so no mutable alias may span the server run.
    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    let (
        host,
        routes,
        ws_routes,
        sse_routes,
        static_routes,
        before_handlers,
        after_handlers,
        cors,
        compression,
        tls,
        ws_broadcast_tx,
        ws_clients,
        ws_abort_signals,
        ws_rooms,
        ws_client_rooms,
        ws_event,
        error_handler,
        sse_broadcast_channels,
        server_shutdown_rx,
        vm,
        current_request,
        current_response,
        running,
        lifecycle,
        openapi_spec,
        body_size_limit,
        ws_connection_count,
        ws_per_ip_count,
        ws_client_ips,
        ws_max_connections,
        ws_max_per_ip,
        ws_message_rate_limit,
        ws_event_aborted,
        ws_dropped_count,
        sse_subscriber_counts,
        sse_max_subscribers,
        job_registry,
        job_registry_for_cancel,
        ip_whitelist,
        ip_blacklist,
        request_timeout_ms,
        proxy_whitelist,
        session_secret,
        csrf_secret,
        csrf_auto_verify,
        max_multipart_fields,
        max_multipart_field_size,
        request_id_uuid,
        force_secure_cookies,
    ) = unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.port = port;
        *server.running.lock() = true;
        *server.lifecycle.lock() = ServerLifecycle::Running;

        let host = server.host.clone();
        let routes = server.routes.clone();
        let ws_routes = server.ws_routes.clone();
        let sse_routes = server.sse_routes.clone();
        let static_routes = server.static_routes.clone();
        let mut before_handlers = server.before_handlers.clone();
        // `@use("name")` registers global middleware; run it after the
        // anonymous @before handlers, before route-specific middleware.
        before_handlers.extend(server.middlewares.iter().cloned());
        let after_handlers = server.after_handlers.clone();
        let cors = server.cors.clone();
        let compression = server.compression;
        let tls = server.tls.clone();
        let ws_broadcast_tx = server.ws_broadcast_tx.clone();
        let ws_clients = Arc::clone(&server.ws_clients);
        let ws_abort_signals = Arc::clone(&server.ws_abort_signals);
        let ws_rooms = Arc::clone(&server.ws_rooms);
        let ws_client_rooms = Arc::clone(&server.ws_client_rooms);
        let ws_event = Arc::clone(&server.ws_event);
        let error_handler = server.error_handler.clone();
        // (The default ringvm_errorhandler is defined before this &mut
        // scope, see above.)
        let sse_broadcast_channels = Arc::clone(&server.sse_broadcast_channels);
        let server_shutdown_rx = server.server_shutdown_tx.subscribe();
        let vm = Arc::clone(&server.vm);
        let current_request = Arc::clone(&server.current_request);
        let current_response = Arc::clone(&server.current_response);
        let running = Arc::clone(&server.running);
        let lifecycle = Arc::clone(&server.lifecycle);
        let openapi_spec = if server.openapi_enabled {
            Some(super::openapi::generate_openapi_spec(
                &routes,
                &server.openapi_title,
                &server.openapi_version,
                &server.openapi_description,
            ))
        } else {
            server.openapi_spec.clone()
        };
        let body_size_limit = Arc::clone(&server.body_size_limit);

        let ws_connection_count = Arc::clone(&server.ws_connection_count);
        let ws_per_ip_count = Arc::clone(&server.ws_per_ip_count);
        let ws_client_ips = Arc::clone(&server.ws_client_ips);
        let ws_max_connections = server.ws_max_connections;
        let ws_max_per_ip = server.ws_max_per_ip;
        let ws_message_rate_limit = server.ws_message_rate_limit;
        let ws_event_aborted = Arc::clone(&server.ws_event_aborted);
        let ws_dropped_count = Arc::clone(&server.ws_dropped_count);
        let sse_subscriber_counts = Arc::new(DashMap::<String, usize>::new());
        let sse_max_subscribers = server.sse_max_subscribers;
        let job_registry = Arc::clone(&server.job_registry);

        let ip_whitelist = server.config.ip_whitelist.clone();
        let ip_blacklist = server.config.ip_blacklist.clone();
        let request_timeout_ms = server.config.request_timeout_ms;
        let proxy_whitelist = server.config.proxy_whitelist.clone();
        let session_secret = server.session_secret.clone();
        let csrf_secret = server.csrf_secret.clone();
        let csrf_auto_verify = server.config.csrf_auto_verify;
        let max_multipart_fields = server.max_multipart_fields;
        let max_multipart_field_size = server.max_multipart_field_size;
        let request_id_uuid = server.config.request_id_uuid;
        let force_secure_cookies = server.config.force_secure_cookies;
        let job_registry_for_cancel = Arc::clone(&server.job_registry);

        let old_cache = Arc::clone(&server.cache);
        server.cache = Arc::new(
            Cache::builder()
                .max_capacity(server.config.cache_max_capacity)
                .expire_after(BoltCacheExpiry(server.config.cache_ttl_secs))
                .build(),
        );
        for (k, v) in old_cache.iter() {
            // moka iter() yields owned values; no clone needed.
            server.cache.insert((*k).clone(), v);
        }

        let old_sessions = Arc::clone(&server.sessions);
        server.sessions = Arc::new(
            Cache::builder()
                .max_capacity(server.config.session_max_capacity)
                .time_to_live(Duration::from_secs(server.config.session_ttl_secs))
                .build(),
        );
        for (k, v) in old_sessions.iter() {
            server.sessions.insert((*k).clone(), Arc::clone(&v));
        }

        (
            host,
            routes,
            ws_routes,
            sse_routes,
            static_routes,
            before_handlers,
            after_handlers,
            cors,
            compression,
            tls,
            ws_broadcast_tx,
            ws_clients,
            ws_abort_signals,
            ws_rooms,
            ws_client_rooms,
            ws_event,
            error_handler,
            sse_broadcast_channels,
            server_shutdown_rx,
            vm,
            current_request,
            current_response,
            running,
            lifecycle,
            openapi_spec,
            body_size_limit,
            ws_connection_count,
            ws_per_ip_count,
            ws_client_ips,
            ws_max_connections,
            ws_max_per_ip,
            ws_message_rate_limit,
            ws_event_aborted,
            ws_dropped_count,
            sse_subscriber_counts,
            sse_max_subscribers,
            job_registry,
            job_registry_for_cancel,
            ip_whitelist,
            ip_blacklist,
            request_timeout_ms,
            proxy_whitelist,
            session_secret,
            csrf_secret,
            csrf_auto_verify,
            max_multipart_fields,
            max_multipart_field_size,
            request_id_uuid,
            force_secure_cookies,
        )
    };

    // Close the env gate before the runtime spawns threads, so a
    // late set_var cannot race worker-thread env reads.
    crate::modules::env::close_env_gate();
    let system = actix_web::rt::System::new();
    super::SERVER_STARTED.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = system.block_on(async {
        run_server(
            host,
            port,
            routes,
            ws_routes,
            sse_routes,
            static_routes,
            before_handlers,
            after_handlers,
            cors,
            compression,
            tls,
            ws_broadcast_tx,
            ws_clients,
            ws_abort_signals,
            ws_rooms,
            ws_client_rooms,
            ws_event,
            error_handler,
            sse_broadcast_channels,
            server_shutdown_rx,
            vm,
            current_request,
            current_response,
            running,
            lifecycle,
            openapi_spec,
            body_size_limit,
            ip_whitelist,
            ip_blacklist,
            proxy_whitelist,
            request_timeout_ms,
            session_secret,
            csrf_secret,
            csrf_auto_verify,
            max_multipart_fields,
            max_multipart_field_size,
            ws_connection_count,
            ws_per_ip_count,
            ws_client_ips,
            ws_max_connections,
            ws_max_per_ip,
            ws_message_rate_limit,
            ws_event_aborted,
            ws_dropped_count,
            sse_subscriber_counts,
            sse_max_subscribers,
            request_id_uuid,
            force_secure_cookies,
            job_registry,
        )
        .await
    });
    // Stop every job timer once the server is down, whichever way
    // run_server returned, so no timer outlives the VM thread. A
    // failed listen keeps the job definitions so a retry on another
    // port still has its schedule; only a clean shutdown clears
    // the registry.
    let start_failed = result.is_err();
    if start_failed {
        job_registry_for_cancel.cancel_timers();
    } else {
        job_registry_for_cancel.cancel_all();
    }
    // Stopped (or failed to start): allow reconfiguration before the
    // next listen.
    super::SERVER_STARTED.store(false, std::sync::atomic::Ordering::SeqCst);

    if start_failed {
        // SAFETY: the &mut server alias is dropped before
        // ring_error! — Ring may re-enter user bytecode synchronously.
        ring_error!(p, "Failed to start server");
        return;
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// Core Server (async)
// ========================================

/// Handle of the currently running VM thread, if any.
static VM_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Take the previous VM thread handle out of `slot` (returns `Some` once, then `None`).
fn take_previous_vm_thread(
    slot: &mut Option<std::thread::JoinHandle<()>>,
) -> Option<std::thread::JoinHandle<()>> {
    slot.take()
}

/// Call a Ring function by name without allocating a `CString` per call.
///
/// `ring_vm_callfunction` lowercases the name in place, so it needs a mutable,
/// NUL-terminated buffer. Handler and middleware names are short, so a stack
/// buffer avoids the heap allocation (plus the `CString` round-trip) that the
/// `ring_vm_callfunction_str` wrapper performs on every request (once per
/// middleware plus the handler itself).
fn call_vm_function(vm_ptr: *mut c_void, name: &str) {
    const STACK_NAME_MAX: usize = 128;

    let bytes = name.as_bytes();
    if bytes.contains(&0) {
        return;
    }
    // A handled error leaves the flag set, so clear it here or the
    // next callback in the same dispatch would have its errors
    // suppressed. The VM sets the flag again before it runs the
    // error handler, so clearing before a nested call does not hide
    // an outer error.
    // SAFETY: `vm_ptr` is the live VM on the VM thread.
    unsafe { super::bolt_vm_clear_error_flag(vm_ptr) };
    if bytes.len() < STACK_NAME_MAX {
        let mut buffer = [0u8; STACK_NAME_MAX];
        buffer[..bytes.len()].copy_from_slice(bytes);
        // SAFETY: `buffer` is NUL-terminated (the rest is zero-initialized),
        // mutable, and outlives the call. Ring only reads/lowercases it.
        unsafe {
            ring_lang_rs::ffi::ring_vm_callfunction(
                vm_ptr.cast::<ring_lang_rs::ffi::VM>(),
                buffer.as_mut_ptr().cast(),
            );
        }
    } else {
        let mut buffer = Vec::with_capacity(bytes.len() + 1);
        buffer.extend_from_slice(bytes);
        buffer.push(0);
        // SAFETY: as above; `buffer` is NUL-terminated and outlives the call.
        unsafe {
            ring_lang_rs::ffi::ring_vm_callfunction(
                vm_ptr.cast::<ring_lang_rs::ffi::VM>(),
                buffer.as_mut_ptr().cast(),
            );
        }
    }
}

/// True when the callback that just ran left the VM in an error
/// state. `call_vm_function` clears the flag before each callback,
/// so checking right after a call attributes the error to that
/// callback alone. Dispatch uses this to stop instead of running
/// later middleware or the handler after a failure: the VM already
/// ran the error handler for the failing callback, and continuing
/// would let a broken guard pass traffic through.
fn vm_error_active(vm_ptr: *mut c_void) -> bool {
    // SAFETY: `vm_ptr` is the live VM on the VM thread.
    unsafe { super::bolt_vm_error_active(vm_ptr) != 0 }
}

/// Only invoke the error handler when the handler produced no response at
/// all: headers-only responses are legitimate and must not be replaced.
#[expect(
    clippy::ref_option,
    reason = "the response is borrowed to avoid cloning the pending body"
)]
fn should_run_error_handler(resp: &Option<PendingResponse>) -> bool {
    resp.is_none()
}

/// Drop a partial response when dispatch raised a VM error.
///
/// A body set before the error belongs to a request that failed
/// as a whole, so it is discarded rather than sent. A body set
/// while the error flag was active stands: Ring runs the error
/// handler during the failing callback and then resumes the
/// handler after the error line, so a status and body set by the
/// error handler or by resumed handler code is a deliberate
/// recovery response, not a partial one. Locked rejection
/// responses also stand, as do all responses from a dispatch
/// that finished without error, header-only ones included.
/// A recovery body stands with its status and body intact, but
/// only with recovery-written metadata: headers and ordinary
/// cookies staged before the error are stripped from it, the
/// same as from the fallback below, so a pre-error header cannot
/// ride on a recovery answer. Committed session cookies are
/// kept on the recovery body as well.
///
/// Headers and cookies are tracked apart from the body, and
/// recovery-written metadata apart from the rest: each header
/// and cookie records whether it was written while the error
/// flag was active. When only headers or cookies were set during
/// recovery, the stale body is still discarded, but the recovery
/// headers and cookies are kept on a plain-text 500 so the error
/// handler output is not lost, while headers and ordinary cookies
/// staged before the error are dropped with the body. Session
/// cookies are kept even when queued before the error: the
/// server-side change behind them is already committed, and
/// dropping the cookie would leave the client holding an id the
/// server no longer accepts. Without any recovery metadata or
/// session cookie to keep, the response is dropped entirely and
/// the caller produces the 500.
/// Order the cookies that survive a VM error by application write
/// order, so for each session cookie name the last write is sent
/// last. `all` holds every cookie in write order; `recovery` is
/// the recovery-written subset, which may hold a cookie that never
/// reached `all`. Anything in neither group is dropped.
fn ordered_surviving_cookies(all: &[String], recovery: &[String]) -> Vec<String> {
    let mut ordered: Vec<String> = Vec::new();
    for cookie in all
        .iter()
        .filter(|cookie| is_session_cookie(cookie) || recovery.contains(*cookie))
    {
        if !ordered.contains(cookie) {
            ordered.push(cookie.clone());
        }
    }
    for cookie in recovery {
        if !ordered.contains(cookie) {
            ordered.push(cookie.clone());
        }
    }
    ordered
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the single bool is the dispatch error outcome being applied"
)]
fn discard_response_on_vm_error(
    vm_error: bool,
    response: Option<PendingResponse>,
) -> Option<PendingResponse> {
    let r = response?;
    if !vm_error || r.locked {
        return Some(r);
    }
    if r.body_after_error {
        // The recovery body stands, but only with metadata
        // written while the error flag was active, plus committed
        // session cookies: headers and ordinary cookies staged by
        // the failed response must not leak onto the recovery
        // answer. Surviving cookies follow application write
        // order, so a session id written during recovery is sent
        // after the stale id it replaced. A recovery body with no
        // cache policy of its own must not be cached.
        let mut headers = r.recovery_headers.clone();
        if !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("cache-control"))
        {
            headers.insert("Cache-Control".to_string(), "no-store".to_string());
        }
        let cookies = ordered_surviving_cookies(&r.cookies, &r.recovery_cookies);
        return Some(PendingResponse {
            status: r.status,
            headers,
            cookies,
            body: r.body,
            only_headers: r.only_headers,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        });
    }
    let session_cookies: Vec<String> = r
        .cookies
        .iter()
        .filter(|cookie| is_session_cookie(cookie))
        .cloned()
        .collect();
    if !r.meta_after_error && session_cookies.is_empty() {
        return None;
    }
    // Keep only the metadata written while the error flag was
    // active, plus committed session cookies: headers and ordinary
    // cookies staged by the failed response must not leak onto
    // the fallback. Surviving cookies follow application write
    // order, so a session id written during recovery is sent
    // after the stale id it replaced.
    let mut headers = if r.meta_after_error {
        r.recovery_headers
    } else {
        HashMap::new()
    };
    set_plain_text_error_headers(&mut headers);
    let recovery_cookies: &[String] = if r.meta_after_error {
        &r.recovery_cookies
    } else {
        &[]
    };
    let cookies = ordered_surviving_cookies(&r.cookies, recovery_cookies);
    Some(PendingResponse {
        status: 500,
        headers,
        cookies,
        body: ResponseBody::Bytes(b"Internal Server Error".to_vec()),
        only_headers: false,
        locked: false,
        body_after_error: false,
        meta_after_error: false,
        recovery_headers: HashMap::new(),
        recovery_cookies: Vec::new(),
    })
}

/// True while a VM thread owns the VM: a server is listening or a
/// previous VM thread handle is still stored. `bolt_listen` checks
/// this process-wide state before the per-server running flag so a
/// callback on the VM thread cannot start a second listen on an
/// idle server object and deadlock joining itself.
fn listen_in_progress() -> bool {
    super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) || vm_thread_lock().is_some()
}

/// Lock `VM_THREAD` without failing on poison: the guarded data
/// (`Option<JoinHandle>`) is always valid, so a poisoned lock is safe to
/// recover from instead of panicking every future `bolt_listen`.
fn vm_thread_lock() -> std::sync::MutexGuard<'static, Option<std::thread::JoinHandle<()>>> {
    VM_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[expect(
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools,
    reason = "run_server is the single Ring entry point that owns the server lifecycle"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "all state is passed explicitly to the long-lived server task"
)]
async fn run_server(
    host: String,
    port: u16,
    routes: Vec<RouteDefinition>,
    ws_routes: Vec<WsRouteDefinition>,
    sse_routes: Vec<SseRouteDefinition>,
    static_routes: Vec<StaticRoute>,
    before_handlers: Vec<String>,
    after_handlers: Vec<String>,
    cors_config: CorsConfig,
    compression: bool,
    tls_config: TlsConfig,
    ws_broadcast_tx: tokio::sync::broadcast::Sender<String>,
    ws_clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>>,
    ws_abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>>,
    ws_rooms: Arc<DashMap<String, HashSet<String>>>,
    ws_client_rooms: Arc<DashMap<String, HashSet<String>>>,
    ws_event: Arc<Mutex<Option<WsEventContext>>>,
    error_handler: Option<String>,
    sse_broadcast_channels: Arc<Mutex<HashMap<String, tokio::sync::broadcast::Sender<SseEvent>>>>,
    mut server_shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    vm: Arc<Mutex<VmPtr>>,
    current_request: Arc<Mutex<Option<RequestContext>>>,
    current_response: Arc<Mutex<Option<PendingResponse>>>,
    running: Arc<Mutex<bool>>,
    lifecycle: Arc<Mutex<ServerLifecycle>>,
    openapi_spec: Option<String>,
    body_size_limit: Arc<std::sync::atomic::AtomicUsize>,
    ip_whitelist: Vec<IpNetwork>,
    ip_blacklist: Vec<IpNetwork>,
    proxy_whitelist: Vec<String>,
    request_timeout_ms: u64,
    session_secret: String,
    csrf_secret: Option<String>,
    csrf_auto_verify: bool,
    max_multipart_fields: usize,
    max_multipart_field_size: usize,
    ws_connection_count: Arc<std::sync::atomic::AtomicUsize>,
    ws_per_ip_count: Arc<DashMap<String, usize>>,
    ws_client_ips: Arc<DashMap<String, String>>,
    ws_max_connections: usize,
    ws_max_per_ip: usize,
    ws_message_rate_limit: u64,
    ws_event_aborted: Arc<Mutex<bool>>,
    ws_dropped_count: Arc<std::sync::atomic::AtomicU64>,
    sse_subscriber_counts: Arc<DashMap<String, usize>>,
    sse_max_subscribers: usize,
    request_id_uuid: bool,
    force_secure_cookies: bool,
    job_registry: Arc<JobRegistry>,
) -> Result<(), std::io::Error> {
    use rustls_pemfile::{certs, ec_private_keys, pkcs8_private_keys, rsa_private_keys};
    use std::io::BufReader;
    // Parse trusted proxy CIDRs once instead of on every request/XFF hop.
    let proxy_networks = parse_proxy_networks(&proxy_whitelist);
    // Wait for a previous VM thread to finish before spawning a new one on
    // the same vm_ptr (two threads calling the non-thread-safe VM would race).
    // Bind first so the mutex guard drops BEFORE the blocking join.
    let prev_vm_thread = take_previous_vm_thread(&mut vm_thread_lock());
    if let Some(h) = prev_vm_thread {
        let _ = h.join();
    }

    let openapi_spec_clone = openapi_spec.clone();

    // Precompute per-route metadata once, before any thread starts, so a
    // route whose schema does not compile fails the whole listen call
    // instead of serving traffic. Each request carries its own `Arc`, so
    // constraints, rate limits, middleware and validators never require
    // scanning all routes (previously three linear scans per request).
    let route_metas = match build_route_metas(&routes) {
        Ok(metas) => Arc::new(metas),
        Err(message) => {
            eprintln!("[bolt] {message}");
            *running.lock() = false;
            *lifecycle.lock() = ServerLifecycle::Idle;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                message,
            ));
        }
    };

    // Separate bounded queues: HTTP requests never wait behind
    // deferred WebSocket or job work, and each side meets its own
    // channel bound under flood.
    let (vm_http_tx, mut vm_http_rx) = tokio::sync::mpsc::channel::<VmWork>(VM_DRAIN_CAP);
    let (vm_deferred_tx, mut vm_deferred_rx) = tokio::sync::mpsc::channel::<VmWork>(VM_DRAIN_CAP);
    // Dedicated sender for the teardown signal; outlives AppState.
    // Shutdown rides the HTTP channel, which the VM drains fully
    // every iteration, so it cannot be stuck behind deferred work.
    let vm_tx_shutdown = vm_http_tx.clone();
    let vm_thread_handle = {
        let current_request = Arc::clone(&current_request);
        let current_response = Arc::clone(&current_response);
        let ws_event_for_vm = Arc::clone(&ws_event);
        let ws_routes_for_vm = ws_routes.clone();
        let error_handler_for_vm = error_handler.clone();
        let ws_event_aborted_for_vm = Arc::clone(&ws_event_aborted);
        let job_registry_for_vm = Arc::clone(&job_registry);

        let vm_ptr = vm.lock().0 as usize;

        match std::thread::Builder::new()
            .name("bolt-vm".into())
            .spawn(move || {
                let vm_ptr = vm_ptr as *mut c_void;
                let mut ws_backlog: VecDeque<VmWork> = VecDeque::new();

                // Dispatch one HTTP work item on the VM. Extracted
                // from the loop body so the shutdown drain below can
                // deliver an HTTP item that arrived on the deferred
                // channel through the same path.
                let dispatch_http = |work: VmWork| {
                    if let VmWork::Http {
                        ctx,
                        meta,
                        response_tx,
                    } = work
                    {
                        // The requester already timed out;
                        // skip the handler so it causes no side effects.
                        if response_tx.is_closed() {
                            return;
                        }
                        let handler_name = &meta.handler_name;
                        // Effective because the release profile uses panic=unwind
                        // After a caught panic the VM may hold
                        // mid-call state; the error flag is cleared before the
                        // next dispatch.
                        // This catch_unwind is the outer boundary. Each
                        // Ring callback also runs behind its own panic
                        // boundary (see src/panic_guard.rs), so a panic
                        // in callback code becomes a Ring error before
                        // it can unwind through the VM's C frames.
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                // INVARIANT: every
                                // handler dispatch must clear the VM error
                                // flag first (bolt_vm_clear_error_flag),
                                // so a previous request's passerror state
                                // cannot suppress this request's errors.
                                // Both dispatch sites (HTTP and WebSocket)
                                // follow this; new dispatch paths must too.
                                // SAFETY: vm_ptr is the live VM, used only on this
                                // thread while run_server is active.
                                unsafe { super::bolt_vm_clear_error_flag(vm_ptr) };
                                *current_request.lock() = Some(ctx);
                                *current_response.lock() = None;

                                // Route metadata arrives with the work item:
                                // no scan of all routes on the VM thread.
                                let mut aborted = false;
                                // Set when any callback raised a VM
                                // error, as opposed to aborting by
                                // producing a response: an error
                                // discards the partial response
                                // below, a produced response stands.
                                let mut vm_error = false;

                                for bh in &before_handlers {
                                    call_vm_function(vm_ptr, bh);
                                    if vm_error_active(vm_ptr) {
                                        aborted = true;
                                        vm_error = true;
                                        break;
                                    }
                                    {
                                        let guard = current_response.lock();
                                        if let Some(ref res) = *guard
                                            && !res.only_headers
                                        {
                                            aborted = true;
                                            break;
                                        }
                                    }
                                }

                                if !aborted {
                                    for bh in &meta.before_middleware {
                                        call_vm_function(vm_ptr, bh);
                                        if vm_error_active(vm_ptr) {
                                            aborted = true;
                                            vm_error = true;
                                            break;
                                        }
                                        {
                                            let guard = current_response.lock();
                                            if let Some(ref res) = *guard
                                                && !res.only_headers
                                            {
                                                aborted = true;
                                                break;
                                            }
                                        }
                                    }
                                }

                                if !aborted {
                                    call_vm_function(vm_ptr, handler_name);
                                    if vm_error_active(vm_ptr) {
                                        aborted = true;
                                        vm_error = true;
                                    }
                                }

                                if !aborted {
                                    for ah in &meta.after_middleware {
                                        call_vm_function(vm_ptr, ah);
                                        if vm_error_active(vm_ptr) {
                                            aborted = true;
                                            vm_error = true;
                                            break;
                                        }
                                    }
                                    if !aborted {
                                        for ah in &after_handlers {
                                            call_vm_function(vm_ptr, ah);
                                            if vm_error_active(vm_ptr) {
                                                vm_error = true;
                                                break;
                                            }
                                        }
                                    }
                                }

                                let mut response = discard_response_on_vm_error(
                                    vm_error,
                                    current_response.lock().take(),
                                );

                                // When dispatch raised a VM error, Ring
                                // already ran the error handler during
                                // the failing callback (the VM calls
                                // ringvm_errorhandler, which invokes
                                // the registered handler and then
                                // resumes execution). Calling it again
                                // here would fire its side effects a
                                // second time for the same request, so
                                // this fallback only covers dispatches
                                // that produced no response and no
                                // error.
                                if !vm_error
                                    && should_run_error_handler(&response)
                                    && let Some(ref eh) = error_handler_for_vm
                                {
                                    call_vm_function(vm_ptr, eh);
                                    response = current_response.lock().take();
                                }

                                response
                            }));

                        if let Ok(response) = result {
                            let _ = response_tx.send(response);
                            *current_request.lock() = None;
                        } else {
                            eprintln!("[bolt] VM panic in HTTP handler: {handler_name}");
                            *current_request.lock() = None;
                            *current_response.lock() = None;
                            let _ = response_tx.send(Some(PendingResponse {
                                status: 500,
                                headers: HashMap::new(),
                                cookies: Vec::new(),
                                body: ResponseBody::Bytes(b"Internal Server Error".to_vec()),
                                only_headers: false,
                                locked: false,
                                body_after_error: false,
                                meta_after_error: false,
                                recovery_headers: HashMap::new(),
                                recovery_cookies: Vec::new(),
                            }));
                        }
                    }
                };

                // Dispatch one deferred work item (WebSocket event
                // or job tick) on the VM. Extracted from the loop
                // body so the shutdown drain below delivers queued
                // items through the same path as normal dispatch.
                let dispatch_deferred = |work: VmWork| {
                    match work {
                        VmWork::Job {
                            handler_name,
                            job_id,
                            done_tx,
                        } => {
                            // A job cancelled or replaced after its
                            // tick was queued must not run. begin_run
                            // checks registration and counts the run
                            // as in flight under one lock hold, so
                            // cancel_all either waits for this run
                            // or the run never starts.
                            if job_registry_for_vm.begin_run(job_id) {
                                let handler_name_clone = handler_name.clone();
                                // Effective because the release profile
                                // uses panic=unwind; the error flag is
                                // cleared per dispatch like every other
                                // handler call, so one failing job
                                // cannot suppress later errors.
                                let result = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| {
                                        // SAFETY: vm_ptr is the live VM, used only on this
                                        // thread while run_server is active.
                                        unsafe { super::bolt_vm_clear_error_flag(vm_ptr) };
                                        *current_response.lock() = None;
                                        call_vm_function(vm_ptr, &handler_name_clone);
                                        let errored = vm_error_active(vm_ptr);
                                        *current_response.lock() = None;
                                        errored
                                    }),
                                );
                                match result {
                                    Ok(false) => {
                                        job_registry_for_vm.record_run(job_id, None);
                                    }
                                    Ok(true) => {
                                        eprintln!(
                                            "[bolt] job {job_id} handler raised a Ring error: {handler_name}"
                                        );
                                        job_registry_for_vm.record_run(
                                            job_id,
                                            Some(
                                                "job handler raised a Ring error"
                                                    .to_string(),
                                            ),
                                        );
                                    }
                                    Err(_) => {
                                        eprintln!(
                                            "[bolt] job {job_id} handler panicked: {handler_name}"
                                        );
                                        job_registry_for_vm.record_run(
                                            job_id,
                                            Some("job handler panicked".to_string()),
                                        );
                                    }
                                }
                                job_registry_for_vm.end_run();
                            }
                            if let Some(done_tx) = done_tx {
                                let _ = done_tx.send(());
                            }
                        }
                        VmWork::WsEvent {
                            handler_name,
                            ctx,
                            done_tx,
                        } => {
                        // The handshake side already timed out and
                        // dropped its receiver, so running middleware
                        // or the handler now would cause side effects
                        // for a connection that was refused.
                        if done_tx
                            .as_ref()
                            .is_some_and(tokio::sync::oneshot::Sender::is_closed)
                        {
                            return;
                        }
                        let handler_name_clone = handler_name.clone();
                        let ws_path = ctx.path.clone();
                        // Effective because the release profile uses panic=unwind
                        // Error flag cleared per dispatch.
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                // Fresh error state per event.
                                // SAFETY: vm_ptr is the live VM, used only on this
                                // thread while run_server is active.
                                unsafe { super::bolt_vm_clear_error_flag(vm_ptr) };
                                // Fresh abort/response state per event:
                                // a previous event's abort must not leak forward.
                                *ws_event_aborted_for_vm.lock() = false;
                                *current_response.lock() = None;
                                *ws_event_for_vm.lock() = Some(ctx);

                                let ws_route_def =
                                    ws_routes_for_vm.iter().find(|r| r.path == ws_path);

                                let mut aborted = false;
                                let mut handler_ran = false;

                                for bh in &before_handlers {
                                    call_vm_function(vm_ptr, bh);
                                    if vm_error_active(vm_ptr) {
                                        aborted = true;
                                        break;
                                    }
                                    if *ws_event_aborted_for_vm.lock() {
                                        aborted = true;
                                        *ws_event_aborted_for_vm.lock() = false;
                                        break;
                                    }
                                    // Middleware that produced a response
                                    // aborts the event, same as HTTP.
                                    {
                                        let guard = current_response.lock();
                                        if let Some(ref res) = *guard
                                            && !res.only_headers
                                        {
                                            aborted = true;
                                            break;
                                        }
                                    }
                                }

                                if !aborted && let Some(rd) = ws_route_def {
                                    for (hn, bh) in &rd.before_middleware {
                                        if hn == &handler_name_clone {
                                            call_vm_function(vm_ptr, bh);
                                            if vm_error_active(vm_ptr) {
                                                aborted = true;
                                                break;
                                            }
                                            if *ws_event_aborted_for_vm.lock() {
                                                aborted = true;
                                                *ws_event_aborted_for_vm.lock() = false;
                                                break;
                                            }
                                            // Response-based abort parity.
                                            {
                                                let guard = current_response.lock();
                                                if let Some(ref res) = *guard
                                                    && !res.only_headers
                                                {
                                                    aborted = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }

                                if !aborted {
                                    handler_ran = true;
                                    call_vm_function(vm_ptr, &handler_name_clone);
                                    if vm_error_active(vm_ptr) {
                                        aborted = true;
                                    }
                                    // The handler may abort its own event
                                    // via wsEventAbort.
                                    if *ws_event_aborted_for_vm.lock() {
                                        aborted = true;
                                        *ws_event_aborted_for_vm.lock() = false;
                                    }
                                }

                                if !aborted {
                                    if let Some(rd) = ws_route_def {
                                        for (hn, ah) in &rd.after_middleware {
                                            if hn == &handler_name_clone {
                                                call_vm_function(vm_ptr, ah);
                                                if vm_error_active(vm_ptr) {
                                                    aborted = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    if !aborted {
                                        for ah in &after_handlers {
                                            call_vm_function(vm_ptr, ah);
                                            if vm_error_active(vm_ptr) {
                                                break;
                                            }
                                        }
                                    }
                                }

                                // The outcome is decided here, while
                                // the dispatch state is still live:
                                // the error flag is sticky within one
                                // dispatch (cleared only at its start),
                                // so it reports any VM error raised by
                                // middleware or the handler, including
                                // a global after-handler error that
                                // leaves `aborted` unset. The abort
                                // flag itself does not refuse the
                                // upgrade: a handler self-abort only
                                // skips after-middleware. A response
                                // staged anywhere in the dispatch is
                                // taken here, so a connect handler or
                                // before middleware that answers with
                                // a rejection response refuses the
                                // upgrade with that response instead
                                // of upgrading past it.
                                let answered = {
                                    let mut guard = current_response.lock();
                                    take_answered_response(&mut guard)
                                };
                                let outcome = ws_connect_outcome(WsDispatchState {
                                    handler_ran,
                                    errored: vm_error_active(vm_ptr),
                                    answered,
                                });

                                *ws_event_for_vm.lock() = None;
                                // After middleware may abort the
                                // event, and that flag must not leak
                                // into later http or job callbacks
                                // that broadcast to ws clients.
                                *ws_event_aborted_for_vm.lock() = false;
                                outcome
                            }));
                        let outcome = if let Ok(outcome) = result {
                            outcome
                        } else {
                            eprintln!("[bolt] VM panic in WS handler: {handler_name}");
                            *ws_event_for_vm.lock() = None;
                            WsDispatchOutcome::Failed
                        };
                        // Clear the abort flag on the panic path
                        // too, since the cleanup inside the closure
                        // did not run when it unwound.
                        *ws_event_aborted_for_vm.lock() = false;
                        if let Some(done_tx) = done_tx {
                            let _ = done_tx.send(outcome);
                        }
                        }
                        _ => {}
                    }
                };

                'vm_loop: loop {
                    let Some((http_batch, shutdown)) = collect_vm_work(
                        &mut vm_http_rx,
                        &mut vm_deferred_rx,
                        &mut ws_backlog,
                        &VM_WAKEUP,
                    ) else {
                        break 'vm_loop;
                    };

                    for work in http_batch {
                        dispatch_http(work);
                    }

                    if shutdown {
                        // Deliver deferred work accepted before the
                        // shutdown signal instead of abandoning it
                        // past the normal per-iteration budget. The
                        // drain is bounded by deadline and count, so
                        // it cannot stretch shutdown without limit.
                        let deadline = std::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
                        drain_deferred_on_shutdown(
                            &mut vm_deferred_rx,
                            &mut ws_backlog,
                            &VM_WAKEUP,
                            DrainLimits {
                                deadline,
                                grace: SHUTDOWN_DRAIN_GRACE,
                                cap: SHUTDOWN_DRAIN_CAP,
                            },
                            &mut |work| match work {
                                http @ VmWork::Http { .. } => dispatch_http(http),
                                other => dispatch_deferred(other),
                            },
                            &mut || {},
                        );
                        break 'vm_loop;
                    }

                    // Budget of up to 8 WS events per loop iteration
                    // so a WS flood cannot starve HTTP work indefinitely.
                    // (Events dropped at the reader's try_send are counted in
                    // ws_dropped_count: silent drops are observable there.)
                    for _ in 0..8 {
                        let Some(work) = ws_backlog.pop_front() else {
                            break;
                        };
                        dispatch_deferred(work);
                    }
                }
            })
        {
            Ok(handle) => handle,
            Err(e) => {
                // No VM thread exists yet, so there is nothing to
                // join. Restore the flags bolt_listen set so the
                // caller can retry instead of seeing a stuck server.
                *running.lock() = false;
                *lifecycle.lock() = ServerLifecycle::Idle;
                super::SERVER_STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
                return Err(e);
            }
        }
    };
    *vm_thread_lock() = Some(vm_thread_handle);

    // Every exit after the VM thread spawns funnels through the
    // teardown below: TLS and bind failures break out of this block
    // with an error instead of returning early and leaking the
    // thread blocked on the work channel.
    let serve_result: Result<(), std::io::Error> = 'serve: {
        // Start timers for jobs registered before listen; jobs added at
        // runtime spawn through the stored handle and channel.
        let runtime_handle = tokio::runtime::Handle::current();
        job_registry.attach(&runtime_handle, &vm_deferred_tx);

        let state = AppState {
            sse_broadcast_channels,
            vm_http_tx,
            vm_deferred_tx,
            ws_broadcast_tx,
            // Cloned, not moved: teardown below still needs the
            // client and abort maps to wait for disconnect events.
            ws_clients: Arc::clone(&ws_clients),
            ws_abort_signals: Arc::clone(&ws_abort_signals),
            ws_rooms,
            ws_client_rooms,
            ip_whitelist,
            ip_blacklist,
            proxy_networks,
            body_size_limit: Arc::clone(&body_size_limit),
            session_secret,
            csrf_secret,
            csrf_auto_verify,
            max_multipart_fields,
            max_multipart_field_size,
            ws_connection_count,
            ws_per_ip_count,
            ws_client_ips,
            ws_max_connections,
            ws_max_per_ip,
            ws_message_rate_limit,
            sse_routes: sse_routes.clone(),
            ws_dropped_count,
            sse_subscriber_counts,
            sse_max_subscribers,
            request_timeout_ms,
            request_id_uuid,
            tls_enabled: tls_config.enabled,
            secure_cookies: tls_config.enabled || force_secure_cookies,
        };

        let limiters_clone = Arc::clone(&route_metas);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            loop {
                interval.tick().await;
                for meta in limiters_clone.iter() {
                    if let Some(limiter) = meta.limiter.get() {
                        // One code path for both records: the sweep
                        // removes stale keys from the admitted-key
                        // record and the governor together, under
                        // the limiter's admission lock.
                        limiter.sweep();
                        if limiter.tracked_len() > MAX_LIMITER_KEYS {
                            eprintln!(
                                "[bolt] Rate limiter for '{}' has {} keys (cap {}), consider tightening window",
                                meta.handler_name,
                                limiter.tracked_len(),
                                MAX_LIMITER_KEYS
                            );
                        }
                    }
                }
                super::rate_limit::rate_limit_cleanup_ip_map();
            }
        });

        let state_data = web::Data::new(state.clone());

        let server = ActixHttpServer::new(move || {
            let app = App::new()
                .app_data(state_data.clone())
                .app_data(web::PayloadConfig::new(100 * 1024 * 1024));

            let app = build_route_app(
                app,
                &routes,
                &route_metas,
                &ws_routes,
                &sse_routes,
                &static_routes,
                &openapi_spec_clone,
            );

            let cors = if cors_config.enabled {
                let has_wildcard = cors_config.origins.iter().any(|o| o == "*");
                if cors_config.origins.is_empty() || has_wildcard {
                    // Wildcard CORS stays restricted to standard
                    // methods/headers (allow_any_method/header let browsers
                    // preflight arbitrary verbs like PURGE with any header).
                    Cors::default()
                        .allow_any_origin()
                        .send_wildcard()
                        .allowed_methods(vec![
                            "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS",
                        ])
                        .allowed_headers(vec![
                            header::CONTENT_TYPE,
                            header::AUTHORIZATION,
                            header::ACCEPT,
                            header::HeaderName::from_static("x-csrf-token"),
                            header::HeaderName::from_static("x-requested-with"),
                        ])
                        .block_on_origin_mismatch(false)
                } else {
                    let mut cors = Cors::default();
                    for origin in &cors_config.origins {
                        cors = cors.allowed_origin(origin);
                    }
                    cors.allowed_methods(vec![
                        "GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD",
                    ])
                    .allowed_headers(vec![
                        header::CONTENT_TYPE,
                        header::AUTHORIZATION,
                        header::ACCEPT,
                        header::HeaderName::from_static("x-csrf-token"),
                        header::HeaderName::from_static("x-requested-with"),
                    ])
                    .block_on_origin_mismatch(false)
                    .max_age(3600)
                }
            } else {
                Cors::default()
            };

            let cors = if cors_config.credentials {
                cors.supports_credentials()
            } else {
                cors
            };

            // Build security headers middleware
            let mut default_headers = actix_web::middleware::DefaultHeaders::new()
                .add(("X-Content-Type-Options", "nosniff"))
                .add(("X-Frame-Options", "DENY"))
                .add(("Referrer-Policy", "strict-origin-when-cross-origin"))
                .add((
                    "Permissions-Policy",
                    "geolocation=(), microphone=(), camera=()",
                ));

            if tls_config.enabled {
                default_headers = default_headers.add((
                    "Strict-Transport-Security",
                    "max-age=31536000; includeSubDomains",
                ));
            }

            app.wrap(default_headers)
                .wrap(Condition::new(compression, Compress::default()))
                .wrap(Condition::new(cors_config.enabled, cors))
                .wrap(actix_web::middleware::from_fn(docs_ip_guard))
        })
        .keep_alive(Duration::from_secs(75))
        .client_request_timeout(Duration::from_millis(client_request_timeout_ms(
            request_timeout_ms,
        )))
        .h1_allow_half_closed(false);

        let addr = format!("{host}:{port}");

        let running_for_signal = Arc::clone(&running);
        let lifecycle_for_signal = Arc::clone(&lifecycle);

        let shutdown_future = async move {
            #[cfg(unix)]
            let terminate = async {
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("Failed to install SIGTERM handler")
                    .recv()
                    .await;
            };

            #[cfg(not(unix))]
            let terminate = std::future::pending::<()>();

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\n[bolt] Received Ctrl+C, shutting down...");
                }
                () = terminate => {
                    println!("\n[bolt] Received SIGTERM, shutting down...");
                }
                () = async {
                    let _ = server_shutdown_rx.recv().await;
                } => {
                    println!("[bolt] Shutdown requested, stopping...");
                }
            }
            *running_for_signal.lock() = false;
            // Teardown starts now but finishes later, after the
            // VM thread join below; free stays blocked until then.
            *lifecycle_for_signal.lock() = ServerLifecycle::Stopping;
        };

        if tls_config.enabled && (tls_config.cert_path.is_empty() || tls_config.key_path.is_empty())
        {
            break 'serve Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "TLS enabled but certificate/key path is empty; refusing to serve plaintext",
            ));
        }

        if tls_config.enabled && !tls_config.cert_path.is_empty() && !tls_config.key_path.is_empty()
        {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

            let cert_file = match std::fs::File::open(&tls_config.cert_path) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("\n[error] Failed to load TLS certificates");
                    eprintln!("        Cert: {}", tls_config.cert_path);
                    eprintln!("        {e}\n");
                    break 'serve Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Failed to load TLS certificates: {e}"),
                    ));
                }
            };

            let cert_chain: Vec<rustls::pki_types::CertificateDer<'_>> =
                certs(&mut BufReader::new(cert_file))
                    .filter_map(Result::ok)
                    .collect();

            let Ok(key_bytes) = std::fs::read(&tls_config.key_path) else {
                eprintln!(
                    "\n[error] Failed to read TLS key: {}\n",
                    tls_config.key_path
                );
                break 'serve Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Failed to read TLS key file",
                ));
            };

            let mut keys: Vec<rustls::pki_types::PrivateKeyDer<'_>> = Vec::new();

            for key in pkcs8_private_keys(&mut std::io::Cursor::new(&key_bytes)).flatten() {
                keys.push(rustls::pki_types::PrivateKeyDer::Pkcs8(key));
            }

            if keys.is_empty() {
                for key in rsa_private_keys(&mut std::io::Cursor::new(&key_bytes)).flatten() {
                    keys.push(rustls::pki_types::PrivateKeyDer::Pkcs1(key));
                }
            }

            if keys.is_empty() {
                for key in ec_private_keys(&mut std::io::Cursor::new(&key_bytes)).flatten() {
                    keys.push(rustls::pki_types::PrivateKeyDer::Sec1(key));
                }
            }

            if keys.is_empty() {
                eprintln!(
                    "\n[error] No valid private keys found in {}\n",
                    tls_config.key_path
                );
                break 'serve Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "No valid private keys found",
                ));
            }

            let tls_config = match rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(cert_chain, keys.remove(0))
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("\n[error] Failed to build TLS config: {e}\n");
                    break 'serve Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Failed to build TLS config: {e}"),
                    ));
                }
            };

            println!("[bolt] HTTPS server running on https://{host}:{port}");

            let server_handle: actix_web::dev::Server =
                match server.bind_rustls_0_23(&addr, tls_config) {
                    Ok(s) => s.run(),
                    Err(e) => {
                        eprintln!("\n[error] Failed to bind HTTPS server on {addr}");
                        eprintln!("        {e}\n");
                        break 'serve Err(e);
                    }
                };

            tokio::select! {
                result = server_handle => {
                    if let Err(e) = result {
                        eprintln!("[error] HTTPS server: {e}");
                    }
                }
                () = shutdown_future => {
                    println!("[bolt] Shutdown complete");
                }
            }
        } else {
            println!("[bolt] Server running on http://{host}:{port}");

            let server_handle: actix_web::dev::Server = match server.bind(&addr) {
                Ok(s) => s.run(),
                Err(e) => {
                    match e.kind() {
                        std::io::ErrorKind::AddrInUse => {
                            eprintln!("\n[error] Port {port} is already in use.");
                            #[cfg(target_os = "windows")]
                            {
                                eprintln!("        Try: netstat -ano | findstr :{}", port);
                                eprintln!("        Then: taskkill /PID <PID> /F");
                                eprintln!("        Or use a different port.\n");
                            }
                            #[cfg(not(target_os = "windows"))]
                            {
                                eprintln!(
                                    "        Try: kill $(lsof -t -i:{port}) or use a different port.\n"
                                );
                            }
                        }
                        std::io::ErrorKind::PermissionDenied => {
                            eprintln!(
                                "\n[error] Permission denied. Ports below 1024 require root.\n"
                            );
                        }
                        _ => {
                            eprintln!("\n[error] Failed to bind server on {addr}");
                            eprintln!("        {e}\n");
                        }
                    }
                    break 'serve Err(e);
                }
            };

            tokio::select! {
                result = server_handle => {
                    if let Err(e) = result {
                        eprintln!("[error] Server: {e}");
                    }
                }
                () = shutdown_future => {
                    println!("[bolt] Shutdown complete");
                }
            }
        }
        Ok(())
    };

    // Stop job timers before the VM thread goes away so no tick can
    // queue work for a thread that is about to exit. A failed serve
    // keeps the job definitions for a retry; a clean shutdown
    // clears the registry.
    if serve_result.is_ok() {
        job_registry.cancel_all();
    } else {
        job_registry.cancel_timers();
    }

    // Let live WebSocket readers finish producing their disconnect
    // events before the shutdown signal starts the drain: a reader
    // that reaches its disconnect enqueue after the drain exits
    // never runs its handler. The wait is bounded by the same
    // deadline the readers give their own disconnect step, so a
    // stuck reader cannot stretch shutdown past it.
    wait_for_ws_disconnects(
        &ws_abort_signals,
        &ws_clients,
        std::time::Instant::now() + WS_EVENT_TIMEOUT,
    )
    .await;

    // Deterministic VM teardown: tell the VM thread to stop and
    // wait for it before returning to Ring, because the VM is not
    // thread-safe and the main thread resumes using it as soon as
    // bolt_listen returns.
    let _ = vm_tx_shutdown.send(VmWork::Shutdown).await;
    notify_vm_work();
    let prev_vm_thread = take_previous_vm_thread(&mut vm_thread_lock());
    if let Some(h) = prev_vm_thread {
        let _ = h.join();
    }
    *running.lock() = false;
    // Teardown and the VM thread join are complete; the server
    // object may be freed or listened on again from here.
    *lifecycle.lock() = ServerLifecycle::Idle;
    serve_result
}

// ========================================
// Shutdown
// ========================================

/// bolt_stop(server) → trigger graceful shutdown
bolt_func!(bolt_stop, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        request_stop(server);
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// Health Check
// ========================================

/// bolt_health_status(server) → JSON health status
bolt_func!(bolt_health_status, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_ret_string!(p, r#"{"status":"error","message":"Invalid server"}"#);
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let uptime = server.start_time.elapsed().as_secs();
        let json = format!(
            r#"{{"status":"healthy","uptime_seconds":{},"cache_size":{}}}"#,
            uptime,
            server.cache.entry_count()
        );
        ring_ret_string!(p, &json);
    }
});

#[cfg(test)]
mod tests {
    use super::super::test_support::{build_test_app, build_test_app_state};
    use super::*;
    use actix_web::{App, test as aw_test, web};

    /// Serializes tests that touch the process-wide VM thread slot.
    static VM_THREAD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_free_null_is_noop() {
        // must not crash on null
        bolt_free_impl(std::ptr::null_mut());
    }

    #[test]
    fn test_client_request_timeout_is_capped() {
        assert_eq!(client_request_timeout_ms(30_000), 30_000);
        assert_eq!(
            client_request_timeout_ms(MAX_CLIENT_REQUEST_TIMEOUT_MS),
            60_000
        );
        assert_eq!(client_request_timeout_ms(31_557_600_000), 60_000);
    }

    #[test]
    fn test_lifecycle_allows_free_only_when_idle() {
        assert!(lifecycle_allows_free(ServerLifecycle::Idle));
        assert!(!lifecycle_allows_free(ServerLifecycle::Running));
        // Stopping means teardown is still in flight; free must wait.
        assert!(!lifecycle_allows_free(ServerLifecycle::Stopping));
    }

    #[test]
    fn test_lifecycle_after_stop_request_only_stops_a_running_server() {
        // A stop request with no listen active must not move the
        // server to Stopping: nothing would ever clear that state,
        // and both listen and free require Idle.
        assert_eq!(
            lifecycle_after_stop_request(ServerLifecycle::Idle),
            ServerLifecycle::Idle
        );
        assert_eq!(
            lifecycle_after_stop_request(ServerLifecycle::Running),
            ServerLifecycle::Stopping
        );
        // A second stop during teardown changes nothing.
        assert_eq!(
            lifecycle_after_stop_request(ServerLifecycle::Stopping),
            ServerLifecycle::Stopping
        );
    }

    #[test]
    fn test_request_stop_before_listen_keeps_server_usable() {
        // Regression: stop before the first listen used to strand
        // the server in Stopping, so a later listen and free both
        // failed forever. The server must stay Idle and usable.
        let server = HttpServer::new(std::ptr::null_mut());
        request_stop(&server);
        assert!(
            matches!(*server.lifecycle.lock(), ServerLifecycle::Idle),
            "stop before listen must leave the lifecycle idle"
        );
        assert!(
            lifecycle_allows_free(*server.lifecycle.lock()),
            "free must stay possible after a stop before listen"
        );
        assert!(!*server.running.lock());

        // While running, stop moves to Stopping so free stays
        // blocked until run_server finishes teardown and the VM
        // thread join and returns the lifecycle to Idle.
        *server.lifecycle.lock() = ServerLifecycle::Running;
        *server.running.lock() = true;
        request_stop(&server);
        assert!(
            matches!(*server.lifecycle.lock(), ServerLifecycle::Stopping),
            "stop while running must enter stopping"
        );
        assert!(
            !lifecycle_allows_free(*server.lifecycle.lock()),
            "free must stay blocked while stopping"
        );

        // Teardown completion (run_server sets Idle after the join)
        // makes free possible again, including after a further
        // stop call in the idle state.
        *server.lifecycle.lock() = ServerLifecycle::Idle;
        request_stop(&server);
        assert!(
            lifecycle_allows_free(*server.lifecycle.lock()),
            "stop after listen returned must leave free possible"
        );
    }

    #[test]
    fn test_discard_response_on_vm_error() {
        let header_only = PendingResponse {
            status: 204,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(Vec::new()),
            only_headers: true,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        // Without a VM error the response stands, header-only included.
        assert!(discard_response_on_vm_error(false, Some(header_only)).is_some());
        assert!(discard_response_on_vm_error(false, None).is_none());
        // With a VM error the partial response set before the error
        // is dropped, so the caller produces the 500.
        let with_body = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(b"ok".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        assert!(discard_response_on_vm_error(true, Some(with_body)).is_none());
        assert!(discard_response_on_vm_error(true, None).is_none());
        // A status and body set while the error flag was active
        // (by the error handler, or by handler code resumed after
        // the error was handled) is a deliberate recovery response
        // and stands with its status and body intact.
        let recovered = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(b"recovered".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: true,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        let kept =
            discard_response_on_vm_error(true, Some(recovered)).expect("recovery body must stand");
        assert_eq!(kept.status, 200);
        match kept.body {
            ResponseBody::Bytes(bytes) => assert_eq!(bytes, b"recovered".to_vec()),
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
        // A locked rejection response stands even when set before
        // the error: it is a final framework answer, not a partial.
        let locked = PendingResponse {
            status: 400,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(b"bad".to_vec()),
            only_headers: false,
            locked: true,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        let kept =
            discard_response_on_vm_error(true, Some(locked)).expect("locked rejection must stand");
        assert_eq!(kept.status, 400);
        match kept.body {
            ResponseBody::Bytes(bytes) => assert_eq!(bytes, b"bad".to_vec()),
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
    }

    #[test]
    fn test_discard_recovery_body_drops_pre_error_metadata() {
        // The handler staged a header and an ordinary cookie before
        // the error, then the error handler wrote a recovery JSON
        // body plus its own header and cookie. The recovery body
        // stands, but only recovery-written metadata may ride on
        // it: the pre-error header and cookie must not reach the
        // client. A committed session cookie queued before the
        // error is kept, and the content type the recovery body
        // setter itself wrote is recovery metadata too.
        let mut headers = HashMap::new();
        headers.insert("X-Before".to_string(), "drop".to_string());
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        headers.insert("X-Recovery".to_string(), "yes".to_string());
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("X-Recovery".to_string(), "yes".to_string());
        recovery_headers.insert("Content-Type".to_string(), "application/json".to_string());
        let recovered = PendingResponse {
            status: 200,
            headers,
            cookies: vec![
                "theme=dark; Path=/".to_string(),
                "notice=seen; Path=/".to_string(),
                "BOLTSESSION=kept.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
            body: ResponseBody::Bytes(b"{\"recovered\":true}".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: true,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: vec!["notice=seen; Path=/".to_string()],
        };
        let kept =
            discard_response_on_vm_error(true, Some(recovered)).expect("recovery body must stand");
        assert_eq!(kept.status, 200);
        assert!(
            !kept.headers.contains_key("X-Before"),
            "pre-error header must not ride on the recovery body, got: {:?}",
            kept.headers
        );
        assert_eq!(
            kept.headers.get("X-Recovery").map(String::as_str),
            Some("yes")
        );
        assert_eq!(
            kept.headers.get("Content-Type").map(String::as_str),
            Some("application/json"),
            "the recovery body setter's own content type must survive"
        );
        assert!(
            !kept.cookies.iter().any(|c| c.starts_with("theme=")),
            "pre-error cookie must not ride on the recovery body, got: {:?}",
            kept.cookies
        );
        assert!(
            kept.cookies.iter().any(|c| c.starts_with("notice=")),
            "recovery cookie must survive, got: {:?}",
            kept.cookies
        );
        assert!(
            kept.cookies
                .iter()
                .any(|c| c.starts_with("BOLTSESSION=kept.sig")),
            "committed session cookie must survive, got: {:?}",
            kept.cookies
        );
        match kept.body {
            ResponseBody::Bytes(bytes) => assert_eq!(bytes, b"{\"recovered\":true}".to_vec()),
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
    }

    #[test]
    fn test_discard_recovery_body_sends_last_session_write_last() {
        // The handler wrote a session id before the error, then
        // recovery wrote a newer id for the same name. The last
        // application write must be sent last, or the client
        // keeps the stale id the server already replaced.
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("X-Recovery".to_string(), "yes".to_string());
        recovery_headers.insert("Content-Type".to_string(), "application/json".to_string());
        let recovered = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec![
                "BOLTSESSION=old.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
                "BOLTSESSION=new.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
            body: ResponseBody::Bytes(b"{\"recovered\":true}".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: true,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: vec![
                "BOLTSESSION=new.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
        };
        let kept =
            discard_response_on_vm_error(true, Some(recovered)).expect("recovery body must stand");
        assert_eq!(
            kept.cookies,
            vec![
                "BOLTSESSION=old.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
                "BOLTSESSION=new.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
            "last session write must be sent last, got: {:?}",
            kept.cookies
        );
    }

    #[test]
    fn test_discard_fallback_sends_last_session_write_last() {
        // Same ordering rule on the fallback 500: a session id
        // written during recovery must not be followed by the
        // stale id staged before the error.
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("X-Recovery".to_string(), "yes".to_string());
        let stale = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec![
                "BOLTSESSION=old.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
                "BOLTSESSION=new.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
            body: ResponseBody::Bytes(b"stale".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: vec![
                "BOLTSESSION=new.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
        };
        let fallback =
            discard_response_on_vm_error(true, Some(stale)).expect("fallback must be produced");
        assert_eq!(fallback.status, 500);
        assert_eq!(
            fallback.cookies,
            vec![
                "BOLTSESSION=old.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
                "BOLTSESSION=new.sig; Path=/; HttpOnly; SameSite=Lax".to_string(),
            ],
            "last session write must be sent last, got: {:?}",
            fallback.cookies
        );
    }

    #[test]
    fn test_discard_recovery_body_defaults_cache_control_no_store() {
        // A recovery body with no cache policy of its own must
        // not be cached: default to no-store.
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("Content-Type".to_string(), "application/json".to_string());
        let recovered = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(b"{\"recovered\":true}".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: true,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: Vec::new(),
        };
        let kept =
            discard_response_on_vm_error(true, Some(recovered)).expect("recovery body must stand");
        assert_eq!(
            kept.headers.get("Cache-Control").map(String::as_str),
            Some("no-store"),
            "recovery body without a cache policy must default to no-store, got: {:?}",
            kept.headers
        );
    }

    #[test]
    fn test_discard_recovery_body_keeps_explicit_cache_policy() {
        // A cache policy set during recovery wins over the
        // default, whatever its header casing.
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("Content-Type".to_string(), "application/json".to_string());
        recovery_headers.insert("cache-control".to_string(), "no-cache".to_string());
        let recovered = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(b"{\"recovered\":true}".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: true,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: Vec::new(),
        };
        let kept =
            discard_response_on_vm_error(true, Some(recovered)).expect("recovery body must stand");
        assert_eq!(
            kept.headers.get("cache-control").map(String::as_str),
            Some("no-cache"),
            "explicit recovery cache policy must survive, got: {:?}",
            kept.headers
        );
        assert!(
            !kept.headers.contains_key("Cache-Control"),
            "default must not be added next to an explicit policy, got: {:?}",
            kept.headers
        );
    }

    #[test]
    fn test_discard_keeps_recovery_header_without_stale_body() {
        // The handler set a body and a header before the error,
        // then recovery code added only a header. The stale body
        // and the pre-error header must go, but the recovery
        // header must reach the client on the 500.
        let mut headers = HashMap::new();
        headers.insert("X-Before".to_string(), "drop".to_string());
        headers.insert("Content-Type".to_string(), "text/html".to_string());
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("X-Recovery".to_string(), "yes".to_string());
        let stale = PendingResponse {
            status: 200,
            headers,
            cookies: Vec::new(),
            body: ResponseBody::Bytes(b"stale".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: Vec::new(),
        };
        let fallback = discard_response_on_vm_error(true, Some(stale))
            .expect("recovery header must produce a fallback");
        assert_eq!(fallback.status, 500);
        assert_eq!(
            fallback.headers.get("X-Recovery").map(String::as_str),
            Some("yes")
        );
        assert!(
            !fallback.headers.contains_key("X-Before"),
            "pre-error header must not ride along, got: {:?}",
            fallback.headers
        );
        assert_eq!(
            fallback.headers.get("Content-Type").map(String::as_str),
            Some("text/plain; charset=utf-8")
        );
        match fallback.body {
            ResponseBody::Bytes(bytes) => {
                assert_eq!(bytes, b"Internal Server Error".to_vec());
            }
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
    }

    #[test]
    fn test_discard_keeps_session_cookie_without_stale_body() {
        // Recovery code touched only the session. The stale body
        // must go, but the session cookie must reach the client.
        let stale = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec!["BOLTSESSION=new-id.sig; Path=/; HttpOnly; SameSite=Lax".to_string()],
            body: ResponseBody::Bytes(b"stale".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: true,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        let fallback = discard_response_on_vm_error(true, Some(stale))
            .expect("recovery session cookie must produce a fallback");
        assert_eq!(fallback.status, 500);
        assert_eq!(
            fallback.cookies,
            vec!["BOLTSESSION=new-id.sig; Path=/; HttpOnly; SameSite=Lax".to_string()]
        );
        match fallback.body {
            ResponseBody::Bytes(bytes) => {
                assert_eq!(bytes, b"Internal Server Error".to_vec());
            }
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
    }

    #[test]
    fn test_discard_keeps_rotated_session_cookie_queued_before_error() {
        // The handler rotated the session id and then raised
        // without setting a recovery response. The old id is
        // already invalidated, so the replacement cookie must
        // ride on the fallback 500 or the client keeps a dead id.
        let rotated = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec!["BOLTSESSION=rotated.sig; Path=/; HttpOnly; SameSite=Lax".to_string()],
            body: ResponseBody::Bytes(Vec::new()),
            only_headers: true,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        let fallback = discard_response_on_vm_error(true, Some(rotated))
            .expect("rotated session cookie must produce a fallback");
        assert_eq!(fallback.status, 500);
        assert_eq!(
            fallback.cookies,
            vec!["BOLTSESSION=rotated.sig; Path=/; HttpOnly; SameSite=Lax".to_string()]
        );
        // Same rotation alongside a body set before the error:
        // the body goes, the replacement cookie stays, and
        // headers set before the error do not ride along.
        let mut headers = HashMap::new();
        headers.insert("X-Before".to_string(), "drop".to_string());
        let rotated_with_body = PendingResponse {
            status: 200,
            headers,
            cookies: vec!["BOLTSESSION=rotated.sig; Path=/; HttpOnly; SameSite=Lax".to_string()],
            body: ResponseBody::Bytes(b"stale".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        let fallback = discard_response_on_vm_error(true, Some(rotated_with_body))
            .expect("rotated session cookie must produce a fallback");
        assert_eq!(fallback.status, 500);
        assert_eq!(
            fallback.cookies,
            vec!["BOLTSESSION=rotated.sig; Path=/; HttpOnly; SameSite=Lax".to_string()]
        );
        assert!(
            !fallback.headers.contains_key("X-Before"),
            "headers set before the error must not ride along, got: {:?}",
            fallback.headers
        );
        match fallback.body {
            ResponseBody::Bytes(bytes) => {
                assert_eq!(bytes, b"Internal Server Error".to_vec());
            }
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
    }

    #[test]
    fn test_discard_drops_pre_error_metadata_without_recovery() {
        // Headers and ordinary cookies set before the error, with
        // no recovery touch after it, belong to the failed
        // response and are dropped with the body.
        let mut headers = HashMap::new();
        headers.insert("X-Before".to_string(), "drop".to_string());
        let partial = PendingResponse {
            status: 200,
            headers,
            cookies: vec!["token=xyz; Path=/".to_string()],
            body: ResponseBody::Bytes(b"stale".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        };
        assert!(discard_response_on_vm_error(true, Some(partial)).is_none());
    }

    #[test]
    fn test_discard_drops_pre_error_metadata_when_recovery_touches_meta() {
        // Headers and an ordinary cookie staged before the error
        // must not ride onto the fallback just because recovery
        // code also touched metadata after the error: only the
        // recovery-written header and cookie belong on the 500.
        let mut headers = HashMap::new();
        headers.insert("X-Before".to_string(), "drop".to_string());
        let mut recovery_headers = HashMap::new();
        recovery_headers.insert("X-Recovery".to_string(), "yes".to_string());
        let stale = PendingResponse {
            status: 200,
            headers,
            cookies: vec!["theme=dark; Path=/".to_string()],
            body: ResponseBody::Bytes(b"stale".to_vec()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: true,
            recovery_headers,
            recovery_cookies: vec!["notice=seen; Path=/".to_string()],
        };
        let fallback = discard_response_on_vm_error(true, Some(stale))
            .expect("recovery metadata must produce a fallback");
        assert_eq!(fallback.status, 500);
        assert_eq!(
            fallback.headers.get("X-Recovery").map(String::as_str),
            Some("yes")
        );
        assert!(
            !fallback.headers.contains_key("X-Before"),
            "pre-error header must not ride along, got: {:?}",
            fallback.headers
        );
        assert_eq!(
            fallback.cookies,
            vec!["notice=seen; Path=/".to_string()],
            "only the recovery cookie belongs on the fallback"
        );
        match fallback.body {
            ResponseBody::Bytes(bytes) => {
                assert_eq!(bytes, b"Internal Server Error".to_vec());
            }
            ResponseBody::File(_) => panic!("expected bytes body"),
        }
    }

    #[test]
    fn test_should_run_error_handler() {
        assert!(should_run_error_handler(&None));
        assert!(!should_run_error_handler(&Some(PendingResponse {
            status: 204,
            headers: HashMap::new(),
            cookies: Vec::new(),
            body: ResponseBody::Bytes(Vec::new()),
            only_headers: true,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        })));
    }

    #[test]
    fn test_ws_connect_outcome_mapping() {
        // Only a handler that ran with no VM error confirms the
        // connect. A skipped handler and a failed one both refuse
        // the upgrade. A handler self-abort is not an input here:
        // it only skips after-middleware, so the connect still
        // upgrades (the existing abort test pins that). A staged
        // rejection response refuses with its own status, and a VM
        // error refuses as failed even when a response was staged.
        let state = |handler_ran: bool, errored: bool, answered: Option<AnsweredResponse>| {
            WsDispatchState {
                handler_ran,
                errored,
                answered,
            }
        };
        let forbidden = || {
            Some(AnsweredResponse {
                status: 403,
                body: ResponseBody::Bytes(b"Forbidden".to_vec()),
                headers: HashMap::new(),
            })
        };
        assert_eq!(
            ws_connect_outcome(state(true, false, None)),
            WsDispatchOutcome::Completed
        );
        assert_eq!(
            ws_connect_outcome(state(false, false, None)),
            WsDispatchOutcome::Skipped,
            "before middleware abort skips the handler"
        );
        assert_eq!(
            ws_connect_outcome(state(false, true, None)),
            WsDispatchOutcome::Failed,
            "a before-middleware error fails the connect, it is not a clean refusal"
        );
        assert_eq!(
            ws_connect_outcome(state(true, true, None)),
            WsDispatchOutcome::Failed,
            "a handler VM error fails the connect"
        );
        assert_eq!(
            ws_connect_outcome(state(true, false, forbidden())),
            WsDispatchOutcome::Answered {
                status: 403,
                body: ResponseBody::Bytes(b"Forbidden".to_vec()),
                headers: HashMap::new(),
            },
            "a handler rejection response answers the handshake"
        );
        assert_eq!(
            ws_connect_outcome(state(false, false, forbidden())),
            WsDispatchOutcome::Answered {
                status: 403,
                body: ResponseBody::Bytes(b"Forbidden".to_vec()),
                headers: HashMap::new(),
            },
            "a before-middleware rejection response answers the handshake"
        );
        let mut rejection_headers = HashMap::new();
        rejection_headers.insert("X-Deny-Reason".to_string(), "not-allowed".to_string());
        assert_eq!(
            ws_connect_outcome(state(
                true,
                false,
                Some(AnsweredResponse {
                    status: 403,
                    body: ResponseBody::Bytes(b"Forbidden".to_vec()),
                    headers: rejection_headers.clone(),
                }),
            )),
            WsDispatchOutcome::Answered {
                status: 403,
                body: ResponseBody::Bytes(b"Forbidden".to_vec()),
                headers: rejection_headers,
            },
            "a rejection response carries its headers to the handshake"
        );
        assert_eq!(
            ws_connect_outcome(state(
                true,
                false,
                Some(AnsweredResponse {
                    status: 200,
                    body: ResponseBody::File("tests/static_test/hello.txt".to_string()),
                    headers: HashMap::new(),
                }),
            )),
            WsDispatchOutcome::Answered {
                status: 200,
                body: ResponseBody::File("tests/static_test/hello.txt".to_string()),
                headers: HashMap::new(),
            },
            "a file rejection response keeps its file path instead of empty bytes"
        );
        assert_eq!(
            ws_connect_outcome(state(true, true, forbidden())),
            WsDispatchOutcome::Failed,
            "a VM error discards a staged response"
        );
    }

    #[test]
    fn test_take_answered_response_carries_file_and_headers() {
        // A file body staged by a connect handler must reach the
        // handshake as a file path, not as empty bytes, and the
        // headers staged with it must travel alongside it.
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), "text/plain".to_string());
        headers.insert("X-Deny-Reason".to_string(), "not-allowed".to_string());
        let mut current = Some(PendingResponse {
            status: 200,
            headers: headers.clone(),
            cookies: Vec::new(),
            body: ResponseBody::File("tests/static_test/hello.txt".to_string()),
            only_headers: false,
            locked: false,
            body_after_error: false,
            meta_after_error: false,
            recovery_headers: HashMap::new(),
            recovery_cookies: Vec::new(),
        });
        assert_eq!(
            take_answered_response(&mut current),
            Some(AnsweredResponse {
                status: 200,
                body: ResponseBody::File("tests/static_test/hello.txt".to_string()),
                headers,
            })
        );
        assert!(current.is_none(), "the staged response is consumed");
    }

    #[test]
    fn test_listen_in_progress_detects_active_vm() {
        let _guard = VM_THREAD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A callback running on the VM thread must not start a
        // second listen: the process-wide guard has to see both the
        // started flag and a live VM thread handle.
        let saved_started = super::super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst);
        super::super::SERVER_STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
        {
            let prev = take_previous_vm_thread(&mut vm_thread_lock());
            assert!(prev.is_none(), "no VM thread should be running in tests");
        }
        assert!(!listen_in_progress());

        *vm_thread_lock() = Some(std::thread::spawn(|| {}));
        assert!(listen_in_progress(), "live VM thread must block listen");
        let handle = take_previous_vm_thread(&mut vm_thread_lock());
        if let Some(h) = handle {
            let _ = h.join();
        }
        assert!(!listen_in_progress());

        super::super::SERVER_STARTED.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(listen_in_progress(), "started flag must block listen");
        super::super::SERVER_STARTED.store(saved_started, std::sync::atomic::Ordering::SeqCst);
    }

    #[actix_web::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "test-only lock serializing VM thread slot tests across the awaited server run; no other task takes it"
    )]
    async fn test_bind_failure_joins_vm_thread_and_clears_running() {
        let _guard = VM_THREAD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Occupy a port so the actix bind fails after the VM thread
        // has spawned. The failure must still stop and join the VM
        // thread, clear the running flag, and keep job definitions
        // for a retry.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy a test port");
        let port = listener.local_addr().expect("listener addr").port();
        let running = Arc::new(Mutex::new(true));
        let lifecycle = Arc::new(Mutex::new(ServerLifecycle::Running));
        let job_registry = Arc::new(JobRegistry::new());
        let job_id = job_registry
            .register(None, 60, "job".to_string())
            .expect("under the job cap");
        let (_shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);

        let result = run_server(
            "127.0.0.1".to_string(),
            port,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            CorsConfig::default(),
            false,
            TlsConfig::default(),
            tokio::sync::broadcast::channel(10).0,
            Arc::new(DashMap::new()),
            Arc::new(DashMap::new()),
            Arc::new(DashMap::new()),
            Arc::new(DashMap::new()),
            Arc::new(Mutex::new(None)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            shutdown_rx,
            Arc::new(Mutex::new(VmPtr(std::ptr::null_mut()))),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::clone(&running),
            Arc::clone(&lifecycle),
            None,
            Arc::new(std::sync::atomic::AtomicUsize::new(1024)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            30_000,
            String::new(),
            None,
            false,
            100,
            1024,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(DashMap::new()),
            Arc::new(DashMap::new()),
            100,
            10,
            100,
            Arc::new(Mutex::new(false)),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(DashMap::new()),
            100,
            false,
            false,
            Arc::clone(&job_registry),
        )
        .await;

        assert!(result.is_err(), "bind on an occupied port must fail");
        assert!(!*running.lock(), "running flag must be cleared");
        assert!(
            matches!(*lifecycle.lock(), ServerLifecycle::Idle),
            "lifecycle must return to idle after teardown"
        );
        assert!(
            vm_thread_lock().is_none(),
            "VM thread must be stopped and joined after a bind failure"
        );
        assert!(
            job_registry.contains(job_id),
            "failed listen must keep job definitions"
        );
        drop(listener);
    }

    #[test]
    fn test_collect_vm_work_caps_receives_per_iteration() {
        // Under load the drain must stop at the cap and dispatch
        // instead of refilling forever as workers free channel slots.
        let (_http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(512);
        for i in 0..300u64 {
            tx.try_send(VmWork::Job {
                handler_name: "job".to_string(),
                job_id: i + 1,
                done_tx: None,
            })
            .expect("test channel holds 300 items");
        }
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        let (batch, shutdown) =
            collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
                .expect("channel open");
        assert!(batch.is_empty(), "job work goes to the backlog");
        assert!(!shutdown);
        assert_eq!(backlog.len(), WS_BACKLOG_CAP);

        // The backlog is at its bound, so the next iteration
        // leaves the rest in the channel instead of growing the
        // queue past the bound.
        let (batch, shutdown) =
            collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
                .expect("channel open");
        assert!(batch.is_empty());
        assert!(!shutdown);
        assert_eq!(backlog.len(), WS_BACKLOG_CAP);
    }

    #[test]
    fn test_collect_vm_work_backlog_cap_applies_backpressure() {
        // Sustained job input must not pile up past the backlog
        // bound: items beyond it stay in the channel, and space
        // freed by dispatching is refilled on the next drain.
        let (_http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(512);
        for i in 0..300u64 {
            tx.try_send(VmWork::Job {
                handler_name: "job".to_string(),
                job_id: i + 1,
                done_tx: None,
            })
            .expect("test channel holds 300 items");
        }
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
            .expect("channel open");
        assert_eq!(backlog.len(), WS_BACKLOG_CAP);
        // The remaining items are still in the channel, in order.
        assert!(
            matches!(rx.try_recv(), Ok(VmWork::Job { job_id: 257, .. })),
            "items past the backlog bound stay in the channel"
        );
        // Put that item back is not possible on a channel, so
        // account for it: 43 items remain queued behind it.
        // Dispatching a few backlog items frees room, and the next
        // drain refills the backlog to the bound from the channel.
        for _ in 0..8 {
            backlog.pop_front().expect("backlog holds items");
        }
        collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
            .expect("channel open");
        assert_eq!(backlog.len(), WS_BACKLOG_CAP);
    }

    #[test]
    fn test_collect_vm_work_http_flows_when_backlog_full() {
        // A full deferred backlog must not delay HTTP collection:
        // HTTP requests travel on their own channel and are
        // collected every iteration.
        let (http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(512);
        for i in 0..300u64 {
            tx.try_send(VmWork::Job {
                handler_name: "job".to_string(),
                job_id: i + 1,
                done_tx: None,
            })
            .expect("test channel holds 300 items");
        }
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
            .expect("channel open");
        assert_eq!(backlog.len(), WS_BACKLOG_CAP, "backlog is full");

        let (response_tx, _response_rx) = tokio::sync::oneshot::channel();
        http_tx
            .try_send(VmWork::Http {
                ctx: RequestContext {
                    id: 1,
                    request_id: "req-1".to_string(),
                    method: "GET".to_string(),
                    path: "/".to_string(),
                    uri: "/".to_string(),
                    params: HashMap::new(),
                    query: std::sync::OnceLock::new(),
                    form: HashMap::new(),
                    headers: actix_web::http::header::HeaderMap::new(),
                    cookie_header: String::new(),
                    body: Vec::new(),
                    handler_name: "h".to_string(),
                    files: Vec::new(),
                    session_id: String::new(),
                    peer_addr: "127.0.0.1".to_string(),
                    client_ip: "127.0.0.1".to_string(),
                },
                meta: Arc::new(RouteMeta {
                    handler_name: "h".to_string(),
                    constraints: Vec::new(),
                    rate_limit: None,
                    before_middleware: Vec::new(),
                    after_middleware: Vec::new(),
                    limiter: std::sync::OnceLock::new(),
                    body_validator: None,
                    params_validator: None,
                }),
                response_tx,
            })
            .expect("send http");
        let (batch, shutdown) =
            collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
                .expect("channel open");
        assert!(!shutdown);
        assert_eq!(batch.len(), 1, "http is collected despite the full backlog");
        assert_eq!(backlog.len(), WS_BACKLOG_CAP, "backlog stays at its bound");
    }

    #[test]
    fn test_collect_vm_work_reports_shutdown_and_stops_draining() {
        let (_http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 1,
            done_tx: None,
        })
        .expect("send job");
        tx.try_send(VmWork::Shutdown).expect("send shutdown");
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 2,
            done_tx: None,
        })
        .expect("send job after shutdown");
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        let (batch, shutdown) =
            collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
                .expect("channel open");
        assert!(batch.is_empty());
        assert!(shutdown, "shutdown must be reported to the loop");
        assert_eq!(backlog.len(), 1, "work after shutdown stays queued");
        assert!(
            matches!(rx.try_recv(), Ok(VmWork::Job { job_id: 2, .. })),
            "drain must stop at shutdown"
        );
    }

    #[test]
    fn test_collect_vm_work_closed_channel_returns_none() {
        let (http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        drop(http_tx);
        drop(tx);
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        assert!(collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new()).is_none());
    }

    #[test]
    fn test_collect_vm_work_wakes_on_notify() {
        // With both channels empty the collector must block, then
        // return promptly when a sender enqueues and notifies,
        // instead of waiting for a polling interval. The idle wait
        // here is far longer than the two-second assertion below,
        // so the fallback poll cannot stand in for a missed
        // wakeup: if notify fails to wake the collector, the
        // assertion times out instead of passing late. The
        // producer waits for the collector to signal it entered
        // the idle wait, after observing both queues empty, before
        // enqueueing: a fixed sleep lets the job land before the
        // collector starts, and then the first channel read finds
        // it and the test passes without the wakeup ever being
        // exercised.
        let (_http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let wakeup = Arc::new(VmWakeup::new());
        let (result_tx, result_rx) = std::sync::mpsc::channel::<(usize, bool)>();
        let (idle_tx, idle_rx) = std::sync::mpsc::channel::<()>();
        let thread_wakeup = Arc::clone(&wakeup);
        let handle = std::thread::spawn(move || {
            let mut backlog: VecDeque<VmWork> = VecDeque::new();
            let collected = collect_vm_work_with_idle_wait(
                &mut http_rx,
                &mut rx,
                &mut backlog,
                &thread_wakeup,
                Duration::from_secs(10),
                &mut || {
                    let _ = idle_tx.send(());
                },
            )
            .expect("channel open");
            let _ = result_tx.send((backlog.len(), collected.1));
        });

        // The collector observed both queues empty and is blocked
        // in its wait before anything is enqueued.
        idle_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("collector must reach its idle wait");
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 1,
            done_tx: None,
        })
        .expect("send job");
        wakeup.notify();

        let (backlog_len, shutdown) = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("collector must wake on notify");
        assert_eq!(backlog_len, 1, "notified work must be collected");
        assert!(!shutdown);
        handle.join().expect("collector thread");
    }

    #[test]
    fn test_drain_deferred_on_shutdown_delivers_queued_work() {
        // Everything already accepted (backlog plus channel) is
        // dispatched during the shutdown drain, in order, instead
        // of only the normal per-iteration budget.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        for job_id in 1..=3u64 {
            backlog.push_back(VmWork::Job {
                handler_name: "job".to_string(),
                job_id,
                done_tx: None,
            });
        }
        for job_id in 4..=5u64 {
            tx.try_send(VmWork::Job {
                handler_name: "job".to_string(),
                job_id,
                done_tx: None,
            })
            .expect("send job");
        }
        drop(tx);

        let mut dispatched_ids: Vec<u64> = Vec::new();
        let dispatched = drain_deferred_on_shutdown(
            &mut rx,
            &mut backlog,
            &VmWakeup::new(),
            DrainLimits {
                deadline: std::time::Instant::now() + Duration::from_secs(5),
                grace: SHUTDOWN_DRAIN_GRACE,
                cap: SHUTDOWN_DRAIN_CAP,
            },
            &mut |work| {
                if let VmWork::Job { job_id, .. } = work {
                    dispatched_ids.push(job_id);
                }
            },
            &mut || {},
        );
        assert_eq!(dispatched, 5);
        assert_eq!(dispatched_ids, vec![1, 2, 3, 4, 5]);
        assert!(backlog.is_empty(), "drain must empty the backlog");
    }

    #[test]
    fn test_drain_deferred_on_shutdown_respects_cap_and_deadline() {
        let (_tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        for job_id in 1..=10u64 {
            backlog.push_back(VmWork::Job {
                handler_name: "job".to_string(),
                job_id,
                done_tx: None,
            });
        }

        // The cap stops the drain and leaves the rest queued.
        let mut count = 0usize;
        let dispatched = drain_deferred_on_shutdown(
            &mut rx,
            &mut backlog,
            &VmWakeup::new(),
            DrainLimits {
                deadline: std::time::Instant::now() + Duration::from_secs(5),
                grace: SHUTDOWN_DRAIN_GRACE,
                cap: 3,
            },
            &mut |_| count += 1,
            &mut || {},
        );
        assert_eq!(dispatched, 3);
        assert_eq!(count, 3);
        assert_eq!(backlog.len(), 7, "items past the cap stay queued");

        // A passed deadline dispatches nothing further.
        let dispatched = drain_deferred_on_shutdown(
            &mut rx,
            &mut backlog,
            &VmWakeup::new(),
            DrainLimits {
                deadline: std::time::Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .expect("one second before now exists"),
                grace: SHUTDOWN_DRAIN_GRACE,
                cap: SHUTDOWN_DRAIN_CAP,
            },
            &mut |_| count += 1,
            &mut || {},
        );
        assert_eq!(dispatched, 0);
        assert_eq!(count, 3);
        assert_eq!(backlog.len(), 7);
    }

    #[test]
    fn test_drain_deferred_on_shutdown_catches_late_enqueue() {
        // Work enqueued while the drain is already running (a
        // disconnect event queued as sockets close) is still
        // delivered: the drain waits one grace period on the
        // wakeup instead of exiting at the first empty read. The
        // test waits for the drain to signal it reached the grace
        // wait before enqueueing, so the job cannot land before
        // the first queue read and pass as already-queued work.
        // The drain here runs with a two-second test grace window
        // instead of the 50 ms production window, so the enqueue
        // step after the grace signal cannot race the window end
        // under load: a pause over 50 ms would otherwise let the
        // drain exit before the job lands and fail the test for
        // scheduling reasons, not for a missed enqueue.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let wakeup = Arc::new(VmWakeup::new());
        let thread_wakeup = Arc::clone(&wakeup);
        let (grace_tx, grace_rx) = std::sync::mpsc::channel::<()>();
        let (result_tx, result_rx) = std::sync::mpsc::channel::<usize>();
        let handle = std::thread::spawn(move || {
            let mut backlog: VecDeque<VmWork> = VecDeque::new();
            let dispatched = drain_deferred_on_shutdown(
                &mut rx,
                &mut backlog,
                &thread_wakeup,
                DrainLimits {
                    deadline: std::time::Instant::now() + Duration::from_secs(5),
                    grace: Duration::from_secs(2),
                    cap: SHUTDOWN_DRAIN_CAP,
                },
                &mut |_| {},
                &mut || {
                    let _ = grace_tx.send(());
                },
            );
            let _ = result_tx.send(dispatched);
        });

        grace_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must reach its grace wait");
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 1,
            done_tx: None,
        })
        .expect("send job");
        wakeup.notify();
        drop(tx);

        let dispatched = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must finish");
        handle.join().expect("drain thread");
        assert_eq!(
            dispatched, 1,
            "late enqueue inside the grace window must be delivered"
        );
    }

    #[test]
    fn test_drain_deferred_on_shutdown_empty_wakeup_does_not_end_grace() {
        // A wakeup that carries no deferred work must not end the
        // grace window: the shared wakeup also fires for HTTP
        // enqueues and job ticks, so an unrelated notify can land
        // while the drain waits. Work enqueued later in the same
        // window is still delivered.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let wakeup = Arc::new(VmWakeup::new());
        let thread_wakeup = Arc::clone(&wakeup);
        let (grace_tx, grace_rx) = std::sync::mpsc::channel::<()>();
        let (result_tx, result_rx) = std::sync::mpsc::channel::<usize>();
        let handle = std::thread::spawn(move || {
            let mut backlog: VecDeque<VmWork> = VecDeque::new();
            // The bare notify is issued here, on the drain thread
            // itself, on the first grace entry: the drain is
            // running at that point, so the notify cannot miss the
            // two-second test grace window. Issuing it from the
            // test thread after the first signal leaves the same
            // scheduling gap the old 15 ms sleep had: a pause over
            // the window lets the drain exit before the notify
            // lands, and the second signal never comes.
            let mut bare_notified = false;
            let dispatched = drain_deferred_on_shutdown(
                &mut rx,
                &mut backlog,
                &thread_wakeup,
                DrainLimits {
                    deadline: std::time::Instant::now() + Duration::from_secs(5),
                    grace: Duration::from_secs(2),
                    cap: SHUTDOWN_DRAIN_CAP,
                },
                &mut |_| {},
                &mut || {
                    let _ = grace_tx.send(());
                    if !bare_notified {
                        bare_notified = true;
                        thread_wakeup.notify();
                    }
                },
            );
            let _ = result_tx.send(dispatched);
        });

        grace_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must reach its grace wait");
        // The hook already sent the bare notify with nothing
        // enqueued, as an unrelated producer would cause. Wait for
        // the drain to signal it re-entered the grace wait: that
        // proves the empty wakeup did not end the window, and the
        // job below still lands inside it.
        grace_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must re-enter its grace wait after the empty wakeup");
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 1,
            done_tx: None,
        })
        .expect("send job");
        wakeup.notify();
        drop(tx);

        let dispatched = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must finish");
        handle.join().expect("drain thread");
        assert_eq!(
            dispatched, 1,
            "work arriving after an empty wakeup but inside the grace window must be delivered"
        );
    }

    #[test]
    fn test_drain_deferred_on_shutdown_stale_pending_does_not_skip_grace() {
        // A pending flag left set by the last collect (it returns
        // early with work present without waiting) must not make
        // the grace wait return at once and drop a late enqueue.
        // The test waits for the drain to signal it reached the
        // grace wait, which proves the stale flag was cleared,
        // before enqueueing. The drain runs with a two-second
        // test grace window, as in the late-enqueue test, so the
        // enqueue after the signal cannot race the window end.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let wakeup = Arc::new(VmWakeup::new());
        // Pre-seed a stale flag: a notify with no wait, as
        // the shutdown notify leaves behind when collect
        // returns with the shutdown signal.
        wakeup.notify();
        let thread_wakeup = Arc::clone(&wakeup);
        let (grace_tx, grace_rx) = std::sync::mpsc::channel::<()>();
        let (result_tx, result_rx) = std::sync::mpsc::channel::<usize>();
        let handle = std::thread::spawn(move || {
            let mut backlog: VecDeque<VmWork> = VecDeque::new();
            let dispatched = drain_deferred_on_shutdown(
                &mut rx,
                &mut backlog,
                &thread_wakeup,
                DrainLimits {
                    deadline: std::time::Instant::now() + Duration::from_secs(5),
                    grace: Duration::from_secs(2),
                    cap: SHUTDOWN_DRAIN_CAP,
                },
                &mut |_| {},
                &mut || {
                    let _ = grace_tx.send(());
                },
            );
            let _ = result_tx.send(dispatched);
        });

        grace_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must reach its grace wait");
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 1,
            done_tx: None,
        })
        .expect("send job");
        wakeup.notify();
        drop(tx);

        let dispatched = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must finish");
        handle.join().expect("drain thread");
        assert_eq!(
            dispatched, 1,
            "late enqueue must be delivered despite a stale wakeup flag"
        );
    }

    #[test]
    fn test_drain_deferred_on_shutdown_grace_window_expiry_ends_drain() {
        // The distinct expiry case, kept separate from the
        // late-enqueue tests: with nothing enqueued, the drain
        // ends when the grace window runs out, not when the
        // five-second deadline runs out. This pins the window
        // itself as the exit, so a drain that waited out the
        // deadline instead would fail the elapsed bound below.
        // The channel stays open here, so a closed channel
        // cannot end the drain early and stand in for expiry.
        let (_tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let wakeup = Arc::new(VmWakeup::new());
        let thread_wakeup = Arc::clone(&wakeup);
        let (grace_tx, grace_rx) = std::sync::mpsc::channel::<()>();
        let (result_tx, result_rx) = std::sync::mpsc::channel::<usize>();
        let handle = std::thread::spawn(move || {
            let mut backlog: VecDeque<VmWork> = VecDeque::new();
            let dispatched = drain_deferred_on_shutdown(
                &mut rx,
                &mut backlog,
                &thread_wakeup,
                DrainLimits {
                    deadline: std::time::Instant::now() + Duration::from_secs(5),
                    grace: SHUTDOWN_DRAIN_GRACE,
                    cap: SHUTDOWN_DRAIN_CAP,
                },
                &mut |_| {},
                &mut || {
                    let _ = grace_tx.send(());
                },
            );
            let _ = result_tx.send(dispatched);
        });

        let start = std::time::Instant::now();
        grace_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must reach its grace wait");
        let dispatched = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain must finish after its grace window");
        let elapsed = start.elapsed();
        handle.join().expect("drain thread");
        assert_eq!(dispatched, 0, "nothing enqueued means nothing dispatched");
        assert!(
            elapsed >= Duration::from_millis(40),
            "drain must wait out its grace window, took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "drain must end at grace expiry, not at its deadline, took {elapsed:?}"
        );
    }

    #[test]
    fn test_collect_vm_work_splits_http_batch_from_backlog() {
        let (http_tx, mut http_rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VmWork>(16);
        let (response_tx, _response_rx) = tokio::sync::oneshot::channel();
        let ctx = RequestContext {
            id: 1,
            request_id: "req-1".to_string(),
            method: "GET".to_string(),
            path: "/".to_string(),
            uri: "/".to_string(),
            params: HashMap::new(),
            query: std::sync::OnceLock::new(),
            form: HashMap::new(),
            headers: actix_web::http::header::HeaderMap::new(),
            cookie_header: String::new(),
            body: Vec::new(),
            handler_name: "h".to_string(),
            files: Vec::new(),
            session_id: String::new(),
            peer_addr: "127.0.0.1".to_string(),
            client_ip: "127.0.0.1".to_string(),
        };
        let meta = Arc::new(RouteMeta {
            handler_name: "h".to_string(),
            constraints: Vec::new(),
            rate_limit: None,
            before_middleware: Vec::new(),
            after_middleware: Vec::new(),
            limiter: std::sync::OnceLock::new(),
            body_validator: None,
            params_validator: None,
        });
        http_tx
            .try_send(VmWork::Http {
                ctx,
                meta,
                response_tx,
            })
            .expect("send http");
        tx.try_send(VmWork::Job {
            handler_name: "job".to_string(),
            job_id: 1,
            done_tx: None,
        })
        .expect("send job");
        let mut backlog: VecDeque<VmWork> = VecDeque::new();
        let (batch, shutdown) =
            collect_vm_work(&mut http_rx, &mut rx, &mut backlog, &VmWakeup::new())
                .expect("channel open");
        assert!(!shutdown);
        assert_eq!(batch.len(), 1, "http work forms the batch");
        assert_eq!(backlog.len(), 1, "job work waits in the backlog");
    }

    #[actix_web::test]
    async fn test_wait_for_ws_disconnects_returns_when_clients_leave() {
        // The wait signals every reader to stop, then returns as
        // soon as the last client record goes away, instead of
        // waiting out its deadline.
        let abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>> =
            Arc::new(DashMap::new());
        let clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>> =
            Arc::new(DashMap::new());
        let (abort_tx, _) = tokio::sync::broadcast::channel::<()>(1);
        let mut abort_rx = abort_tx.subscribe();
        abort_signals.insert("c1".to_string(), abort_tx);
        let (client_tx, _client_rx) = tokio::sync::mpsc::channel::<WsOutMessage>(1);
        clients.insert("c1".to_string(), client_tx);

        let clients_for_task = Arc::clone(&clients);
        let abort_for_task = Arc::clone(&abort_signals);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            // Reader cleanup removes both records, client first
            // then abort signal, only after the disconnect step.
            clients_for_task.remove("c1");
            abort_for_task.remove("c1");
        });

        let start = std::time::Instant::now();
        wait_for_ws_disconnects(
            &abort_signals,
            &clients,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "wait must return when clients leave, not at its deadline"
        );
        assert_eq!(
            abort_rx.try_recv().expect("abort must be signalled"),
            (),
            "every tracked reader must get the stop signal"
        );
        assert!(clients.is_empty(), "client record must be gone");
    }

    #[actix_web::test]
    async fn test_wait_for_ws_disconnects_waits_for_close_requested_reader() {
        // A client closed through the close API has no client
        // record left: the close call removes it before the reader
        // produces its disconnect event. The abort signal record
        // stays until reader cleanup finishes, so the wait must
        // follow that record and return only after the reader is
        // done, not at once on the empty client map.
        let abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>> =
            Arc::new(DashMap::new());
        let clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>> =
            Arc::new(DashMap::new());
        let (abort_tx, _) = tokio::sync::broadcast::channel::<()>(1);
        let mut abort_rx = abort_tx.subscribe();
        abort_signals.insert("c1".to_string(), abort_tx);

        let abort_for_task = Arc::clone(&abort_signals);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            abort_for_task.remove("c1");
        });

        let start = std::time::Instant::now();
        wait_for_ws_disconnects(
            &abort_signals,
            &clients,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40),
            "wait must not return before the close-requested reader finishes, took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "wait must return when the reader finishes, not at its deadline, took {elapsed:?}"
        );
        assert!(
            abort_signals.is_empty(),
            "reader record must be gone when the wait returns"
        );
        assert_eq!(
            abort_rx.try_recv().expect("abort must be signalled"),
            (),
            "the close-requested reader must get the stop signal"
        );
    }

    #[actix_web::test]
    async fn test_wait_for_ws_disconnects_signals_client_admitted_during_wait() {
        // A client admitted after the wait starts must still get
        // the stop signal: admission inserts into the abort map
        // with no gate against shutdown, so a snapshot taken at
        // entry can miss it. The wait keeps one client present
        // from the start so it is inside its loop when the second
        // client arrives; a one-time snapshot would leave the
        // late client unsignalled even though the wait sees its
        // record and only returns after both readers finish.
        let abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>> =
            Arc::new(DashMap::new());
        let clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>> =
            Arc::new(DashMap::new());
        let (abort_tx, _) = tokio::sync::broadcast::channel::<()>(1);
        let mut first_rx = abort_tx.subscribe();
        abort_signals.insert("c1".to_string(), abort_tx);
        let (client_tx, _client_rx) = tokio::sync::mpsc::channel::<WsOutMessage>(1);
        clients.insert("c1".to_string(), client_tx);

        let abort_for_task = Arc::clone(&abort_signals);
        let clients_for_task = Arc::clone(&clients);
        let late_rx = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let (late_tx, _) = tokio::sync::broadcast::channel::<()>(1);
            let late_rx = late_tx.subscribe();
            abort_for_task.insert("c2".to_string(), late_tx);
            let (late_client_tx, _late_client_rx) = tokio::sync::mpsc::channel::<WsOutMessage>(1);
            clients_for_task.insert("c2".to_string(), late_client_tx);
            tokio::time::sleep(Duration::from_millis(60)).await;
            abort_for_task.remove("c2");
            clients_for_task.remove("c2");
            late_rx
        });
        let abort_for_task = Arc::clone(&abort_signals);
        let clients_for_task = Arc::clone(&clients);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            abort_for_task.remove("c1");
            clients_for_task.remove("c1");
        });

        let start = std::time::Instant::now();
        wait_for_ws_disconnects(
            &abort_signals,
            &clients,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "wait must return when the readers finish, not at its deadline, took {elapsed:?}"
        );
        assert_eq!(
            first_rx.try_recv().expect("abort must be signalled"),
            (),
            "the client present at entry must get the stop signal"
        );
        let mut late_rx = late_rx.await.expect("admission task");
        assert_eq!(
            late_rx.try_recv().expect("abort must be signalled"),
            (),
            "the client admitted during the wait must get the stop signal"
        );
    }

    #[actix_web::test]
    async fn test_wait_for_ws_disconnects_gives_up_at_deadline() {
        // A client record that never goes away must not pin
        // shutdown: the wait ends at its deadline.
        let abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>> =
            Arc::new(DashMap::new());
        let clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>> =
            Arc::new(DashMap::new());
        let (abort_tx, _) = tokio::sync::broadcast::channel::<()>(1);
        abort_signals.insert("c1".to_string(), abort_tx);
        let (client_tx, _client_rx) = tokio::sync::mpsc::channel::<WsOutMessage>(1);
        clients.insert("c1".to_string(), client_tx);

        let start = std::time::Instant::now();
        wait_for_ws_disconnects(
            &abort_signals,
            &clients,
            std::time::Instant::now() + Duration::from_millis(100),
        )
        .await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "wait must give up near its deadline, took {elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(100),
            "wait must not return before its deadline, took {elapsed:?}"
        );
    }

    #[test]
    fn test_take_previous_vm_thread_invariant() {
        let mut slot: Option<std::thread::JoinHandle<()>> = None;
        let first = take_previous_vm_thread(&mut slot);
        assert!(first.is_none());
        let thread = std::thread::spawn(|| {});
        slot = Some(thread);
        let taken = take_previous_vm_thread(&mut slot);
        assert!(taken.is_some());
        assert!(take_previous_vm_thread(&mut slot).is_none());
    }

    #[actix_web::test]
    async fn test_sse_wildcard_route_matches_nested_path() {
        // SSE routes store the converted actix pattern, like HTTP
        // routes. Registering must use it as-is: converting again
        // mangles {tail:.*} into a pattern that matches nothing.
        let pattern = "/events/{tail:.*}".to_string();
        let mut state = build_test_app_state();
        state.sse_routes = vec![SseRouteDefinition {
            path: pattern.clone(),
            handler_name: "sse".into(),
            filter_params: false,
        }];
        state
            .sse_broadcast_channels
            .lock()
            .insert(pattern.clone(), tokio::sync::broadcast::channel(10).0);
        let sse_routes = state.sse_routes.clone();
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(web::Data::new(state)),
            &[],
            &[],
            &[],
            &sse_routes,
            &[],
            &None,
        ))
        .await;

        let req = aw_test::TestRequest::get()
            .uri("/events/foo/bar")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "wildcard SSE route must match");
    }

    #[actix_web::test]
    async fn test_integration_get_route() {
        let routes = vec![RouteDefinition {
            method: "GET".into(),
            path: "/users/{id}".into(),
            handler_name: "get_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![("id".into(), r"^\d+$".into())],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/users/123").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["handler"], "test_handler");
        assert_eq!(body["path_params"]["id"], "123");
    }

    #[actix_web::test]
    async fn test_catch_all_registered_after_framework_endpoints() {
        // Catch-all listed FIRST to prove registration order, not input
        // order, decides precedence.
        let routes = vec![
            RouteDefinition {
                method: "GET".into(),
                path: "/{_:.*}".into(),
                handler_name: "spa_fallback".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: None,
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
            RouteDefinition {
                method: "GET".into(),
                path: "/files/{path:.*}".into(),
                handler_name: "serve_file".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: None,
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
        ];
        let spec = r#"{"openapi":"3.1.0","info":{"title":"Bolt API","version":"1.0.0"}}"#;

        let route_metas = build_route_metas(&routes).expect("test routes have valid schemas");
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &routes,
            &route_metas,
            &[],
            &[],
            &[],
            &Some(spec.to_string()),
        ))
        .await;

        // Framework endpoints win over the catch-all.
        let req = aw_test::TestRequest::get().uri("/docs").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 302);

        let req = aw_test::TestRequest::get()
            .uri("/openapi.json")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["info"]["title"], "Bolt API");

        // The catch-all still handles non-framework paths. It dispatches to
        // the VM, which is absent in tests (its receiver is dropped), so the
        // send fails and the handler yields 503 ServiceUnavailable — proving
        // the catch-all matched rather than a framework endpoint. (Only a
        // genuine deadline expiry yields 504 Gateway Timeout.)
        let req = aw_test::TestRequest::get()
            .uri("/anything/else")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 503);

        let req = aw_test::TestRequest::get().uri("/files/a/b").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 503);
    }

    #[actix_web::test]
    async fn test_first_segment_param_registered_after_framework_endpoints() {
        // A first-segment parameter route matches single-segment
        // framework paths, so it must not shadow them even when it
        // is listed first.
        let routes = vec![RouteDefinition {
            method: "GET".into(),
            path: "/{id}".into(),
            handler_name: "by_id".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];
        let spec = r#"{"openapi":"3.1.0","info":{"title":"Bolt API","version":"1.0.0"}}"#;

        let route_metas = build_route_metas(&routes).expect("test routes have valid schemas");
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &routes,
            &route_metas,
            &[],
            &[],
            &[],
            &Some(spec.to_string()),
        ))
        .await;

        // Framework endpoints win over the parameter route.
        let req = aw_test::TestRequest::get().uri("/docs").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 302);

        let req = aw_test::TestRequest::get()
            .uri("/openapi.json")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);

        // The parameter route still handles other single-segment
        // paths. It dispatches to the VM, which is absent in tests,
        // so the handler yields 503, proving the route matched.
        let req = aw_test::TestRequest::get().uri("/123").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 503);
    }

    #[actix_web::test]
    async fn test_integration_post_route_with_query() {
        let routes = vec![RouteDefinition {
            method: "POST".into(),
            path: "/search".into(),
            handler_name: "do_search".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::post()
            .uri("/search?q=rust&limit=10")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["query"]["q"], "rust");
        assert_eq!(body["query"]["limit"], "10");
    }

    #[actix_web::test]
    async fn test_integration_delete_route() {
        let routes = vec![RouteDefinition {
            method: "DELETE".into(),
            path: "/users/{id}".into(),
            handler_name: "delete_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::delete().uri("/users/42").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["path_params"]["id"], "42");
    }

    #[actix_web::test]
    async fn test_integration_multiple_routes() {
        let routes = vec![
            RouteDefinition {
                method: "GET".into(),
                path: "/users".into(),
                handler_name: "list_users".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: None,
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
            RouteDefinition {
                method: "POST".into(),
                path: "/users".into(),
                handler_name: "create_user".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: None,
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
            RouteDefinition {
                method: "GET".into(),
                path: "/users/{id}".into(),
                handler_name: "get_user".into(),
                description: None,
                tags: vec![],
                constraints: vec![("id".into(), r"^\d+$".into())],
                rate_limit: None,
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
        ];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/users").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        let req = aw_test::TestRequest::post().uri("/users").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        let req = aw_test::TestRequest::get().uri("/users/123").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        let req = aw_test::TestRequest::get().uri("/users/abc").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400);
    }

    #[actix_web::test]
    async fn test_integration_404_unknown_route() {
        let routes = vec![RouteDefinition {
            method: "GET".into(),
            path: "/known".into(),
            handler_name: "known".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/unknown").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert_eq!(resp.status(), 404);
    }
}
