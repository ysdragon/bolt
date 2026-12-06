// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! HTTP Server Core

pub mod auth;
pub mod cache;
pub mod config;
pub mod cron;
pub mod logging;
pub mod middleware;
pub mod openapi;
pub mod rate_limit;
pub mod request;
pub mod response;
pub mod routing;
pub mod run;
pub mod sessions;
pub mod sse;
pub mod static_files;
pub mod templates;
pub mod uploads;
pub mod util;
pub mod validation;
pub mod websocket;

unsafe extern "C" {
    /// Clears Ring's stuck error flags before each handler dispatch.
    /// Compiled from `shim/bolt_vm_shim.c` by build.rs against $RING's headers.
    fn bolt_vm_clear_error_flag(pVM: *mut std::ffi::c_void);
    /// Reports whether the VM has an active error (runcode failure signal).
    fn bolt_vm_error_active(pVM: *mut std::ffi::c_void) -> i32;
}

pub use auth::*;
pub use cache::*;
pub use config::*;
pub use cron::*;
pub use logging::*;
pub use middleware::*;
pub use openapi::*;
pub use rate_limit::*;
pub use request::*;
pub use response::*;
pub use routing::*;
pub use run::*;
pub use sessions::*;
pub use sse::*;
pub use static_files::*;
pub use templates::*;
pub use uploads::*;
pub use util::*;
pub use validation::*;
pub use websocket::*;

use dashmap::DashMap;
use moka::sync::Cache;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ipnetwork::IpNetwork;

// Hand-written Debug impls: derived Debug would print live
// secrets (session/CSRF secrets, session ids, Authorization headers, cookie
// values, request/response bodies) into any log line or panic message that
// formats these types. Redact secret-bearing fields; print counts/lengths
// for bulk data.

impl std::fmt::Debug for HttpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpServer")
            .field("port", &self.port)
            .field("host", &self.host)
            .field("routes", &self.routes.len())
            .field("ws_routes", &self.ws_routes.len())
            .field("sse_routes", &self.sse_routes.len())
            .field("static_routes", &self.static_routes.len())
            .field(
                "csrf_secret",
                &self.csrf_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("session_secret", &"<redacted>")
            .field("ws_clients", &self.ws_clients.len())
            .field("sse_max_subscribers", &self.sse_max_subscribers)
            .field("jobs", &self.job_registry.len())
            .finish_non_exhaustive()
    }
}

/// Struct vmptr(pub *mut c void);.
#[derive(Debug)]
pub struct VmPtr(pub *mut c_void);

// SAFETY: The VM pointer is only dereferenced on the dedicated bolt-vm thread
// while run_server is active, and on the Ring main thread strictly BEFORE
// bolt_listen starts or AFTER it returns (run_server joins the VM thread
// before returning). The Mutex serializes handle ownership, not
// VM access; exclusion comes from that lifecycle, not from the lock.
unsafe impl Send for VmPtr {}
// SAFETY: `VmPtr` is only dereferenced from the single bolt-vm thread, or on the
// Ring main thread before the VM starts / after it is joined.
unsafe impl Sync for VmPtr {}

