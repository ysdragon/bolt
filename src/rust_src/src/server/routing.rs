// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Route definitions, registration, and app factory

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
    reason = "Ring C ABI entry points emit diagnostics directly; no logging facade is a dependency"
)]
// Ring's C ABI delivers all numbers as f64. Setters range-validate where the
// domain requires it (rate limits, JWT TTL, SSE cap, timeouts); the remaining
// casts are lossless widening or saturating f64→int conversions whose
// semantics are part of the established C ABI contract.
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "Ring f64 ABI boundary: domain values are range-checked at setters; other casts are widening or documented saturating conversions"
)]

use actix_web::{HttpRequest, HttpResponse, web};
use governor::{Quota, RateLimiter};
use ring_lang_rs::{
    ring_api_getcpointer, ring_check_cpointer, ring_check_paracount, ring_check_string, ring_error,
    ring_get_string, ring_ret_number,
};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::{
    AppState, HttpServer, SseRouteDefinition, StaticRoute, WsRouteDefinition, check_openapi_ip,
    compile_json_schema, handle_request, is_ip_allowed, parse_client_ip, resolve_client_ip,
};
use crate::HTTP_SERVER_TYPE;

/// Route definition
#[derive(Debug, Clone)]
pub struct RouteDefinition {
    /// Method.
    pub method: String,
    /// Path.
    pub path: String,
    /// Handler name.
    pub handler_name: String,
    /// Description.
    pub description: Option<String>,
    /// Tags.
    pub tags: Vec<String>,
    /// Constraints.
    pub constraints: Vec<(String, String)>,
    /// Rate limit.
    pub rate_limit: Option<(u64, u64)>,
    /// Before middleware.
    pub before_middleware: Vec<String>,
    /// After middleware.
    pub after_middleware: Vec<String>,
    /// JSON Schema text for the request body, validated at registration.
    pub body_schema: Option<String>,
    /// JSON Schema text for path and query params, validated at registration.
    pub params_schema: Option<String>,
    /// Response schemas as `(status, schema text)` pairs, for the
    /// generated `OpenAPI` document. Not enforced at runtime.
    pub response_schemas: Vec<(u16, String)>,
}

/// Per-route metadata computed once at listen time and shared with every
/// request through an `Arc`.
///
/// The hot path used to scan `AppState::routes` three times per request (route
/// constraints, route rate limit, and middleware in the VM thread) and to
/// re-lock a global regex cache. This type carries the precomputed form so a
/// request only needs the `Arc` it was registered with.
pub(crate) struct RouteMeta {
    /// Handler function name in the Ring VM.
    pub handler_name: String,
    /// Constraints with their regexes compiled once at startup. Invalid
    /// patterns are replaced with `^$` (fail closed) after a warning.
    pub constraints: Vec<(String, regex::Regex)>,
    /// Optional `(max_requests, window_seconds)` rate limit.
    pub rate_limit: Option<(u64, u64)>,
    /// Per-route before middleware.
    pub before_middleware: Vec<String>,
    /// Per-route after middleware.
    pub after_middleware: Vec<String>,
    /// Keyed limiter, created lazily on the first rate-limited request.
    /// It owns the governor quota, the admitted-key record, the
    /// sweep counter, and the admission lock, so no caller touches
    /// those pieces separately.
    pub limiter: OnceLock<Arc<RouteLimiter>>,
    /// Compiled validator for the request body, when the route declares one.
    pub body_validator: Option<jsonschema::Validator>,
    /// Compiled validator for path and query params, when declared.
    pub params_validator: Option<jsonschema::Validator>,
}

/// Most validation error details returned to a client in one response.
/// A schema with many failing rules must not produce an unbounded body.
pub(crate) const MAX_VALIDATION_DETAILS: usize = 20;

/// Most combinations of repeated query values validated per request.
///
/// A handler can observe any combination of one value per repeated
/// key, so each combination is checked as a full params object. The
/// count grows as the product of the per-key value counts, which an
/// attacker controls, so it is capped: 256 covers generous real
/// requests (eight keys with two values each, or one key with 256
/// values) while bounding the schema evaluations per request. Past
/// the cap the request fails closed instead of skipping checks.
pub(crate) const MAX_PARAM_COMBINATIONS: usize = 256;

impl RouteMeta {
    fn from_definition(route: &RouteDefinition) -> Result<Self, String> {
        let constraints = route
            .constraints
            .iter()
            .map(|(param, pattern)| {
                let compiled = regex::Regex::new(pattern).unwrap_or_else(|err| {
                    eprintln!(
                        "[bolt] invalid constraint regex for '{param}' on route '{}': {err}; \
                         all values will be rejected",
                        route.path
                    );
                    // Fail closed: the old per-request path also fell back to
                    // a never-matching pattern.
                    regex::Regex::new("^$").expect("literal fallback regex always compiles")
                });
                (param.clone(), compiled)
            })
            .collect();

        // Schemas are validated again here even though registration checks
        // them: a route built without going through the Ring registration
        // functions must still fail fast at startup, not at first request.
        let body_validator = route
            .body_schema
            .as_deref()
            .map(|text| {
                compile_json_schema(text)
                    .map_err(|e| format!("invalid body schema on route '{}': {e}", route.path))
            })
            .transpose()?;
        let params_validator = route
            .params_schema
            .as_deref()
            .map(|text| {
                compile_json_schema(text)
                    .map_err(|e| format!("invalid params schema on route '{}': {e}", route.path))
            })
            .transpose()?;

        Ok(Self {
            handler_name: route.handler_name.clone(),
            constraints,
            rate_limit: route.rate_limit,
            before_middleware: route.before_middleware.clone(),
            after_middleware: route.after_middleware.clone(),
            limiter: OnceLock::new(),
            body_validator,
            params_validator,
        })
    }
}

/// Precompute metadata for every configured route. Order matches `routes`.
///
/// # Errors
///
/// Returns a message naming the route when a declared schema does not
/// compile, so the server refuses to start instead of serving a route
/// whose validation can never run.
pub(crate) fn build_route_metas(routes: &[RouteDefinition]) -> Result<Vec<Arc<RouteMeta>>, String> {
    // Middleware is attached by handler name, so every route that
    // shares a handler runs the same attachments. A route registered
    // after an attachment was made starts with an empty list even
    // though the attachment names its handler, so merge the lists
    // per handler here: the merged list keeps each name as many
    // times as the route that carries it most often (attachments
    // append without deduping, so a repeated name runs repeatedly),
    // in first-seen order across the routes in registration order.
    fn merged_by_handler(
        routes: &[RouteDefinition],
        pick: fn(&RouteDefinition) -> &[String],
    ) -> HashMap<String, Vec<String>> {
        let mut merged: HashMap<String, Vec<String>> = HashMap::new();
        for route in routes {
            let list = pick(route);
            let entry = merged.entry(route.handler_name.clone()).or_default();
            for name in list {
                let in_entry = entry.iter().filter(|seen| *seen == name).count();
                let in_route = list.iter().filter(|seen| *seen == name).count();
                if in_entry < in_route {
                    entry.push(name.clone());
                }
            }
        }
        merged
    }

    let before = merged_by_handler(routes, |route| &route.before_middleware);
    let after = merged_by_handler(routes, |route| &route.after_middleware);

    routes
        .iter()
        .map(|route| {
            let mut meta = RouteMeta::from_definition(route)?;
            if let Some(list) = before.get(&route.handler_name) {
                meta.before_middleware.clone_from(list);
            }
            if let Some(list) = after.get(&route.handler_name) {
                meta.after_middleware.clone_from(list);
            }
            Ok(Arc::new(meta))
        })
        .collect()
}

/// Validate a request against the schemas its route declares.
///
/// Returns the validation error details, capped at
/// [`MAX_VALIDATION_DETAILS`]; an empty vector means the request passes.
/// Routes without schemas always pass. The body must be JSON when a body
/// schema is declared; `body_bytes` is `None` for multipart requests,
/// whose body is form fields and files rather than JSON, so body
/// schemas do not apply to them. Params are checked as one object built
/// from the path params and the first value of each query key, all as
/// strings; a path param wins over a query key of the same name. Then
/// every combination of one value per repeated query key is checked
/// as a full object too, so a valid first value cannot smuggle an
/// invalid later one, or an invalid combination of later values from
/// different keys, past the schema to a handler that reads all
/// values. Checking full objects (rather than values on their own)
/// means cross-field rules such as `if`/`then`, `dependentSchemas`,
/// and a root-level `not` judge every value in the same context the
/// handler will see, and `$ref` into `$defs` or `definitions`,
/// `patternProperties`, and `additionalProperties` keep working for
/// repeated keys too. The combination count is capped at
/// [`MAX_PARAM_COMBINATIONS`]; past the cap the request fails closed
/// instead of skipping checks. A failure already reported for one
/// combination is not repeated when another combination trips the
/// same rule.
pub(crate) fn validate_route_schemas(
    meta: &RouteMeta,
    body_bytes: Option<&[u8]>,
    path_params: &HashMap<String, String>,
    query: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();

    if let (Some(validator), Some(body_bytes)) = (&meta.body_validator, body_bytes) {
        match serde_json::from_slice::<serde_json::Value>(body_bytes) {
            Ok(value) => {
                errors.extend(
                    validator
                        .iter_errors(&value)
                        .take(MAX_VALIDATION_DETAILS)
                        .map(|e| e.to_string()),
                );
            }
            Err(e) => errors.push(format!("invalid JSON body: {e}")),
        }
    }

    if let Some(validator) = &meta.params_validator {
        let mut merged = serde_json::Map::new();
        for (key, values) in query {
            if let Some(first) = values.first() {
                merged.insert(key.clone(), serde_json::Value::String(first.clone()));
            }
        }
        for (key, value) in path_params {
            merged.insert(key.clone(), serde_json::Value::String(value.clone()));
        }
        // Candidate values per query key: every distinct value a
        // handler can observe for that key. A key shadowed by a path
        // param also carries the path value, because the merged
        // object (and the handler's path view) uses it. Identical
        // repeats collapse: they would validate the same instance.
        let mut varying: Vec<(&String, Vec<&String>)> = Vec::new();
        let mut combinations: usize = 1;
        // Distinct values are tracked in a set so a key repeated
        // many times stays linear instead of rescanning a growing
        // list per value. The running product is updated as each
        // distinct value lands, and collection stops as soon as it
        // passes the cap: the request fails closed below either
        // way, so gathering the remaining candidates would only
        // waste work on a request that is already rejected. A
        // product of exactly the cap still validates.
        'collect: for (key, values) in query {
            let mut seen: HashSet<&String> = HashSet::new();
            let mut candidates: Vec<&String> = Vec::new();
            if let Some(path_value) = path_params.get(key) {
                seen.insert(path_value);
                candidates.push(path_value);
            }
            for value in values {
                if !seen.insert(value) {
                    continue;
                }
                let before = candidates.len();
                candidates.push(value);
                if before == 1 {
                    combinations = combinations.saturating_mul(2);
                } else if before > 1 {
                    combinations = combinations
                        .saturating_div(before)
                        .saturating_mul(before + 1);
                }
                if combinations > MAX_PARAM_COMBINATIONS {
                    break 'collect;
                }
            }
            if candidates.len() > 1 {
                varying.push((key, candidates));
            }
        }

        // Raw messages already reported, keyed by instance path so
        // distinct failures with identical text are not collapsed.
        let mut reported: Vec<(String, String)> = Vec::new();
        let merged_value = serde_json::Value::Object(merged.clone());
        collect_schema_errors(validator, &merged_value, &mut reported, &mut errors);

        if combinations > MAX_PARAM_COMBINATIONS {
            // Fail closed: checking only some combinations would let
            // a violating one through exactly when the request is
            // most hostile.
            errors.push(format!(
                "too many combinations of repeated query parameter values to validate \
                 (limit {MAX_PARAM_COMBINATIONS})"
            ));
        } else if !varying.is_empty() {
            // Validate every combination of one value per repeated
            // key as a full params object, so rules about
            // combinations of values from different keys judge every
            // pair (or triple) a handler can observe. The merged
            // object is the all-first-values combination; dedupe
            // keeps its failures from being reported twice.
            let mut instances = vec![merged];
            for (key, candidates) in &varying {
                let mut next = Vec::with_capacity(instances.len() * candidates.len());
                for base in &instances {
                    for candidate in candidates {
                        let mut instance = base.clone();
                        instance.insert(
                            (*key).clone(),
                            serde_json::Value::String((*candidate).clone()),
                        );
                        next.push(instance);
                    }
                }
                instances = next;
            }
            for instance in instances {
                if errors.len() >= MAX_VALIDATION_DETAILS {
                    break;
                }
                collect_schema_errors(
                    validator,
                    &serde_json::Value::Object(instance),
                    &mut reported,
                    &mut errors,
                );
            }
        }
    }

    errors.truncate(MAX_VALIDATION_DETAILS);
    errors
}

/// Validate one params object, appending failures not already
/// reported. Failures are deduped by instance path and message text.
fn collect_schema_errors(
    validator: &jsonschema::Validator,
    instance: &serde_json::Value,
    reported: &mut Vec<(String, String)>,
    errors: &mut Vec<String>,
) {
    for error in validator.iter_errors(instance).take(MAX_VALIDATION_DETAILS) {
        let message = error.to_string();
        let key = (error.instance_path().as_str().to_string(), message.clone());
        if !reported.contains(&key) {
            reported.push(key);
            errors.push(message);
        }
    }
}

/// Check a route's path-parameter constraints.
///
/// Regexes are precompiled at listen time (`RouteMeta`), so this runs without
/// scanning all routes, locking a cache, or allocating.
pub(crate) fn check_route_constraints(
    meta: &RouteMeta,
    params: &HashMap<String, String>,
) -> Option<String> {
    for (param_name, pattern) in &meta.constraints {
        if let Some(value) = params.get(param_name)
            && !pattern.is_match(value)
        {
            return Some(param_name.clone());
        }
    }
    None
}

/// Hard cap on distinct keys per route limiter. An attacker controlling many
/// source addresses (trivially with IPv6) could otherwise grow the limiter's
/// map without bound between cleanup ticks.
pub(crate) const MAX_LIMITER_KEYS: usize = 100_000;

/// How often a capacity miss triggers a stale-key sweep for its
/// own limiter: the first miss sweeps straight away, later misses
/// are amortized one sweep per 64 misses.
const LIMITER_SWEEP_EVERY: u64 = 64;

