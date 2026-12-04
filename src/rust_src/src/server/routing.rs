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
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::{
    AppState, HttpServer, SseRouteDefinition, StaticRoute, WsRouteDefinition, check_openapi_ip,
    compile_json_schema, handle_request, is_ip_allowed, resolve_client_ip,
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
    pub limiter: OnceLock<Arc<governor::DefaultKeyedRateLimiter<String>>>,
    /// Compiled validator for the request body, when the route declares one.
    pub body_validator: Option<jsonschema::Validator>,
    /// Compiled validator for path and query params, when declared.
    pub params_validator: Option<jsonschema::Validator>,
}

/// Most validation error details returned to a client in one response.
/// A schema with many failing rules must not produce an unbounded body.
pub(crate) const MAX_VALIDATION_DETAILS: usize = 20;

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
    routes
        .iter()
        .map(|route| RouteMeta::from_definition(route).map(Arc::new))
        .collect()
}

/// Validate a request against the schemas its route declares.
///
/// Returns the validation error details, capped at
/// [`MAX_VALIDATION_DETAILS`]; an empty vector means the request passes.
/// Routes without schemas always pass. The body must be JSON when a body
/// schema is declared. Params are checked as one object built from the
/// path params and the first value of each query key, all as strings;
/// a path param wins over a query key of the same name.
pub(crate) fn validate_route_schemas(
    meta: &RouteMeta,
    body_bytes: &[u8],
    path_params: &HashMap<String, String>,
    query: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();

    if let Some(validator) = &meta.body_validator {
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
        let value = serde_json::Value::Object(merged);
        errors.extend(
            validator
                .iter_errors(&value)
                .take(MAX_VALIDATION_DETAILS)
                .map(|e| e.to_string()),
        );
    }

    errors.truncate(MAX_VALIDATION_DETAILS);
    errors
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

/// Build the per-route keyed limiter from `(max_requests, window_seconds)`.
pub(crate) fn build_route_limiter(
    max_req: u64,
    window_secs: u64,
) -> Arc<governor::DefaultKeyedRateLimiter<String>> {
    let burst = NonZeroU32::new(max_req as u32)
        .unwrap_or_else(|| NonZeroU32::new(1).expect("one is non-zero"));
    let max_req_u32 = (max_req as u32).max(1);
    let window_nanos = Duration::from_secs(window_secs.max(1)).as_nanos();
    let period_nanos = (window_nanos / u128::from(max_req_u32)).max(1) as u64;
    let quota = Quota::with_period(Duration::from_nanos(period_nanos))
        .expect("period is clamped to at least one nanosecond")
        .allow_burst(burst);
    Arc::new(RateLimiter::keyed(quota))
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

/// Register all user routes plus framework endpoints on the app.
///
/// Registration order matters: actix matches routes in registration order,
/// so catch-all routes (`/*`, `/*name`) are registered last to prevent them
/// from shadowing framework endpoints (`OpenAPI` spec, docs UI) and static
/// file mounts.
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
    let mut catch_all_routes: Vec<(&RouteDefinition, &Arc<RouteMeta>)> = Vec::new();
    let mut normal_routes: Vec<(&RouteDefinition, &Arc<RouteMeta>)> = Vec::new();
    for (route, meta) in routes.iter().zip(route_metas) {
        if is_catch_all_path(&route.path) {
            catch_all_routes.push((route, meta));
        } else {
            normal_routes.push((route, meta));
        }
    }

    for (route, meta) in normal_routes {
        app = register_http_route(app, &route.method, &route.path, Arc::clone(meta));
    }

    let mut catch_all_ws: Vec<&WsRouteDefinition> = Vec::new();
    for ws_route in ws_routes {
        let path = convert_path_params(&ws_route.path);
        if is_catch_all_path(&path) {
            catch_all_ws.push(ws_route);
            continue;
        }
        app = register_ws_route(app, &path, ws_route);
    }

    let mut catch_all_sse: Vec<&SseRouteDefinition> = Vec::new();
    for sse_route in sse_routes {
        let path = convert_path_params(&sse_route.path);
        if is_catch_all_path(&path) {
            catch_all_sse.push(sse_route);
            continue;
        }
        app = register_sse_route(app, &path);
    }

    for static_route in static_routes {
        let url_path = static_route.url_path.trim_end_matches('/');
        let url_path = if url_path.is_empty() { "/" } else { url_path };
        let dir_path = static_route.dir_path.clone();
        let canonical_root = std::path::Path::new(&dir_path).canonicalize().ok();
        // The raw Files service bypassed IP allow/deny lists.
        // Guarded handler keeps the canonicalized path filter, index_file
        // and dotfile-hiding semantics, and answers GET + HEAD.
        let mount = format!("{url_path}/{{bolt_static_path:.*}}");
        // Move (not clone) into the handler captures: neither value is
        // used again in this iteration (clippy redundant_clone).
        let dir_for_handler = dir_path;
        let root_for_handler = canonical_root;
        let handler = move |req: HttpRequest, state: web::Data<AppState>| {
            let dir = dir_for_handler.clone();
            let root = root_for_handler.clone();
            async move {
                let peer = req
                    .peer_addr()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_default();
                let ip_str = resolve_client_ip(&peer, req.headers(), &state.proxy_networks);
                // Fail closed like check_openapi_ip. The
                // old `if let Ok(ip) = parse` shape skipped the check
                // entirely when the address did not parse (peer_addr
                // defaults to "", which never parses).
                let parsed_ip = ip_str
                    .parse::<std::net::IpAddr>()
                    .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
                if !is_ip_allowed(parsed_ip, &state.ip_whitelist, &state.ip_blacklist) {
                    return HttpResponse::Forbidden().body("Forbidden");
                }
                let rel: String = req
                    .match_info()
                    .get("bolt_static_path")
                    .unwrap_or("")
                    .to_string();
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
                match actix_files::NamedFile::open_async(resolved).await {
                    Ok(f) => f.into_response(&req),
                    Err(_) => HttpResponse::NotFound().body("Not Found"),
                }
            }
        };
        app = app.route(
            &mount,
            web::route()
                .guard(actix_web::guard::Any(actix_web::guard::Get()).or(actix_web::guard::Head()))
                .to(handler.clone()),
        );
        if url_path != "/" {
            app = app.route(
                url_path,
                web::route()
                    .guard(
                        actix_web::guard::Any(actix_web::guard::Get()).or(actix_web::guard::Head()),
                    )
                    .to(handler),
            );
        }
    }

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
        let path = convert_path_params(&sse_route.path);
        app = register_sse_route(app, &path);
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
    use super::super::test_support::build_test_app;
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
            validate_route_schemas(&metas[0], br#"{"name":"ada"}"#, &params, &query).is_empty(),
            "valid body must pass"
        );
        let errors = validate_route_schemas(&metas[0], br#"{"name":""}"#, &params, &query);
        assert!(!errors.is_empty(), "empty name must fail");
        let errors = validate_route_schemas(&metas[0], b"not json", &params, &query);
        assert!(
            errors.iter().any(|e| e.contains("invalid JSON")),
            "non-JSON body must report a parse error: {errors:?}"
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
            validate_route_schemas(&metas[0], b"", &params, &query).is_empty(),
            "valid params must pass"
        );
        params.insert("id".into(), "abc".into());
        assert!(
            !validate_route_schemas(&metas[0], b"", &params, &query).is_empty(),
            "non-numeric id must fail"
        );
        params.insert("id".into(), "42".into());
        query.insert("verbose".into(), vec!["9".into()]);
        assert!(
            !validate_route_schemas(&metas[0], b"", &params, &query).is_empty(),
            "verbose outside the enum must fail"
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
        let errors = validate_route_schemas(&metas[0], b"{}", &HashMap::new(), &HashMap::new());
        assert_eq!(errors.len(), MAX_VALIDATION_DETAILS);
    }

    #[actix_web::test]
    async fn test_integration_schema_body_validation() {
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
        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::post()
            .uri("/users")
            .set_payload(br#"{"name":"ada"}"#.to_vec())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);

        let req = aw_test::TestRequest::post()
            .uri("/users")
            .set_payload(br#"{"name":""}"#.to_vec())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400);
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["error"], "validation failed");
        let details = body["details"].as_array().expect("details array");
        assert_ne!(details.len(), 0, "details must not be empty");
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
}