/// HTTP Server state
#[expect(
    clippy::type_complexity,
    reason = "HttpServer fields mirror the Ring-facing state layout"
)]
pub struct HttpServer {
    /// Port.
    pub port: u16,
    /// Host.
    pub host: String,
    /// Routes.
    pub routes: Vec<RouteDefinition>,
    /// Ws routes.
    pub ws_routes: Vec<WsRouteDefinition>,
    /// Sse routes.
    pub sse_routes: Vec<SseRouteDefinition>,
    /// Static routes.
    pub static_routes: Vec<StaticRoute>,
    /// Middlewares.
    pub middlewares: Vec<String>,
    /// Before handlers.
    pub before_handlers: Vec<String>,
    /// After handlers.
    pub after_handlers: Vec<String>,
    /// Cors.
    pub cors: CorsConfig,
    /// Compression.
    pub compression: bool,
    /// Tls.
    pub tls: TlsConfig,
    /// Config.
    pub config: ServerConfig,
    /// Start time.
    pub start_time: Instant,
    /// Sessions.
    pub sessions: Arc<Cache<String, Arc<Mutex<HashMap<String, String>>>>>,
    /// Max multipart fields.
    pub max_multipart_fields: usize,
    /// Max multipart field size.
    pub max_multipart_field_size: usize,
    /// Cache.
    pub cache: Arc<Cache<String, (String, u64)>>,
    /// Ws broadcast tx.
    pub ws_broadcast_tx: tokio::sync::broadcast::Sender<String>,
    /// Vm.
    pub vm: Arc<Mutex<VmPtr>>,
    /// Running.
    pub running: Arc<Mutex<bool>>,
    /// Current request.
    pub current_request: Arc<Mutex<Option<RequestContext>>>,
    /// Current response.
    pub current_response: Arc<Mutex<Option<PendingResponse>>>,
    /// Ws clients.
    pub ws_clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>>,
    /// Ws abort signals.
    pub ws_abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>>,
    /// Ws rooms.
    pub ws_rooms: Arc<DashMap<String, HashSet<String>>>,
    /// Ws client rooms.
    pub ws_client_rooms: Arc<DashMap<String, HashSet<String>>>,
    /// Ws event.
    pub ws_event: Arc<Mutex<Option<WsEventContext>>>,
    /// Sse broadcast channels.
    pub sse_broadcast_channels:
        Arc<Mutex<HashMap<String, tokio::sync::broadcast::Sender<SseEvent>>>>,
    /// Error handler.
    pub error_handler: Option<String>,
    /// Openapi spec.
    pub openapi_spec: Option<String>,
    /// Openapi enabled.
    pub openapi_enabled: bool,
    /// Openapi title.
    pub openapi_title: String,
    /// Openapi version.
    pub openapi_version: String,
    /// Openapi description.
    pub openapi_description: String,
    /// Server shutdown tx.
    pub server_shutdown_tx: tokio::sync::broadcast::Sender<()>,
    /// Template cache.
    pub template_cache: Arc<std::sync::RwLock<HashMap<String, (String, u128)>>>,
    /// Csrf secret.
    pub csrf_secret: Option<String>,
    /// Session secret.
    pub session_secret: String,
    /// Body size limit.
    pub body_size_limit: Arc<std::sync::atomic::AtomicUsize>,
    /// Ws connection count.
    pub ws_connection_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Ws per ip count.
    pub ws_per_ip_count: Arc<DashMap<String, usize>>,
    /// Ws client ips.
    pub ws_client_ips: Arc<DashMap<String, String>>,
    /// Ws max connections.
    pub ws_max_connections: usize,
    /// Ws max per ip.
    pub ws_max_per_ip: usize,
    /// Ws message rate limit.
    pub ws_message_rate_limit: u64,
    /// Ws event aborted.
    pub ws_event_aborted: Arc<Mutex<bool>>,
    /// Ws dropped count.
    pub ws_dropped_count: Arc<std::sync::atomic::AtomicU64>,
    /// Sse max subscribers.
    pub sse_max_subscribers: usize,
    /// Scheduled interval jobs.
    pub job_registry: Arc<JobRegistry>,
}

impl HttpServer {
    /// New.
    pub fn new(vm: *mut c_void) -> Self {
        let mut server = Self {
            port: 3000,
            host: "0.0.0.0".to_string(),
            routes: Vec::new(),
            ws_routes: Vec::new(),
            sse_routes: Vec::new(),
            static_routes: Vec::new(),
            middlewares: Vec::new(),
            before_handlers: Vec::new(),
            after_handlers: Vec::new(),
            cors: CorsConfig::default(),
            compression: false,
            tls: TlsConfig::default(),
            config: ServerConfig::default(),
            start_time: Instant::now(),
            sessions: Arc::new(
                Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(Duration::from_secs(300))
                    .build(),
            ),
            max_multipart_fields: 0,     // initialized from config below
            max_multipart_field_size: 0, // initialized from config below
            cache: Arc::new(
                Cache::builder()
                    .max_capacity(10_000)
                    .expire_after(BoltCacheExpiry(300))
                    .build(),
            ),
            ws_broadcast_tx: tokio::sync::broadcast::channel(10_000).0,
            vm: Arc::new(Mutex::new(VmPtr(vm))),
            running: Arc::new(Mutex::new(false)),
            current_request: Arc::new(Mutex::new(None)),
            current_response: Arc::new(Mutex::new(None)),
            ws_clients: Arc::new(DashMap::new()),
            ws_abort_signals: Arc::new(DashMap::new()),
            ws_rooms: Arc::new(DashMap::new()),
            ws_client_rooms: Arc::new(DashMap::new()),
            ws_event: Arc::new(Mutex::new(None)),
            sse_broadcast_channels: Arc::new(Mutex::new(HashMap::new())),
            error_handler: None,
            openapi_spec: None,
            openapi_enabled: false,
            openapi_title: "Bolt API".to_string(),
            openapi_version: "1.0.0".to_string(),
            openapi_description: String::new(),
            server_shutdown_tx: tokio::sync::broadcast::channel(1).0,
            template_cache: Arc::new(std::sync::RwLock::new(HashMap::new())),
            csrf_secret: None,
            session_secret: uuid::Uuid::new_v4().to_string(),
            body_size_limit: Arc::new(std::sync::atomic::AtomicUsize::new(50 * 1024 * 1024)),
            ws_connection_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ws_per_ip_count: Arc::new(DashMap::new()),
            ws_client_ips: Arc::new(DashMap::new()),
            ws_max_connections: 1000,
            ws_max_per_ip: 10,
            ws_message_rate_limit: 100,
            ws_event_aborted: Arc::new(Mutex::new(false)),
            ws_dropped_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            sse_max_subscribers: 1000,
            job_registry: Arc::new(JobRegistry::new()),
        };
        server.max_multipart_fields = server.config.max_multipart_fields;
        server.max_multipart_field_size = server.config.max_multipart_field_size;
        server
    }