/// One keyed limiter per route, owning every piece of admission
/// state for that route.
///
/// The governor holds the per-key quota. `known_keys` is the
/// authoritative record of which keys are admitted, with the last
/// time each was seen; the capacity cap counts this record, never
/// the governor, because a governor entry can linger up to a full
/// window after its key stops being seen, and counting it would
/// deny a key whose quota has already replenished. The reverse
/// holds too: the sweep drops a governor entry as soon as its
/// quota has fully replenished, which can be well before the
/// window ends, so a tracked key can keep its cap slot for up
/// to one window after its last sighting even though its
/// governor entry is already gone. A slot frees at the next
/// sweep after a full window without a sighting, so the number
/// of slots held by keys with no governor entry is bounded by
/// the cap itself.
///
/// The governor keyed API cannot report whether a key is tracked
/// without creating an entry, so admission reads use
/// `known_keys` only. The sweep counter is per limiter, so a
/// busy route cannot spend another route's sweep opportunities.
/// The admission lock guards only the admission decision and
/// the sweep, never a quota check for a tracked key: a tracked
/// key reads and refreshes its own record and asks the governor
/// directly, both of which are safe to run concurrently, so a
/// hot route is never serialized on one lock. The lock keeps a
/// cap read and the slot reservation atomic, and keeps a sweep
/// from running mid-admission. A tracked check refreshes its key
/// with one atomic map lookup, so a sweep cannot split the
/// observation from the refresh: either the refresh lands first
/// and the sweep sees the fresh timestamp, or the sweep evicts
/// first and the check falls through to admission and its cap
/// check instead of re-inserting the key. The governor entry a
/// tracked check needs is either still there or recreated with
/// the same fully-replenished quota, so no quota decision changes.
pub(crate) struct RouteLimiter {
    governor: governor::DefaultKeyedRateLimiter<String>,
    known_keys: dashmap::DashMap<String, Instant>,
    sweep_counter: AtomicU64,
    admission_lock: parking_lot::Mutex<()>,
    window: Duration,
}

/// Build the per-route keyed limiter from `(max_requests, window_seconds)`.
pub(crate) fn build_route_limiter(max_req: u64, window_secs: u64) -> Arc<RouteLimiter> {
    let burst = NonZeroU32::new(max_req as u32)
        .unwrap_or_else(|| NonZeroU32::new(1).expect("one is non-zero"));
    let max_req_u32 = (max_req as u32).max(1);
    let window_nanos = Duration::from_secs(window_secs.max(1)).as_nanos();
    let period_nanos = (window_nanos / u128::from(max_req_u32)).max(1) as u64;
    let quota = Quota::with_period(Duration::from_nanos(period_nanos))
        .expect("period is clamped to at least one nanosecond")
        .allow_burst(burst);
    Arc::new(RouteLimiter {
        governor: RateLimiter::keyed(quota),
        known_keys: dashmap::DashMap::new(),
        sweep_counter: AtomicU64::new(0),
        admission_lock: parking_lot::Mutex::new(()),
        window: Duration::from_secs(window_secs.max(1)),
    })
}

impl RouteLimiter {
    /// Check one client key, honoring the tracked-key cap.
    ///
    /// The cap bounds how many distinct keys the limiter stores, so
    /// it only gates keys that are not tracked yet: a tracked key
    /// always gets its quota check, even at the cap, while a new key
    /// at the cap is rejected without being inserted. A key evicted
    /// by a sweep is not tracked anymore, so its next request goes
    /// through the cap check like any other new key, even when the
    /// governor still holds its entry. The quota check for a
    /// tracked key takes no lock; only admitting a new key takes
    /// the admission lock, and only from the cap read through
    /// the slot reservation, so the cap stays exact while the
    /// hot path stays unserialized.
    pub(crate) fn check(&self, key: &str, cap: usize) -> RouteLimiterCheck {
        let now = Instant::now();
        if let Some(outcome) = self.check_tracked(key, now) {
            return outcome;
        }
        {
            let _guard = self.admission_lock.lock();
            // Another thread may have admitted the key while this
            // one waited, so re-check before reserving a slot.
            if !self.known_keys.contains_key(key) {
                if self.known_keys.len() >= cap {
                    // Capacity miss: this limiter's own sweep counter
                    // decides whether to sweep, so other routes cannot
                    // consume its sweep opportunities. The first miss
                    // sweeps straight away, so a limiter that just filled
                    // its cap reclaims stale slots promptly instead of
                    // denying new keys until the next amortized sweep.
                    if self
                        .sweep_counter
                        .fetch_add(1, Ordering::Relaxed)
                        .is_multiple_of(LIMITER_SWEEP_EVERY)
                    {
                        self.sweep_locked(now);
                    }
                    if self.known_keys.len() >= cap {
                        return RouteLimiterCheck::CapacityExceeded;
                    }
                }
                // Reserve the slot before releasing the lock, so the
                // cap read above and the insert cannot be split by
                // another admission. The timestamp is captured here,
                // under the lock, not from before the lock wait, so
                // a key admitted after waiting cannot look older
                // than it is. The quota check below runs without
                // the lock; the key is already tracked, and a sweep
                // cannot evict it while its timestamp is fresh, so
                // the quota check needs no revalidation.
                self.known_keys.insert(key.to_string(), Instant::now());
            }
        }
        self.check_quota(key)
    }

    /// Quota check for a key that is already tracked: refresh its
    /// last-seen time and ask the governor. The refresh is one
    /// atomic map lookup, so a sweep cannot evict the key between
    /// the observation and the refresh: either the refresh lands
    /// first and the sweep sees the fresh timestamp, or the sweep
    /// evicts first and this returns `None`, sending the caller
    /// through the admission path and its cap check instead of
    /// re-inserting the key. The refresh only moves the timestamp
    /// forward, so a check whose timestamp was captured before
    /// another thread refreshed the key cannot write the older
    /// time over the newer one and make the key look stale. The
    /// check creates the governor entry whether or not the quota
    /// allowed this request, so a tracked key whose governor entry
    /// was swept as fully replenished gets a fresh entry with the
    /// same quota it would have had.
    fn check_tracked(&self, key: &str, now: Instant) -> Option<RouteLimiterCheck> {
        let mut seen = self.known_keys.get_mut(key)?;
        if *seen < now {
            *seen = now;
        }
        drop(seen);
        Some(self.check_quota(key))
    }

    /// Quota check for a key known to be tracked: ask the governor
    /// only, without touching the admission record.
    fn check_quota(&self, key: &str) -> RouteLimiterCheck {
        if self.governor.check_key(&key.to_string()).is_ok() {
            RouteLimiterCheck::Allowed
        } else {
            RouteLimiterCheck::QuotaExceeded
        }
    }

    /// Sweep stale keys from both records together. Keys not seen
    /// for a full window have a fully replenished quota, so they
    /// hold neither a cap slot nor a governor entry.
    pub(crate) fn sweep(&self) {
        let _guard = self.admission_lock.lock();
        self.sweep_locked(Instant::now());
    }

    fn sweep_locked(&self, now: Instant) {
        self.known_keys
            .retain(|_, seen| now.duration_since(*seen) < self.window);
        self.governor.retain_recent();
    }

    /// True when the key is admitted, read from the authoritative
    /// record only. This never touches the governor, so asking
    /// cannot create a governor entry.
    #[cfg(test)]
    pub(crate) fn is_tracked(&self, key: &str) -> bool {
        self.known_keys.contains_key(key)
    }

    /// Number of admitted keys, which is what the cap counts.
    pub(crate) fn tracked_len(&self) -> usize {
        self.known_keys.len()
    }

    /// Number of keys the governor still holds. This can exceed
    /// `tracked_len` for up to a window after eviction, because the
    /// governor only drops entries whose quota state is old enough
    /// by its own criterion; those entries count for nothing.
    /// It can also fall below `tracked_len`: a tracked key whose
    /// quota has fully replenished loses its governor entry at
    /// the next sweep while keeping its cap slot until it goes
    /// a full window unseen.
    #[cfg(test)]
    pub(crate) fn governor_len(&self) -> usize {
        self.governor.len()
    }
}

/// Outcome of one per-route limiter check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteLimiterCheck {
    /// The request counts against the key's quota and may proceed.
    Allowed,
    /// The key is tracked and its quota is exhausted.
    QuotaExceeded,
    /// The key is new and the limiter already tracks `cap` keys.
    CapacityExceeded,
}

/// Convert Express-style path params (:param) to Actix-style ({param}).
///
/// Also converts wildcard segments:
///   - `*name` → `{name:.*}`  (catch-all, accessible via $bolt.param("name"))
///   - `*`    → `{_:.*}`      (anonymous catch-all, not exposed as a named param)
///
/// # Panics
///
/// Does not panic: a peeked character is always available to `next()`, and all
/// allocations are infallible for valid string input.
pub fn convert_path_params(path: &str) -> String {
    let mut result = String::new();
    let mut chars = path.chars().peekable();

    while let Some(c) = chars.next() {
        if c == ':' {
            // :param -> {param}
            result.push('{');
            while let Some(&next) = chars.peek() {
                if next.is_alphanumeric() || next == '_' {
                    result.push(chars.next().expect("peeked character must exist"));
                } else {
                    break;
                }
            }
            result.push('}');
        } else if c == '*' {
            // *name -> {name:.*}, or bare * -> {_:.*}
            let mut name = String::new();
            while let Some(&next) = chars.peek() {
                if next.is_alphanumeric() || next == '_' {
                    name.push(chars.next().expect("peeked character must exist"));
                } else {
                    break;
                }
            }
            if name.is_empty() {
                result.push_str("{_:.*}");
            } else {
                result.push('{');
                result.push_str(&name);
                result.push_str(":.*}");
            }
        } else {
            result.push(c);
        }
    }

    result
}

/// Validate an Actix path pattern before registration.
///
/// `ResourceDef::new` panics on an empty capture-group name (e.g. a stray
/// `:` converted to `{}`) or a duplicate group; that panic happens inside an
/// Actix worker after "Server running" was printed. Reject bad patterns at
/// configuration time instead.
pub(crate) fn validate_route_pattern(pattern: &str) -> Result<(), String> {
    if !pattern.starts_with('/') {
        return Err("route path must start with '/'".to_string());
    }
    if pattern.chars().any(char::is_control) {
        return Err("route path must not contain control characters".to_string());
    }
    let mut seen = HashSet::new();
    let mut chars = pattern.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch != '{' {
            continue;
        }
        let rest = &pattern[index + 1..];
        let Some(end) = rest.find('}') else {
            return Err("route path has an unclosed '{'".to_string());
        };
        let spec = &rest[..end];
        let name = spec.split(':').next().unwrap_or("");
        if name.is_empty() {
            return Err("route parameter name must not be empty".to_string());
        }
        if !name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!("invalid route parameter name '{name}'"));
        }
        if !seen.insert(name.to_string()) {
            return Err(format!("duplicate route parameter '{name}'"));
        }
        // Skip the spec; the closing brace is consumed as a literal by the
        // outer loop. Regex quantifiers such as `{2}` inside the spec are
        // irrelevant to this name/duplicate validation.
        for _ in 0..rest[..=end].chars().count() {
            chars.next();
        }
    }
    Ok(())
}

/// True when the path is a catch-all whose first segment is a wildcard
/// (e.g. `/{_:.*}` or `/{name:.*}`). Such routes can match framework
/// endpoints like `/docs` and `/openapi.json`, so they are registered
/// after those endpoints to prevent shadowing them.
fn is_catch_all_path(path: &str) -> bool {
    path.trim_start_matches('/')
        .split('/')
        .next()
        .is_some_and(|seg| seg.starts_with('{') && seg.ends_with(":.*}"))
}

/// True when the path can shadow a framework endpoint and must be
/// registered after those endpoints, but before true catch-alls.
///
/// Any path whose first segment contains a parameter or wildcard
/// can match `/docs` or `/openapi.json` as a single segment,
/// including regex segments such as `/{id:\d+}` and embedded
/// parameters such as `/doc{suffix}`, which matches `/docs` with
/// the suffix `s`. The check is deliberately conservative: it
/// does not try to prove that a regex cannot match the framework
/// names. Exact `/docs` and `/openapi.json` user paths collide
/// directly, and user paths under `/docs/` collide with the docs
/// UI mount. True catch-alls are excluded here because they form
/// the last tier.
fn is_deferred_path(path: &str) -> bool {
    if is_catch_all_path(path) {
        return false;
    }
    if path == "/docs" || path == "/openapi.json" || path.starts_with("/docs/") {
        return true;
    }
    path.trim_start_matches('/')
        .split('/')
        .next()
        .is_some_and(|seg| seg.contains('{'))
}

/// Register a single HTTP route on the app for the given method.
fn register_http_route<T>(
    mut app: actix_web::App<T>,
    method: &str,
    path: &str,
    meta: Arc<RouteMeta>,
) -> actix_web::App<T>
where
    T: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Error = actix_web::Error,
            InitError = (),
        >,
{
    match method {
        "GET" => {
            app = app.route(
                path,
                web::get().to(move |req, state, payload| {
                    handle_request(req, state, payload, Arc::clone(&meta))
                }),
            );
        }
        "POST" => {
            app = app.route(
                path,
                web::post().to(move |req, state, payload| {
                    handle_request(req, state, payload, Arc::clone(&meta))
                }),
            );
        }
        "PUT" => {
            app = app.route(
                path,
                web::put().to(move |req, state, payload| {
                    handle_request(req, state, payload, Arc::clone(&meta))
                }),
            );
        }
        "DELETE" => {
            app = app.route(
                path,
                web::delete().to(move |req, state, payload| {
                    handle_request(req, state, payload, Arc::clone(&meta))
                }),
            );
        }
        "PATCH" => {
            app = app.route(
                path,
                web::patch().to(move |req, state, payload| {
                    handle_request(req, state, payload, Arc::clone(&meta))
                }),
            );
        }
        "OPTIONS" => {
            app = app.route(
                path,
                web::route().method(actix_web::http::Method::OPTIONS).to(
                    move |req, state, payload| {
                        handle_request(req, state, payload, Arc::clone(&meta))
                    },
                ),
            );
        }
        "HEAD" => {
            app = app.route(
                path,
                web::route().method(actix_web::http::Method::HEAD).to(
                    move |req, state, payload| {
                        handle_request(req, state, payload, Arc::clone(&meta))
                    },
                ),
            );
        }
        _ => {
            let custom_method = method.to_string();
            match actix_web::http::Method::from_bytes(custom_method.as_bytes()) {
                Ok(method) => {
                    app = app.route(
                        path,
                        web::route().method(method).to(move |req, state, payload| {
                            handle_request(req, state, payload, Arc::clone(&meta))
                        }),
                    );
                }
                Err(_) => {
                    eprintln!(
                        "[bolt] Warning: invalid HTTP method '{custom_method}' for route {path}"
                    );
                }
            }
        }
    }
    app
}

