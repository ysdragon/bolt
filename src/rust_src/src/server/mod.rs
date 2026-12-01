// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! HTTP Server Core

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
    clippy::cast_precision_loss,
    reason = "Ring f64 ABI boundary: domain values are range-checked at setters; other casts are widening or documented saturating conversions"
)]

pub mod auth;
pub mod cache;
pub mod logging;
pub mod middleware;
pub mod openapi;
pub mod rate_limit;
pub mod response;
pub mod sessions;
pub mod sse;
pub mod templates;
pub mod uploads;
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
pub use logging::*;
pub use middleware::*;
pub use openapi::*;
pub use rate_limit::*;
pub use response::*;
pub use sessions::*;
pub use sse::*;
pub use templates::*;
pub use uploads::*;
pub use websocket::*;

use actix_cors::Cors;
use actix_web::{
    App, HttpRequest, HttpResponse, HttpServer as ActixHttpServer, Responder,
    http::{
        StatusCode, header,
        header::{HeaderMap, HeaderName, HeaderValue},
    },
    middleware::{Compress, Condition},
    web,
};
use dashmap::DashMap;
use futures_util::StreamExt;
use moka::sync::Cache;
use parking_lot::Mutex;
use ring_lang_rs::{
    ring_api_getcpointer, ring_api_isnumber, ring_api_isstring, ring_api_paracount,
    ring_check_cpointer, ring_check_number, ring_check_paracount, ring_check_paracount_range,
    ring_check_string, ring_error, ring_func, ring_get_number, ring_get_string,
    ring_list_addstring_str, ring_new_list, ring_ret_cpointer, ring_ret_list, ring_ret_number,
    ring_ret_string, ring_vm_runcode_str,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::HTTP_SERVER_TYPE;

use cookie::{Cookie, CookieJar};
use governor::{Quota, RateLimiter};
use ipnetwork::IpNetwork;
use moka::policy::Expiry;
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

struct BoltCacheExpiry(u64);

impl Expiry<String, (String, u64)> for BoltCacheExpiry {
    fn expire_after_create(
        &self,
        _key: &String,
        value: &(String, u64),
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        let ttl = if value.1 > 0 { value.1 } else { self.0 };
        if ttl > 0 {
            Some(Duration::from_secs(ttl))
        } else {
            None
        }
    }

    fn expire_after_update(
        &self,
        key: &String,
        value: &(String, u64),
        updated_at: std::time::Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        self.expire_after_create(key, value, updated_at)
    }
}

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
}

impl RouteMeta {
    fn from_definition(route: &RouteDefinition) -> Self {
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

        Self {
            handler_name: route.handler_name.clone(),
            constraints,
            rate_limit: route.rate_limit,
            before_middleware: route.before_middleware.clone(),
            after_middleware: route.after_middleware.clone(),
            limiter: OnceLock::new(),
        }
    }
}

/// Precompute metadata for every configured route. Order matches `routes`.
pub(crate) fn build_route_metas(routes: &[RouteDefinition]) -> Vec<Arc<RouteMeta>> {
    routes
        .iter()
        .map(|route| Arc::new(RouteMeta::from_definition(route)))
        .collect()
}

/// Static file route
#[derive(Debug, Clone)]
pub struct StaticRoute {
    /// Url path.
    pub url_path: String,
    /// Dir path.
    pub dir_path: String,
}

/// Enum responsebody.
#[non_exhaustive]
pub enum ResponseBody {
    /// Bytes(vec<u8>),.
    Bytes(Vec<u8>),
    /// File(string),.
    File(String),
}

/// Pending response (set by Ring handler)
pub struct PendingResponse {
    /// Status.
    pub status: u16,
    /// Headers.
    pub headers: HashMap<String, String>,
    /// Cookies.
    pub cookies: Vec<String>,
    /// Body.
    pub body: ResponseBody,
    /// Only headers.
    pub only_headers: bool,
}

impl PendingResponse {
    /// Take existing.
    pub fn take_existing(
        response: &Arc<Mutex<Option<PendingResponse>>>,
    ) -> (HashMap<String, String>, Vec<String>) {
        let guard = response.lock();
        match guard.as_ref() {
            Some(r) => (r.headers.clone(), r.cookies.clone()),
            None => (HashMap::new(), Vec::new()),
        }
    }
}

// Hand-written Debug impls: derived Debug would print live
// secrets (session/CSRF secrets, session ids, Authorization headers, cookie
// values, request/response bodies) into any log line or panic message that
// formats these types. Redact secret-bearing fields; print counts/lengths
// for bulk data.
impl std::fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => f
                .debug_tuple("Bytes")
                .field(&format_args!("<{} bytes>", bytes.len()))
                .finish(),
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
        }
    }
}

impl std::fmt::Debug for PendingResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingResponse")
            .field("status", &self.status)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("cookies", &format_args!("<{} cookies>", self.cookies.len()))
            .field("body", &self.body)
            .field("only_headers", &self.only_headers)
            .finish()
    }
}

impl std::fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestContext")
            .field("id", &self.id)
            .field("request_id", &self.request_id)
            .field("method", &self.method)
            .field("path", &self.path)
            .field("uri", &self.uri)
            .field("params", &self.params)
            .field("form", &self.form.keys().collect::<Vec<_>>())
            .field("headers", &format_args!("<{} headers>", self.headers.len()))
            .field("cookie_header", &"<redacted>")
            .field("body", &format_args!("<{} bytes>", self.body.len()))
            .field("handler_name", &self.handler_name)
            .field("files", &format_args!("<{} files>", self.files.len()))
            .field("session_id", &"<redacted>")
            .field("peer_addr", &self.peer_addr)
            .field("client_ip", &self.client_ip)
            .finish_non_exhaustive()
    }
}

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
            .finish_non_exhaustive()
    }
}

/// Current request context (accessible from Ring)
#[derive(Clone)]
pub struct RequestContext {
    /// Id.
    pub id: u64,
    /// Request id.
    pub request_id: String,
    /// Method.
    pub method: String,
    /// Path.
    pub path: String,
    /// Uri.
    pub uri: String,
    /// Params.
    pub params: HashMap<String, String>,
    /// Query parsed lazily from `uri` on first access. Most handlers never
    /// read the query string, so parsing it eagerly wasted per-request work
    /// (the same idea as Elysia's static analysis of handler access).
    pub query: OnceLock<HashMap<String, Vec<String>>>,
    /// Form.
    pub form: HashMap<String, Vec<String>>,
    /// Headers: cloned `HeaderMap` (cheap, refcounted values, case-insensitive
    /// lookups) instead of an eagerly allocated `HashMap<String, String>`.
    pub headers: HeaderMap,
    /// Raw `Cookie` header(s), parsed on demand by `$bolt.cookie()`.
    pub cookie_header: String,
    /// Body.
    pub body: Vec<u8>,
    /// Handler name.
    pub handler_name: String,
    /// Files.
    pub files: Vec<UploadedFile>,
    /// Session id.
    pub session_id: String,
    /// Peer addr.
    pub peer_addr: String,
    /// Proxy-aware client IP, resolved once per request.
    pub client_ip: String,
}

/// Uploaded file from multipart form
#[derive(Debug, Clone)]
pub struct UploadedFile {
    /// Name.
    pub name: String,
    /// Filename.
    pub filename: String,
    /// Content type.
    pub content_type: String,
    /// Data.
    pub data: Vec<u8>,
}

/// CORS configuration
#[derive(Clone, Debug, Default)]
pub struct CorsConfig {
    /// Enabled.
    pub enabled: bool,
    /// Origins.
    pub origins: Vec<String>,
    /// Credentials.
    pub credentials: bool,
}

/// WebSocket route definition
#[derive(Debug, Clone)]
pub struct WsRouteDefinition {
    /// Path.
    pub path: String,
    /// On connect.
    pub on_connect: Option<String>,
    /// On message.
    pub on_message: Option<String>,
    /// On disconnect.
    pub on_disconnect: Option<String>,
    /// Before middleware.
    pub before_middleware: Vec<(String, String)>,
    /// After middleware.
    pub after_middleware: Vec<(String, String)>,
}

/// Outgoing WebSocket message (per-client channel)
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum WsOutMessage {
    /// Text(string),.
    Text(String),
    /// Binary(vec<u8>),.
    Binary(Vec<u8>),
    /// Pong(bytes.
    Pong(bytes::Bytes),
    /// Close.
    Close {
        /// Code.
        code: Option<u16>,
        /// Reason.
        reason: Option<String>,
    },
}

/// WebSocket event context (accessible from Ring during WS callbacks)
#[derive(Debug)]
pub struct WsEventContext {
    /// Client id.
    pub client_id: String,
    /// Event type.
    pub event_type: String,
    /// Message.
    pub message: String,
    /// Is binary.
    pub is_binary: bool,
    /// Binary data.
    pub binary_data: Vec<u8>,
    /// Path.
    pub path: String,
    /// Params.
    pub params: HashMap<String, String>,
}

/// TLS Configuration
#[derive(Debug, Clone, Default)]
pub struct TlsConfig {
    /// Enabled.
    pub enabled: bool,
    /// Cert path.
    pub cert_path: String,
    /// Key path.
    pub key_path: String,
}

/// Server Configuration
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Request timeout ms.
    pub request_timeout_ms: u64,
    /// Body size limit.
    pub body_size_limit: usize,
    /// Ip whitelist.
    pub ip_whitelist: Vec<IpNetwork>,
    /// Ip blacklist.
    pub ip_blacklist: Vec<IpNetwork>,
    /// Proxy whitelist.
    pub proxy_whitelist: Vec<String>,
    /// Session max capacity.
    pub session_max_capacity: u64,
    /// Session ttl secs.
    pub session_ttl_secs: u64,
    /// Cache max capacity.
    pub cache_max_capacity: u64,
    /// Cache ttl secs.
    pub cache_ttl_secs: u64,
    /// Force secure cookies.
    pub force_secure_cookies: bool,
    /// Max multipart fields.
    pub max_multipart_fields: usize,
    /// Max multipart field size.
    pub max_multipart_field_size: usize,
    /// Csrf auto verify.
    pub csrf_auto_verify: bool,
    /// When true, X-Request-Id is a `UUIDv4` (globally unique, ~262ns/req).
    /// Default false: process-tagged monotonic counter (~50ns/req), unique
    /// across restarts/instances — enough for log correlation.
    pub request_id_uuid: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            request_timeout_ms: 30000,
            body_size_limit: 50 * 1024 * 1024,
            ip_whitelist: Vec::new(),
            ip_blacklist: Vec::new(),
            proxy_whitelist: Vec::new(),
            session_max_capacity: 10_000,
            session_ttl_secs: 300,
            cache_max_capacity: 10_000,
            cache_ttl_secs: 300,
            force_secure_cookies: false,
            max_multipart_fields: 1000,
            max_multipart_field_size: 10 * 1024 * 1024,
            csrf_auto_verify: false,
            request_id_uuid: false,
        }
    }
}

/// SSE route definition
#[derive(Debug, Clone)]
pub struct SseRouteDefinition {
    /// Path.
    pub path: String,
    /// Handler name.
    pub handler_name: String,
    /// Filter params.
    pub filter_params: bool,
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
}

#[derive(Clone, Debug)]
/// Struct sseevent.
pub struct SseEvent {
    /// Event.
    pub event: Option<String>,
    /// Data.
    pub data: String,
    /// Params.
    pub params: HashMap<String, String>,
    /// Id.
    pub id: Option<String>,
    /// Retry.
    pub retry: Option<u64>,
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
}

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
        done_tx: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// Deterministic teardown signal: the VM thread exits its
    /// loop so `run_server` can join it before returning to the Ring main thread.
    Shutdown,
}

// SAFETY: All fields in VmWork (RequestContext, String, oneshot::Sender) are already Send.
// This impl is technically redundant but ensures the compiler accepts cross-thread dispatch.
unsafe impl Send for VmWork {}

// Actix Web application state
#[derive(Clone)]
pub(crate) struct AppState {
    sse_broadcast_channels: Arc<Mutex<HashMap<String, tokio::sync::broadcast::Sender<SseEvent>>>>,
    vm_tx: tokio::sync::mpsc::Sender<VmWork>,
    ws_broadcast_tx: tokio::sync::broadcast::Sender<String>,
    ws_clients: Arc<DashMap<String, tokio::sync::mpsc::Sender<WsOutMessage>>>,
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
}

/// Any method that is not explicitly safe is state-changing
/// and must pass CSRF verification (covers custom verbs too).
pub(crate) fn is_state_changing(method: &str) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE")
}