    /// Add ws route.
    pub fn add_ws_route(
        &mut self,
        path: &str,
        on_connect: Option<String>,
        on_message: Option<String>,
        on_disconnect: Option<String>,
    ) {
        self.ws_routes.push(WsRouteDefinition {
            path: path.to_string(),
            on_connect,
            on_message,
            on_disconnect,
            before_middleware: Vec::new(),
            after_middleware: Vec::new(),
        });
    }

    /// Add static.
    pub fn add_static(&mut self, url_path: &str, dir_path: &str) {
        self.static_routes.push(StaticRoute {
            url_path: url_path.to_string(),
            dir_path: dir_path.to_string(),
        });
    }

    /// Add route.
    pub fn add_route(&mut self, method: &str, path: &str, handler_name: &str) {
        let actix_path = convert_path_params(path);
        self.routes.push(RouteDefinition {
            method: method.to_uppercase(),
            path: actix_path,
            handler_name: handler_name.to_string(),
            description: None,
            tags: Vec::new(),
            constraints: Vec::new(),
            rate_limit: None,
            before_middleware: Vec::new(),
            after_middleware: Vec::new(),
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        });
    }

    /// Set route description.
    pub fn set_route_description(&mut self, method: &str, path: &str, description: &str) {
        let actix_path = convert_path_params(path);
        for route in &mut self.routes {
            if route.method == method.to_uppercase() && route.path == actix_path {
                route.description = Some(description.to_string());
                break;
            }
        }
    }

    /// Add route tag.
    pub fn add_route_tag(&mut self, method: &str, path: &str, tag: &str) {
        let actix_path = convert_path_params(path);
        for route in &mut self.routes {
            if route.method == method.to_uppercase() && route.path == actix_path {
                if !route.tags.contains(&tag.to_string()) {
                    route.tags.push(tag.to_string());
                }
                break;
            }
        }
    }

    /// Add constraint. Returns true when at least one route matched.
    pub fn add_constraint(&mut self, handler_name: &str, param_name: &str, pattern: &str) -> bool {
        let mut found = false;
        for route in &mut self.routes {
            if route.handler_name == handler_name {
                route
                    .constraints
                    .push((param_name.to_string(), pattern.to_string()));
                found = true;
            }
        }
        found
    }

    /// Set the request body schema on every route with this handler name.
    /// Returns true when at least one route matched.
    pub fn set_route_body_schema(&mut self, handler_name: &str, schema_text: &str) -> bool {
        let mut found = false;
        for route in &mut self.routes {
            if route.handler_name == handler_name {
                route.body_schema = Some(schema_text.to_string());
                found = true;
            }
        }
        found
    }

    /// Set the params schema on every route with this handler name.
    /// Returns true when at least one route matched.
    pub fn set_route_params_schema(&mut self, handler_name: &str, schema_text: &str) -> bool {
        let mut found = false;
        for route in &mut self.routes {
            if route.handler_name == handler_name {
                route.params_schema = Some(schema_text.to_string());
                found = true;
            }
        }
        found
    }

    /// Add a response schema for one status code on every route with this
    /// handler name, replacing an earlier schema for the same status.
    /// Returns true when at least one route matched.
    pub fn add_route_response_schema(
        &mut self,
        handler_name: &str,
        status: u16,
        schema_text: &str,
    ) -> bool {
        let mut found = false;
        for route in &mut self.routes {
            if route.handler_name == handler_name {
                if let Some(existing) = route
                    .response_schemas
                    .iter_mut()
                    .find(|(code, _)| *code == status)
                {
                    existing.1 = schema_text.to_string();
                } else {
                    route
                        .response_schemas
                        .push((status, schema_text.to_string()));
                }
                found = true;
            }
        }
        found
    }
}