/// Register a WebSocket route on the app.
fn register_ws_route<T>(
    app: actix_web::App<T>,
    path: &str,
    ws_route: &WsRouteDefinition,
) -> actix_web::App<T>
where
    T: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Error = actix_web::Error,
            InitError = (),
        >,
{
    let on_connect = ws_route.on_connect.clone();
    let on_message = ws_route.on_message.clone();
    let on_disconnect = ws_route.on_disconnect.clone();
    let ws_path = ws_route.path.clone();

    app.route(
        path,
        web::get().to(
            move |req, stream: web::Payload, state: web::Data<AppState>| {
                super::websocket::handle_websocket(
                    req,
                    stream,
                    state,
                    on_connect.clone(),
                    on_message.clone(),
                    on_disconnect.clone(),
                    ws_path.clone(),
                )
            },
        ),
    )
}

/// Register an SSE route on the app.
fn register_sse_route<T>(app: actix_web::App<T>, path: &str) -> actix_web::App<T>
where
    T: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Error = actix_web::Error,
            InitError = (),
        >,
{
    app.route(path, web::get().to(super::sse::handle_sse))
}

/// True when a static mount claims the request path: the
/// resolved target exists, so the mount answers it. A missing
/// file claims nothing, so routing falls through to the routes
/// registered after the mount. A path with a dot component
/// still claims the path, so the handler answers 404 instead
/// of letting a later route serve a hidden or traversing path.
/// A directory claims the path only when it has a regular
/// index file, matching the handler, which can only open a
/// regular file. The guard avoids canonicalization:
/// the handler still canonicalizes and checks containment
/// before serving, so for ordinary paths the guard only needs
/// existence, not a resolved path.
fn static_mount_claims(dir: &str, rel: &str) -> bool {
    let rel = urlencoding::decode(rel).map_or(rel.to_string(), std::borrow::Cow::into_owned);
    // Preserve the handler's dotfile hiding: a dot component
    // is claimed even when the target does not exist, so a
    // missing dotfile or an encoded traversal never falls
    // through to a later route.
    if std::path::Path::new(&rel)
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    {
        return true;
    }
    // An empty relative path is the bare mount prefix. The
    // handler answers it only from an index file, so claim
    // only when the directory holds one, whatever the
    // configured path itself is.
    if rel.is_empty() {
        return std::path::Path::new(dir).join("index.html").is_file();
    }
    let full = std::path::Path::new(dir).join(&rel);
    match std::fs::metadata(&full) {
        Ok(meta) if meta.is_dir() => full.join("index.html").is_file(),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// Route guard for a static mount: the mount only matches
/// requests for files it actually has, so a missing file falls
/// through to the routes registered after the mount instead of
/// answering 404 in front of them. The method guard stays
/// separate, so this guard only judges the file.
fn static_mount_guard(url_path: String, dir_path: String) -> impl actix_web::guard::Guard {
    let prefix = url_path;
    let dir = dir_path;
    actix_web::guard::fn_guard(move |ctx| {
        let path = ctx.head().uri.path();
        let rel = if prefix == "/" {
            path.strip_prefix('/').unwrap_or(path)
        } else {
            match path.strip_prefix(prefix.as_str()) {
                Some(rest) => rest.strip_prefix('/').unwrap_or(rest),
                None => return false,
            }
        };
        static_mount_claims(&dir, rel)
    })
}

/// Terminal 404 for a static mount: answers GET and HEAD
/// requests under the mount that no earlier route handled. A
/// guarded mount that does not claim a request lets routing
/// continue, but actix then reports a path that matched a
/// resource yet no route as 405 instead of 404 when nothing
/// later handles it. This route restores the 404 for missing
/// files under a mount. It registers after the deferred routes
/// so a missing file can still reach them first, and before
/// the catch-alls so a missing file still answers 404 instead
/// of falling into one.
fn register_static_not_found<T>(
    mut app: actix_web::App<T>,
    static_route: &StaticRoute,
) -> actix_web::App<T>
where
    T: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Error = actix_web::Error,
            InitError = (),
        >,
{
    let url_path = static_route.url_path.trim_end_matches('/');
    let url_path = if url_path.is_empty() { "/" } else { url_path };
    let mount = if url_path == "/" {
        "/{bolt_static_path:.*}".to_string()
    } else {
        format!("{url_path}/{{bolt_static_path:.*}}")
    };
    // The terminal 404 applies the same allow-list check as
    // the mount handler, so a blocked client cannot tell a
    // missing file from an existing one: both answer 403.
    let not_found = |req: HttpRequest, state: web::Data<AppState>| async move {
        if let Some(resp) = check_openapi_ip(&req, &state) {
            return resp;
        }
        HttpResponse::NotFound().body("Not Found")
    };
    app = app.route(
        &mount,
        web::route()
            .guard(actix_web::guard::Any(actix_web::guard::Get()).or(actix_web::guard::Head()))
            .to(not_found),
    );
    if url_path != "/" {
        app = app.route(
            url_path,
            web::route()
                .guard(actix_web::guard::Any(actix_web::guard::Get()).or(actix_web::guard::Head()))
                .to(not_found),
        );
    }
    app
}

/// Register one static mount on the app: the wildcard path
/// plus, for a named mount, the bare prefix path that serves
/// its index. Split out of `build_route_app` so named mounts
/// can register ahead of the deferred routes while the root
/// mount stays behind them. The mount carries a file-existence
/// guard, so it only matches files it has: a missing file falls
/// through to the deferred routes instead of shadowing them
/// with a 404, while an existing file still wins over them.
fn register_static_mount<T>(
    mut app: actix_web::App<T>,
    static_route: &StaticRoute,
) -> actix_web::App<T>
where
    T: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Error = actix_web::Error,
            InitError = (),
        >,
{
    let url_path = static_route.url_path.trim_end_matches('/');
    let url_path = if url_path.is_empty() { "/" } else { url_path };
    let dir_path = static_route.dir_path.clone();
    let canonical_root = std::path::Path::new(&dir_path).canonicalize().ok();
    // The raw Files service bypassed IP allow/deny lists.
    // Guarded handler keeps the canonicalized path filter, index_file
    // and dotfile-hiding semantics, and answers GET + HEAD.
    // A root mount needs the single-slash form: joining "/" with
    // "/{...}" would produce a double slash that matches nothing.
    let mount = if url_path == "/" {
        "/{bolt_static_path:.*}".to_string()
    } else {
        format!("{url_path}/{{bolt_static_path:.*}}")
    };
    // Move (not clone) into the handler captures: neither value is
    // used again in this iteration (clippy redundant_clone).
    let dir_for_handler = dir_path;
    let root_for_handler = canonical_root;
    let guard_dir = dir_for_handler.clone();
    let handler = move |req: HttpRequest, state: web::Data<AppState>| {
        let dir = dir_for_handler.clone();
        let root = root_for_handler.clone();
        async move {
            let peer = req
                .peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default();
            let ip_str = resolve_client_ip(&peer, req.headers(), &state.proxy_networks);
            // Fail closed like check_openapi_ip: an unparseable
            // address (peer_addr defaults to "") must still be
            // checked instead of skipping the allow lists.
            let parsed_ip = parse_client_ip(&ip_str);
            if !is_ip_allowed(parsed_ip, &state.ip_whitelist, &state.ip_blacklist) {
                return HttpResponse::Forbidden().body("Forbidden");
            }
            let rel: String = req
                .match_info()
                .get("bolt_static_path")
                .unwrap_or("")
                .to_string();
            // The router leaves escapes for a few characters
            // (such as %2B for '+') undecoded in captures, so
            // decode the captured path before the dot-component
            // and containment checks below, matching the former
            // Files service behavior. Decoding first also means
            // an encoded dot segment is judged by the same
            // rules as a literal one.
            let rel = urlencoding::decode(&rel).map_or(rel.clone(), std::borrow::Cow::into_owned);
            // Preserve actix-files dotfile hiding (also blocks '..').
            if std::path::Path::new(&rel)
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            {
                return HttpResponse::NotFound().body("Not Found");
            }
            let mut full = std::path::Path::new(&dir).join(&rel);
            if rel.is_empty() || full.is_dir() {
                full = full.join("index.html");
            }
            let Ok(resolved) = full.canonicalize() else {
                return HttpResponse::NotFound().body("Not Found");
            };
            match root {
                Some(ref r) if resolved.starts_with(r) => {}
                _ => return HttpResponse::NotFound().body("Not Found"),
            }
            match actix_files::NamedFile::open(resolved) {
                Ok(f) => f.into_response(&req),
                Err(_) => HttpResponse::NotFound().body("Not Found"),
            }
        }
    };
    app = app.route(
        &mount,
        web::route()
            .guard(actix_web::guard::Any(actix_web::guard::Get()).or(actix_web::guard::Head()))
            .guard(static_mount_guard(url_path.to_string(), guard_dir.clone()))
            .to(handler.clone()),
    );
    if url_path != "/" {
        app = app.route(
            url_path,
            web::route()
                .guard(actix_web::guard::Any(actix_web::guard::Get()).or(actix_web::guard::Head()))
                .guard(static_mount_guard(url_path.to_string(), guard_dir))
                .to(handler),
        );
    }
    app
}

/// Register all user routes plus framework endpoints on the app.
///
/// Registration order matters: actix matches routes in registration order,
/// so routes that can shadow framework endpoints are registered after
/// them. First-segment parameter routes and exact framework-colliding
/// paths form a deferred tier, registered after the framework endpoints
/// and the named static mounts but before the root mount, and catch-all
/// routes (`/*`, `/*name`) are registered last.
#[expect(
    clippy::too_many_lines,
    reason = "route registration is kept in one place so ordering guarantees are visible"
)]
#[expect(
    clippy::ref_option,
    reason = "the OpenAPI spec is optional and borrowed from the shared config"
)]
pub(crate) fn build_route_app<T>(
    mut app: actix_web::App<T>,
    routes: &[RouteDefinition],
    route_metas: &[Arc<RouteMeta>],
    ws_routes: &[WsRouteDefinition],
    sse_routes: &[SseRouteDefinition],
    static_routes: &[StaticRoute],
    openapi_spec: &Option<String>,
) -> actix_web::App<T>
where
    T: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Error = actix_web::Error,
            InitError = (),
        >,
{
    // Deferral exists only to keep user routes from shadowing the
    // framework endpoints, and those endpoints are installed only
    // when a spec is present. Without one, deferrable routes keep
    // their registration order among the normal routes. Catch-alls
    // stay in the last tier either way.
    let deferral_active = openapi_spec.is_some();
    let mut catch_all_routes: Vec<(&RouteDefinition, &Arc<RouteMeta>)> = Vec::new();
    let mut deferred_routes: Vec<(&RouteDefinition, &Arc<RouteMeta>)> = Vec::new();
    let mut normal_routes: Vec<(&RouteDefinition, &Arc<RouteMeta>)> = Vec::new();
    for (route, meta) in routes.iter().zip(route_metas) {
        if is_catch_all_path(&route.path) {
            catch_all_routes.push((route, meta));
        } else if deferral_active && is_deferred_path(&route.path) {
            deferred_routes.push((route, meta));
        } else {
            normal_routes.push((route, meta));
        }
    }

    for (route, meta) in normal_routes {
        app = register_http_route(app, &route.method, &route.path, Arc::clone(meta));
    }

    let mut catch_all_ws: Vec<&WsRouteDefinition> = Vec::new();
    let mut deferred_ws: Vec<&WsRouteDefinition> = Vec::new();
    for ws_route in ws_routes {
        let path = convert_path_params(&ws_route.path);
        if is_catch_all_path(&path) {
            catch_all_ws.push(ws_route);
            continue;
        }
        if deferral_active && is_deferred_path(&path) {
            deferred_ws.push(ws_route);
            continue;
        }
        app = register_ws_route(app, &path, ws_route);
    }

    let mut catch_all_sse: Vec<&SseRouteDefinition> = Vec::new();
    let mut deferred_sse: Vec<&SseRouteDefinition> = Vec::new();
    for sse_route in sse_routes {
        // SSE routes store the converted actix pattern at
        // registration, like HTTP routes, so use it as-is.
        // Converting again mangles wildcards such as {tail:.*}
        // into a pattern that matches nothing. WebSocket routes
        // store the raw path instead and still convert here.
        let path = &sse_route.path;
        if is_catch_all_path(path) {
            catch_all_sse.push(sse_route);
            continue;
        }
        if deferral_active && is_deferred_path(path) {
            deferred_sse.push(sse_route);
            continue;
        }
        app = register_sse_route(app, path);
    }

    // Framework endpoints go before the static mounts: a root
    // static mount is a wildcard that matches every path, so
    // registering it first would shadow the spec and the docs UI.
    // The wildcard still serves every other path, such as
    // /file.txt, because actix falls through to it when the exact
    // framework routes do not match.
    if let Some(spec) = openapi_spec {
        let spec_for_json = spec.clone();
        app = app.route(
            "/openapi.json",
            web::get().to(move |req: HttpRequest, state: web::Data<AppState>| {
                let s = spec_for_json.clone();
                async move {
                    if let Some(resp) = check_openapi_ip(&req, &state) {
                        return resp;
                    }
                    HttpResponse::Ok().content_type("application/json").body(s)
                }
            }),
        );

        let spec_parsed: utoipa::openapi::OpenApi = serde_json::from_str(spec).unwrap_or_default();
        app = app.route(
            "/docs",
            web::get().to(
                move |req: HttpRequest, state: web::Data<AppState>| async move {
                    if let Some(resp) = check_openapi_ip(&req, &state) {
                        return resp;
                    }
                    HttpResponse::Found()
                        .insert_header(("location", "/docs/"))
                        .finish()
                },
            ),
        );
        app = app.service(
            utoipa_swagger_ui::SwaggerUi::new("/docs/{_:.*}").url("/openapi.json", spec_parsed),
        );
    }

    // A named static mount owns its prefix, so it registers ahead
    // of the deferred routes: an existing file under /assets must
    // win over a deferred parameter route that also matches the
    // path. The mount carries a file-existence guard, so only an
    // existing file wins: a missing file falls through to the
    // deferred routes instead of shadowing them with a 404. Only
    // the root mount stays behind them. The split is stable, so
    // mounts keep their relative order within each tier.
    let (named_static, root_static): (Vec<&StaticRoute>, Vec<&StaticRoute>) = static_routes
        .iter()
        .partition(|s| !s.url_path.trim_end_matches('/').is_empty());
    for static_route in named_static {
        app = register_static_mount(app, static_route);
    }

    // Deferred routes are registered after the framework endpoints
    // so they cannot shadow them, and after the named static
    // mounts, but before the root mount: a root static mount is a
    // wildcard that matches every path, so registering it first
    // would answer a parameter route such as /{id} with 404 when
    // no matching file exists. A specific parameter route still
    // wins over a wildcard, and the static mounts still serve
    // paths no earlier route matches.
    for (route, meta) in deferred_routes {
        app = register_http_route(app, &route.method, &route.path, Arc::clone(meta));
    }

    for ws_route in deferred_ws {
        let path = convert_path_params(&ws_route.path);
        app = register_ws_route(app, &path, ws_route);
    }

    for sse_route in deferred_sse {
        app = register_sse_route(app, &sse_route.path);
    }

    for static_route in root_static {
        app = register_static_mount(app, static_route);
    }

    // Terminal 404 routes for the mounts, after the deferred
    // routes and the root mount but before the catch-alls: a
    // missing file under a mount that no route handled answers
    // 404 here instead of the 405 actix reports for a path
    // whose resource matched but whose routes all declined.
    for static_route in static_routes {
        app = register_static_not_found(app, static_route);
    }

    // Catch-all routes are registered last so they do not shadow
    // framework endpoints (OpenAPI spec, docs UI) registered above.
    for (route, meta) in catch_all_routes {
        app = register_http_route(app, &route.method, &route.path, Arc::clone(meta));
    }

    for ws_route in catch_all_ws {
        let path = convert_path_params(&ws_route.path);
        app = register_ws_route(app, &path, ws_route);
    }

    for sse_route in catch_all_sse {
        app = register_sse_route(app, &sse_route.path);
    }

    app
}