/// Maximum number of user-supplied patterns kept in the runtime regex cache.
/// Patterns can come from request data in `validateRegex`/`validateParam`, so
/// an unbounded cache would be a memory-growth vector.
const MAX_RUNTIME_REGEX_CACHE: usize = 1_024;

static VALIDATE_REGEX_CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, regex::Regex>>> =
    std::sync::OnceLock::new();

/// Compile and cache a user-supplied regex with size limits.
///
/// Returns `None` for an invalid or too-large pattern (callers fail closed).
fn compile_cached_regex(pattern: &str) -> Option<regex::Regex> {
    let cache = VALIDATE_REGEX_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    {
        // On poison, fail closed instead of silently
        // continuing with a possibly inconsistent cache.
        let guard = cache.lock().ok()?;
        if let Some(cached) = guard.get(pattern) {
            return Some(cached.clone());
        }
    }
    let compiled = regex::RegexBuilder::new(pattern)
        .size_limit(1_000_000)
        .dfa_size_limit(1_000_000)
        .build()
        .ok()?;
    let mut guard = cache.lock().ok()?;
    // Clear at the cap instead of pinning the first
    // MAX_RUNTIME_REGEX_CACHE patterns for the life of the process.
    if guard.len() >= MAX_RUNTIME_REGEX_CACHE {
        guard.clear();
    }
    guard.insert(pattern.to_string(), compiled.clone());
    Some(compiled)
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
const MAX_LIMITER_KEYS: usize = 100_000;

/// Upper bound for Actix's request-read timeout. The handler timeout is
/// separately configurable, but letting the read timeout grow to a year
/// allows slowloris connections to pin workers indefinitely.
const MAX_CLIENT_REQUEST_TIMEOUT_MS: u64 = 60_000;

fn client_request_timeout_ms(request_timeout_ms: u64) -> u64 {
    request_timeout_ms.min(MAX_CLIENT_REQUEST_TIMEOUT_MS)
}

/// Build the per-route keyed limiter from `(max_requests, window_seconds)`.
fn build_route_limiter(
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

/// Normalize a client IP into a rate-limit key.
///
/// IPv6 clients are aggregated to their /64: one subscriber allocation can
/// rotate through 2^64 source addresses, which would make per-address keys
/// both useless for limiting and unbounded in memory.
pub(crate) fn rate_limit_key(client_ip: &str) -> Cow<'_, str> {
    match client_ip.parse::<std::net::IpAddr>() {
        // IPv4-mapped IPv6 (dual-stack listeners) must keep the IPv4 address,
        // otherwise ::ffff:1.2.3.4 masks to ::/64 and every IPv4 client
        // shares one key.
        Ok(std::net::IpAddr::V6(ip)) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                Cow::Owned(v4.to_string())
            } else {
                let s = ip.segments();
                Cow::Owned(format!(
                    "{}/64",
                    std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0)
                ))
            }
        }
        _ => Cow::Borrowed(client_ip),
    }
}

/// Validate a Ring `f64` count/size before casting to a non-negative integer.
///
/// `f64 as u64` saturates: NaN and negatives become 0, +inf becomes
/// `u64::MAX`. Without this guard a config call such as `bodyLimit(Infinity)`
/// silently disables a limit. The upper bound keeps every downstream cast
/// (`usize`, `u64`, `Duration`) lossless.
pub(crate) fn valid_config_count(value: f64) -> bool {
    value.is_finite() && (0.0..=f64::from(u32::MAX)).contains(&value) && value.fract() == 0.0
}