// Actix Web application state
#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "fields mirror independent server config toggles fixed at listen time"
)]
pub(crate) struct AppState {
    sse_broadcast_channels: Arc<Mutex<HashMap<String, tokio::sync::broadcast::Sender<SseEvent>>>>,
    vm_tx: tokio::sync::mpsc::Sender<VmWork>,
    ws_broadcast_tx: tokio::sync::broadcast::Sender<String>,
    ws_clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>>,
    ws_abort_signals: Arc<DashMap<String, tokio::sync::broadcast::Sender<()>>>,
    ws_rooms: Arc<DashMap<String, HashSet<String>>>,
    ws_client_rooms: Arc<DashMap<String, HashSet<String>>>,
    ip_whitelist: Vec<IpNetwork>,
    ip_blacklist: Vec<IpNetwork>,
    /// Trusted proxy networks, parsed once at listen time.
    proxy_networks: Vec<IpNetwork>,
    body_size_limit: Arc<std::sync::atomic::AtomicUsize>,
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
    sse_routes: Vec<SseRouteDefinition>,
    ws_dropped_count: Arc<std::sync::atomic::AtomicU64>,
    sse_subscriber_counts: Arc<DashMap<String, usize>>,
    sse_max_subscribers: usize,
    request_timeout_ms: u64,
    request_id_uuid: bool,
    tls_enabled: bool,
    /// True when session cookies use the secure `__Host-` name (TLS on
    /// or secure cookies forced). Decides which cookie name the
    /// request pipeline reads the session id from.
    secure_cookies: bool,
}