/// bolt_route(server, method, path, handler_name) → register HTTP route
bolt_func!(bolt_route, |p| {
    ring_check_paracount!(p, 4);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_string!(p, 3);
    ring_check_string!(p, 4);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let method = ring_get_string!(p, 2);
    let path = ring_get_string!(p, 3);
    let handler_name = ring_get_string!(p, 4);

    let actix_path = convert_path_params(path);
    if let Err(message) = validate_route_pattern(&actix_path) {
        ring_error!(p, &message);
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.add_route(method, path, handler_name);
    }

    ring_ret_number!(p, 1.0);
});

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        build_prod_test_app_with_state, build_test_app, build_test_app_state_with_vm, spawn_fake_vm,
    };
    use super::*;
    use actix_web::test as aw_test;
    use parking_lot::Mutex;

    #[test]
    fn test_convert_path_params_no_params() {
        assert_eq!(convert_path_params("/users"), "/users");
        assert_eq!(convert_path_params("/"), "/");
        assert_eq!(convert_path_params("/users/list"), "/users/list");
        assert_eq!(convert_path_params(""), "");
    }

    #[test]
    fn test_convert_path_params_single_param() {
        assert_eq!(convert_path_params("/users/:id"), "/users/{id}");
        assert_eq!(convert_path_params("/:resource"), "/{resource}");
        assert_eq!(convert_path_params("/:id"), "/{id}");
    }

    #[test]
    fn test_convert_path_params_multiple_params() {
        assert_eq!(
            convert_path_params("/users/:uid/posts/:pid"),
            "/users/{uid}/posts/{pid}"
        );
        assert_eq!(
            convert_path_params("/api/:version/users/:id"),
            "/api/{version}/users/{id}"
        );
    }

    #[test]
    fn test_convert_path_params_param_with_underscore() {
        assert_eq!(convert_path_params("/users/:user_id"), "/users/{user_id}");
    }

    #[test]
    fn test_convert_path_params_colon_with_digits() {
        assert_eq!(convert_path_params("/v:123"), "/v{123}");
        assert_eq!(convert_path_params("/path:value"), "/path{value}");
    }

    #[test]
    fn test_convert_path_params_named_wildcard() {
        assert_eq!(convert_path_params("/*path"), "/{path:.*}");
        assert_eq!(convert_path_params("/files/*path"), "/files/{path:.*}");
        assert_eq!(convert_path_params("/api/v1/*rest"), "/api/v1/{rest:.*}");
    }

    #[test]
    fn test_convert_path_params_anonymous_wildcard() {
        assert_eq!(convert_path_params("/*"), "/{_:.*}");
        assert_eq!(convert_path_params("/files/*"), "/files/{_:.*}");
    }

    #[test]
    fn test_convert_path_params_wildcard_with_underscore() {
        assert_eq!(convert_path_params("/*file_path"), "/{file_path:.*}");
    }

    #[test]
    fn test_convert_path_params_wildcard_preserves_trailing_slash_form() {
        // wildcard as the entire path
        assert_eq!(convert_path_params("*all"), "{all:.*}");
    }

    #[test]
    fn test_convert_path_params_mixed_param_and_wildcard() {
        assert_eq!(
            convert_path_params("/users/:id/files/*path"),
            "/users/{id}/files/{path:.*}"
        );
        assert_eq!(
            convert_path_params("/api/:version/*rest"),
            "/api/{version}/{rest:.*}"
        );
    }

    #[test]
    fn test_is_catch_all_path_anonymous_wildcard() {
        assert!(is_catch_all_path("/{_:.*}"));
    }

    #[test]
    fn test_is_catch_all_path_named_wildcard() {
        assert!(is_catch_all_path("/{path:.*}"));
    }

    #[test]
    fn test_is_catch_all_path_wildcard_after_static_prefix() {
        // `/files/*path` — first segment is static, cannot shadow /docs or /openapi.json
        assert!(!is_catch_all_path("/files/{path:.*}"));
    }

    #[test]
    fn test_is_catch_all_path_regular_first_param() {
        // `/:id` or `/{id}/posts/{x:.*}` — first segment is a regular param
        assert!(!is_catch_all_path("/{id}"));
        assert!(!is_catch_all_path("/{id}/posts/{x:.*}"));
    }

    #[test]
    fn test_is_catch_all_path_plain_paths() {
        assert!(!is_catch_all_path("/"));
        assert!(!is_catch_all_path("/users"));
        assert!(!is_catch_all_path("/users/{id}"));
        assert!(!is_catch_all_path(""));
    }

    #[test]
    fn test_is_deferred_path_first_segment_param() {
        assert!(is_deferred_path("/{id}"));
        assert!(is_deferred_path("/{id}/posts"));
        assert!(is_deferred_path("/{id:\\d+}"));
        assert!(is_deferred_path("/{id:\\d{2}}"));
    }

    #[test]
    fn test_is_deferred_path_embedded_param() {
        // A parameter embedded in the first segment still matches
        // a framework endpoint: /doc{suffix} matches /docs, and
        // /openapi{suffix} matches /openapi.json.
        assert!(is_deferred_path("/doc{suffix}"));
        assert!(is_deferred_path("/openapi{suffix}"));
        assert!(is_deferred_path("/doc{suffix}/more"));
        // A parameter in a later segment cannot match the
        // single-segment framework endpoints.
        assert!(!is_deferred_path("/users/doc{suffix}"));
    }

    #[test]
    fn test_is_deferred_path_framework_collisions() {
        assert!(is_deferred_path("/docs"));
        assert!(is_deferred_path("/openapi.json"));
        assert!(is_deferred_path("/docs/guide"));
        assert!(is_deferred_path("/docs/"));
    }

    #[test]
    fn test_is_deferred_path_excludes_catch_alls_and_plain() {
        // True catch-alls form the last tier, not the deferred tier.
        assert!(!is_deferred_path("/{_:.*}"));
        assert!(!is_deferred_path("/{path:.*}"));
        // Plain paths and static-first paths cannot shadow the
        // single-segment framework endpoints.
        assert!(!is_deferred_path("/"));
        assert!(!is_deferred_path("/users"));
        assert!(!is_deferred_path("/users/{id}"));
        assert!(!is_deferred_path("/files/{path:.*}"));
        assert!(!is_deferred_path("/docsfoo"));
        assert!(!is_deferred_path(""));
    }

    #[test]
    fn test_convert_path_params_mixed_param_and_anonymous_wildcard() {
        assert_eq!(convert_path_params("/users/:id/*"), "/users/{id}/{_:.*}");
    }

    #[test]
    fn test_validate_route_pattern_rejects_empty_and_duplicate_params() {
        for (path, expected) in [
            ("/{}", "empty"),
            ("/users/{}", "empty"),
            ("/users/{id}/{id}", "duplicate"),
            ("/{9bad}", "invalid"),
            ("/unclosed/{id", "unclosed"),
            ("users/{id}", "start"),
        ] {
            let err = validate_route_pattern(path).unwrap_err();
            assert!(
                err.contains(expected),
                "{path}: expected {expected:?} in {err:?}"
            );
        }
        assert!(validate_route_pattern("/users/{id}").is_ok());
        assert!(validate_route_pattern("/files/{path:.*}").is_ok());
        assert!(validate_route_pattern("/users/{id}/posts/{pid}").is_ok());
    }

    #[test]
    fn test_check_route_constraints_match() {
        let routes = [RouteDefinition {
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");

        let mut params = HashMap::new();
        params.insert("id".into(), "42".into());
        assert_eq!(check_route_constraints(&metas[0], &params), None);
    }

    #[test]
    fn test_check_route_constraints_no_match() {
        let routes = [RouteDefinition {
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");

        let mut params = HashMap::new();
        params.insert("id".into(), "abc".into());
        assert_eq!(
            check_route_constraints(&metas[0], &params),
            Some("id".into())
        );
    }

    #[test]
    fn test_check_route_constraints_no_matching_route() {
        let routes = [RouteDefinition {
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");

        let params = HashMap::new();
        assert_eq!(check_route_constraints(&metas[0], &params), None);
    }

    #[test]
    fn test_check_route_constraints_missing_param() {
        let routes = [RouteDefinition {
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");

        let params = HashMap::new();
        assert_eq!(check_route_constraints(&metas[0], &params), None);
    }

    #[test]
    fn test_check_route_constraints_multiple() {
        let routes = [RouteDefinition {
            method: "GET".into(),
            path: "/users/{uid}/posts/{pid}".into(),
            handler_name: "get_post".into(),
            description: None,
            tags: vec![],
            constraints: vec![
                ("uid".into(), r"^\d+$".into()),
                ("pid".into(), r"^[a-z]+$".into()),
            ],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");

        let mut params = HashMap::new();
        params.insert("uid".into(), "123".into());
        params.insert("pid".into(), "hello".into());
        assert_eq!(check_route_constraints(&metas[0], &params), None);

        params.insert("pid".into(), "1234".into());
        assert_eq!(
            check_route_constraints(&metas[0], &params),
            Some("pid".into())
        );
    }

    #[test]
    fn test_route_definition_constraints() {
        let route = RouteDefinition {
            method: "GET".into(),
            path: "/users/{id}".into(),
            handler_name: "get_user".into(),
            description: Some("Get user by ID".into()),
            tags: vec!["users".into()],
            constraints: vec![("id".into(), r"^\d+$".into())],
            rate_limit: Some((100, 60)),
            before_middleware: vec!["auth".into()],
            after_middleware: vec!["log".into()],
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        };

        assert_eq!(route.method, "GET");
        assert_eq!(route.description, Some("Get user by ID".into()));
        assert_eq!(route.tags, vec!["users"]);
        assert_eq!(route.rate_limit, Some((100, 60)));
        assert_eq!(route.before_middleware, vec!["auth"]);
        assert_eq!(route.after_middleware, vec!["log"]);
    }

    #[test]
    fn test_route_definition_empty_constraints() {
        let route = RouteDefinition {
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
        };
        assert_eq!(
            route.constraints,
            [] as [(std::string::String, std::string::String); 0]
        );
        assert!(route.rate_limit.is_none());
    }

    #[test]
    fn test_route_matching_concurrent_access() {
        let routes = Arc::new(Mutex::new(vec![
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
        ]));

        let handles: Vec<_> = (0..20)
            .map(|i| {
                let routes = Arc::clone(&routes);
                std::thread::spawn(move || {
                    let guard = routes.lock();
                    let route = &guard[i % 2];
                    assert_ne!(route.handler_name, "");
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[actix_web::test]
    async fn test_integration_constraint_failure() {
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

        let req = aw_test::TestRequest::get().uri("/users/abc").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert_eq!(resp.status(), 400);
        let body = aw_test::read_body(resp).await;
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("Invalid parameter: id"));
    }

    #[test]
    fn test_check_route_constraints_empty_routes() {
        let routes: Vec<RouteDefinition> = vec![];
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");
        assert!(metas.is_empty());
        let params = HashMap::new();
        assert_eq!(
            check_route_constraints(
                &RouteMeta {
                    handler_name: "any".into(),
                    constraints: Vec::new(),
                    rate_limit: None,
                    before_middleware: Vec::new(),
                    after_middleware: Vec::new(),
                    limiter: OnceLock::new(),
                    body_validator: None,
                    params_validator: None,
                },
                &params
            ),
            None
        );
    }

    #[test]
    fn test_build_route_metas_compiles_schemas() {
        let routes = [RouteDefinition {
            method: "POST".into(),
            path: "/users".into(),
            handler_name: "create_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: Some(
                r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}"#
                    .into(),
            ),
            params_schema: None,
            response_schemas: vec![],
        }];
        let metas = build_route_metas(&routes).expect("valid schema compiles");
        assert!(metas[0].body_validator.is_some());
        assert!(metas[0].params_validator.is_none());

        let params = HashMap::new();
        let query = HashMap::new();
        assert!(
            validate_route_schemas(&metas[0], Some(br#"{"name":"ada"}"#), &params, &query)
                .is_empty(),
            "valid body must pass"
        );
        let errors = validate_route_schemas(&metas[0], Some(br#"{"name":""}"#), &params, &query);
        assert!(!errors.is_empty(), "empty name must fail");
        let errors = validate_route_schemas(&metas[0], Some(b"not json"), &params, &query);
        assert!(
            errors.iter().any(|e| e.contains("invalid JSON")),
            "non-JSON body must report a parse error: {errors:?}"
        );
    }

    #[test]
    fn test_validate_route_schemas_skips_body_when_none() {
        // Multipart requests carry no JSON body; the caller passes
        // None and the body schema must not reject them. Params
        // schemas still apply.
        let routes = [RouteDefinition {
            method: "POST".into(),
            path: "/upload".into(),
            handler_name: "upload".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: Some(
                r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}"#
                    .into(),
            ),
            params_schema: Some(
                r#"{"type":"object","properties":{"verbose":{"type":"string","enum":["0","1"]}}}"#
                    .into(),
            ),
            response_schemas: vec![],
        }];
        let metas = build_route_metas(&routes).expect("valid schema compiles");
        let params = HashMap::new();
        let mut query: HashMap<String, Vec<String>> = HashMap::new();
        assert!(
            validate_route_schemas(&metas[0], None, &params, &query).is_empty(),
            "no JSON body must skip the body schema"
        );
        // An empty JSON body still fails when one is expected.
        assert!(
            !validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "empty JSON body must fail"
        );
        // Params validation still runs when the body check is skipped.
        query.insert("verbose".into(), vec!["9".into()]);
        assert!(
            !validate_route_schemas(&metas[0], None, &params, &query).is_empty(),
            "params schema must still apply without a JSON body"
        );
    }

    #[test]
    fn test_build_route_metas_rejects_invalid_schema() {
        for bad in ["{not json", r#"{"type":"nonsense"}"#] {
            let routes = [RouteDefinition {
                method: "POST".into(),
                path: "/users".into(),
                handler_name: "create_user".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: None,
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: Some(bad.into()),
                params_schema: None,
                response_schemas: vec![],
            }];
            let err = build_route_metas(&routes)
                .err()
                .expect("invalid schema must fail at meta build");
            assert!(err.contains("/users"), "error names the route: {err}");
        }
    }

    #[test]
    fn test_validate_route_schemas_params() {
        let routes = [RouteDefinition {
            method: "GET".into(),
            path: "/users/{id}".into(),
            handler_name: "get_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: Some(
                r#"{"type":"object","properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"type":"string","enum":["0","1"]}}}"#
                    .into(),
            ),
            response_schemas: vec![],
        }];
        let metas = build_route_metas(&routes).expect("valid schema compiles");
        let mut params = HashMap::new();
        params.insert("id".into(), "42".into());
        let mut query: HashMap<String, Vec<String>> = HashMap::new();
        query.insert("verbose".into(), vec!["1".into()]);
        assert!(
            validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "valid params must pass"
        );
        params.insert("id".into(), "abc".into());
        assert!(
            !validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "non-numeric id must fail"
        );
        params.insert("id".into(), "42".into());
        query.insert("verbose".into(), vec!["9".into()]);
        assert!(
            !validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "verbose outside the enum must fail"
        );
    }

    #[test]
    fn test_validate_route_schemas_repeated_query_values() {
        let routes = [RouteDefinition {
            method: "GET".into(),
            path: "/users/{id}".into(),
            handler_name: "get_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: Some(
                r#"{"type":"object","properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"type":"string","enum":["0","1"]}}}"#
                    .into(),
            ),
            response_schemas: vec![],
        }];
        let metas = build_route_metas(&routes).expect("valid schema compiles");
        let mut params = HashMap::new();
        params.insert("id".into(), "42".into());
        let mut query: HashMap<String, Vec<String>> = HashMap::new();

        // Every repeated value is valid: passes.
        query.insert("verbose".into(), vec!["0".into(), "1".into()]);
        assert!(
            validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "repeated valid values must pass"
        );

        // A later invalid value must fail even when the first is valid:
        // handlers can read every value, not just the first.
        query.insert("verbose".into(), vec!["0".into(), "9".into()]);
        assert!(
            !validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "invalid later value must fail"
        );

        // An invalid first value still fails.
        query.insert("verbose".into(), vec!["9".into(), "0".into()]);
        assert!(
            !validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "invalid first value must fail"
        );

        // A query key shadowed by a path param is still checked: the
        // merged object carries the path value, so query values for
        // that name would otherwise escape validation entirely.
        query.clear();
        query.insert("id".into(), vec!["abc".into()]);
        assert!(
            !validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "query value shadowed by a path param must fail"
        );
        query.insert("id".into(), vec!["7".into()]);
        assert!(
            validate_route_schemas(&metas[0], Some(b""), &params, &query).is_empty(),
            "valid shadowed query value must pass"
        );
    }

    #[test]
    fn test_validate_route_schemas_caps_details() {
        let required: Vec<String> = (0..30).map(|i| format!("\"f{i}\"")).collect();
        let schema = format!(r#"{{"type":"object","required":[{}]}}"#, required.join(","));
        let routes = [RouteDefinition {
            method: "POST".into(),
            path: "/many".into(),
            handler_name: "many".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: Some(schema),
            params_schema: None,
            response_schemas: vec![],
        }];
        let metas = build_route_metas(&routes).expect("valid schema compiles");
        let errors =
            validate_route_schemas(&metas[0], Some(b"{}"), &HashMap::new(), &HashMap::new());
        assert_eq!(errors.len(), MAX_VALIDATION_DETAILS);
    }

    #[actix_web::test]
    async fn test_integration_schema_body_validation() {
        // Production pipeline with a fake VM receiver: a valid body
        // reaches the VM, an invalid one is rejected before dispatch.
        let routes = vec![RouteDefinition {
            method: "POST".into(),
            path: "/users".into(),
            handler_name: "create_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: Some(
                r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}"#
                    .into(),
            ),
            params_schema: None,
            response_schemas: vec![],
        }];
        let (state, vm_rx) = build_test_app_state_with_vm();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake_vm = spawn_fake_vm(vm_rx, Arc::clone(&hits));
        let app = aw_test::init_service(build_prod_test_app_with_state(routes, state)).await;

        let req = aw_test::TestRequest::post()
            .uri("/users")
            .insert_header(("Content-Type", "application/json"))
            .set_payload(br#"{"name":"ada"}"#.to_vec())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "valid request must reach the VM"
        );

        let req = aw_test::TestRequest::post()
            .uri("/users")
            .insert_header(("Content-Type", "application/json"))
            .set_payload(br#"{"name":""}"#.to_vec())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400);
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["error"], "validation failed");
        let details = body["details"].as_array().expect("details array");
        assert_ne!(details.len(), 0, "details must not be empty");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "invalid request must not reach the VM"
        );

        fake_vm.abort();
    }

    #[test]
    fn test_check_route_constraints_empty_params() {
        let routes = [RouteDefinition {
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");
        let meta = metas.first().expect("one route yields one meta");
        let params = HashMap::new();
        // Missing param should not trigger constraint failure
        assert_eq!(check_route_constraints(meta, &params), None);
    }

    fn meta_with_params_schema(schema: &str) -> Arc<RouteMeta> {
        let routes = [RouteDefinition {
            method: "GET".into(),
            path: "/users/{id}".into(),
            handler_name: "get_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: Some(schema.to_string()),
            response_schemas: Vec::new(),
        }];
        let mut metas = build_route_metas(&routes).expect("test params schema compiles");
        metas.remove(0)
    }

    fn query_map(pairs: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(key, values)| {
                (
                    (*key).to_string(),
                    values.iter().map(|value| (*value).to_string()).collect(),
                )
            })
            .collect()
    }

    fn id_path_params() -> HashMap<String, String> {
        HashMap::from([("id".to_string(), "42".to_string())])
    }

    fn params_errors(
        meta: &RouteMeta,
        path: &HashMap<String, String>,
        pairs: &[(&str, &[&str])],
    ) -> Vec<String> {
        validate_route_schemas(meta, None, path, &query_map(pairs))
    }

    fn assert_params_pass(
        meta: &RouteMeta,
        path: &HashMap<String, String>,
        pairs: &[(&str, &[&str])],
    ) {
        assert_eq!(
            params_errors(meta, path, pairs),
            Vec::<String>::new(),
            "params {pairs:?} must pass"
        );
    }

    fn assert_params_fail(
        meta: &RouteMeta,
        path: &HashMap<String, String>,
        pairs: &[(&str, &[&str])],
        why: &str,
    ) {
        assert_ne!(
            params_errors(meta, path, pairs),
            Vec::<String>::new(),
            "{why}"
        );
    }

    #[test]
    fn test_params_schema_repeated_query_values_all_checked() {
        let meta = meta_with_params_schema(
            r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"type":"string","enum":["0","1"]}}}"#,
        );
        let path = id_path_params();
        assert_params_pass(&meta, &path, &[("verbose", &["1"])]);
        assert_params_pass(&meta, &path, &[("verbose", &["0", "1"])]);
        assert_params_fail(
            &meta,
            &path,
            &[("verbose", &["0", "9"])],
            "invalid later value of a repeated key must fail",
        );
    }

    #[test]
    fn test_params_schema_ref_into_defs_compiles_and_validates() {
        // A property that references a shared subschema in $defs must
        // not fail startup, and repeated values must still be checked
        // against the referenced schema.
        let meta = meta_with_params_schema(
            r##"{"type":"object","required":["id"],"$defs":{"flag":{"type":"string","enum":["0","1"]}},"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"$ref":"#/$defs/flag"}}}"##,
        );
        let path = id_path_params();
        assert_params_pass(&meta, &path, &[("verbose", &["1"])]);
        assert_params_pass(&meta, &path, &[("verbose", &["0", "1"])]);
        assert_params_fail(
            &meta,
            &path,
            &[("verbose", &["0", "9"])],
            "invalid later value behind a $ref must fail",
        );
    }

    #[test]
    fn test_params_schema_ref_into_definitions_compiles_and_validates() {
        // Same as the $defs case, with the draft-07 definitions spelling.
        let meta = meta_with_params_schema(
            r##"{"type":"object","required":["id"],"definitions":{"flag":{"type":"string","enum":["0","1"]}},"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"$ref":"#/definitions/flag"}}}"##,
        );
        let path = id_path_params();
        assert_params_pass(&meta, &path, &[("verbose", &["1"])]);
        assert_params_pass(&meta, &path, &[("verbose", &["0", "1"])]);
        assert_params_fail(
            &meta,
            &path,
            &[("verbose", &["0", "9"])],
            "invalid later value behind a $ref must fail",
        );
    }

    #[test]
    fn test_params_schema_additional_properties_repeated_values_checked() {
        // Keys governed by additionalProperties instead of named
        // properties must still have every repeated value checked.
        let meta = meta_with_params_schema(
            r#"{"type":"object","additionalProperties":{"type":"string","enum":["0","1"]}}"#,
        );
        let path = HashMap::new();
        assert_params_pass(&meta, &path, &[("x", &["0", "1"])]);
        assert_params_fail(
            &meta,
            &path,
            &[("x", &["0", "9"])],
            "invalid later value under additionalProperties must fail",
        );
    }

    #[test]
    fn test_params_schema_pattern_properties_repeated_values_checked() {
        // Keys governed by patternProperties must still have every
        // repeated value checked.
        let meta = meta_with_params_schema(
            r#"{"type":"object","patternProperties":{"^x_":{"type":"string","enum":["0","1"]}}}"#,
        );
        let path = HashMap::new();
        assert_params_pass(&meta, &path, &[("x_flag", &["0", "1"])]);
        assert_params_fail(
            &meta,
            &path,
            &[("x_flag", &["0", "9"])],
            "invalid later value under patternProperties must fail",
        );
    }

    #[test]
    fn test_params_schema_if_then_repeated_values_checked() {
        // Cross-field rules must judge every repeated value: a later
        // value that triggers the rule must fail even when the first
        // value does not.
        let meta = meta_with_params_schema(
            r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"a":{"enum":["0","1"]},"b":{"type":"string"}},"if":{"properties":{"a":{"const":"0"}}},"then":{"required":["b"]}}"#,
        );
        let path = id_path_params();
        assert_params_pass(&meta, &path, &[("a", &["1"])]);
        assert_params_pass(&meta, &path, &[("a", &["0"]), ("b", &["x"])]);
        assert_params_pass(&meta, &path, &[("a", &["1", "0"]), ("b", &["x"])]);
        assert_params_fail(&meta, &path, &[("a", &["0"])], "a=0 without b must fail");
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["1", "0"])],
            "later a=0 without b must fail",
        );
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["0", "1"])],
            "first a=0 without b must fail",
        );
    }

    #[test]
    fn test_params_schema_dependent_schemas_repeated_values_checked() {
        // A dependentSchemas rule whose inner condition depends on
        // the value must also see later repeated values.
        let meta = meta_with_params_schema(
            r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"a":{"enum":["0","1"]},"b":{"type":"string"}},"dependentSchemas":{"a":{"if":{"properties":{"a":{"const":"0"}}},"then":{"required":["b"]}}}}"#,
        );
        let path = id_path_params();
        assert_params_pass(&meta, &path, &[("a", &["1"])]);
        assert_params_pass(&meta, &path, &[("a", &["1", "0"]), ("b", &["x"])]);
        assert_params_fail(&meta, &path, &[("a", &["0"])], "a=0 without b must fail");
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["1", "0"])],
            "later a=0 without b must fail",
        );
    }

    #[test]
    fn test_params_schema_root_not_repeated_values_checked() {
        // A root-level not is a composite rule about the whole
        // object; a later repeated value that trips it must fail.
        let meta = meta_with_params_schema(
            r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"a":{"enum":["0","1"]}},"not":{"required":["a"],"properties":{"a":{"const":"0"}}}}"#,
        );
        let path = id_path_params();
        assert_params_pass(&meta, &path, &[("a", &["1"])]);
        assert_params_pass(&meta, &path, &[("a", &["1", "1"])]);
        assert_params_fail(&meta, &path, &[("a", &["0"])], "a=0 must fail the root not");
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["1", "0"])],
            "later a=0 must fail the root not",
        );
    }

    #[test]
    fn test_params_schema_repeated_value_errors_deduped() {
        // The same failure surfacing in both the merged-object pass
        // and a substituted-value pass is reported once.
        let meta =
            meta_with_params_schema(r#"{"type":"object","properties":{"a":{"enum":["0","1"]}}}"#);
        let path = HashMap::new();
        let errors = params_errors(&meta, &path, &[("a", &["9", "9"])]);
        assert_eq!(
            errors.len(),
            1,
            "identical failure must be reported once: {errors:?}"
        );
    }

    #[test]
    fn test_params_schema_same_message_different_keys_both_reported() {
        // Two keys can produce the same raw message (the same value
        // rejected by the same enum). They are distinct failures and
        // both must be reported.
        let meta = meta_with_params_schema(
            r#"{"type":"object","properties":{"a":{"enum":["0","1"]},"b":{"enum":["0","1"]}}}"#,
        );
        let path = HashMap::new();
        let errors = params_errors(&meta, &path, &[("a", &["9"]), ("b", &["9"])]);
        assert_eq!(
            errors.len(),
            2,
            "distinct keys must both be reported: {errors:?}"
        );
    }

    #[test]
    fn test_params_schema_multi_key_combination_rejected() {
        // A rule about a combination of values from two keys must
        // judge later values of both keys together, not one key at
        // a time with the other left at its first value.
        let meta = meta_with_params_schema(
            r#"{"type":"object","properties":{"a":{"enum":["0","1"]},"b":{"enum":["0","1"]}},"not":{"allOf":[{"properties":{"a":{"const":"0"}},"required":["a"]},{"properties":{"b":{"const":"0"}},"required":["b"]}]}}"#,
        );
        let path = HashMap::new();
        assert_params_pass(&meta, &path, &[("a", &["1"]), ("b", &["1"])]);
        assert_params_pass(&meta, &path, &[("a", &["0"]), ("b", &["1"])]);
        assert_params_pass(&meta, &path, &[("a", &["1", "1"]), ("b", &["1", "1"])]);
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["0"]), ("b", &["0"])],
            "a=0 together with b=0 must fail",
        );
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["1", "0"]), ("b", &["0"])],
            "later a=0 together with b=0 must fail",
        );
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["1", "0"]), ("b", &["1", "0"])],
            "later a=0 together with later b=0 must fail",
        );
    }

    #[test]
    fn test_params_schema_three_key_combination_rejected() {
        // The forbidden combination needs later values of all three
        // keys at once; any two of them together are fine.
        let meta = meta_with_params_schema(
            r#"{"type":"object","properties":{"a":{"enum":["0","1"]},"b":{"enum":["0","1"]},"c":{"enum":["0","1"]}},"not":{"allOf":[{"properties":{"a":{"const":"0"}},"required":["a"]},{"properties":{"b":{"const":"0"}},"required":["b"]},{"properties":{"c":{"const":"0"}},"required":["c"]}]}}"#,
        );
        let path = HashMap::new();
        assert_params_pass(
            &meta,
            &path,
            &[("a", &["1", "0"]), ("b", &["1", "0"]), ("c", &["1"])],
        );
        assert_params_fail(
            &meta,
            &path,
            &[("a", &["1", "0"]), ("b", &["1", "0"]), ("c", &["1", "0"])],
            "later values of all three keys together must fail",
        );
    }

    #[test]
    fn test_params_schema_combination_cap_fails_closed() {
        // Past the combination cap the request fails closed instead
        // of skipping checks. The schema allows everything, so only
        // the cap can fail these requests.
        let meta = meta_with_params_schema(r#"{"type":"object"}"#);
        let path = HashMap::new();
        let vals: [&str; 2] = ["0", "1"];

        // 8 keys with 2 values each = 256 combinations: at the cap.
        let keys_at: Vec<String> = (0..8).map(|i| format!("k{i}")).collect();
        let pairs_at: Vec<(&str, &[&str])> =
            keys_at.iter().map(|k| (k.as_str(), &vals[..])).collect();
        assert_params_pass(&meta, &path, &pairs_at);

        // 9 keys with 2 values each = 512 combinations: over the cap.
        let keys_over: Vec<String> = (0..9).map(|i| format!("k{i}")).collect();
        let pairs_over: Vec<(&str, &[&str])> =
            keys_over.iter().map(|k| (k.as_str(), &vals[..])).collect();
        let errors = params_errors(&meta, &path, &pairs_over);
        assert!(!errors.is_empty(), "over-cap combinations must fail closed");
        assert!(
            errors.iter().any(|e| e.contains("too many")),
            "cap failure must say why: {errors:?}"
        );
    }

    #[actix_web::test]
    async fn test_root_static_mount_serves_files() {
        use super::super::test_support::build_test_app_state;
        use actix_web::App;

        let dir = std::env::temp_dir().join(format!("bolt-root-static-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file.txt"), "hello").unwrap();
        std::fs::write(dir.join("index.html"), "index").unwrap();

        let static_routes = vec![StaticRoute {
            url_path: "/".into(),
            dir_path: dir.to_string_lossy().into_owned(),
        }];
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &[],
            &[],
            &[],
            &[],
            &static_routes,
            &None,
        ))
        .await;

        let req = aw_test::TestRequest::get().uri("/file.txt").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "root mount must serve files");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "hello");

        let req = aw_test::TestRequest::get().uri("/").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "root mount must serve the index");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "index");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_static_mount_claims_matches_handler_decisions() {
        // The guard only decides claim versus fall-through, so it
        // must agree with the handler on every shape of path: an
        // existing file claims, a missing file does not, a dot
        // component claims even when missing, and a directory
        // claims only when it holds an index file.
        let dir = std::env::temp_dir().join(format!("bolt-static-claims-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("file.txt"), "hello").unwrap();
        std::fs::write(dir.join("index.html"), "index").unwrap();
        std::fs::write(dir.join("sub").join("index.html"), "subindex").unwrap();
        let dir_str = dir.to_string_lossy().into_owned();

        assert!(static_mount_claims(&dir_str, "file.txt"));
        assert!(static_mount_claims(&dir_str, ""));
        assert!(static_mount_claims(&dir_str, "sub"));
        assert!(!static_mount_claims(&dir_str, "missing.txt"));
        assert!(!static_mount_claims(&dir_str, "empty"));
        assert!(static_mount_claims(&dir_str, ".hidden"));
        assert!(static_mount_claims(&dir_str, "sub/.hidden"));
        assert!(static_mount_claims(&dir_str, "sub/../file.txt"));

        #[cfg(unix)]
        {
            // A symlink to a file outside the mount still claims:
            // the handler answers 404 for it after the containment
            // check, so the guard must not let it fall through.
            let outside =
                std::env::temp_dir().join(format!("bolt-static-claims-out-{}", std::process::id()));
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("secret.txt"), "secret").unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("link.txt")).unwrap();
            assert!(static_mount_claims(&dir_str, "link.txt"));
            std::os::unix::fs::symlink(outside.join("gone.txt"), dir.join("broken.txt")).unwrap();
            assert!(!static_mount_claims(&dir_str, "broken.txt"));
            std::fs::remove_dir_all(&outside).unwrap();
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_static_mount_claims_empty_rel() {
        // The handler appends index.html for an empty relative
        // path and answers 404 when there is no index, so the
        // guard must claim only when the directory holds one.
        // A regular file configured as the mount directory
        // cannot hold an index, so it must not claim either.
        let base = std::env::temp_dir().join(format!("bolt-static-empty-{}", std::process::id()));
        let with_index = base.join("with-index");
        let without_index = base.join("without-index");
        std::fs::create_dir_all(&with_index).unwrap();
        std::fs::create_dir_all(&without_index).unwrap();
        std::fs::write(with_index.join("index.html"), "index").unwrap();
        std::fs::write(without_index.join("file.txt"), "hello").unwrap();
        let file_dir = base.join("plain-file");
        std::fs::write(&file_dir, "not a directory").unwrap();
        let missing = base.join("missing");

        assert!(static_mount_claims(&with_index.to_string_lossy(), ""));
        assert!(!static_mount_claims(&without_index.to_string_lossy(), ""));
        assert!(!static_mount_claims(&file_dir.to_string_lossy(), ""));
        assert!(!static_mount_claims(&missing.to_string_lossy(), ""));

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn test_static_mount_claims_requires_regular_index_file() {
        // The handler serves an index only when it opens as a
        // file, so the guard must claim a directory only when
        // its index.html is a regular file. A directory or a
        // symlink to a directory named index.html must not
        // claim, or the mount would shadow a later route with
        // a 404 instead of falling through to it.
        let base =
            std::env::temp_dir().join(format!("bolt-static-index-file-{}", std::process::id()));
        let dir_index = base.join("dir-index");
        std::fs::create_dir_all(dir_index.join("sub")).unwrap();
        std::fs::create_dir_all(dir_index.join("index.html")).unwrap();
        std::fs::create_dir_all(dir_index.join("sub").join("index.html")).unwrap();
        let dir_str = dir_index.to_string_lossy().into_owned();
        assert!(!static_mount_claims(&dir_str, ""));
        assert!(!static_mount_claims(&dir_str, "sub"));

        let file_index = base.join("file-index");
        std::fs::create_dir_all(file_index.join("sub")).unwrap();
        std::fs::write(file_index.join("index.html"), "index").unwrap();
        std::fs::write(file_index.join("sub").join("index.html"), "subindex").unwrap();
        let file_str = file_index.to_string_lossy().into_owned();
        assert!(static_mount_claims(&file_str, ""));
        assert!(static_mount_claims(&file_str, "sub"));

        #[cfg(unix)]
        {
            let outside =
                std::env::temp_dir().join(format!("bolt-static-index-out-{}", std::process::id()));
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("real.html"), "index").unwrap();
            std::fs::create_dir_all(outside.join("real-dir")).unwrap();

            let link_file = base.join("link-file");
            std::fs::create_dir_all(link_file.join("sub")).unwrap();
            std::os::unix::fs::symlink(outside.join("real.html"), link_file.join("index.html"))
                .unwrap();
            std::os::unix::fs::symlink(
                outside.join("real.html"),
                link_file.join("sub").join("index.html"),
            )
            .unwrap();
            let link_file_str = link_file.to_string_lossy().into_owned();
            assert!(static_mount_claims(&link_file_str, ""));
            assert!(static_mount_claims(&link_file_str, "sub"));

            let link_dir = base.join("link-dir");
            std::fs::create_dir_all(link_dir.join("sub")).unwrap();
            std::os::unix::fs::symlink(outside.join("real-dir"), link_dir.join("index.html"))
                .unwrap();
            std::os::unix::fs::symlink(
                outside.join("real-dir"),
                link_dir.join("sub").join("index.html"),
            )
            .unwrap();
            let link_dir_str = link_dir.to_string_lossy().into_owned();
            assert!(!static_mount_claims(&link_dir_str, ""));
            assert!(!static_mount_claims(&link_dir_str, "sub"));

            std::fs::remove_dir_all(&outside).unwrap();
        }

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[actix_web::test]
    async fn test_static_not_found_applies_ip_lists() {
        use super::super::test_support::build_test_app_state;
        use actix_web::App;

        // A blocked client must not be able to tell an existing
        // file from a missing one: the mount handler answers 403
        // for the file it has, so the terminal 404 must answer
        // 403 for the file it does not have. An allowed client
        // still gets 404 for missing files and 200 for files.
        let root_dir =
            std::env::temp_dir().join(format!("bolt-static-nf-root-{}", std::process::id()));
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::write(root_dir.join("file.txt"), "hello").unwrap();
        let assets_dir =
            std::env::temp_dir().join(format!("bolt-static-nf-assets-{}", std::process::id()));
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("logo.svg"), "<svg/>").unwrap();

        let static_routes = vec![
            StaticRoute {
                url_path: "/assets".into(),
                dir_path: assets_dir.to_string_lossy().into_owned(),
            },
            StaticRoute {
                url_path: "/".into(),
                dir_path: root_dir.to_string_lossy().into_owned(),
            },
        ];
        let mut state = build_test_app_state();
        state.ip_blacklist = vec!["10.0.0.0/8".parse().unwrap()];
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(web::Data::new(state)),
            &[],
            &[],
            &[],
            &[],
            &static_routes,
            &None,
        ))
        .await;

        let blocked: std::net::SocketAddr = "10.1.2.3:1234".parse().unwrap();
        let allowed: std::net::SocketAddr = "192.168.1.5:1234".parse().unwrap();

        let req = aw_test::TestRequest::get()
            .uri("/file.txt")
            .peer_addr(blocked)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            403,
            "blocked client must not read an existing file"
        );

        let req = aw_test::TestRequest::get()
            .uri("/missing.txt")
            .peer_addr(blocked)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            403,
            "blocked client must get the same answer for a missing file as for an existing one"
        );

        let req = aw_test::TestRequest::get()
            .uri("/assets/missing.svg")
            .peer_addr(blocked)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            403,
            "blocked client must get the same answer under a named mount"
        );

        let req = aw_test::TestRequest::get()
            .uri("/assets")
            .peer_addr(blocked)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            403,
            "blocked client must get the same answer for the bare mount prefix"
        );

        let req = aw_test::TestRequest::get()
            .uri("/missing.txt")
            .peer_addr(allowed)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            404,
            "allowed client must still get 404 for a missing file"
        );

        let req = aw_test::TestRequest::get()
            .uri("/assets/missing.svg")
            .peer_addr(allowed)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            404,
            "allowed client must still get 404 under a named mount"
        );

        let req = aw_test::TestRequest::get()
            .uri("/file.txt")
            .peer_addr(allowed)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "allowed client must still read an existing file"
        );

        std::fs::remove_dir_all(&root_dir).unwrap();
        std::fs::remove_dir_all(&assets_dir).unwrap();
    }

    fn aged_instant(seconds: u64) -> std::time::Instant {
        std::time::Instant::now()
            .checked_sub(Duration::from_secs(seconds))
            .expect("test clock has run longer than the aged interval")
    }

    #[test]
    fn test_route_limiter_check_cap_rejects_only_new_keys() {
        // At the tracked-key cap, a new key is rejected without
        // being inserted, while tracked keys keep counting against
        // their own quota instead of being denied outright.
        let limiter = build_route_limiter(2, 60);
        let check = |key: &str| limiter.check(key, 2);

        assert_eq!(check("a"), RouteLimiterCheck::Allowed);
        assert_eq!(check("b"), RouteLimiterCheck::Allowed);
        // Two keys tracked, at the cap: a new key is rejected...
        assert_eq!(check("c"), RouteLimiterCheck::CapacityExceeded);
        assert_eq!(
            limiter.tracked_len(),
            2,
            "rejected new key must not be tracked"
        );
        assert_eq!(
            limiter.governor_len(),
            2,
            "rejected new key must not be inserted"
        );
        // ...while a tracked key still gets its quota check: its
        // second request is allowed and its third hits the quota.
        assert_eq!(check("a"), RouteLimiterCheck::Allowed);
        assert_eq!(check("a"), RouteLimiterCheck::QuotaExceeded);
        assert_eq!(check("b"), RouteLimiterCheck::Allowed);
        assert_eq!(check("c"), RouteLimiterCheck::CapacityExceeded);
    }

    #[test]
    fn test_route_limiter_admission_read_creates_no_governor_entry() {
        // Asking whether a key is tracked reads the authoritative
        // record only; it must not create a governor entry or
        // change cap accounting.
        let limiter = build_route_limiter(2, 60);
        for _ in 0..5 {
            assert!(!limiter.is_tracked("x"));
        }
        assert_eq!(limiter.tracked_len(), 0);
        assert_eq!(limiter.governor_len(), 0, "reads must not insert");
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        assert!(limiter.is_tracked("a"));
        assert_eq!(limiter.tracked_len(), 1);
        assert_eq!(limiter.governor_len(), 1);
    }

    #[test]
    fn test_route_limiter_capacity_miss_sweeps_its_own_stale_keys() {
        // A capacity miss sweeps this limiter's stale keys on the
        // first miss, using its own counter: no other route can
        // spend this limiter's sweep opportunity.
        let limiter = build_route_limiter(2, 60);
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        assert_eq!(limiter.check("b", 2), RouteLimiterCheck::Allowed);
        // Age "a" past the window without touching "b".
        limiter
            .known_keys
            .insert("a".to_string(), aged_instant(120));
        assert_eq!(
            limiter.check("c", 2),
            RouteLimiterCheck::Allowed,
            "the first capacity miss must sweep the stale key and admit the new one"
        );
        assert!(!limiter.is_tracked("a"), "stale key must be swept");
        assert!(limiter.is_tracked("b"));
        assert!(limiter.is_tracked("c"));
        assert_eq!(limiter.tracked_len(), 2);
    }

    #[test]
    fn test_route_limiter_evicted_key_re_admitted_through_cap_check() {
        // A key evicted by the sweep is not tracked anymore, so its
        // next request goes through the cap check like any new key,
        // even though the governor may still hold its entry.
        let limiter = build_route_limiter(2, 60);
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        assert_eq!(limiter.check("b", 2), RouteLimiterCheck::Allowed);
        limiter
            .known_keys
            .insert("a".to_string(), aged_instant(120));
        limiter.sweep();
        assert!(!limiter.is_tracked("a"));
        // Fill the freed slot with another key, so the evicted
        // key returns while the cap is full.
        assert_eq!(limiter.check("c", 2), RouteLimiterCheck::Allowed);
        assert_eq!(
            limiter.check("a", 2),
            RouteLimiterCheck::CapacityExceeded,
            "evicted key must face the cap check, not bypass it through the governor"
        );
        assert_eq!(
            limiter.governor_len(),
            3,
            "denied key must not be reinserted"
        );
        // Free a slot and the evicted key is admitted again.
        limiter
            .known_keys
            .insert("b".to_string(), aged_instant(120));
        limiter.sweep();
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        assert!(limiter.is_tracked("a"));
    }

    #[test]
    fn test_route_limiter_replenished_key_not_denied_after_eviction() {
        // A key whose quota has replenished must be admitted after
        // eviction, not denied for the governor entry it left behind.
        // Burst 10 over a 1 second window replenishes one token
        // every 100ms, so a short sleep is enough to replenish.
        let limiter = build_route_limiter(10, 1);
        for _ in 0..10 {
            assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        }
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::QuotaExceeded);
        limiter.known_keys.insert("a".to_string(), aged_instant(2));
        limiter.sweep();
        assert!(!limiter.is_tracked("a"));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            limiter.check("a", 2),
            RouteLimiterCheck::Allowed,
            "replenished key must be admitted after eviction"
        );
    }

    #[test]
    fn test_route_limiter_tracked_key_can_outlive_governor_entry() {
        // A tracked key keeps its cap slot for a full window after
        // its last sighting, while its governor entry is dropped
        // at the next sweep once its quota has fully replenished.
        // Burst 10 over a 1 second window replenishes one token
        // every 100ms, so a single use is fully replenished after
        // 200ms and a short sleep is enough for the sweep to drop
        // the governor entry while the key stays tracked.
        let limiter = build_route_limiter(10, 1);
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        std::thread::sleep(Duration::from_millis(300));
        limiter.sweep();
        assert!(
            limiter.is_tracked("a"),
            "key seen 300ms ago must keep its slot for the full 1s window"
        );
        assert_eq!(
            limiter.governor_len(),
            0,
            "fully replenished governor entry must be dropped by the sweep"
        );
        assert_eq!(
            limiter.check("a", 2),
            RouteLimiterCheck::Allowed,
            "tracked key with a dropped governor entry must still get a quota check"
        );
        assert_eq!(limiter.governor_len(), 1);
    }

    #[test]
    fn test_route_limiter_concurrent_tracked_checks_keep_quota() {
        // Tracked-key checks run concurrently without a
        // route-wide lock: every thread's quota accounting must
        // come out exact, and no key may be lost or double-counted.
        use std::sync::Barrier;
        let limiter = Arc::new(build_route_limiter(4, 60));
        let keys: Vec<String> = (0..8).map(|i| format!("key-{i}")).collect();
        for key in &keys {
            assert_eq!(limiter.check(key, 64), RouteLimiterCheck::Allowed);
        }
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = keys
            .into_iter()
            .map(|key| {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let mut allowed = 0;
                    for _ in 0..3 {
                        if limiter.check(&key, 64) == RouteLimiterCheck::Allowed {
                            allowed += 1;
                        }
                    }
                    allowed
                })
            })
            .collect();
        let total: usize = handles
            .into_iter()
            .map(|h| h.join().expect("limiter thread must not panic"))
            .sum();
        // Burst 4, one already used per key, three more requests
        // per key: all three must be allowed, the fourth would
        // exceed the quota.
        assert_eq!(
            total,
            8 * 3,
            "every tracked key must get its exact remaining quota"
        );
        assert_eq!(limiter.tracked_len(), 8);
        for i in 0..8 {
            assert_eq!(
                limiter.check(&format!("key-{i}"), 64),
                RouteLimiterCheck::QuotaExceeded,
                "quota must be exhausted after the burst is used"
            );
        }
    }

    #[test]
    fn test_route_limiter_concurrent_new_keys_respect_cap() {
        // Concurrent admissions for distinct new keys must not
        // overshoot the cap: the slot reservation is atomic.
        use std::sync::Barrier;
        let limiter = Arc::new(build_route_limiter(100, 60));
        let barrier = Arc::new(Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|t| {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let mut admitted = 0;
                    for i in 0..4 {
                        if limiter.check(&format!("t{t}-k{i}"), 10) == RouteLimiterCheck::Allowed {
                            admitted += 1;
                        }
                    }
                    admitted
                })
            })
            .collect();
        let total: usize = handles
            .into_iter()
            .map(|h| h.join().expect("limiter thread must not panic"))
            .sum();
        assert_eq!(total, 10, "exactly the cap many new keys must be admitted");
        assert_eq!(limiter.tracked_len(), 10);
    }

    #[test]
    fn test_route_limiter_evicted_key_is_not_resurrected_by_tracked_check() {
        // A tracked check for a key the sweep already evicted must
        // not re-insert it: the cap is full, so resurrecting it
        // would push the tracked count over the cap.
        let limiter = build_route_limiter(2, 60);
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        assert_eq!(limiter.check("b", 2), RouteLimiterCheck::Allowed);
        limiter
            .known_keys
            .insert("a".to_string(), aged_instant(120));
        limiter.sweep();
        assert!(!limiter.is_tracked("a"));
        assert_eq!(limiter.check("c", 2), RouteLimiterCheck::Allowed);
        assert_eq!(limiter.tracked_len(), 2);
        assert!(
            limiter
                .check_tracked("a", std::time::Instant::now())
                .is_none(),
            "evicted key must not be re-inserted by a tracked check"
        );
        assert_eq!(
            limiter.tracked_len(),
            2,
            "evicted key must not be re-inserted over the cap"
        );
        assert!(
            !limiter.is_tracked("a"),
            "evicted key must stay untracked until admitted through the cap check"
        );
    }

    #[test]
    fn test_route_limiter_tracked_check_never_moves_last_seen_backward() {
        // A tracked check whose timestamp was captured before
        // another thread refreshed the key must not write the
        // older time over the newer one: the key would look stale
        // and the next sweep could evict it even though it was
        // just seen.
        let limiter = build_route_limiter(10, 60);
        assert_eq!(limiter.check("a", 2), RouteLimiterCheck::Allowed);
        let fresh = std::time::Instant::now();
        limiter.known_keys.insert("a".to_string(), fresh);
        let outcome = limiter.check_tracked("a", aged_instant(120));
        assert_eq!(outcome, Some(RouteLimiterCheck::Allowed));
        let stored = limiter
            .known_keys
            .get("a")
            .expect("tracked key must still be stored");
        assert_eq!(
            *stored, fresh,
            "older timestamp must not overwrite a newer last-seen time"
        );
        drop(stored);
        // A newer timestamp still refreshes the key forward.
        limiter
            .known_keys
            .insert("a".to_string(), aged_instant(120));
        let now = std::time::Instant::now();
        assert_eq!(
            limiter.check_tracked("a", now),
            Some(RouteLimiterCheck::Allowed)
        );
        let stored = limiter
            .known_keys
            .get("a")
            .expect("tracked key must still be stored");
        assert_eq!(*stored, now, "newer timestamp must refresh the key");
    }

    #[test]
    fn test_route_limiter_concurrent_sweep_cannot_push_tracked_keys_over_cap() {
        // A stale key racing a sweep must not come back over the
        // cap: every round starts at the cap with stale keys only,
        // then stale-key requests, new-key requests and a looping
        // sweep run together. A stale request whose key the sweep
        // evicted must face the cap check like any new key, so
        // the tracked count must never exceed the cap.
        use std::sync::Barrier;
        const CAP: usize = 32;
        const THREADS: usize = 8;
        const KEYS_PER_THREAD: usize = 4;
        const ROUNDS: usize = 60;
        let mut worst = 0usize;
        for round in 0..ROUNDS {
            let limiter = Arc::new(build_route_limiter(1000, 1));
            for t in 0..THREADS {
                for k in 0..KEYS_PER_THREAD {
                    limiter
                        .known_keys
                        .insert(format!("stale-{t}-{k}"), aged_instant(2));
                }
            }
            assert_eq!(limiter.tracked_len(), CAP);
            let barrier = Arc::new(Barrier::new(2 * THREADS + 1));
            let mut handles = Vec::new();
            for t in 0..THREADS {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    for k in 0..KEYS_PER_THREAD {
                        limiter.check(&format!("stale-{t}-{k}"), CAP);
                    }
                }));
            }
            for t in 0..THREADS {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    for k in 0..KEYS_PER_THREAD {
                        limiter.check(&format!("new-{t}-{k}"), CAP);
                    }
                }));
            }
            {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..500 {
                        limiter.sweep();
                    }
                }));
            }
            for handle in handles {
                handle.join().expect("limiter thread must not panic");
            }
            let len = limiter.tracked_len();
            worst = worst.max(len);
            assert!(
                len <= CAP,
                "round {round}: tracked keys {len} exceeded cap {CAP}"
            );
        }
        assert!(worst <= CAP, "tracked keys reached {worst}, over cap {CAP}");
    }

    #[test]
    fn test_build_route_metas_propagates_middleware_to_later_routes() {
        // Middleware attaches by handler name, so a route registered
        // after the attachment (starting with empty lists) must
        // still run it. Other handlers are unaffected.
        let routes = [
            RouteDefinition {
                method: "GET".into(),
                path: "/a".into(),
                handler_name: "shared".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: None,
                before_middleware: vec!["auth".into()],
                after_middleware: vec!["log".into()],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
            RouteDefinition {
                method: "GET".into(),
                path: "/b".into(),
                handler_name: "shared".into(),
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
                path: "/c".into(),
                handler_name: "other".into(),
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");
        assert_eq!(metas[0].before_middleware, vec!["auth"]);
        assert_eq!(
            metas[1].before_middleware,
            vec!["auth"],
            "later route with the same handler must run the attachment"
        );
        assert_eq!(metas[1].after_middleware, vec!["log"]);
        assert!(
            metas[2].before_middleware.is_empty() && metas[2].after_middleware.is_empty(),
            "a different handler must not inherit the attachments"
        );
    }

    #[test]
    fn test_params_schema_combination_cap_boundary_and_duplicates() {
        // Exactly at the cap still validates; one distinct value
        // past it fails closed; repeats of one value collapse to a
        // single candidate and never trip the cap.
        let meta = meta_with_params_schema(r#"{"type":"object"}"#);
        let path = HashMap::new();

        let at: Vec<String> = (0..256).map(|i| i.to_string()).collect();
        let at_refs: Vec<&str> = at.iter().map(String::as_str).collect();
        assert_params_pass(&meta, &path, &[("x", &at_refs[..])]);

        let over: Vec<String> = (0..257).map(|i| i.to_string()).collect();
        let over_refs: Vec<&str> = over.iter().map(String::as_str).collect();
        let errors = params_errors(&meta, &path, &[("x", &over_refs[..])]);
        assert!(
            errors.iter().any(|e| e.contains("too many")),
            "257 distinct values must fail closed: {errors:?}"
        );

        let repeats: Vec<&str> = vec!["0"; 300];
        assert_params_pass(&meta, &path, &[("x", &repeats[..])]);
    }

    #[actix_web::test]
    async fn test_shared_handler_routes_have_separate_rate_budgets() {
        // Contract: the per-route limiter is keyed by client IP
        // inside each route's own limiter, so two routes sharing a
        // handler each get the full configured budget. Exhausting
        // one route must not throttle the other. This runs through
        // the production pipeline with a fake VM, not the echo
        // test handler, so the production limiter is what is
        // actually exercised.
        let routes = vec![
            RouteDefinition {
                method: "GET".into(),
                path: "/a".into(),
                handler_name: "shared".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: Some((2, 60)),
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
            RouteDefinition {
                method: "GET".into(),
                path: "/b".into(),
                handler_name: "shared".into(),
                description: None,
                tags: vec![],
                constraints: vec![],
                rate_limit: Some((2, 60)),
                before_middleware: vec![],
                after_middleware: vec![],
                body_schema: None,
                params_schema: None,
                response_schemas: Vec::new(),
            },
        ];
        let (state, vm_rx) = build_test_app_state_with_vm();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake_vm = spawn_fake_vm(vm_rx, Arc::clone(&hits));
        let app = aw_test::init_service(build_prod_test_app_with_state(routes, state)).await;

        // One peer address for every request, so /a and /b share
        // the same client key and only route identity separates
        // their budgets. Without a peer address the production
        // pipeline skips the limiter entirely.
        let peer: std::net::SocketAddr = "203.0.113.7:40000".parse().expect("peer addr");

        for uri in ["/a", "/a"] {
            let req = aw_test::TestRequest::get()
                .uri(uri)
                .peer_addr(peer)
                .to_request();
            let resp = aw_test::call_service(&app, req).await;
            assert_eq!(resp.status(), 200, "{uri} within its budget");
        }
        let req = aw_test::TestRequest::get()
            .uri("/a")
            .peer_addr(peer)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 429, "/a exhausted its own budget");

        for uri in ["/b", "/b"] {
            let req = aw_test::TestRequest::get()
                .uri(uri)
                .peer_addr(peer)
                .to_request();
            let resp = aw_test::call_service(&app, req).await;
            assert_eq!(
                resp.status(),
                200,
                "{uri} has its own budget despite the shared handler"
            );
        }
        let req = aw_test::TestRequest::get()
            .uri("/b")
            .peer_addr(peer)
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 429, "/b exhausted its own budget");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "only the four in-budget requests must reach the VM"
        );

        fake_vm.abort();
    }

    #[actix_web::test]
    async fn test_root_static_mount_does_not_shadow_framework_endpoints() {
        use super::super::test_support::build_test_app_state;
        use actix_web::App;

        let dir =
            std::env::temp_dir().join(format!("bolt-root-static-openapi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file.txt"), "hello").unwrap();
        std::fs::write(dir.join("index.html"), "index").unwrap();

        let static_routes = vec![StaticRoute {
            url_path: "/".into(),
            dir_path: dir.to_string_lossy().into_owned(),
        }];
        let spec = Some(
            r#"{"openapi":"3.0.0","info":{"title":"t","version":"1"},"paths":{}}"#.to_string(),
        );
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &[],
            &[],
            &[],
            &[],
            &static_routes,
            &spec,
        ))
        .await;

        let req = aw_test::TestRequest::get()
            .uri("/openapi.json")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "the spec must win over the root static wildcard"
        );
        let body = aw_test::read_body(resp).await;
        assert!(String::from_utf8_lossy(&body).contains("openapi"));

        let req = aw_test::TestRequest::get().uri("/docs").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 302, "the docs redirect must win too");

        let req = aw_test::TestRequest::get().uri("/file.txt").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the wildcard still serves files");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "hello");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[actix_web::test]
    async fn test_static_mount_decodes_encoded_file_names() {
        use super::super::test_support::build_test_app_state;
        use actix_web::App;

        let dir = std::env::temp_dir().join(format!("bolt-static-decode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a+b.txt"), "plus").unwrap();
        std::fs::write(dir.join(".hidden"), "secret").unwrap();
        std::fs::write(dir.join("file.txt"), "hello").unwrap();

        let static_routes = vec![StaticRoute {
            url_path: "/".into(),
            dir_path: dir.to_string_lossy().into_owned(),
        }];
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &[],
            &[],
            &[],
            &[],
            &static_routes,
            &None,
        ))
        .await;

        // The router leaves %2B undecoded in captures; the handler
        // decodes it, so the file with a literal '+' is served.
        let req = aw_test::TestRequest::get().uri("/a%2Bb.txt").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "encoded plus must resolve to the file");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "plus");

        // An encoded leading dot is still a dotfile after decoding.
        let req = aw_test::TestRequest::get().uri("/%2Ehidden").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 404, "encoded dotfile must stay hidden");

        // An encoded traversal segment is rejected after decoding.
        let req = aw_test::TestRequest::get()
            .uri("/..%2Ffile.txt")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 404, "encoded traversal must be rejected");

        let req = aw_test::TestRequest::get().uri("/file.txt").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "plain names still serve");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[actix_web::test]
    async fn test_deferred_param_route_beats_root_static_mount() {
        use super::super::test_support::build_test_app_state_with_vm;
        use actix_web::App;

        // A root static mount is a wildcard, so it used to be
        // registered before deferred parameter routes and answered
        // GET /123 with 404 when no matching file existed. The
        // spec is present so /{id} lands in the deferred tier;
        // without one it is a normal route and already precedes
        // the static mount.
        let dir =
            std::env::temp_dir().join(format!("bolt-root-static-deferred-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("file.txt"), "nested").unwrap();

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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");
        let static_routes = vec![StaticRoute {
            url_path: "/".into(),
            dir_path: dir.to_string_lossy().into_owned(),
        }];
        let spec = Some(
            r#"{"openapi":"3.0.0","info":{"title":"t","version":"1"},"paths":{}}"#.to_string(),
        );
        let (state, vm_rx) = build_test_app_state_with_vm();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake_vm = spawn_fake_vm(vm_rx, Arc::clone(&hits));
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(web::Data::new(state)),
            &routes,
            &metas,
            &[],
            &[],
            &static_routes,
            &spec,
        ))
        .await;

        let req = aw_test::TestRequest::get().uri("/123").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "the parameter route must win over the root static wildcard"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the parameter request must reach the VM"
        );

        // The static mount still serves files the single-segment
        // parameter route cannot match.
        let req = aw_test::TestRequest::get()
            .uri("/sub/file.txt")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "the static mount must still serve files"
        );
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "nested");

        // Framework endpoints still come first.
        let req = aw_test::TestRequest::get()
            .uri("/openapi.json")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the spec must still win over both");

        fake_vm.abort();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[actix_web::test]
    async fn test_named_static_mount_beats_deferred_param_route() {
        use super::super::test_support::build_test_app_state_with_vm;
        use actix_web::App;

        // A named static mount owns its prefix: an existing file
        // under /assets must win over a deferred two-segment
        // parameter route that also matches the path. The root
        // mount stays behind the deferred routes, so /{id} still
        // answers /123 and the root mount still serves files no
        // route matches.
        let assets_dir =
            std::env::temp_dir().join(format!("bolt-named-static-assets-{}", std::process::id()));
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("logo.svg"), "<svg/>").unwrap();
        let root_dir =
            std::env::temp_dir().join(format!("bolt-named-static-root-{}", std::process::id()));
        std::fs::create_dir_all(root_dir.join("sub").join("deep")).unwrap();
        std::fs::write(root_dir.join("sub").join("deep").join("file.txt"), "nested").unwrap();

        let routes = vec![
            RouteDefinition {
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
            },
            RouteDefinition {
                method: "GET".into(),
                path: "/{a}/{b}".into(),
                handler_name: "by_ab".into(),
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");
        let static_routes = vec![
            StaticRoute {
                url_path: "/assets".into(),
                dir_path: assets_dir.to_string_lossy().into_owned(),
            },
            StaticRoute {
                url_path: "/".into(),
                dir_path: root_dir.to_string_lossy().into_owned(),
            },
        ];
        let spec = Some(
            r#"{"openapi":"3.0.0","info":{"title":"t","version":"1"},"paths":{}}"#.to_string(),
        );
        let (state, vm_rx) = build_test_app_state_with_vm();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake_vm = spawn_fake_vm(vm_rx, Arc::clone(&hits));
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(web::Data::new(state)),
            &routes,
            &metas,
            &[],
            &[],
            &static_routes,
            &spec,
        ))
        .await;

        // The named mount serves its file instead of the deferred
        // two-segment route: the fake VM answers 200 "ok", so the
        // body and the hit count tell the two apart.
        let req = aw_test::TestRequest::get()
            .uri("/assets/logo.svg")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the named mount must answer");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "<svg/>", "the file must win over the deferred route");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the deferred route must not run for an existing static file"
        );

        // The deferred single-segment route still answers /123
        // ahead of the root wildcard.
        let req = aw_test::TestRequest::get().uri("/123").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the parameter route must win /123");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the parameter request must reach the VM"
        );

        // The root mount still serves files no route matches.
        let req = aw_test::TestRequest::get()
            .uri("/sub/deep/file.txt")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the root mount must still serve files");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "nested");

        fake_vm.abort();
        std::fs::remove_dir_all(&assets_dir).unwrap();
        std::fs::remove_dir_all(&root_dir).unwrap();
    }

    #[actix_web::test]
    async fn test_named_static_mount_falls_through_on_missing_file() {
        use super::super::test_support::build_test_app_state_with_vm;
        use actix_web::App;

        // A named static mount owns its prefix only for files it
        // actually has. A request for a missing file under /assets
        // must fall through to the deferred routes it would
        // otherwise shadow: a three-segment HTTP parameter route,
        // a deferred WebSocket route, and a deferred SSE route.
        // An existing file must still win over the deferred
        // routes, and /{id} must still answer /123 ahead of the
        // root wildcard.
        let assets_dir =
            std::env::temp_dir().join(format!("bolt-named-static-missing-{}", std::process::id()));
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("logo.svg"), "<svg/>").unwrap();
        let root_dir = std::env::temp_dir().join(format!(
            "bolt-named-static-missing-root-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root_dir.join("sub")).unwrap();
        std::fs::write(root_dir.join("sub").join("file.txt"), "nested").unwrap();

        let routes = vec![
            RouteDefinition {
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
            },
            RouteDefinition {
                method: "GET".into(),
                path: "/{a}/{b}/{c}".into(),
                handler_name: "by_abc".into(),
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");
        let ws_routes = vec![WsRouteDefinition {
            path: "/{tenant}/live".into(),
            on_connect: None,
            on_message: None,
            on_disconnect: None,
            before_middleware: vec![],
            after_middleware: vec![],
        }];
        let sse_routes = vec![SseRouteDefinition {
            path: "/{tenant}/events".into(),
            handler_name: "events".into(),
            filter_params: false,
        }];
        let static_routes = vec![
            StaticRoute {
                url_path: "/assets".into(),
                dir_path: assets_dir.to_string_lossy().into_owned(),
            },
            StaticRoute {
                url_path: "/".into(),
                dir_path: root_dir.to_string_lossy().into_owned(),
            },
        ];
        let spec = Some(
            r#"{"openapi":"3.0.0","info":{"title":"t","version":"1"},"paths":{}}"#.to_string(),
        );
        let (state, vm_rx) = build_test_app_state_with_vm();
        // handle_sse answers 404 without a broadcast channel for
        // the route pattern, so seed one like run_server does.
        state.sse_broadcast_channels.lock().insert(
            "/{tenant}/events".to_string(),
            tokio::sync::broadcast::channel::<super::super::SseEvent>(16).0,
        );
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake_vm = spawn_fake_vm(vm_rx, Arc::clone(&hits));
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(web::Data::new(state)),
            &routes,
            &metas,
            &ws_routes,
            &sse_routes,
            &static_routes,
            &spec,
        ))
        .await;

        // The existing file still wins over the deferred routes.
        let req = aw_test::TestRequest::get()
            .uri("/assets/logo.svg")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the named mount must answer");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "<svg/>", "the file must win over the deferred route");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the deferred route must not run for an existing static file"
        );

        // A missing file falls through to the deferred HTTP route.
        let req = aw_test::TestRequest::get().uri("/assets/x/y").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "a missing file must fall through to the deferred route"
        );
        let body = aw_test::read_body(resp).await;
        assert_eq!(
            body, "ok",
            "the deferred route must answer the missing file"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the missing-file request must reach the VM"
        );

        // A missing file falls through to the deferred SSE route.
        let req = aw_test::TestRequest::get()
            .uri("/assets/events")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            200,
            "a missing file must fall through to the deferred SSE route"
        );
        assert!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("text/event-stream")),
            "the SSE route must answer, got headers: {:?}",
            resp.headers()
        );

        // A missing file falls through to the deferred WS route:
        // no connect handler is registered, so the handshake
        // upgrades straight away.
        let req = aw_test::TestRequest::get()
            .uri("/assets/live")
            .insert_header(("connection", "upgrade"))
            .insert_header(("upgrade", "websocket"))
            .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
            .insert_header(("sec-websocket-version", "13"))
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            101,
            "a missing file must fall through to the deferred WS route"
        );

        // A missing file no route handles still answers 404, not
        // the 405 actix reports for a path whose resource matched
        // but whose routes all declined.
        let req = aw_test::TestRequest::get()
            .uri("/assets/missing.txt")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            404,
            "an unhandled missing file must answer 404"
        );

        // The deferred single-segment route still answers /123
        // ahead of the root wildcard.
        let req = aw_test::TestRequest::get().uri("/123").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the parameter route must win /123");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the parameter request must reach the VM"
        );

        // The root mount still serves files no route matches.
        let req = aw_test::TestRequest::get()
            .uri("/sub/file.txt")
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "the root mount must still serve files");
        let body = aw_test::read_body(resp).await;
        assert_eq!(body, "nested");

        fake_vm.abort();
        std::fs::remove_dir_all(&assets_dir).unwrap();
        std::fs::remove_dir_all(&root_dir).unwrap();
    }

    #[actix_web::test]
    async fn test_deferred_routes_keep_registration_order_without_openapi() {
        use super::super::test_support::build_test_app_state;
        use actix_web::App;

        // `/{id}` is registered first and can match `/users`; its
        // constraint makes the match observable: when `/{id}` wins,
        // the request fails the constraint with a 400 before any
        // handler runs. When `/users` wins, the request reaches
        // the (absent) VM and the test pipeline answers 503.
        let routes = vec![
            RouteDefinition {
                method: "GET".into(),
                path: "/{id}".into(),
                handler_name: "by_id".into(),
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
            RouteDefinition {
                method: "GET".into(),
                path: "/users".into(),
                handler_name: "users".into(),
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
        let metas = build_route_metas(&routes).expect("test routes have valid schemas");

        // No spec: no framework endpoints to protect, so `/{id}`
        // keeps its earlier registration position and wins.
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &routes,
            &metas,
            &[],
            &[],
            &[],
            &None,
        ))
        .await;
        let req = aw_test::TestRequest::get().uri("/users").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            400,
            "without a spec the earlier parameter route must win /users"
        );

        // With a spec: `/{id}` is deferred behind `/users`, so the
        // exact route wins and the request proceeds past routing.
        let spec = Some(
            r#"{"openapi":"3.0.0","info":{"title":"t","version":"1"},"paths":{}}"#.to_string(),
        );
        let state_data = web::Data::new(build_test_app_state());
        let app = aw_test::init_service(build_route_app(
            App::new().app_data(state_data),
            &routes,
            &metas,
            &[],
            &[],
            &[],
            &spec,
        ))
        .await;
        let req = aw_test::TestRequest::get().uri("/users").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            503,
            "with a spec the exact route must win /users"
        );
        let req = aw_test::TestRequest::get().uri("/123").to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(
            resp.status(),
            503,
            "the deferred route still serves numeric ids"
        );
    }

    #[test]
    fn test_params_schema_invalid_property_schema_fails_startup() {
        // A genuinely invalid schema must still fail at startup; the
        // whole-schema compile is the guard.
        let routes = [RouteDefinition {
            method: "GET".into(),
            path: "/users/{id}".into(),
            handler_name: "get_user".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
            body_schema: None,
            params_schema: Some(
                r#"{"type":"object","properties":{"verbose":{"type":"nonsense"}}}"#.to_string(),
            ),
            response_schemas: Vec::new(),
        }];
        match build_route_metas(&routes) {
            Ok(_) => panic!("invalid params schema must fail startup"),
            Err(err) => assert!(
                err.contains("invalid params schema"),
                "unexpected startup error: {err}"
            ),
        }
    }
}