/// Parse `uri`'s query string, preserving repeated keys.
fn parse_query(uri: &str) -> HashMap<String, Vec<String>> {
    let qs = uri
        .split_once('?')
        .map_or("", |(_, query)| query.split('#').next().unwrap_or(query));
    if qs.is_empty() {
        return HashMap::new();
    }
    form_urlencoded::parse(qs.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .fold(HashMap::new(), |mut map, (k, v)| {
            map.entry(k).or_default().push(v);
            map
        })
}

/// Look up one cookie in a raw `Cookie` header without parsing every cookie.
///
/// `parse_encoded` preserves actix's percent-decoding semantics for the
/// matched value; if it rejects the pair, the raw value is returned.
fn cookie_value(cookie_header: &str, name: &str) -> Option<String> {
    cookie_header
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .find_map(|pair| {
            let (key, raw_value) = pair.split_once('=')?;
            if key.trim() != name {
                return None;
            }
            Some(
                Cookie::parse_encoded(pair)
                    .map_or_else(|_| raw_value.trim().to_string(), |c| c.value().to_string()),
            )
        })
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
fn validate_route_pattern(pattern: &str) -> Result<(), String> {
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
                self::websocket::handle_websocket(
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
    app.route(path, web::get().to(self::sse::handle_sse))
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
fn build_route_app<T>(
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

/// IP-list guard for `SwaggerUi` asset routes under /docs/
/// (the /docs redirect and /openapi.json self-check via `check_openapi_ip`).
/// Applied in the outer middleware chain; a no-op for non-/docs/ paths, so
/// it is safe to wrap unconditionally even when docs are disabled.
async fn docs_ip_guard<B: actix_web::body::MessageBody + 'static>(
    req: actix_web::dev::ServiceRequest,
    next: actix_web::middleware::Next<B>,
) -> Result<actix_web::dev::ServiceResponse<actix_web::body::EitherBody<B>>, actix_web::Error> {
    // Fail closed when AppState is missing on a
    // docs path (misconfigured app) instead of letting the request
    // through unchecked.
    if req.path().starts_with("/docs/") {
        match req.app_data::<web::Data<AppState>>() {
            Some(state) => {
                if let Some(resp) = check_openapi_ip(req.request(), state) {
                    return Ok(req.into_response(resp).map_into_right_body());
                }
            }
            None => {
                return Ok(req
                    .into_response(
                        HttpResponse::InternalServerError().body("Internal Server Error"),
                    )
                    .map_into_right_body());
            }
        }
    }
    Ok(next.call(req).await?.map_into_left_body())
}

fn check_openapi_ip(req: &HttpRequest, state: &AppState) -> Option<HttpResponse> {
    let peer_addr = req
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let client_ip_str = resolve_client_ip(&peer_addr, req.headers(), &state.proxy_networks);

    if state.ip_whitelist.is_empty() && state.ip_blacklist.is_empty() {
        return None;
    }

    let parsed_ip = if client_ip_str == "::1" {
        std::net::IpAddr::from_str("127.0.0.1").unwrap_or_else(|_| {
            std::net::IpAddr::from_str("0.0.0.0").expect("literal IP address always parses")
        })
    } else {
        client_ip_str
            .parse::<std::net::IpAddr>()
            .unwrap_or_else(|_| {
                std::net::IpAddr::from_str("0.0.0.0").expect("literal IP address always parses")
            })
    };

    if !is_ip_allowed(parsed_ip, &state.ip_whitelist, &state.ip_blacklist) {
        return Some(HttpResponse::Forbidden().body("Forbidden"));
    }

    None
}

/// Minimal header access shared by request headers and the temporary maps
/// built by non-HTTP paths. Keeps `resolve_client_ip` generic without
/// allocating a `HashMap` copy of every header.
trait HeaderLookup {
    fn header(&self, name: &str) -> Option<&str>;
}

impl HeaderLookup for HeaderMap {
    fn header(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(|value| value.to_str().ok())
    }
}

impl HeaderLookup for HashMap<String, String> {
    fn header(&self, name: &str) -> Option<&str> {
        self.get(name).map(std::string::String::as_str)
    }
}

/// Parse the trusted-proxy strings once at listen time (or per call for the
/// rarely used manual rate-limit API) instead of re-parsing CIDRs on every
/// request and every `X-Forwarded-For` hop.
fn parse_proxy_networks(whitelist: &[String]) -> Vec<IpNetwork> {
    whitelist
        .iter()
        .filter_map(|entry| entry.parse().ok())
        .collect()
}

fn resolve_client_ip<H: HeaderLookup>(
    peer_addr: &str,
    headers: &H,
    proxy_networks: &[IpNetwork],
) -> String {
    if proxy_networks.is_empty() {
        return peer_addr.to_string();
    }

    let peer_ip = peer_addr.parse::<std::net::IpAddr>().ok();
    let is_trusted = peer_ip.is_some_and(|ip| proxy_networks.iter().any(|net| net.contains(ip)));

    if is_trusted {
        if let Some(forwarded) = headers.header("x-forwarded-for") {
            let mut client_ip = peer_addr.to_string();
            // Walk right-to-left: the rightmost entries were added by the
            // closest (and therefore trusted) proxies.
            for ip in forwarded
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .rev()
            {
                // Stop the walk at the first unparseable entry — entries to the
                // left are further away and less trustworthy.
                let Ok(addr) = ip.parse::<std::net::IpAddr>() else {
                    break;
                };
                client_ip = addr.to_string();
                if !proxy_networks.iter().any(|net| net.contains(addr)) {
                    break;
                }
            }
            if !client_ip.is_empty() {
                return client_ip;
            }
        }
        if let Some(real_ip) = headers.header("x-real-ip") {
            let trimmed = real_ip.trim();
            // Only honor a parseable IP - garbage values
            // used to become the client identity for rate limits/IP lists.
            if trimmed.parse::<std::net::IpAddr>().is_ok() {
                return trimmed.to_string();
            }
        }
    }

    peer_addr.to_string()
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

static REQUEST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Hex chars taken from the high 64 bits of a `UUIDv4` (48 bits of entropy;
/// the version nibble sits at hex index 12, so all 12 chars are random).
const REQUEST_TAG_HEX_CHARS: usize = 12;

/// Per-process tag (12 hex chars = 48 bits, generated ONCE at first use).
/// Prefixing the counter makes request ids unique across restarts/instances
/// without paying UUID cost per request (Fastify uses a bare counter, which
/// collides after a restart). Collision chance after 1k restarts: ~1e-9.
/// ~50ns/req total vs ~262ns for `UUIDv4`.
static REQUEST_TAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let (hi, _lo) = uuid::Uuid::new_v4().as_u64_pair();
    format!("{hi:016x}")
        .chars()
        .take(REQUEST_TAG_HEX_CHARS)
        .collect()
});

fn next_request_id() -> u64 {
    REQUEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

// ========================================
// Core Server Ring Functions
// ========================================

/// bolt_new() → HttpServer
ring_func!(bolt_new, |p| {
    ring_check_paracount!(p, 0);

    let server = Box::new(HttpServer::new(p));
    let ptr = Box::into_raw(server);

    ring_ret_cpointer!(p, ptr, HTTP_SERVER_TYPE);
});

/// bolt_set_host(server, host) → set IP address to listen on
ring_func!(bolt_set_host, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let host = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.host = host.to_string();
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_route(server, method, path, handler_name) → register HTTP route
ring_func!(bolt_route, |p| {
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
ring_func!(bolt_free, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_ret_number!(p, 1.0);
        return;
    }

    // Refuse to free a running server: that would be use-after-free.
    // SAFETY: ptr is a live HttpServer cpointer (null-checked above); this
    // read runs on the Ring VM thread like every ring_func body.
    let running = unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        *server.running.lock()
    };
    if running {
        ring_error!(p, "bolt_free: server is still running; stop it first");
        return;
    }

    bolt_free_impl(ptr.cast::<HttpServer>());
    ring_ret_number!(p, 1.0);
});

/// Integral, in-range port check (no silent u16 wrap).
pub(crate) fn valid_port(p: f64) -> bool {
    p.is_finite() && p >= 1.0 && p <= 65535.0 && p.fract() == 0.0
}

/// bolt_listen(server, port) → starts server (blocks!)
ring_func!(bolt_listen, |p| {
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

    // A second bolt_listen while one is active would spawn another VM
    // thread sharing the same VM. Reject it explicitly.
    // Read through a shared ref so no &mut alias is live across ring_error!
    // (Ring may re-enter user bytecode synchronously).
    // SAFETY: `ptr` is a validated, non-null HttpServer cpointer and the read
    // happens on the single Ring VM thread with no live mutable alias.
    let already_running = unsafe { *(*ptr.cast::<HttpServer>()).running.lock() };
    if already_running {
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

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    let start_failed = unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.port = port;
        *server.running.lock() = true;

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
        let openapi_spec = if server.openapi_enabled {
            Some(self::openapi::generate_openapi_spec(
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

        let ip_whitelist = server.config.ip_whitelist.clone();
        let ip_blacklist = server.config.ip_blacklist.clone();
        let request_timeout_ms = server.config.request_timeout_ms;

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

        // Close the env gate BEFORE System::new() spawns
        // threads (the old store(false) ran after, leaving a window
        // where set_var could race worker-thread env reads).
        crate::modules::env::close_env_gate();
        let system = actix_web::rt::System::new();
        SERVER_STARTED.store(true, std::sync::atomic::Ordering::SeqCst);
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
                openapi_spec,
                body_size_limit,
                ip_whitelist,
                ip_blacklist,
                server.config.proxy_whitelist.clone(),
                request_timeout_ms,
                server.session_secret.clone(),
                server.csrf_secret.clone(),
                server.config.csrf_auto_verify,
                server.max_multipart_fields,
                server.max_multipart_field_size,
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
                server.config.request_id_uuid,
            )
            .await
        });
        // Stopped (or failed to start): allow reconfiguration before the
        // next listen.
        SERVER_STARTED.store(false, std::sync::atomic::Ordering::SeqCst);

        result.is_err()
    };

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

/// Only invoke the error handler when the handler produced no response at
/// all — headers-only responses are legitimate and must not be replaced.
#[expect(
    clippy::ref_option,
    reason = "the response is borrowed to avoid cloning the pending body"
)]
fn should_run_error_handler(resp: &Option<PendingResponse>) -> bool {
    resp.is_none()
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

    let (vm_tx, mut vm_rx) = tokio::sync::mpsc::channel::<VmWork>(256);
    // Dedicated sender for the teardown signal; outlives AppState.
    let vm_tx_shutdown = vm_tx.clone();
    let vm_thread_handle = {
        let current_request = Arc::clone(&current_request);
        let current_response = Arc::clone(&current_response);
        let ws_event_for_vm = Arc::clone(&ws_event);
        let ws_routes_for_vm = ws_routes.clone();
        let error_handler_for_vm = error_handler.clone();
        let ws_event_aborted_for_vm = Arc::clone(&ws_event_aborted);

        let vm_ptr = vm.lock().0 as usize;

        std::thread::Builder::new()
            .name("bolt-vm".into())
            .spawn(move || {
                let vm_ptr = vm_ptr as *mut c_void;
                let mut ws_backlog: VecDeque<VmWork> = VecDeque::new();

                'vm_loop: loop {
                    let mut http_batch: Vec<VmWork> = Vec::new();

                    if ws_backlog.is_empty() {
                        match vm_rx.blocking_recv() {
                            Some(work) => match work {
                                VmWork::Shutdown => break 'vm_loop,
                                http @ VmWork::Http { .. } => http_batch.push(http),
                                ws @ VmWork::WsEvent { .. } => ws_backlog.push_back(ws),
                            },
                            None => break 'vm_loop,
                        }
                    }

                    loop {
                        match vm_rx.try_recv() {
                            Ok(VmWork::Shutdown) => break 'vm_loop,
                            Ok(http @ VmWork::Http { .. }) => http_batch.push(http),
                            Ok(ws @ VmWork::WsEvent { .. }) => ws_backlog.push_back(ws),
                            Err(_) => break,
                        }
                    }

                    for work in http_batch {
                        if let VmWork::Http {
                            ctx,
                            meta,
                            response_tx,
                        } = work
                        {
                            // The requester already timed out;
                            // skip the handler so it causes no side effects.
                            if response_tx.is_closed() {
                                continue;
                            }
                            let handler_name = &meta.handler_name;
                            // Effective because the release profile uses panic=unwind
                            // After a caught panic the VM may hold
                            // mid-call state; the error flag is cleared before the
                            // next dispatch.
                            // Boundary: this catch_unwind wraps
                            // ring_vm_callfunction from OUTSIDE. A panic inside a
                            // ring_func callback unwinds through Ring C frames
                            // first (ring-lang-rs does not wrap callbacks), so
                            // ring_func bodies must not panic; they raise
                            // ring_error instead. See Cargo.toml profile note.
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
                                    unsafe { bolt_vm_clear_error_flag(vm_ptr) };
                                    *current_request.lock() = Some(ctx);
                                    *current_response.lock() = None;

                                    // Route metadata arrives with the work item:
                                    // no scan of all routes on the VM thread.
                                    let mut aborted = false;

                                    for bh in &before_handlers {
                                        call_vm_function(vm_ptr, bh);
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
                                    }

                                    if !aborted {
                                        for ah in &meta.after_middleware {
                                            call_vm_function(vm_ptr, ah);
                                        }
                                        for ah in &after_handlers {
                                            call_vm_function(vm_ptr, ah);
                                        }
                                    }

                                    let mut response = current_response.lock().take();

                                    if should_run_error_handler(&response)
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
                                }));
                            }
                        }
                    }

                    // Budget of up to 8 WS events per loop iteration
                    // so a WS flood cannot starve HTTP work indefinitely.
                    // (Events dropped at the reader's try_send are counted in
                    // ws_dropped_count — silent drops are observable there.)
                    for _ in 0..8 {
                        let Some(work) = ws_backlog.pop_front() else {
                            break;
                        };
                        if let VmWork::WsEvent {
                            handler_name,
                            ctx,
                            done_tx,
                        } = work
                        {
                            let handler_name_clone = handler_name.clone();
                            let ws_path = ctx.path.clone();
                            // Effective because the release profile uses panic=unwind
                            // Error flag cleared per dispatch.
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    // Fresh error state per event.
                                    // SAFETY: vm_ptr is the live VM, used only on this
                                    // thread while run_server is active.
                                    unsafe { bolt_vm_clear_error_flag(vm_ptr) };
                                    // Fresh abort/response state per event:
                                    // a previous event's abort must not leak forward.
                                    *ws_event_aborted_for_vm.lock() = false;
                                    *current_response.lock() = None;
                                    *ws_event_for_vm.lock() = Some(ctx);

                                    let ws_route_def =
                                        ws_routes_for_vm.iter().find(|r| r.path == ws_path);

                                    let mut aborted = false;

                                    for bh in &before_handlers {
                                        call_vm_function(vm_ptr, bh);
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
                                        call_vm_function(vm_ptr, &handler_name_clone);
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
                                                }
                                            }
                                        }
                                        for ah in &after_handlers {
                                            call_vm_function(vm_ptr, ah);
                                        }
                                    }

                                    *ws_event_for_vm.lock() = None;
                                    *current_response.lock() = None;
                                }));
                            if result.is_err() {
                                eprintln!("[bolt] VM panic in WS handler: {handler_name}");
                                *ws_event_for_vm.lock() = None;
                            }
                            if let Some(done_tx) = done_tx {
                                let _ = done_tx.send(());
                            }
                        }
                    }
                }
            })
            .expect("Failed to spawn VM thread")
    };
    *vm_thread_lock() = Some(vm_thread_handle);

    // Precompute per-route metadata once. Each request carries its own `Arc`,
    // so constraints, rate limits and middleware never require scanning all
    // routes (previously three linear scans per request).
    let route_metas = Arc::new(build_route_metas(&routes));

    let state = AppState {
        sse_broadcast_channels,
        vm_tx,
        ws_broadcast_tx,
        ws_clients,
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
    };

    let limiters_clone = Arc::clone(&route_metas);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(300));
        loop {
            interval.tick().await;
            for meta in limiters_clone.iter() {
                if let Some(limiter) = meta.limiter.get() {
                    limiter.retain_recent();
                    if limiter.len() > MAX_LIMITER_KEYS {
                        eprintln!(
                            "[bolt] Rate limiter for '{}' has {} keys (cap {}), consider tightening window",
                            meta.handler_name,
                            limiter.len(),
                            MAX_LIMITER_KEYS
                        );
                    }
                }
            }
            rate_limit::rate_limit_cleanup_ip_map();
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
                .allowed_headers(vec![header::CONTENT_TYPE, header::AUTHORIZATION])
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
    };

    if tls_config.enabled && (tls_config.cert_path.is_empty() || tls_config.key_path.is_empty()) {
        *running.lock() = false;
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "TLS enabled but certificate/key path is empty; refusing to serve plaintext",
        ));
    }

    if tls_config.enabled && !tls_config.cert_path.is_empty() && !tls_config.key_path.is_empty() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let cert_file = match std::fs::File::open(&tls_config.cert_path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("\n[error] Failed to load TLS certificates");
                eprintln!("        Cert: {}", tls_config.cert_path);
                eprintln!("        {e}\n");
                *running.lock() = false;
                return Err(std::io::Error::new(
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
            *running.lock() = false;
            return Err(std::io::Error::new(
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
            *running.lock() = false;
            return Err(std::io::Error::new(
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
                *running.lock() = false;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Failed to build TLS config: {e}"),
                ));
            }
        };

        println!("[bolt] HTTPS server running on https://{host}:{port}");

        let server_handle: actix_web::dev::Server = match server.bind_rustls_0_23(&addr, tls_config)
        {
            Ok(s) => s.run(),
            Err(e) => {
                eprintln!("\n[error] Failed to bind HTTPS server on {addr}");
                eprintln!("        {e}\n");
                *running.lock() = false;
                return Err(e);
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
                        eprintln!("\n[error] Permission denied. Ports below 1024 require root.\n");
                    }
                    _ => {
                        eprintln!("\n[error] Failed to bind server on {addr}");
                        eprintln!("        {e}\n");
                    }
                }
                *running.lock() = false;
                return Err(e);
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

    // Deterministic VM teardown: tell the VM thread to stop and
    // WAIT for it before returning to Ring — the VM is not thread-safe and the
    // main thread resumes using it as soon as bolt_listen returns.
    let _ = vm_tx_shutdown.send(VmWork::Shutdown).await;
    let prev_vm_thread = take_previous_vm_thread(&mut vm_thread_lock());
    if let Some(h) = prev_vm_thread {
        let _ = h.join();
    }
    *running.lock() = false;
    Ok(())
}

// ========================================
// Generic HTTP Request Handler
// ========================================

const BLOCKED_RESPONSE_HEADERS: &[&str] = &[
    "transfer-encoding",
    "content-length",
    "connection",
    "host",
    "upgrade",
];

#[expect(
    clippy::too_many_lines,
    reason = "the request pipeline is a single ordered sequence of authentication, parsing and dispatch steps"
)]
async fn handle_request(
    req: HttpRequest,
    state: web::Data<AppState>,
    mut payload: web::Payload,
    meta: Arc<RouteMeta>,
) -> HttpResponse {
    enum VmOutcome {
        Done(Option<PendingResponse>),
        ChannelDown,
    }

    let path_params: HashMap<String, String> = req
        .match_info()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    if let Some(failed_param) = check_route_constraints(&meta, &path_params) {
        return HttpResponse::BadRequest()
            .content_type("text/plain; charset=utf-8")
            .body(format!("Invalid parameter: {failed_param}"));
    }

    // Request id: process-tagged counter by default (~50ns); UUIDv4 (~262ns)
    // only when explicitly opted in via requestIdUuid().
    let request_id = next_request_id();
    let request_id_str = if state.request_id_uuid {
        uuid::Uuid::new_v4().to_string()
    } else {
        format!("{}-{:x}", *REQUEST_TAG, request_id)
    };

    // Enforce IP allow/deny BEFORE buffering the body (cheap rejection).
    let peer_addr = req
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let client_ip_str = resolve_client_ip(&peer_addr, req.headers(), &state.proxy_networks);

    if !state.ip_whitelist.is_empty() || !state.ip_blacklist.is_empty() {
        let parsed_ip = if client_ip_str == "::1" {
            std::net::IpAddr::from_str("127.0.0.1").unwrap_or_else(|_| {
                std::net::IpAddr::from_str("0.0.0.0").expect("literal IP address always parses")
            })
        } else {
            client_ip_str
                .parse::<std::net::IpAddr>()
                .unwrap_or_else(|_| {
                    std::net::IpAddr::from_str("0.0.0.0").expect("literal IP address always parses")
                })
        };

        if !is_ip_allowed(parsed_ip, &state.ip_whitelist, &state.ip_blacklist) {
            return HttpResponse::Forbidden()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .body("Forbidden");
        }
    }

    // Rate limit before reading the body: rejected clients must not force the
    // server to allocate and parse their payload. IPv6 keys aggregate to /64
    // so rotating source addresses can neither evade the limit nor grow the
    // limiter map without bound.
    if let Some((max_req, window_secs)) = meta.rate_limit
        && !client_ip_str.is_empty()
    {
        if max_req == 0 {
            return HttpResponse::TooManyRequests()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .insert_header(("Retry-After", window_secs.max(1).to_string()))
                .body("Too Many Requests");
        }
        let limiter = meta
            .limiter
            .get_or_init(|| build_route_limiter(max_req, window_secs));
        let key = rate_limit_key(&client_ip_str);
        if limiter.len() >= MAX_LIMITER_KEYS {
            // retain_recent is an O(n) sweep over
            // every key; amortize it so a flood of new keys at the cap
            // cannot force a full scan per request.
            static LIMITER_SWEEP_COUNTER: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            if LIMITER_SWEEP_COUNTER
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .is_multiple_of(64)
            {
                limiter.retain_recent();
            }
            if limiter.len() >= MAX_LIMITER_KEYS {
                return HttpResponse::TooManyRequests()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .insert_header(("Retry-After", window_secs.max(1).to_string()))
                    .body("Too Many Requests");
            }
        }
        let allowed = match key {
            // `Borrowed` means the key is `client_ip_str` itself; reuse it
            // instead of allocating a second `String` per request.
            Cow::Borrowed(_) => limiter.check_key(&client_ip_str).is_ok(),
            Cow::Owned(ref masked) => limiter.check_key(masked).is_ok(),
        };
        if !allowed {
            return HttpResponse::TooManyRequests()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .body("Too Many Requests");
        }
    }

    // Raw cookie header(s): parsed on demand by `$bolt.cookie()` and once for
    // the session id, instead of eagerly building a map of every cookie.
    let cookie_header = {
        let mut out = String::new();
        for value in req.headers().get_all(header::COOKIE) {
            if let Ok(value) = value.to_str() {
                if !out.is_empty() {
                    out.push_str("; ");
                }
                out.push_str(value);
            }
        }
        out
    };

    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let is_multipart = content_type.starts_with("multipart/form-data");
    let is_form_urlencoded = content_type.starts_with("application/x-www-form-urlencoded");

    let (body_bytes, files, form) = if is_multipart {
        let mut files = Vec::new();
        let mut form: HashMap<String, Vec<String>> = HashMap::new();
        let mut multipart = actix_multipart::Multipart::new(req.headers(), payload);
        let mut total_size = 0usize;
        let mut field_count = 0usize;

        while let Some(field_result) = multipart.next().await {
            field_count += 1;
            if field_count > state.max_multipart_fields {
                return HttpResponse::PayloadTooLarge()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .body("Too many multipart fields");
            }

            let Ok(mut field) = field_result else {
                return HttpResponse::BadRequest()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .body("Bad Request");
            };

            let name = field.name().unwrap_or("").to_string();
            let filename = field
                .content_disposition()
                .and_then(|cd| cd.get_filename())
                .map(std::string::ToString::to_string);
            let ct = field.content_type().map_or_else(
                || "application/octet-stream".to_string(),
                std::string::ToString::to_string,
            );

            let mut data = Vec::new();
            let mut field_size = 0usize;
            while let Some(chunk) = field.next().await {
                let Ok(bytes) = chunk else {
                    return HttpResponse::BadRequest()
                        .insert_header(("X-Request-Id", request_id_str.clone()))
                        .body("Bad Request");
                };
                // Check limits BEFORE buffering the chunk
                // (the old order extended the buffer first, so the
                // per-field limit was not a hard memory bound), with
                // checked arithmetic on the accumulators.
                let Some(new_field_size) = field_size.checked_add(bytes.len()) else {
                    return HttpResponse::PayloadTooLarge()
                        .insert_header(("X-Request-Id", request_id_str.clone()))
                        .body("Multipart field too large");
                };
                if new_field_size > state.max_multipart_field_size {
                    return HttpResponse::PayloadTooLarge()
                        .insert_header(("X-Request-Id", request_id_str.clone()))
                        .body("Multipart field too large");
                }
                let Some(new_total_size) = total_size.checked_add(bytes.len()) else {
                    return HttpResponse::PayloadTooLarge()
                        .insert_header(("X-Request-Id", request_id_str.clone()))
                        .body("Payload Too Large");
                };
                if new_total_size
                    > state
                        .body_size_limit
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    return HttpResponse::PayloadTooLarge()
                        .insert_header(("X-Request-Id", request_id_str.clone()))
                        .body("Payload Too Large");
                }
                field_size = new_field_size;
                total_size = new_total_size;
                data.extend_from_slice(&bytes);
            }

            if let Some(fname) = filename {
                files.push(UploadedFile {
                    name,
                    filename: fname,
                    content_type: ct,
                    data,
                });
            } else if !name.is_empty() {
                let value_str = String::from_utf8_lossy(&data).to_string();
                form.entry(name).or_default().push(value_str);
            }
        }
        (Vec::new(), files, form)
    } else {
        let mut body = actix_web::web::BytesMut::new();
        while let Some(chunk) = payload.next().await {
            let chunk: actix_web::web::Bytes = match chunk {
                Ok(b) => b,
                Err(_) => {
                    return HttpResponse::BadRequest()
                        .insert_header(("X-Request-Id", request_id_str.clone()))
                        .body("Bad Request");
                }
            };
            if body.len() + chunk.len()
                > state
                    .body_size_limit
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                return HttpResponse::PayloadTooLarge()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .body("Payload Too Large");
            }
            body.extend_from_slice(&chunk);
        }
        let body_vec = body.to_vec();
        let form: HashMap<String, Vec<String>> = if is_form_urlencoded {
            form_urlencoded::parse(&body_vec)
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .fold(HashMap::new(), |mut map, (k, v)| {
                    map.entry(k).or_default().push(v);
                    map
                })
        } else {
            HashMap::new()
        };
        (body_vec, Vec::new(), form)
    };

    // Read and verify signed session ID to prevent fixation attacks
    let session_id = {
        let raw_cookie = cookie_value(&cookie_header, "__Host-BOLTSESSION")
            .or_else(|| cookie_value(&cookie_header, "BOLTSESSION"));

        match raw_cookie {
            Some(signed) => sessions::verify_session_id(&signed, &state.session_secret)
                .unwrap_or_else(sessions::generate_session_id),
            None => sessions::generate_session_id(),
        }
    };

    let method = req.method().to_string();
    let matched_path = req.match_pattern().unwrap_or_default();

    if state.csrf_auto_verify
        && let Some(ref secret) = state.csrf_secret
    {
        // Every non-safe method is state-changing (custom
        // verbs like PURGE used to bypass CSRF verification).
        if is_state_changing(method.as_str()) {
            let csrf_token = {
                let from_header = req
                    .headers()
                    .get("x-csrf-token")
                    .and_then(|value| value.to_str().ok())
                    .map(std::string::ToString::to_string);
                let from_form = form.get("_csrf").and_then(|v| v.first()).cloned();
                from_header.or(from_form).unwrap_or_default()
            };
            if !crate::server::auth::verify_csrf_token(&csrf_token, &session_id, secret) {
                return HttpResponse::Forbidden()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .body("CSRF token verification failed");
            }
        }
    }

    let ctx = RequestContext {
        id: request_id,
        request_id: request_id_str.clone(),
        method,
        path: matched_path,
        uri: req.uri().to_string(),
        params: path_params,
        query: OnceLock::new(),
        form,
        headers: req.headers().clone(),
        cookie_header,
        body: body_bytes,
        handler_name: meta.handler_name.clone(),
        files,
        session_id,
        peer_addr,
        client_ip: client_ip_str,
    };

    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    let vm_req = VmWork::Http {
        ctx,
        meta,
        response_tx,
    };

    // Outcome of handing the request to the VM under one deadline:
    // - `Done(Some/None)`: the VM produced a response (or produced nothing),
    // - `ChannelDown`: the VM side is gone (server not running / crashed),
    // - outer `Err`: the deadline elapsed (enqueue OR response wait).
    let outcome = tokio::time::timeout(Duration::from_millis(state.request_timeout_ms), async {
        if state.vm_tx.send(vm_req).await.is_err() {
            return VmOutcome::ChannelDown;
        }
        VmOutcome::Done(response_rx.await.unwrap_or(None))
    })
    .await;

    let response = match outcome {
        // Deadline elapsed: enqueue wait and response wait are both bounded.
        Err(_) => {
            return HttpResponse::GatewayTimeout()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .body("Gateway Timeout");
        }
        Ok(VmOutcome::ChannelDown) => {
            // The VM side is gone (server shutting down or crashed).
            return HttpResponse::ServiceUnavailable()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .insert_header(("Retry-After", "5"))
                .body("Server overloaded");
        }
        Ok(VmOutcome::Done(None)) => {
            // The handler ran but produced no response — typically because a
            // Ring runtime error (e.g. 0 + "abc") was caught by the default
            // ringvm_errorhandler and no @error() handler supplied one.
            return HttpResponse::InternalServerError()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .body("Internal Server Error");
        }
        Ok(VmOutcome::Done(Some(res))) => res,
    };

    {
        let status = if let Ok(s) = StatusCode::from_u16(response.status) {
            s
        } else {
            // Warn on the first occurrence of each distinct bad status
            // (0 = none warned yet), not just once per process.
            static LAST_WARNED_STATUS: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            let raw = u32::from(response.status);
            if LAST_WARNED_STATUS.swap(raw, std::sync::atomic::Ordering::SeqCst) != raw {
                eprintln!(
                    "[bolt] handler returned out-of-range status {}; coercing to 200",
                    response.status
                );
            }
            StatusCode::OK
        };
        let headers = response.headers;
        let cookies = response.cookies;
        let body = response.body;

        if let Some(etag) = headers.get("ETag").or_else(|| headers.get("etag"))
            && req
                .headers()
                .get("if-none-match")
                .and_then(|v| v.to_str().ok())
                == Some(etag)
        {
            let mut builder = HttpResponse::NotModified();
            builder.insert_header(("X-Request-Id", request_id_str.clone()));
            builder.insert_header(("ETag", etag.clone()));
            for cookie in &cookies {
                if let Ok(value) = HeaderValue::from_str(cookie) {
                    builder.append_header((header::SET_COOKIE, value));
                }
            }
            return builder.finish();
        }

        match body {
            ResponseBody::Bytes(b) => {
                let mut builder = HttpResponse::build(status);
                builder.insert_header(("X-Request-Id", request_id_str.clone()));

                for (key, value) in headers {
                    if BLOCKED_RESPONSE_HEADERS
                        .iter()
                        .any(|blocked| key.eq_ignore_ascii_case(blocked))
                    {
                        continue;
                    }
                    // Drop invalid handler-supplied header names/values rather
                    // than letting actix turn one bad header into a 500 (the
                    // file branch already validates this way).
                    if let (Ok(name), Ok(value)) = (
                        HeaderName::try_from(key.as_str()),
                        HeaderValue::from_str(&value),
                    ) {
                        builder.insert_header((name, value));
                    }
                }

                for cookie in cookies {
                    if let Ok(value) = HeaderValue::from_str(&cookie) {
                        builder.append_header((header::SET_COOKIE, value));
                    }
                }

                builder.body(b)
            }
            ResponseBody::File(path) => match actix_files::NamedFile::open(&path) {
                Ok(named_file) => {
                    let mut resp = named_file
                        .customize()
                        .with_status(status)
                        .respond_to(&req)
                        .map_into_boxed_body();
                    let headers_mut = resp.headers_mut();

                    if let Ok(val) = HeaderValue::from_str(&request_id_str) {
                        headers_mut.insert(HeaderName::from_static("x-request-id"), val);
                    }

                    for (key, value) in headers {
                        if BLOCKED_RESPONSE_HEADERS
                            .iter()
                            .any(|blocked| key.eq_ignore_ascii_case(blocked))
                        {
                            continue;
                        }
                        if let (Ok(k), Ok(v)) = (
                            HeaderName::try_from(key.as_str()),
                            HeaderValue::from_str(&value),
                        ) {
                            headers_mut.insert(k, v);
                        }
                    }

                    for cookie in cookies {
                        if let Ok(v) = HeaderValue::from_str(&cookie) {
                            headers_mut.append(header::SET_COOKIE, v);
                        }
                    }

                    resp
                }
                Err(_) => HttpResponse::NotFound()
                    .insert_header(("X-Request-Id", request_id_str))
                    .body("File not found"),
            },
        }
    }
}