/// True while a server is listening. Security/session/cache
/// configuration must not change under running workers; reset on stop so a
/// restarted server can be reconfigured before its next listen.
///
/// Process-global, not per-server. That matches the
/// single-VM architecture (one Ring VM thread serves every `HttpServer` in
/// the process), but a second server object in the same process shares
/// this gate: starting one server locks configuration for both.
pub static SERVER_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) mod test_support {
    use super::{
        AppState, Arc, DashMap, HashMap, Mutex, RouteDefinition, RouteMeta, VmWork,
        build_route_metas, check_route_constraints, is_ip_allowed, next_request_id,
        parse_client_ip, request_id_string, validate_route_schemas,
    };
    use actix_web::{App, web};
    use std::sync::OnceLock;

    // ========================================
    // Integration Test Helpers
    // ========================================

    /// Minimal route metadata for direct `.to()` test handlers, which are not
    /// registered through `RouteDefinition`.
    pub(crate) fn direct_route_meta() -> Arc<RouteMeta> {
        Arc::new(RouteMeta {
            handler_name: "direct".to_string(),
            constraints: Vec::new(),
            rate_limit: None,
            before_middleware: Vec::new(),
            after_middleware: Vec::new(),
            limiter: OnceLock::new(),
            body_validator: None,
            params_validator: None,
        })
    }

    /// Direct test handler for .`to()` usage (4 params, no `handler_name`)
    pub(crate) async fn test_handle_request_direct(
        req: actix_web::HttpRequest,
        state: web::Data<AppState>,
        payload: web::Payload,
    ) -> actix_web::HttpResponse {
        test_handle_request_core(req, state, payload, direct_route_meta()).await
    }

    /// Buffer the payload and run route schema validation, returning the
    /// 400 response when validation fails. Mirrors the real pipeline in
    /// `handle_request` so unit tests exercise the same behavior.
    async fn test_schema_validation_response(
        req: &actix_web::HttpRequest,
        payload: &mut web::Payload,
        meta: &RouteMeta,
        path_params: &HashMap<String, String>,
    ) -> Option<actix_web::HttpResponse> {
        use futures_util::StreamExt;
        if meta.body_validator.is_none() && meta.params_validator.is_none() {
            return None;
        }
        let mut body_bytes = Vec::new();
        while let Some(chunk) = payload.next().await {
            if let Ok(bytes) = chunk {
                body_bytes.extend_from_slice(&bytes);
            }
        }
        let query_map: HashMap<String, Vec<String>> =
            form_urlencoded::parse(req.query_string().as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .fold(HashMap::new(), |mut map, (k, v)| {
                    map.entry(k).or_default().push(v);
                    map
                });
        // Production passes None for multipart bodies (body schemas
        // describe JSON bodies) while still validating parameters.
        // Mirror that here so tests exercise the same behavior.
        let content_type = req
            .headers()
            .get(actix_web::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let body = if super::request::media_type_is(content_type, "multipart/form-data") {
            None
        } else {
            Some(body_bytes.as_slice())
        };
        let errors = validate_route_schemas(meta, body, path_params, &query_map);
        if errors.is_empty() {
            return None;
        }
        let body = serde_json::json!({
            "error": "validation failed",
            "details": errors,
        })
        .to_string();
        Some(
            actix_web::HttpResponse::BadRequest()
                .content_type("application/json")
                .body(body),
        )
    }

    pub(crate) async fn test_handle_request_core(
        req: actix_web::HttpRequest,
        state: web::Data<AppState>,
        mut payload: web::Payload,
        meta: Arc<RouteMeta>,
    ) -> actix_web::HttpResponse {
        // Build a minimal response using the same logic as handle_request
        // but skipping the VM channel entirely
        let path_params: HashMap<String, String> = req
            .match_info()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        if let Some(failed_param) = check_route_constraints(&meta, &path_params) {
            return actix_web::HttpResponse::BadRequest()
                .content_type("text/plain; charset=utf-8")
                .body(format!("Invalid parameter: {failed_param}"));
        }

        // Mirror the real pipeline: buffer the body, then run the route
        // schema validation before the (skipped) VM dispatch.
        if let Some(resp) =
            test_schema_validation_response(&req, &mut payload, &meta, &path_params).await
        {
            return resp;
        }

        let headers: HashMap<String, String> = req
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();

        let cookies: HashMap<String, String> = req
            .cookies()
            .map(|cookies| {
                cookies
                    .iter()
                    .map(|c| (c.name().to_string(), c.value().to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // Same request-id formats as the real pipeline: tagged
        // counter by default, UUIDv4 only when opted in.
        let req_id_header = request_id_string(&state, next_request_id());

        // Check IP filtering if configured
        let client_ip_str = req
            .peer_addr()
            .map_or_else(|| "unknown".to_string(), |a| a.ip().to_string());

        if !state.ip_whitelist.is_empty() || !state.ip_blacklist.is_empty() {
            // Use the shared allow check so loopback bridging and
            // mapped-address handling match the real pipeline.
            let parsed_ip = parse_client_ip(&client_ip_str);
            if !is_ip_allowed(parsed_ip, &state.ip_whitelist, &state.ip_blacklist) {
                return actix_web::HttpResponse::Forbidden()
                    .insert_header(("X-Request-Id", req_id_header))
                    .body("Forbidden");
            }
        }

        let query_inner: HashMap<String, String> = req
            .query_string()
            .split('&')
            .filter(|s| !s.is_empty())
            .filter_map(|pair| {
                let mut parts = pair.splitn(2, '=');
                let key = parts.next()?;
                let val = parts.next().unwrap_or("");
                Some((key.to_string(), val.to_string()))
            })
            .collect();

        // Return a JSON response with what we captured
        let response_body = serde_json::json!({
            "handler": "test_handler",
            "path_params": path_params,
            "query": query_inner,
            "headers": headers,
            "cookies": cookies,
            "request_id": req_id_header,
        });

        actix_web::HttpResponse::Ok()
            .insert_header(("X-Request-Id", req_id_header))
            .content_type("application/json")
            .body(response_body.to_string())
    }

    pub(crate) fn build_test_app_state() -> AppState {
        let (vm_tx, _vm_rx) = tokio::sync::mpsc::channel::<VmWork>(256);
        AppState {
            sse_broadcast_channels: Arc::new(Mutex::new(HashMap::new())),
            vm_tx,
            ws_broadcast_tx: tokio::sync::broadcast::channel(10).0,
            ws_clients: Arc::new(DashMap::new()),
            ws_abort_signals: Arc::new(DashMap::new()),
            ws_rooms: Arc::new(DashMap::new()),
            ws_client_rooms: Arc::new(DashMap::new()),
            ip_whitelist: Vec::new(),
            ip_blacklist: Vec::new(),
            proxy_networks: Vec::new(),
            body_size_limit: Arc::new(std::sync::atomic::AtomicUsize::new(50 * 1024 * 1024)),
            session_secret: String::new(),
            csrf_secret: None,
            csrf_auto_verify: false,
            max_multipart_fields: 1000,
            max_multipart_field_size: 10 * 1024 * 1024,
            ws_connection_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ws_per_ip_count: Arc::new(DashMap::new()),
            ws_client_ips: Arc::new(DashMap::new()),
            ws_max_connections: 1000,
            ws_max_per_ip: 10,
            ws_message_rate_limit: 100,
            sse_routes: Vec::new(),
            ws_dropped_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            sse_subscriber_counts: Arc::new(DashMap::new()),
            sse_max_subscribers: 1000,
            request_timeout_ms: 30000,
            request_id_uuid: false,
            tls_enabled: false,
            secure_cookies: false,
        }
    }

    pub(crate) fn build_test_app(
        routes: Vec<RouteDefinition>,
    ) -> App<
        impl actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Response = actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>,
            Error = actix_web::Error,
            InitError = (),
        >,
    > {
        build_test_app_with_state(routes, build_test_app_state())
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "test helper consumes a fresh route vector at each call site"
    )]
    pub(crate) fn build_test_app_with_state(
        routes: Vec<RouteDefinition>,
        state: AppState,
    ) -> App<
        impl actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Response = actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>,
            Error = actix_web::Error,
            InitError = (),
        >,
    > {
        let state_data = web::Data::new(state);
        let route_metas = build_route_metas(&routes).expect("test routes have valid schemas");

        let mut app = App::new()
            .app_data(state_data)
            .app_data(web::PayloadConfig::new(50 * 1024 * 1024));

        for (route, meta) in routes.iter().zip(route_metas) {
            let path = route.path.clone();
            let meta_for_route = Arc::clone(&meta);

            app = match route.method.as_str() {
                "GET" => app.route(
                    &path,
                    web::get().to(move |req, state, payload| {
                        test_handle_request_core(req, state, payload, Arc::clone(&meta_for_route))
                    }),
                ),
                "POST" => app.route(
                    &path,
                    web::post().to(move |req, state, payload| {
                        test_handle_request_core(req, state, payload, Arc::clone(&meta_for_route))
                    }),
                ),
                "PUT" => app.route(
                    &path,
                    web::put().to(move |req, state, payload| {
                        test_handle_request_core(req, state, payload, Arc::clone(&meta_for_route))
                    }),
                ),
                "DELETE" => app.route(
                    &path,
                    web::delete().to(move |req, state, payload| {
                        test_handle_request_core(req, state, payload, Arc::clone(&meta_for_route))
                    }),
                ),
                _ => {
                    let custom_method = route.method.clone();
                    match actix_web::http::Method::from_bytes(custom_method.as_bytes()) {
                        Ok(method) => app.route(
                            &path,
                            web::route().method(method).to(move |req, state, payload| {
                                test_handle_request_core(
                                    req,
                                    state,
                                    payload,
                                    Arc::clone(&meta_for_route),
                                )
                            }),
                        ),
                        Err(_) => app,
                    }
                }
            };
        }

        app
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::header::HeaderMap;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn test_add_constraint_applies_to_every_route_with_handler() {
        let mut server = HttpServer::new(std::ptr::null_mut());
        server.add_route("GET", "/a/:id", "shared");
        server.add_route("GET", "/b/:id", "shared");
        server.add_route("GET", "/other/:id", "other");

        assert!(server.add_constraint("shared", "id", r"^\d+$"));
        assert!(!server.add_constraint("missing", "id", r"^\d+$"));

        for route in server.routes.iter().filter(|r| r.handler_name == "shared") {
            assert_eq!(
                route.constraints.len(),
                1,
                "{} lacks constraint",
                route.path
            );
        }
        let other = server
            .routes
            .iter()
            .find(|r| r.handler_name == "other")
            .unwrap();
        assert_eq!(other.constraints, Vec::<(String, String)>::new());
    }

    #[test]
    fn test_route_schemas_set_by_handler_name() {
        let mut server = HttpServer::new(std::ptr::null_mut());
        server.add_route("POST", "/users", "create_user");
        server.add_route("GET", "/users/:id", "get_user");

        assert!(server.set_route_body_schema("create_user", "{\"type\":\"object\"}"));
        assert!(!server.set_route_body_schema("missing", "{\"type\":\"object\"}"));
        assert!(server.set_route_params_schema("get_user", "{\"type\":\"object\"}"));
        assert!(!server.set_route_params_schema("missing", "{\"type\":\"object\"}"));
        assert!(server.add_route_response_schema("create_user", 201, "{\"type\":\"object\"}"));
        assert!(!server.add_route_response_schema("missing", 201, "{\"type\":\"object\"}"));
        // Re-declaring the same status replaces the earlier schema.
        assert!(server.add_route_response_schema("create_user", 201, "{\"type\":\"array\"}"));

        let create = &server.routes[0];
        assert_eq!(create.body_schema.as_deref(), Some("{\"type\":\"object\"}"));
        assert_eq!(create.response_schemas.len(), 1);
        assert_eq!(create.response_schemas[0].1, "{\"type\":\"array\"}");
        let get = &server.routes[1];
        assert_eq!(get.params_schema.as_deref(), Some("{\"type\":\"object\"}"));
        assert!(get.body_schema.is_none());
    }

    #[test]
    fn test_http_server_add_route() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("get", "/users/:id", "get_user");

        assert_eq!(server.routes.len(), 1);
        assert_eq!(server.routes[0].method, "GET");
        assert_eq!(server.routes[0].path, "/users/{id}");
        assert_eq!(server.routes[0].handler_name, "get_user");
        assert!(server.routes[0].description.is_none());
        assert_eq!(server.routes[0].tags, Vec::<std::string::String>::new());
    }

    #[test]
    fn test_http_server_add_multiple_routes() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("GET", "/users", "list_users");
        server.add_route("POST", "/users", "create_user");
        server.add_route("DELETE", "/users/:id", "delete_user");

        assert_eq!(server.routes.len(), 3);
        assert_eq!(server.routes[0].method, "GET");
        assert_eq!(server.routes[1].method, "POST");
        assert_eq!(server.routes[2].method, "DELETE");
    }

    #[test]
    fn test_http_server_set_route_description() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("GET", "/users/:id", "get_user");
        server.set_route_description("GET", "/users/:id", "Fetch a user by ID");

        assert_eq!(
            server.routes[0].description,
            Some("Fetch a user by ID".into())
        );
    }

    #[test]
    fn test_http_server_set_route_description_no_match() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("GET", "/users/:id", "get_user");
        server.set_route_description("POST", "/users/:id", "nope");

        assert!(server.routes[0].description.is_none());
    }

    #[test]
    fn test_http_server_add_route_tag() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("GET", "/users/:id", "get_user");
        server.add_route_tag("GET", "/users/:id", "users");
        server.add_route_tag("GET", "/users/:id", "public");

        assert_eq!(server.routes[0].tags, vec!["users", "public"]);
    }

    #[test]
    fn test_http_server_add_route_tag_duplicate() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("GET", "/users/:id", "get_user");
        server.add_route_tag("GET", "/users/:id", "users");
        server.add_route_tag("GET", "/users/:id", "users");

        assert_eq!(server.routes[0].tags, vec!["users"]);
    }

    #[test]
    fn test_http_server_add_constraint() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_route("GET", "/users/:id", "get_user");
        server.add_constraint("get_user", "id", r"^\d+$");

        assert_eq!(server.routes[0].constraints.len(), 1);
        assert_eq!(server.routes[0].constraints[0].0, "id");
        assert_eq!(server.routes[0].constraints[0].1, r"^\d+$");
    }

    #[test]
    fn test_http_server_add_ws_route() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_ws_route(
            "/ws",
            Some("ws_connect".into()),
            Some("ws_message".into()),
            Some("ws_disconnect".into()),
        );

        assert_eq!(server.ws_routes.len(), 1);
        assert_eq!(server.ws_routes[0].path, "/ws");
        assert_eq!(server.ws_routes[0].on_connect, Some("ws_connect".into()));
        assert_eq!(server.ws_routes[0].on_message, Some("ws_message".into()));
        assert_eq!(
            server.ws_routes[0].on_disconnect,
            Some("ws_disconnect".into())
        );
    }

    #[test]
    fn test_http_server_add_ws_route_none_callbacks() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_ws_route("/ws", None, None, None);

        assert_eq!(server.ws_routes.len(), 1);
        assert_eq!(server.ws_routes[0].path, "/ws");
        assert!(server.ws_routes[0].on_connect.is_none());
        assert!(server.ws_routes[0].on_message.is_none());
        assert!(server.ws_routes[0].on_disconnect.is_none());
    }

    #[test]
    fn test_http_server_add_static() {
        let server = HttpServer::new(std::ptr::null_mut());
        let mut server = server;
        server.add_static("/public", "./static");

        assert_eq!(server.static_routes.len(), 1);
        assert_eq!(server.static_routes[0].url_path, "/public");
        assert_eq!(server.static_routes[0].dir_path, "./static");
    }

    #[test]
    fn test_http_server_new_defaults() {
        let server = HttpServer::new(std::ptr::null_mut());
        assert_eq!(server.port, 3000);
        assert_eq!(server.host, "0.0.0.0");
        assert!(server.routes.is_empty());
        assert!(server.ws_routes.is_empty());
        assert!(!server.compression);
        assert!(!server.cors.enabled);
        assert_eq!(server.config.request_timeout_ms, 30000);
        assert_eq!(server.config.body_size_limit, 50 * 1024 * 1024);
    }

    // Concurrent stress tests

    #[test]
    fn test_dashmap_concurrent_insertions() {
        use dashmap::DashMap;
        let map = Arc::new(DashMap::new());
        let handles: Vec<_> = (0..50)
            .map(|i| {
                let map = Arc::clone(&map);
                std::thread::spawn(move || {
                    map.insert(i, format!("value{i}"));
                    assert!(map.contains_key(&i));
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(map.len(), 50);
    }

    #[test]
    fn test_dashmap_concurrent_reads_and_writes() {
        use dashmap::DashMap;
        let map = Arc::new(DashMap::new());

        // Pre-populate
        for i in 0..100 {
            map.insert(i, i * 2);
        }

        let write_handles: Vec<_> = (0..10)
            .map(|t| {
                let map = Arc::clone(&map);
                std::thread::spawn(move || {
                    for i in 0..100 {
                        map.insert(i, t * 100 + i);
                    }
                })
            })
            .collect();

        let read_handles: Vec<_> = (0..10)
            .map(|_| {
                let map = Arc::clone(&map);
                std::thread::spawn(move || {
                    for i in 0..100 {
                        let _ = map.get(&i);
                    }
                })
            })
            .collect();

        for handle in write_handles {
            handle.join().unwrap();
        }
        for handle in read_handles {
            handle.join().unwrap();
        }

        assert_eq!(map.len(), 100);
    }

    #[test]
    fn test_cache_concurrent_insert_and_get() {
        let server = HttpServer::new(std::ptr::null_mut());
        let server = Arc::new(server);

        let handles: Vec<_> = (0..30)
            .map(|i| {
                let server = Arc::clone(&server);
                std::thread::spawn(move || {
                    server
                        .cache
                        .insert(format!("key{i}"), (format!("value{i}"), 0));
                    let _ = server.cache.get(&format!("key{i}"));
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_sessions_concurrent_insert_and_get() {
        let server = HttpServer::new(std::ptr::null_mut());
        let server = Arc::new(server);

        let handles: Vec<_> = (0..30)
            .map(|i| {
                let server = Arc::clone(&server);
                std::thread::spawn(move || {
                    let session = Arc::new(Mutex::new(HashMap::new()));
                    session
                        .lock()
                        .insert(format!("key{i}"), format!("value{i}"));
                    server.sessions.insert(format!("session{i}"), session);
                    let _ = server.sessions.get(&format!("session{i}"));
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_http_server_new_concurrent() {
        let handles: Vec<_> = (0..10)
            .map(|_| {
                std::thread::spawn(|| {
                    let server = HttpServer::new(std::ptr::null_mut());
                    assert_eq!(server.port, 3000);
                    assert!(server.routes.is_empty());
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
    }

    // ========================================
    // Edge Case / Error Branch Tests
    // ========================================

    #[test]
    fn test_http_server_no_routes_empty() {
        let server = HttpServer::new(std::ptr::null_mut());
        assert!(server.routes.is_empty());
        assert!(server.ws_routes.is_empty());
        assert!(server.static_routes.is_empty());
        assert_eq!(server.before_handlers, Vec::<std::string::String>::new());
        assert_eq!(server.after_handlers, Vec::<std::string::String>::new());
    }

    #[test]
    fn test_debug_redacts_secrets() {
        // Derived Debug used to print session/CSRF secrets,
        // session ids, header values, cookie values and bodies.
        let server = HttpServer::new(std::ptr::null_mut());
        let out = format!("{server:?}");
        assert!(
            !out.contains(&server.session_secret),
            "session secret leaked: {out}"
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            actix_web::http::header::AUTHORIZATION,
            actix_web::http::header::HeaderValue::from_static("Bearer topsecret"),
        );
        let ctx = RequestContext {
            id: 1,
            request_id: "req-1".to_string(),
            method: "GET".to_string(),
            path: "/".to_string(),
            uri: "/".to_string(),
            params: HashMap::new(),
            query: std::sync::OnceLock::new(),
            form: HashMap::new(),
            headers,
            cookie_header: "BOLTSESSION=signed-secret".to_string(),
            body: b"body-secret".to_vec(),
            handler_name: "h".to_string(),
            files: Vec::new(),
            session_id: "session-secret-id".to_string(),
            peer_addr: "127.0.0.1".to_string(),
            client_ip: "127.0.0.1".to_string(),
        };
        let out = format!("{ctx:?}");
        for leaked in [
            "topsecret",
            "signed-secret",
            "body-secret",
            "session-secret-id",
        ] {
            assert!(!out.contains(leaked), "{leaked} leaked: {out}");
        }

        let res = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec!["BOLTSESSION=signed-secret".to_string()],
            body: ResponseBody::Bytes(b"body-secret".to_vec()),
            only_headers: false,
        };
        let out = format!("{res:?}");
        assert!(!out.contains("signed-secret"), "cookie leaked: {out}");
        assert!(!out.contains("body-secret"), "body leaked: {out}");
    }
}