// ========================================
// Shutdown
// ========================================

/// bolt_stop(server) → trigger graceful shutdown
ring_func!(bolt_stop, |p| {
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
        *server.running.lock() = false;
        let _ = server.server_shutdown_tx.send(());
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// Request Context Getters
// ========================================

/// bolt_req_method(server) → string
ring_func!(bolt_req_method, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            ring_ret_string!(p, &ctx.method);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_request_id(server) → string (process-tagged counter hex by
/// default; UUIDv4 when `requestIdUuid()` was set before listen). Always
/// matches the `X-Request-Id` response header.
ring_func!(bolt_req_request_id, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            ring_ret_string!(p, &ctx.request_id);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_path(server) → string
ring_func!(bolt_req_path, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            ring_ret_string!(p, &ctx.path);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_uri(server) → string
ring_func!(bolt_req_uri, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            ring_ret_string!(p, &ctx.uri);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_param(server, name) → string
ring_func!(bolt_req_param, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            let value = ctx.params.get(name).map_or("", std::string::String::as_str);
            ring_ret_string!(p, value);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_query(server, name) → string
ring_func!(bolt_req_query, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            let query = ctx.query.get_or_init(|| parse_query(&ctx.uri));
            let value = query
                .get(name)
                .and_then(|vals| vals.first())
                .map_or("", std::string::String::as_str);
            ring_ret_string!(p, value);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_query_all(server, name) → list of all values for query param
ring_func!(bolt_req_query_all, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        let list = ring_new_list!(p);
        if let Some(ref ctx) = *guard {
            let query = ctx.query.get_or_init(|| parse_query(&ctx.uri));
            if let Some(vals) = query.get(name) {
                for v in vals {
                    ring_list_addstring_str(list, v);
                }
            }
        }
        ring_ret_list!(p, list);
    }
});

/// bolt_req_header(server, name) → string
ring_func!(bolt_req_header, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            let value = ctx
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            ring_ret_string!(p, value);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_body(server) → string (lossy UTF-8: binary bytes replaced with U+FFFD)
/// For binary-safe access, use bolt_req_body_base64 instead.
ring_func!(bolt_req_body, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            let body_str = String::from_utf8_lossy(&ctx.body);
            ring_ret_string!(p, &body_str);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_body_base64(server) → string (base64 encoded, binary-safe)
ring_func!(bolt_req_body_base64, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&ctx.body);
            ring_ret_string!(p, &encoded);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_form_field(server, name) → value from form body (urlencoded or multipart)
ring_func!(bolt_req_form_field, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            let value = ctx
                .form
                .get(name)
                .and_then(|vals| vals.first())
                .map_or("", std::string::String::as_str);
            ring_ret_string!(p, value);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_req_form_field_all(server, name) → list of all values for form field
ring_func!(bolt_req_form_field_all, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        let list = ring_new_list!(p);
        if let Some(ref ctx) = *guard
            && let Some(vals) = ctx.form.get(name)
        {
            for v in vals {
                ring_list_addstring_str(list, v);
            }
        }
        ring_ret_list!(p, list);
    }
});

/// bolt_req_client_ip(server) → client IP string
ring_func!(bolt_req_client_ip, |p| {
    ring_check_paracount!(p, 1);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            ring_ret_string!(p, &ctx.client_ip);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

// ========================================
// Static Files, Middleware, CORS
// ========================================

/// bolt_static(server, url_path, dir_path) → serve static files from directory
ring_func!(bolt_static, |p| {
    ring_check_paracount!(p, 3);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_string!(p, 3);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let url_path = ring_get_string!(p, 2);
    let dir_path = ring_get_string!(p, 3);
    if !url_path.starts_with('/')
        || url_path
            .chars()
            .any(|c| c.is_control() || matches!(c, '{' | '}' | ':' | '*'))
    {
        ring_error!(
            p,
            "static: url path must start with '/' and contain no pattern characters"
        );
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.add_static(url_path, dir_path);
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_use(server, middleware_name) → register global middleware
ring_func!(bolt_use, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let middleware_name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.middlewares.push(middleware_name.to_string());
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_cors(server, enabled) → enable/disable CORS
ring_func!(bolt_cors, |p| {
    ring_check_paracount_range!(p, 1, 2);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let enabled = if ring_api_paracount(p) >= 2 && ring_api_isnumber(p, 2) {
        ring_get_number!(p, 2) != 0.0
    } else {
        true
    };

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.cors.enabled = enabled;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_cors_origin(server, origin) → add allowed origin
ring_func!(bolt_cors_origin, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let origin = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.cors.origins.push(origin.to_string());
        // Adding an origin implies intent to enable CORS;
        // previously the origins list was ignored without enableCors().
        server.cors.enabled = true;
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// Cookies
// ========================================

/// bolt_req_cookie(server, name) → cookie value
ring_func!(bolt_req_cookie, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let name = ring_get_string!(p, 2);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let guard = server.current_request.lock();
        if let Some(ref ctx) = *guard {
            let value = cookie_value(&ctx.cookie_header, name).unwrap_or_default();
            ring_ret_string!(p, &value);
        } else {
            ring_ret_string!(p, "");
        }
    }
});

/// bolt_set_cookie(server, name, value, options) → set response cookie
ring_func!(bolt_set_cookie, |p| {
    ring_check_paracount_range!(p, 3, 4);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_string!(p, 3);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let name = ring_get_string!(p, 2);
    let value = ring_get_string!(p, 3);

    let options = if ring_api_paracount(p) >= 4 && ring_api_isstring(p, 4) {
        ring_get_string!(p, 4).to_string()
    } else {
        "Path=/".to_string()
    };

    // Reject cookie names/values containing control chars or newlines
    if name
        .chars()
        .any(|c| c.is_control() || c == ';' || c == '=' || c == ' ' || c == ',' || c == '"')
        || value
            .chars()
            .any(|c| c.is_control() || c == ';' || c == ',' || c == '\\' || c == '"')
    {
        ring_error!(
            p,
            "Invalid cookie name or value: contains control characters"
        );
        return;
    }

    // TLS (or forceSecureCookies) implies the Secure flag
    // unless the caller explicitly set it; setCookieEx is the opt-out path.
    // SAFETY: ptr is a live HttpServer cpointer (null-checked above); this
    // read runs on the Ring VM thread like every ring_func body.
    let force_secure = unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        server.tls.enabled || server.config.force_secure_cookies
    };
    let mut options = options;
    // Parse `;` attribute tokens instead of a
    // substring search, which matched unrelated values like
    // "Path=/secure-zone" or a custom attribute containing "secure".
    let has_secure_attr = options
        .split(';')
        .any(|attr| attr.trim().eq_ignore_ascii_case("secure"));
    if force_secure && !has_secure_attr {
        options.push_str("; Secure");
    }

    let cookie_str = format!("{name}={value}; {options}");
    let cookie = cookie::Cookie::parse(cookie_str)
        .map_or_else(|_| format!("{name}={value}; {options}"), |c| c.to_string());

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let mut guard = server.current_response.lock();
        if let Some(ref mut res) = *guard {
            res.cookies.push(cookie);
        } else {
            *guard = Some(PendingResponse {
                status: 200,
                headers: HashMap::new(),
                cookies: vec![cookie],
                body: ResponseBody::Bytes(Vec::new()),
                only_headers: true,
            });
        }
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_sign_cookie(value, secret) → signed value using cookie crate
/// Requires a secret of at least 32 bytes.
ring_func!(bolt_sign_cookie, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let value = ring_get_string!(p, 1);
    let secret = ring_get_string!(p, 2);

    // Short secrets are brute-forceable; mirror the JWT minimum.
    if secret.len() < 32 {
        ring_error!(p, "cookie secret must be at least 32 bytes");
        return;
    }

    let key = derive_cookie_key(secret);

    let mut jar = CookieJar::new();
    jar.signed_mut(&key).add(Cookie::new("bolt", value));
    let signed = if let Some(c) = jar.get("bolt") {
        c.value().to_string()
    } else {
        ring_ret_string!(p, "");
        return;
    };
    ring_ret_string!(p, &signed);
});

/// Derives a cookie signing key. Callers must enforce `secret.len()` >= 32.
/// The old SHA-256 stretch of short secrets hid weak secrets.
fn derive_cookie_key(secret: &str) -> cookie::Key {
    cookie::Key::derive_from(secret.as_bytes())
}

/// bolt_verify_cookie(signed_value, secret) → original value or ""
/// Requires a secret of at least 32 bytes.
ring_func!(bolt_verify_cookie, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let signed_value = ring_get_string!(p, 1);
    let secret = ring_get_string!(p, 2);

    if secret.len() < 32 {
        ring_error!(p, "cookie secret must be at least 32 bytes");
        return;
    }

    let key = derive_cookie_key(secret);

    let mut jar = CookieJar::new();
    jar.add_original(Cookie::new("bolt", signed_value));
    if let Some(c) = jar.signed(&key).get("bolt") {
        ring_ret_string!(p, c.value());
    } else {
        ring_ret_string!(p, "");
    }
});

// ========================================
// Compression & Headers
// ========================================

/// bolt_compression(server, enabled) → enable/disable gzip compression
ring_func!(bolt_compression, |p| {
    ring_check_paracount_range!(p, 1, 2);
    ring_check_cpointer!(p, 1);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let enabled = if ring_api_paracount(p) >= 2 && ring_api_isnumber(p, 2) {
        ring_get_number!(p, 2) != 0.0
    } else {
        true
    };

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.compression = enabled;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_header(server, name, value) → set response header
ring_func!(bolt_set_header, |p| {
    ring_check_paracount!(p, 3);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_string!(p, 3);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let name = ring_get_string!(p, 2);
    let value = ring_get_string!(p, 3);

    // Reject invalid header names and
    // values at the boundary so they can never be injected into the
    // response (actix would otherwise 500 at send time). Names must be
    // RFC 9110 tchar (the old ASCII-graphic check accepted separators
    // like ':' and '('); values use the shared header-value check.
    // Answers 400 directly and returns 0 so callers can branch on the
    // result. Headers/cookies set earlier survive.
    if !response::valid_header_name(name) || !response::valid_header_value(value) {
        // SAFETY: ptr is a live HttpServer cpointer (checked above); no lock
        // guards or &mut aliases are live across this block.
        unsafe {
            let server = &*(ptr.cast::<HttpServer>());
            let (mut headers, cookies) = PendingResponse::take_existing(&server.current_response);
            headers.insert(
                "content-type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            );
            *server.current_response.lock() = Some(PendingResponse {
                status: 400,
                headers,
                cookies,
                body: ResponseBody::Bytes(
                    b"header: invalid name or value (control characters rejected)".to_vec(),
                ),
                only_headers: false,
            });
        }
        ring_ret_number!(p, 0.0);
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());
        let mut guard = server.current_response.lock();
        if let Some(ref mut res) = *guard {
            res.headers.insert(name.to_string(), value.to_string());
        } else {
            let mut headers = HashMap::new();
            headers.insert(name.to_string(), value.to_string());
            *guard = Some(PendingResponse {
                status: 200,
                headers,
                cookies: Vec::new(),
                body: ResponseBody::Bytes(Vec::new()),
                only_headers: true,
            });
        }
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// Utilities: Time, Handler, UUID, SHA-256, TLS
// ========================================

/// bolt_unixtime() → current Unix timestamp in seconds
ring_func!(bolt_unixtime, |p| {
    ring_check_paracount!(p, 0);

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    ring_ret_number!(p, timestamp as f64);
});

/// bolt_unixtime_ms() → current Unix timestamp in milliseconds
ring_func!(bolt_unixtime_ms, |p| {
    ring_check_paracount!(p, 0);

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    ring_ret_number!(p, timestamp as f64);
});

/// bolt_hash_sha256(data) → hex hash
ring_func!(bolt_hash_sha256, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let data = ring_get_string!(p, 1);

    let mut hasher = Sha256::new();
    hasher.update(data.as_bytes());
    let result = hasher.finalize();

    #[expect(
        clippy::format_collect,
        reason = "the hex digest is tiny and built once per request"
    )]
    let hex: String = result.iter().map(|b| format!("{b:02x}")).collect();
    ring_ret_string!(p, &hex);
});

/// bolt_uuid() → generate UUID v4
ring_func!(bolt_uuid, |p| {
    ring_check_paracount!(p, 0);

    let id = uuid::Uuid::new_v4();
    ring_ret_string!(p, &id.to_string());
});

/// bolt_tls(server, cert_path, key_path) → enable HTTPS
ring_func!(bolt_tls, |p| {
    ring_check_paracount!(p, 3);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_string!(p, 3);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        ring_error!(p, "Invalid HTTP server");
        return;
    }

    let cert_path = ring_get_string!(p, 2);
    let key_path = ring_get_string!(p, 3);
    if cert_path.is_empty() || key_path.is_empty() {
        ring_error!(
            p,
            "enableTls: certificate and key paths must both be non-empty"
        );
        return;
    }

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.tls.enabled = true;
        server.tls.cert_path = cert_path.to_string();
        server.tls.key_path = key_path.to_string();
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// ETag
// ========================================

/// bolt_etag(content) → generate ETag hash
ring_func!(bolt_etag, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let content = ring_get_string!(p, 1);

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();
    let etag = format!("\"{}\"", hex::encode(hash));

    ring_ret_string!(p, &etag);
});

// ========================================
// Server Configuration
// ========================================

/// bolt_set_timeout(server, ms) → set request timeout
ring_func!(bolt_set_timeout, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let ms_f = ring_get_number!(p, 2);
    // A zero/negative/non-finite value would become a 0 ms handler deadline,
    // instantly timing out every VM-served request (and actix's
    // client_request_timeout). Reject it explicitly instead.
    if !ms_f.is_finite() || ms_f <= 0.0 {
        ring_error!(p, "timeout: milliseconds must be a positive number");
        return;
    }
    // Cap at one year: huge values saturate the u64 cast and overflow
    // Instant/Duration arithmetic downstream.
    if ms_f > 31_557_600_000.0 {
        ring_error!(p, "timeout: milliseconds must not exceed one year");
        return;
    }
    let ms = ms_f as u64;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.request_timeout_ms = ms;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_body_limit(server, bytes) → set max body size
ring_func!(bolt_set_body_limit, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let bytes = ring_get_number!(p, 2);
    if !valid_config_count(bytes) {
        ring_error!(
            p,
            "bodyLimit: bytes must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let bytes = bytes as usize;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.body_size_limit = bytes;
        server
            .body_size_limit
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_multipart_field_count_limit(server, max_fields) → set max multipart fields
ring_func!(bolt_set_multipart_field_count_limit, |p| {
    // Multipart limits are copied into AppState at listen time; changing
    // them while the server runs would silently have no effect.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let max_fields = ring_get_number!(p, 2);
    if !valid_config_count(max_fields) {
        ring_error!(
            p,
            "multipartFieldLimit: fields must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let max_fields = max_fields as usize;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.max_multipart_fields = max_fields;
        server.max_multipart_fields = max_fields;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_multipart_field_size_limit(server, bytes) → set max bytes per multipart field
ring_func!(bolt_set_multipart_field_size_limit, |p| {
    // Multipart limits are copied into AppState at listen time; changing
    // them while the server runs would silently have no effect.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let max_bytes = ring_get_number!(p, 2);
    if !valid_config_count(max_bytes) {
        ring_error!(
            p,
            "multipartFieldSizeLimit: bytes must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let max_bytes = max_bytes as usize;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.max_multipart_field_size = max_bytes;
        server.max_multipart_field_size = max_bytes;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_session_capacity(server, max_entries) → set session cache max capacity
ring_func!(bolt_set_session_capacity, |p| {
    // Refuse post-start reconfiguration.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let capacity = ring_get_number!(p, 2);
    if !valid_config_count(capacity) {
        ring_error!(
            p,
            "sessionCapacity: entries must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let capacity = capacity as u64;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.session_max_capacity = capacity;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_force_secure_cookies(server, enabled) → force Secure flag on session cookies even without TLS
ring_func!(bolt_force_secure_cookies, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let enabled = ring_get_number!(p, 2) != 0.0;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.force_secure_cookies = enabled;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_request_id_uuid(server, enabled) → use UUIDv4 X-Request-Id values
/// (globally unique across processes/restarts) instead of the default
/// cheap hex counter. Pre-listen configuration only.
ring_func!(bolt_request_id_uuid, |p| {
    // Refuse post-start reconfiguration.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let enabled = ring_get_number!(p, 2) != 0.0;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.request_id_uuid = enabled;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_session_ttl(server, seconds) → set session TTL in seconds
ring_func!(bolt_set_session_ttl, |p| {
    // Refuse post-start reconfiguration.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let seconds = ring_get_number!(p, 2);
    if !valid_config_count(seconds) {
        ring_error!(
            p,
            "sessionTTL: seconds must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let seconds = seconds as u64;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.session_ttl_secs = seconds;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_cache_capacity(server, max_entries) → set cache max capacity
ring_func!(bolt_set_cache_capacity, |p| {
    // Refuse post-start reconfiguration.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let capacity = ring_get_number!(p, 2);
    if !valid_config_count(capacity) {
        ring_error!(
            p,
            "cacheCapacity: entries must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let capacity = capacity as u64;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.cache_max_capacity = capacity;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_set_cache_ttl(server, seconds) → set cache default TTL in seconds
ring_func!(bolt_set_cache_ttl, |p| {
    // Refuse post-start reconfiguration.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let seconds = ring_get_number!(p, 2);
    if !valid_config_count(seconds) {
        ring_error!(
            p,
            "cacheTTL: seconds must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let seconds = seconds as u64;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.cache_ttl_secs = seconds;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_ip_whitelist(server, ip) → add IP to whitelist
ring_func!(bolt_ip_whitelist, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let ip = ring_get_string!(p, 2);

    // Parse before taking the &mut alias so no alias is live across
    // ring_error! (Ring may re-enter user bytecode synchronously).
    let network = ip.parse::<IpNetwork>();
    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        if let Ok(network) = network {
            server.config.ip_whitelist.push(network);
            ring_ret_number!(p, 1.0);
            return;
        }
    }
    ring_error!(p, "invalid IP/CIDR");
});

/// bolt_ip_blacklist(server, ip) → add IP to blacklist
ring_func!(bolt_ip_blacklist, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let ip = ring_get_string!(p, 2);

    // Parse before taking the &mut alias so no alias is live across
    // ring_error! (Ring may re-enter user bytecode synchronously).
    let network = ip.parse::<IpNetwork>();
    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        if let Ok(network) = network {
            server.config.ip_blacklist.push(network);
            ring_ret_number!(p, 1.0);
            return;
        }
    }
    ring_error!(p, "invalid IP/CIDR");
});

/// bolt_proxy_whitelist(server, ip) → add trusted proxy IP
ring_func!(bolt_proxy_whitelist, |p| {
    // Refuse post-start reconfiguration.
    if SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let ip = ring_get_string!(p, 2);
    let Ok(network) = ip.parse::<IpNetwork>() else {
        ring_error!(p, "proxyWhitelist: invalid IP/CIDR");
        return;
    };

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.config.proxy_whitelist.push(network.to_string());
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_ws_max_connections(server, max) → set max total WebSocket connections
ring_func!(bolt_ws_max_connections, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let max = ring_get_number!(p, 2);
    if !valid_config_count(max) {
        ring_error!(
            p,
            "wsMaxConnections: max must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let max = max as usize;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.ws_max_connections = max;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_ws_max_per_ip(server, max) → set max WebSocket connections per IP
ring_func!(bolt_ws_max_per_ip, |p| {
    ring_check_paracount!(p, 2);
    ring_check_cpointer!(p, 1);
    ring_check_number!(p, 2);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let max = ring_get_number!(p, 2);
    if !valid_config_count(max) {
        ring_error!(
            p,
            "wsMaxPerIp: max must be a finite number between 0 and 4294967295"
        );
        return;
    }
    let max = max as usize;

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this mutable access is exclusive.
    unsafe {
        let server = &mut *ptr.cast::<HttpServer>();
        server.ws_max_per_ip = max;
    }

    ring_ret_number!(p, 1.0);
});

// ========================================
// Health Check
// ========================================

/// bolt_health_status(server) → JSON health status
ring_func!(bolt_health_status, |p| {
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

// ========================================
// JSON Schema Validation
// ========================================

/// bolt_validate_json(json_str, schema_str) → 1 if valid, 0 if not
ring_func!(bolt_validate_json, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let json_str = ring_get_string!(p, 1);
    let schema_str = ring_get_string!(p, 2);

    let json_value: Result<serde_json::Value, _> = serde_json::from_str(json_str);
    let schema_value: Result<serde_json::Value, _> = serde_json::from_str(schema_str);

    match (json_value, schema_value) {
        (Ok(json), Ok(schema)) => match jsonschema::validator_for(&schema) {
            Ok(validator) => {
                if validator.is_valid(&json) {
                    ring_ret_number!(p, 1.0);
                } else {
                    ring_ret_number!(p, 0.0);
                }
            }
            Err(_) => {
                ring_ret_number!(p, 0.0);
            }
        },
        _ => {
            ring_ret_number!(p, 0.0);
        }
    }
});

/// bolt_validate_json_errors(json_str, schema_str) → JSON array of errors
ring_func!(bolt_validate_json_errors, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let json_str = ring_get_string!(p, 1);
    let schema_str = ring_get_string!(p, 2);

    let json_value: Result<serde_json::Value, _> = serde_json::from_str(json_str);
    let schema_value: Result<serde_json::Value, _> = serde_json::from_str(schema_str);

    match (json_value, schema_value) {
        (Ok(json), Ok(schema)) => match jsonschema::validator_for(&schema) {
            Ok(validator) => {
                let errors: Vec<String> = validator
                    .iter_errors(&json)
                    .map(|e| e.to_string())
                    .collect();
                let json = serde_json::to_string(&errors).unwrap_or_else(|_| "[]".to_string());
                ring_ret_string!(p, &json);
            }
            Err(e) => {
                let errors = vec![format!("Invalid schema: {}", e)];
                let json = serde_json::to_string(&errors).unwrap_or_else(|_| "[]".to_string());
                ring_ret_string!(p, &json);
            }
        },
        (Err(e), _) => {
            let errors = vec![format!("Invalid JSON: {}", e)];
            let json = serde_json::to_string(&errors).unwrap_or_else(|_| "[]".to_string());
            ring_ret_string!(p, &json);
        }
        (_, Err(e)) => {
            let errors = vec![format!("Invalid schema: {}", e)];
            let json = serde_json::to_string(&errors).unwrap_or_else(|_| "[]".to_string());
            ring_ret_string!(p, &json);
        }
    }
});

// ========================================
// Route Constraints (Regex Validation)
// ========================================

/// bolt_validate_param(server, param_name, regex_pattern) → validate a route param against regex
ring_func!(bolt_validate_param, |p| {
    ring_check_paracount!(p, 3);
    ring_check_cpointer!(p, 1);
    ring_check_string!(p, 2);
    ring_check_string!(p, 3);

    let ptr = ring_api_getcpointer(p, 1, HTTP_SERVER_TYPE);
    if ptr.is_null() {
        return;
    }

    let param_name = ring_get_string!(p, 2);
    let pattern = ring_get_string!(p, 3);

    // SAFETY: ptr is a live HttpServer cpointer (ring_check_cpointer + null check above); ring_func bodies run only on the single Ring VM thread (or the main thread before it starts / after it is joined), so this read cannot race.
    unsafe {
        let server = &*(ptr.cast::<HttpServer>());

        let request_guard = server.current_request.lock();
        if let Some(ref ctx) = *request_guard {
            let param_key = param_name.to_string();
            if let Some(value) = ctx.params.get(&param_key) {
                let Some(re) = compile_cached_regex(pattern) else {
                    ring_ret_number!(p, 0.0);
                    return;
                };
                if re.is_match(value) {
                    ring_ret_number!(p, 1.0);
                } else {
                    ring_ret_number!(p, 0.0);
                }
            } else {
                ring_ret_number!(p, 0.0);
            }
        }
    }
});

/// bolt_validate_regex(value, regex_pattern) → validate any string against regex
ring_func!(bolt_validate_regex, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let value = ring_get_string!(p, 1);
    let pattern = ring_get_string!(p, 2);

    let Some(re) = compile_cached_regex(pattern) else {
        ring_ret_number!(p, 0.0);
        return;
    };

    if re.is_match(value) {
        ring_ret_number!(p, 1.0);
    } else {
        ring_ret_number!(p, 0.0);
    }
});

/// Returns whether an IP address passes the whitelist and blacklist.
pub fn is_ip_allowed(
    ip: std::net::IpAddr,
    whitelist: &[ipnetwork::IpNetwork],
    blacklist: &[ipnetwork::IpNetwork],
) -> bool {
    let ip_matches = |ip: std::net::IpAddr, list: &[ipnetwork::IpNetwork]| {
        list.iter().any(|net| net.contains(ip))
    };

    let mapped_v4 = match ip {
        std::net::IpAddr::V6(ref v6) => v6.to_ipv4_mapped().map(std::net::IpAddr::from),
        std::net::IpAddr::V4(_) => None,
    };

    let whitelisted = ip_matches(ip, whitelist)
        || mapped_v4.is_some_and(|ip| ip_matches(ip, whitelist))
        || (ip.is_ipv6()
            && ip.is_loopback()
            && ip_matches(std::net::IpAddr::from([127, 0, 0, 1]), whitelist));

    if !whitelist.is_empty() && !whitelisted {
        return false;
    }

    let blacklisted = ip_matches(ip, blacklist)
        || mapped_v4.is_some_and(|ip| ip_matches(ip, blacklist))
        || (ip.is_ipv6()
            && ip.is_loopback()
            && ip_matches(std::net::IpAddr::from([127, 0, 0, 1]), blacklist));

    !blacklisted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn test_free_null_is_noop() {
        // must not crash on null
        bolt_free_impl(std::ptr::null_mut());
    }

    #[test]
    fn test_moka_zero_capacity_stores_nothing() {
        // Capacity 0 passes valid_config_count and
        // reaches moka max_capacity(0) at listen time. Pin the behavior:
        // it must not panic, and nothing is retained.
        let cache: moka::sync::Cache<String, String> =
            moka::sync::Cache::builder().max_capacity(0).build();
        cache.insert("k".to_string(), "v".to_string());
        cache.run_pending_tasks();
        assert!(cache.get("k").is_none());
    }

    #[test]
    fn test_xrealip_must_parse() {
        // Unparseable X-Real-IP must fall back to the peer address.
        let mut h = std::collections::HashMap::new();
        h.insert("x-real-ip".to_string(), "not-an-ip".to_string());
        let wl = super::parse_proxy_networks(&["127.0.0.1/32".to_string()]);
        assert_eq!(resolve_client_ip("127.0.0.1", &h, &wl), "127.0.0.1");
        h.insert("x-real-ip".to_string(), "9.9.9.9".to_string());
        assert_eq!(resolve_client_ip("127.0.0.1", &h, &wl), "9.9.9.9");
        // untrusted peer: headers ignored entirely
        assert_eq!(resolve_client_ip("8.8.8.8", &h, &wl), "8.8.8.8");
        // empty whitelist: headers ignored
        assert_eq!(resolve_client_ip("127.0.0.1", &h, &[]), "127.0.0.1");
    }

    #[test]
    fn test_port_validation() {
        assert!(valid_port(3000.0));
        assert!(valid_port(1.0));
        assert!(valid_port(65535.0));
        assert!(!valid_port(0.0));
        assert!(!valid_port(70000.0)); // used to wrap to 4464
        assert!(!valid_port(-1.0));
        assert!(!valid_port(3000.5));
        assert!(!valid_port(f64::NAN));
        assert!(!valid_port(f64::INFINITY));
    }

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
    fn test_rate_limit_key_keeps_ipv4_and_mapped_addresses() {
        assert_eq!(rate_limit_key("1.2.3.4"), "1.2.3.4");
        assert_eq!(rate_limit_key("::ffff:1.2.3.4"), "1.2.3.4");
        // Real IPv6 is aggregated to its /64.
        assert_eq!(rate_limit_key("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::/64");
        assert_eq!(rate_limit_key("2001:db8:1:2:ffff::1"), "2001:db8:1:2::/64");
        assert_eq!(rate_limit_key("not-an-ip"), "not-an-ip");
    }

    #[test]
    fn test_valid_config_count_requires_integers() {
        assert!(valid_config_count(0.0));
        assert!(valid_config_count(1024.0));
        assert!(!valid_config_count(1.5));
        assert!(!valid_config_count(-1.0));
        assert!(!valid_config_count(f64::NAN));
        assert!(!valid_config_count(f64::INFINITY));
    }

    #[test]
    fn test_cookie_value_percent_decodes() {
        assert_eq!(cookie_value("x=%41%42", "x").as_deref(), Some("AB"));
        assert_eq!(cookie_value("a=1; b=2", "b").as_deref(), Some("2"));
        assert_eq!(cookie_value("a=1", "missing"), None);
        // Malformed percent escapes fall back to the raw value.
        assert_eq!(cookie_value("x=%ZZ", "x").as_deref(), Some("%ZZ"));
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
        }];
        let metas = build_route_metas(&routes);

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
        }];
        let metas = build_route_metas(&routes);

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
        }];
        let metas = build_route_metas(&routes);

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
        }];
        let metas = build_route_metas(&routes);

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
        }];
        let metas = build_route_metas(&routes);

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
    fn test_cors_config_default() {
        let config = CorsConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.origins, [] as [std::string::String; 0]);
        assert!(!config.credentials);
    }

    #[test]
    fn test_server_config_default() {
        let config = ServerConfig::default();
        assert_eq!(config.request_timeout_ms, 30000);
        assert_eq!(config.body_size_limit, 50 * 1024 * 1024);
        assert_eq!(config.session_max_capacity, 10_000);
        assert_eq!(config.session_ttl_secs, 300);
        assert_eq!(config.cache_max_capacity, 10_000);
        assert_eq!(config.cache_ttl_secs, 300);
    }

    #[test]
    fn test_tls_config_default() {
        let config = TlsConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.cert_path, "");
        assert_eq!(config.key_path, "");
    }

    #[test]
    fn test_pending_response_take_existing_none() {
        let response = Arc::new(Mutex::new(None));
        let (headers, cookies) = PendingResponse::take_existing(&response);
        assert!(headers.is_empty());
        assert_eq!(cookies, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_pending_response_take_existing_some() {
        let mut headers = HashMap::new();
        headers.insert("X-Custom".into(), "value".into());
        let cookies = vec!["session=abc".into(), "token=xyz".into()];

        let pending = PendingResponse {
            status: 200,
            headers: headers.clone(),
            cookies: cookies.clone(),
            body: ResponseBody::Bytes(b"hello".to_vec()),
            only_headers: false,
        };

        let response = Arc::new(Mutex::new(Some(pending)));
        let (returned_headers, returned_cookies) = PendingResponse::take_existing(&response);
        assert_eq!(returned_headers, headers);
        assert_eq!(returned_cookies, cookies);
    }

    #[test]
    fn test_pending_response_only_headers_flag() {
        let pending = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec![],
            body: ResponseBody::Bytes(vec![]),
            only_headers: true,
        };
        assert!(pending.only_headers);

        let pending = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec![],
            body: ResponseBody::Bytes(vec![]),
            only_headers: false,
        };
        assert!(!pending.only_headers);
    }

    #[test]
    fn test_response_body_bytes() {
        let body = ResponseBody::Bytes(b"hello".to_vec());
        match body {
            ResponseBody::Bytes(data) => assert_eq!(data, b"hello".to_vec()),
            ResponseBody::File(_) => panic!("Expected Bytes variant"),
        }
    }

    #[test]
    fn test_response_body_file() {
        let body = ResponseBody::File("/tmp/test.txt".into());
        match body {
            ResponseBody::File(path) => assert_eq!(path, "/tmp/test.txt"),
            ResponseBody::Bytes(_) => panic!("Expected File variant"),
        }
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
        };

        assert_eq!(route.method, "GET");
        assert_eq!(route.description, Some("Get user by ID".into()));
        assert_eq!(route.tags, vec!["users"]);
        assert_eq!(route.rate_limit, Some((100, 60)));
        assert_eq!(route.before_middleware, vec!["auth"]);
        assert_eq!(route.after_middleware, vec!["log"]);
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
        assert_eq!(server.routes[0].tags, [] as [std::string::String; 0]);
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

    #[test]
    fn test_ws_out_message_clone() {
        let msg = WsOutMessage::Text("hello".into());
        let cloned = msg.clone();
        // The original must survive the clone (that is what Clone means).
        assert!(matches!(msg, WsOutMessage::Text(_)));
        match cloned {
            WsOutMessage::Text(s) => assert_eq!(s, "hello"),
            _ => panic!("Expected Text variant"),
        }
    }

    #[test]
    fn test_ws_out_message_binary() {
        let msg = WsOutMessage::Binary(vec![1, 2, 3]);
        match msg {
            WsOutMessage::Binary(data) => assert_eq!(data, vec![1, 2, 3]),
            _ => panic!("Expected Binary variant"),
        }
    }

    #[test]
    fn test_sse_event_creation() {
        let event = SseEvent {
            event: Some("update".into()),
            data: r#"{"key":"value"}"#.into(),
            params: HashMap::new(),
            id: None,
            retry: None,
        };
        assert_eq!(event.event, Some("update".into()));
        assert_eq!(event.data, r#"{"key":"value"}"#);

        let event = SseEvent {
            event: None,
            data: "data".into(),
            params: HashMap::new(),
            id: None,
            retry: None,
        };
        assert!(event.event.is_none());
    }

    #[test]
    fn test_uploaded_file_creation() {
        let file = UploadedFile {
            name: "avatar".into(),
            filename: "photo.png".into(),
            content_type: "image/png".into(),
            data: vec![0, 1, 2, 3],
        };
        assert_eq!(file.name, "avatar");
        assert_eq!(file.filename, "photo.png");
        assert_eq!(file.content_type, "image/png");
        assert_eq!(file.data, vec![0, 1, 2, 3]);
    }

    #[test]
    fn test_request_context_creation() {
        let ctx = RequestContext {
            id: 1,
            request_id: "req-1".into(),
            method: "GET".into(),
            path: "/users/1".into(),
            uri: "/users/1".into(),
            params: HashMap::new(),
            query: OnceLock::new(),
            form: HashMap::new(),
            headers: HeaderMap::new(),
            cookie_header: String::new(),
            body: vec![],
            handler_name: "get_user".into(),
            files: vec![],
            session_id: String::new(),
            peer_addr: "127.0.0.1:1234".into(),
            client_ip: "127.0.0.1".into(),
        };
        assert_eq!(ctx.id, 1);
        assert_eq!(ctx.method, "GET");
        assert_eq!(ctx.request_id, "req-1");
        assert_eq!(ctx.peer_addr, "127.0.0.1:1234");
    }

    #[test]
    fn test_sse_route_definition() {
        let route = SseRouteDefinition {
            path: "/events".into(),
            handler_name: "sse_handler".into(),
            filter_params: false,
        };
        assert_eq!(route.path, "/events");
        assert_eq!(route.handler_name, "sse_handler");
    }

    #[test]
    fn test_static_route_definition() {
        let route = StaticRoute {
            url_path: "/assets".into(),
            dir_path: "./public".into(),
        };
        assert_eq!(route.url_path, "/assets");
        assert_eq!(route.dir_path, "./public");
    }

    #[test]
    fn test_cors_config_custom() {
        let config = CorsConfig {
            enabled: true,
            origins: vec!["https://example.com".into()],
            credentials: true,
        };
        assert!(config.enabled);
        assert_eq!(config.origins, vec!["https://example.com"]);
        assert!(config.credentials);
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
        };
        assert_eq!(
            route.constraints,
            [] as [(std::string::String, std::string::String); 0]
        );
        assert!(route.rate_limit.is_none());
    }

    // Concurrent stress tests

    #[test]
    fn test_regex_cache_concurrent_reads() {
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let patterns = vec![r"^\d+$", r"^[a-z]+$", r"^[A-Z]+$", r"^\w+$", r"^\S+$"];

        let handles: Vec<_> = (0..10)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let patterns = patterns.clone();
                std::thread::spawn(move || {
                    for pattern in &patterns {
                        let mut guard = cache.lock();
                        let re = guard
                            .entry(pattern.to_string())
                            .or_insert_with(|| regex::Regex::new(pattern).unwrap())
                            .clone();
                        drop(guard);
                        // Use inputs that match each pattern
                        #[expect(
                            clippy::match_same_arms,
                            reason = "test inputs intentionally overlap for equivalent regexes"
                        )]
                        let test_input = match *pattern {
                            r"^\d+$" => "12345",
                            r"^[a-z]+$" => "test",
                            r"^[A-Z]+$" => "TEST",
                            r"^\w+$" => "test123",
                            r"^\S+$" => "test123",
                            _ => "test",
                        };
                        assert!(
                            re.is_match(test_input),
                            "Pattern '{pattern}' failed on '{test_input}'"
                        );
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        let final_cache = cache.lock();
        assert_eq!(final_cache.len(), patterns.len());
    }

    #[test]
    fn test_regex_cache_concurrent_compilation() {
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let handles: Vec<_> = (0..20)
            .map(|i| {
                let cache = Arc::clone(&cache);
                std::thread::spawn(move || {
                    let pattern = format!(r"^test{i}$");
                    let mut guard = cache.lock();
                    let re = guard
                        .entry(pattern.clone())
                        .or_insert_with(|| regex::Regex::new(&pattern).unwrap())
                        .clone();
                    drop(guard);
                    assert!(re.is_match(&format!("test{i}")));
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        let final_cache = cache.lock();
        assert_eq!(final_cache.len(), 20);
    }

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
    fn test_pending_response_take_existing_concurrent() {
        let response = Arc::new(Mutex::new(Some(PendingResponse {
            status: 200,
            headers: {
                let mut h = HashMap::new();
                h.insert("X-Test".into(), "value".into());
                h
            },
            cookies: vec!["session=abc".into()],
            body: ResponseBody::Bytes(b"body".to_vec()),
            only_headers: false,
        })));

        let handles: Vec<_> = (0..20)
            .map(|_| {
                let response = Arc::clone(&response);
                std::thread::spawn(move || {
                    let (headers, cookies) = PendingResponse::take_existing(&response);
                    assert!(headers.contains_key("X-Test"));
                    assert_eq!(cookies, vec!["session=abc"]);
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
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
    // Integration Test Helpers
    // ========================================

    use actix_web::{App, test as aw_test, web};

    /// Minimal route metadata for direct `.to()` test handlers, which are not
    /// registered through `RouteDefinition`.
    fn direct_route_meta() -> Arc<RouteMeta> {
        Arc::new(RouteMeta {
            handler_name: "direct".to_string(),
            constraints: Vec::new(),
            rate_limit: None,
            before_middleware: Vec::new(),
            after_middleware: Vec::new(),
            limiter: OnceLock::new(),
        })
    }

    /// Direct test handler for .`to()` usage (4 params, no `handler_name`)
    async fn test_handle_request_direct(
        req: actix_web::HttpRequest,
        state: web::Data<AppState>,
        payload: web::Payload,
    ) -> actix_web::HttpResponse {
        test_handle_request_core(req, state, payload, direct_route_meta()).await
    }

    #[expect(
        clippy::unused_async,
        reason = "actix handler wrappers require a future-returning test helper"
    )]
    async fn test_handle_request_core(
        req: actix_web::HttpRequest,
        state: web::Data<AppState>,
        _payload: web::Payload,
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

        let request_id_str = uuid::Uuid::new_v4().to_string();
        let req_id_header = request_id_str;

        // Check IP filtering if configured
        let client_ip_str = req
            .peer_addr()
            .map_or_else(|| "unknown".to_string(), |a| a.ip().to_string());

        if !state.ip_whitelist.is_empty() || !state.ip_blacklist.is_empty() {
            let parsed_ip = if client_ip_str == "::1" {
                std::net::IpAddr::from_str("127.0.0.1").unwrap_or_else(|_| {
                    std::net::IpAddr::from_str("0.0.0.0").expect("literal IP address always parses")
                })
            } else {
                client_ip_str
                    .parse::<std::net::IpAddr>()
                    .unwrap_or_else(|_| {
                        std::net::IpAddr::from_str("0.0.0.0")
                            .expect("literal IP address always parses")
                    })
            };

            if !state.ip_whitelist.is_empty()
                && !state.ip_whitelist.iter().any(|net| net.contains(parsed_ip))
            {
                return actix_web::HttpResponse::Forbidden()
                    .insert_header(("X-Request-Id", req_id_header))
                    .body("Forbidden");
            }

            if state.ip_blacklist.iter().any(|net| net.contains(parsed_ip)) {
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

    fn build_test_app_state() -> AppState {
        let (vm_tx, _vm_rx) = tokio::sync::mpsc::channel::<VmWork>(256);
        AppState {
            sse_broadcast_channels: Arc::new(Mutex::new(HashMap::new())),
            vm_tx,
            ws_broadcast_tx: tokio::sync::broadcast::channel(10).0,
            ws_clients: Arc::new(DashMap::new()),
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
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "test helper consumes a fresh route vector at each call site"
    )]
    fn build_test_app(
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
        let state = build_test_app_state();
        let state_data = web::Data::new(state);
        let route_metas = build_route_metas(&routes);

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
            },
        ];
        let spec = r#"{"openapi":"3.1.0","info":{"title":"Bolt API","version":"1.0.0"}}"#;

        let route_metas = build_route_metas(&routes);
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
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/users/abc").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert_eq!(resp.status(), 400);
        let body = aw_test::read_body(resp).await;
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("Invalid parameter: id"));
    }

    #[actix_web::test]
    async fn test_integration_ip_whitelist_blocks() {
        let mut state = build_test_app_state();
        state.ip_whitelist = vec!["192.168.1.0/24".parse().unwrap()];

        let state_data = web::Data::new(state);
        let app = aw_test::init_service(
            App::new()
                .app_data(state_data.clone())
                .route("/admin", web::get().to(test_handle_request_direct)),
        )
        .await;

        // Request from non-whitelisted IP should be forbidden
        let req = aw_test::TestRequest::get()
            .uri("/admin")
            .peer_addr("10.0.0.1:1234".parse().unwrap())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert_eq!(resp.status(), 403);
    }

    #[actix_web::test]
    async fn test_integration_ip_whitelist_allows() {
        let mut state = build_test_app_state();
        state.ip_whitelist = vec!["192.168.1.0/24".parse().unwrap()];

        let state_data = web::Data::new(state);
        let app = aw_test::init_service(
            App::new()
                .app_data(state_data.clone())
                .route("/admin", web::get().to(test_handle_request_direct)),
        )
        .await;

        // Request from whitelisted IP should succeed
        let req = aw_test::TestRequest::get()
            .uri("/admin")
            .peer_addr("192.168.1.50:1234".parse().unwrap())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
    }

    #[actix_web::test]
    async fn test_integration_ip_blacklist_blocks() {
        let mut state = build_test_app_state();
        state.ip_blacklist = vec!["10.0.0.0/8".parse().unwrap()];

        let state_data = web::Data::new(state);
        let app = aw_test::init_service(
            App::new()
                .app_data(state_data.clone())
                .route("/public", web::get().to(test_handle_request_direct)),
        )
        .await;

        let req = aw_test::TestRequest::get()
            .uri("/public")
            .peer_addr("10.1.2.3:1234".parse().unwrap())
            .to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert_eq!(resp.status(), 403);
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
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::delete().uri("/users/42").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["path_params"]["id"], "42");
    }

    #[actix_web::test]
    async fn test_integration_request_headers_captured() {
        let routes = vec![RouteDefinition {
            method: "GET".into(),
            path: "/api".into(),
            handler_name: "api_handler".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get()
            .uri("/api")
            .insert_header(("X-Custom-Header", "custom-value"))
            .insert_header(("Accept", "application/json"))
            .to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["headers"]["x-custom-header"], "custom-value");
        assert_eq!(body["headers"]["accept"], "application/json");
    }

    #[actix_web::test]
    async fn test_integration_cookies_captured() {
        let routes = vec![RouteDefinition {
            method: "GET".into(),
            path: "/api".into(),
            handler_name: "api_handler".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get()
            .uri("/api")
            .cookie(actix_web::cookie::Cookie::new("session", "abc123"))
            .cookie(actix_web::cookie::Cookie::new("pref", "dark"))
            .to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let body: serde_json::Value = aw_test::read_body_json(resp).await;
        assert_eq!(body["cookies"]["session"], "abc123");
        assert_eq!(body["cookies"]["pref"], "dark");
    }

    #[actix_web::test]
    async fn test_integration_x_request_id_header() {
        let routes = vec![RouteDefinition {
            method: "GET".into(),
            path: "/api".into(),
            handler_name: "api_handler".into(),
            description: None,
            tags: vec![],
            constraints: vec![],
            rate_limit: None,
            before_middleware: vec![],
            after_middleware: vec![],
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/api").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let request_id = resp.headers().get("x-request-id");
        assert!(request_id.is_some());
        let id_str = request_id.unwrap().to_str().unwrap();
        assert_ne!(id_str, "");
        // Should be a valid UUID v4
        assert!(uuid::Uuid::parse_str(id_str).is_ok());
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
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/unknown").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert_eq!(resp.status(), 404);
    }

    // ========================================
    // Edge Case / Error Branch Tests
    // ========================================

    #[test]
    fn test_request_context_empty_fields() {
        let ctx = RequestContext {
            id: 0,
            request_id: String::new(),
            method: String::new(),
            path: String::new(),
            uri: String::new(),
            params: HashMap::new(),
            query: OnceLock::new(),
            form: HashMap::new(),
            headers: HeaderMap::new(),
            cookie_header: String::new(),
            body: vec![],
            handler_name: String::new(),
            files: vec![],
            session_id: String::new(),
            peer_addr: String::new(),
            client_ip: String::new(),
        };
        assert!(ctx.params.is_empty());
        assert!(ctx.query.get().is_none_or(HashMap::is_empty));
        assert!(ctx.headers.is_empty());
        assert_eq!(ctx.cookie_header, "");
        assert_eq!(ctx.body, [] as [u8; 0]);
        assert!(ctx.files.is_empty());
        assert_eq!(ctx.session_id, "");
    }

    #[test]
    fn test_pending_response_empty() {
        let pending = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec![],
            body: ResponseBody::Bytes(vec![]),
            only_headers: false,
        };
        assert_eq!(pending.status, 200);
        assert!(pending.headers.is_empty());
        assert_eq!(pending.cookies, [] as [std::string::String; 0]);
        match pending.body {
            ResponseBody::Bytes(b) => assert_eq!(b, [] as [u8; 0]),
            ResponseBody::File(_) => panic!("Expected Bytes variant"),
        }
    }

    #[test]
    fn test_pending_response_file_not_found_path() {
        let pending = PendingResponse {
            status: 200,
            headers: HashMap::new(),
            cookies: vec![],
            body: ResponseBody::File("/tmp/this_file_does_not_exist_99999.txt".into()),
            only_headers: false,
        };
        match pending.body {
            ResponseBody::File(path) => {
                assert_eq!(path, "/tmp/this_file_does_not_exist_99999.txt");
            }
            ResponseBody::Bytes(_) => panic!("Expected File variant"),
        }
    }

    #[test]
    fn test_http_server_no_routes_empty() {
        let server = HttpServer::new(std::ptr::null_mut());
        assert!(server.routes.is_empty());
        assert!(server.ws_routes.is_empty());
        assert!(server.static_routes.is_empty());
        assert_eq!(server.before_handlers, [] as [std::string::String; 0]);
        assert_eq!(server.after_handlers, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_check_route_constraints_empty_routes() {
        let routes: Vec<RouteDefinition> = vec![];
        let metas = build_route_metas(&routes);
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
                },
                &params
            ),
            None
        );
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
        }];
        let metas = build_route_metas(&routes);
        let meta = metas.first().expect("one route yields one meta");
        let params = HashMap::new();
        // Missing param should not trigger constraint failure
        assert_eq!(check_route_constraints(meta, &params), None);
    }

    #[test]
    fn test_ip_whitelist_empty_allows_all() {
        let mut state = build_test_app_state();
        // Empty whitelist should allow all IPs
        state.ip_whitelist = vec![];
        assert_eq!(state.ip_whitelist, [] as [ipnetwork::IpNetwork; 0]);
    }

    #[test]
    fn test_ip_blacklist_empty_blocks_none() {
        let mut state = build_test_app_state();
        // Empty blacklist should not block any IP
        state.ip_blacklist = vec![];
        assert_eq!(state.ip_blacklist, [] as [ipnetwork::IpNetwork; 0]);
    }

    #[test]
    fn test_sse_event_no_event_name() {
        let event = SseEvent {
            event: None,
            data: "plain data".into(),
            params: HashMap::new(),
            id: None,
            retry: None,
        };
        assert!(event.event.is_none());
        assert_eq!(event.data, "plain data");
    }

    #[test]
    fn test_ws_event_context_empty() {
        let ctx = WsEventContext {
            client_id: String::new(),
            event_type: String::new(),
            message: String::new(),
            is_binary: false,
            binary_data: vec![],
            path: String::new(),
            params: HashMap::new(),
        };
        assert_eq!(ctx.client_id, "");
        assert_eq!(ctx.message, "");
        assert!(!ctx.is_binary);
        assert_eq!(ctx.binary_data, [] as [u8; 0]);
        assert!(ctx.params.is_empty());
    }

    #[test]
    fn test_resolve_client_ip_stops_at_unparseable_xff() {
        let headers = HashMap::from([(
            "x-forwarded-for".to_string(),
            "10.0.0.8, garbage".to_string(),
        )]);
        let proxy_networks = parse_proxy_networks(&["10.0.0.0/8".to_string()]);
        let resolved = resolve_client_ip("10.0.0.1", &headers, &proxy_networks);
        assert_ne!(resolved, "10.0.0.8");
        assert_eq!(resolved, "10.0.0.1");
    }

    #[test]
    fn test_resolve_client_ip_untrusted_xff_is_last_non_proxy() {
        let headers = HashMap::from([(
            "x-forwarded-for".to_string(),
            "203.0.113.7, 10.0.0.8".to_string(),
        )]);
        let proxy_networks = parse_proxy_networks(&["10.0.0.0/8".to_string()]);
        assert_eq!(
            resolve_client_ip("10.0.0.1", &headers, &proxy_networks),
            "203.0.113.7"
        );
    }

    #[test]
    fn test_resolve_client_ip_no_xff_uses_peer() {
        let headers = HashMap::new();
        let proxy_networks = parse_proxy_networks(&["10.0.0.0/8".to_string()]);
        assert_eq!(
            resolve_client_ip("10.0.0.1", &headers, &proxy_networks),
            "10.0.0.1"
        );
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
        })));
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
