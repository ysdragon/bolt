// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! HTTP request handling and request accessors

#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]
#![expect(
    clippy::print_stderr,
    reason = "Ring C ABI entry points emit diagnostics directly; no logging facade is a dependency"
)]

use actix_web::{
    HttpRequest, HttpResponse, Responder,
    http::{
        StatusCode, header,
        header::{HeaderMap, HeaderName, HeaderValue},
    },
    web,
};
use cookie::Cookie;
use futures_util::StreamExt;
use ipnetwork::IpNetwork;
use ring_lang_rs::{
    ring_api_getcpointer, ring_check_cpointer, ring_check_paracount, ring_check_string,
    ring_get_string, ring_list_addstring_str, ring_new_list, ring_ret_list, ring_ret_string,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::{
    AppState, HttpServer, MAX_LIMITER_KEYS, PendingResponse, ResponseBody, RouteLimiterCheck,
    RouteMeta, UploadedFile, VmWork, build_route_limiter, check_route_constraints, is_ip_allowed,
    rate_limit_key, route_limiter_check, validate_route_schemas,
};
use crate::HTTP_SERVER_TYPE;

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

// Hand-written Debug impls: derived Debug would print live
// secrets (session/CSRF secrets, session ids, Authorization headers, cookie
// values, request/response bodies) into any log line or panic message that
// formats these types. Redact secret-bearing fields; print counts/lengths
// for bulk data.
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

/// Any method that is not explicitly safe is state-changing
/// and must pass CSRF verification (covers custom verbs too).
pub(crate) fn is_state_changing(method: &str) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE")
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
pub(crate) fn cookie_value(cookie_header: &str, name: &str) -> Option<String> {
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

/// Cookie name carrying the session id for the active cookie mode.
///
/// Secure mode (TLS or forced secure cookies) uses the `__Host-` name,
/// which browsers only accept together with the Secure flag; plain mode
/// uses the bare name because browsers reject `__Host-` cookies without
/// Secure. Reading only the mode-appropriate name keeps a sibling
/// subdomain from planting a plain-name cookie that secure mode would
/// then honor, and keeps a cleared secure cookie from being revived by
/// a leftover plain one.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "mirrors the secure_cookies config toggle fixed at listen time"
)]
pub(crate) fn session_cookie_name(secure_cookies: bool) -> &'static str {
    if secure_cookies {
        "__Host-BOLTSESSION"
    } else {
        "BOLTSESSION"
    }
}

/// Resolve the session id from a raw `Cookie` header for the active mode.
///
/// Only the mode-appropriate cookie name is read (see
/// [`session_cookie_name`]). A missing or unverifiable cookie yields a
/// fresh id, so a planted or forged value never becomes the session.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "mirrors the secure_cookies config toggle fixed at listen time"
)]
pub(crate) fn session_id_from_cookies(
    cookie_header: &str,
    secret: &str,
    secure_cookies: bool,
) -> String {
    match cookie_value(cookie_header, session_cookie_name(secure_cookies)) {
        Some(signed) => super::sessions::verify_session_id(&signed, secret)
            .unwrap_or_else(super::sessions::generate_session_id),
        None => super::sessions::generate_session_id(),
    }
}

/// True when a `Content-Type` header value carries the given media type.
///
/// Compares the type/subtype before the first `;`, trimmed and
/// case-insensitively. Parameters (`boundary=`, `charset=`) never
/// change the media type, and a longer subtype that merely starts with
/// the expected name (`multipart/form-data-ish`) or a parameter value
/// containing the name does not match, unlike a prefix check.
pub(crate) fn media_type_is(content_type: &str, expected: &str) -> bool {
    content_type
        .split(';')
        .next()
        .map(str::trim)
        .is_some_and(|media_type| media_type.eq_ignore_ascii_case(expected))
}

/// Rewrite a `Content-Type` value without whitespace around the
/// `;` separators and `=` signs.
///
/// [`media_type_is`] trims the media type, so a header such as
/// `multipart/form-data ; boundary=abc` classifies as multipart,
/// but the mime parser behind `Multipart::new` rejects the space
/// before the `;` and the request would fail as a bad multipart
/// body. Normalizing the value handed to the parser keeps the
/// classifier and the parser in agreement. Parameter values keep
/// their inner spaces; only the ends of each name and value are
/// trimmed.
pub(crate) fn normalize_content_type(content_type: &str) -> String {
    let mut parts = content_type.split(';');
    let media_type = parts.next().unwrap_or_default().trim();
    let mut normalized = media_type.to_string();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        normalized.push_str("; ");
        match part.split_once('=') {
            Some((name, value)) => {
                normalized.push_str(name.trim());
                normalized.push('=');
                normalized.push_str(value.trim());
            }
            None => normalized.push_str(part),
        }
    }
    normalized
}

/// Minimal header access shared by request headers and the temporary maps
/// built by non-HTTP paths. Keeps `resolve_client_ip` generic without
/// allocating a `HashMap` copy of every header.
pub(crate) trait HeaderLookup {
    fn header(&self, name: &str) -> Option<&str>;

    /// All values for `name` joined as one comma-separated list.
    ///
    /// Proxies may send a list header such as `X-Forwarded-For` as
    /// several lines instead of one comma-joined line. Reading only
    /// the first line would drop the hops added by later proxies, so
    /// list headers must go through this joined view. Values that
    /// are not valid header text are skipped.
    fn header_joined(&self, name: &str) -> Option<Cow<'_, str>>;
}

impl HeaderLookup for HeaderMap {
    fn header(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(|value| value.to_str().ok())
    }

    fn header_joined(&self, name: &str) -> Option<Cow<'_, str>> {
        let values: Vec<&str> = self
            .get_all(name)
            .filter_map(|value| value.to_str().ok())
            .collect();
        match values.len() {
            0 => None,
            1 => Some(Cow::Borrowed(values[0])),
            _ => Some(Cow::Owned(values.join(", "))),
        }
    }
}

impl HeaderLookup for HashMap<String, String> {
    fn header(&self, name: &str) -> Option<&str> {
        self.get(name).map(std::string::String::as_str)
    }

    fn header_joined(&self, name: &str) -> Option<Cow<'_, str>> {
        self.get(name).map(|value| Cow::Borrowed(value.as_str()))
    }
}

/// Parse the trusted-proxy strings once at listen time (or per call for the
/// rarely used manual rate-limit API) instead of re-parsing CIDRs on every
/// request and every `X-Forwarded-For` hop.
pub(crate) fn parse_proxy_networks(whitelist: &[String]) -> Vec<IpNetwork> {
    whitelist
        .iter()
        .filter_map(|entry| entry.parse().ok())
        .collect()
}

pub(crate) fn resolve_client_ip<H: HeaderLookup>(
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
        if let Some(forwarded) = headers.header_joined("x-forwarded-for") {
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

/// Parse a resolved client address for allow-list checks.
///
/// Unparseable input (including the empty string used when the peer
/// address is unknown) falls back to the unspecified address, which
/// matches no allow-list entry in practice and therefore fails
/// closed when a whitelist is configured. The address is parsed as
/// written: IPv6 loopback stays IPv6 so `::1/128` entries work, and
/// the allow check itself bridges loopback to `127.0.0.1` entries.
pub(crate) fn parse_client_ip(client_ip_str: &str) -> std::net::IpAddr {
    client_ip_str
        .parse::<std::net::IpAddr>()
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
}

static REQUEST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Amortizes the per-route limiter stale-key sweep across requests
/// (see the rate-limit step in `handle_request`).
static LIMITER_SWEEP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Hex chars taken from the high 64 bits of a `UUIDv4` (48 bits of entropy;
/// the version nibble sits at hex index 12, so all 12 chars are random).
const REQUEST_TAG_HEX_CHARS: usize = 12;

/// Per-process tag (12 hex chars = 48 bits, generated ONCE at first use).
/// Prefixing the counter keeps request ids unique within a process and
/// makes collisions across restarts or instances probabilistically
/// negligible rather than guaranteed (Fastify uses a bare counter, which
/// collides after a restart). Collision chance after 1k restarts: ~1e-9.
/// ~50ns/req total vs ~262ns for `UUIDv4`.
static REQUEST_TAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let (hi, _lo) = uuid::Uuid::new_v4().as_u64_pair();
    format!("{hi:016x}")
        .chars()
        .take(REQUEST_TAG_HEX_CHARS)
        .collect()
});

pub(crate) fn next_request_id() -> u64 {
    REQUEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Build the `X-Request-Id` value for one request.
///
/// The default is the process-tagged counter (cheap, monotonic within a
/// process); `UUIDv4` is used only when the server opted in via
/// `requestIdUuid()`. Shared by the real pipeline and the test handler
/// so tests observe the same formats production emits.
pub(crate) fn request_id_string(state: &AppState, counter: u64) -> String {
    if state.request_id_uuid {
        uuid::Uuid::new_v4().to_string()
    } else {
        format!("{}-{:x}", *REQUEST_TAG, counter)
    }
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
    // Reserved for the generated request id: handler-supplied
    // values are dropped in both response branches so an app
    // header cannot replace the id the framework issued (and
    // logged) for this request. Setting it to the same generated
    // value, as some apps do, stays a no-op.
    "x-request-id",
];

/// True when a handler-supplied response header must not be copied
/// onto the wire response. Header names compare case-insensitively,
/// matching HTTP semantics.
fn is_blocked_response_header(key: &str) -> bool {
    BLOCKED_RESPONSE_HEADERS
        .iter()
        .any(|blocked| key.eq_ignore_ascii_case(blocked))
}

#[expect(
    clippy::too_many_lines,
    reason = "the request pipeline is a single ordered sequence of authentication, parsing and dispatch steps"
)]
pub(crate) async fn handle_request(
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
    let request_id_str = request_id_string(&state, request_id);

    // Enforce IP allow/deny BEFORE buffering the body (cheap rejection).
    let peer_addr = req
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let client_ip_str = resolve_client_ip(&peer_addr, req.headers(), &state.proxy_networks);

    if !state.ip_whitelist.is_empty() || !state.ip_blacklist.is_empty() {
        let parsed_ip = parse_client_ip(&client_ip_str);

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
        // The stale-key sweep is an O(n) scan over every key;
        // amortize it so a flood of new keys at the cap cannot
        // force a full scan per request.
        let allow_sweep = LIMITER_SWEEP_COUNTER
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .is_multiple_of(64);
        // The cap rejects only keys the limiter does not track
        // yet; tracked clients keep their quota check at the cap
        // instead of being denied outright.
        match route_limiter_check(
            limiter,
            &meta.limiter_keys,
            &key,
            MAX_LIMITER_KEYS,
            window_secs,
            allow_sweep,
        ) {
            RouteLimiterCheck::Allowed => {}
            RouteLimiterCheck::QuotaExceeded => {
                return HttpResponse::TooManyRequests()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .body("Too Many Requests");
            }
            RouteLimiterCheck::CapacityExceeded => {
                return HttpResponse::TooManyRequests()
                    .insert_header(("X-Request-Id", request_id_str.clone()))
                    .insert_header(("Retry-After", window_secs.max(1).to_string()))
                    .body("Too Many Requests");
            }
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
    let is_multipart = media_type_is(content_type, "multipart/form-data");
    let is_form_urlencoded = media_type_is(content_type, "application/x-www-form-urlencoded");

    let (body_bytes, files, form) = if is_multipart {
        let mut files = Vec::new();
        let mut form: HashMap<String, Vec<String>> = HashMap::new();
        // The classifier trims the media type, but the mime parser
        // behind Multipart::new rejects whitespace before the
        // parameter separator. Hand it a normalized header so a
        // spaced Content-Type parses instead of failing the body.
        let normalized = normalize_content_type(content_type);
        let normalized_headers;
        let multipart_headers = if normalized == content_type {
            req.headers()
        } else {
            normalized_headers = {
                let mut headers = req.headers().clone();
                if let Ok(value) = actix_web::http::header::HeaderValue::from_str(&normalized) {
                    headers.insert(header::CONTENT_TYPE, value);
                }
                headers
            };
            &normalized_headers
        };
        let mut multipart = actix_multipart::Multipart::new(multipart_headers, payload);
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

    // Read and verify the signed session ID to prevent fixation
    // attacks. Only the cookie name for the active mode is read, so a
    // plain-name cookie planted by a sibling subdomain is never
    // honored in secure mode.
    let session_id =
        session_id_from_cookies(&cookie_header, &state.session_secret, state.secure_cookies);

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

    // Per-route schema validation runs after the body is buffered and
    // before the request reaches the VM, so a failing request never
    // runs handler code. Routes without schemas skip this entirely.
    if meta.body_validator.is_some() || meta.params_validator.is_some() {
        let query_map = if meta.params_validator.is_some() {
            parse_query(&req.uri().to_string())
        } else {
            HashMap::new()
        };
        // Body schemas describe JSON bodies; a multipart request
        // carries form fields and files instead, so it skips the
        // body check (params schemas still apply).
        let json_body = if is_multipart {
            None
        } else {
            Some(body_bytes.as_slice())
        };
        let errors = validate_route_schemas(&meta, json_body, &path_params, &query_map);
        if !errors.is_empty() {
            let body = serde_json::json!({
                "error": "validation failed",
                "details": errors,
            })
            .to_string();
            return HttpResponse::BadRequest()
                .insert_header(("X-Request-Id", request_id_str.clone()))
                .content_type("application/json")
                .body(body);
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
        if state.vm_http_tx.send(vm_req).await.is_err() {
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

        // Only a successful GET or HEAD may collapse to 304; an
        // error response that happens to carry an ETag must reach
        // the client with its status and body intact.
        if status == StatusCode::OK
            && matches!(
                req.method(),
                &actix_web::http::Method::GET | &actix_web::http::Method::HEAD
            )
            && let Some(etag) = headers.get("ETag").or_else(|| headers.get("etag"))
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
                    if is_blocked_response_header(&key) {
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
                        if is_blocked_response_header(&key) {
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
// Request Context Getters
// ========================================

/// bolt_req_method(server) → string
bolt_func!(bolt_req_method, |p| {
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
bolt_func!(bolt_req_request_id, |p| {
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
bolt_func!(bolt_req_path, |p| {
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
bolt_func!(bolt_req_uri, |p| {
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
bolt_func!(bolt_req_param, |p| {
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
bolt_func!(bolt_req_query, |p| {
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
bolt_func!(bolt_req_query_all, |p| {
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
bolt_func!(bolt_req_header, |p| {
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
bolt_func!(bolt_req_body, |p| {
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
bolt_func!(bolt_req_body_base64, |p| {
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
bolt_func!(bolt_req_form_field, |p| {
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
bolt_func!(bolt_req_form_field_all, |p| {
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
bolt_func!(bolt_req_client_ip, |p| {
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

/// bolt_req_cookie(server, name) → cookie value
bolt_func!(bolt_req_cookie, |p| {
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

#[cfg(test)]
mod tests {
    use super::super::RouteDefinition;
    use super::super::test_support::{
        build_test_app, build_test_app_state, build_test_app_with_state,
    };
    use super::*;
    use actix_web::test as aw_test;

    #[test]
    fn test_blocked_response_headers_reserve_request_id() {
        // The generated request id is reserved in the filter both
        // response branches share, so a handler-supplied value in
        // any casing cannot replace it on the wire.
        assert!(is_blocked_response_header("X-Request-Id"));
        assert!(is_blocked_response_header("x-request-id"));
        assert!(is_blocked_response_header("X-REQUEST-ID"));
        assert!(is_blocked_response_header("Content-Length"));
        assert!(is_blocked_response_header("transfer-encoding"));
        assert!(!is_blocked_response_header("X-Custom"));
        assert!(!is_blocked_response_header("ETag"));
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
    fn test_cookie_value_percent_decodes() {
        assert_eq!(cookie_value("x=%41%42", "x").as_deref(), Some("AB"));
        assert_eq!(cookie_value("a=1; b=2", "b").as_deref(), Some("2"));
        assert_eq!(cookie_value("a=1", "missing"), None);
        // Malformed percent escapes fall back to the raw value.
        assert_eq!(cookie_value("x=%ZZ", "x").as_deref(), Some("%ZZ"));
    }

    #[test]
    fn test_session_cookie_secure_mode_ignores_plain_cookie() {
        let secret = "test-secret";
        let id = super::super::sessions::generate_session_id();
        let signed = super::super::sessions::sign_session_id(&id, secret).unwrap();
        let header = format!("BOLTSESSION={signed}");
        // Secure mode reads only the __Host- name, so a validly signed
        // plain cookie (plantable by a sibling subdomain) is ignored and
        // a fresh id is issued instead.
        assert_ne!(session_id_from_cookies(&header, secret, true), id);
        // Plain mode still accepts the plain cookie.
        assert_eq!(session_id_from_cookies(&header, secret, false), id);
    }

    #[test]
    fn test_session_cookie_secure_mode_accepts_host_cookie() {
        let secret = "test-secret";
        let id = super::super::sessions::generate_session_id();
        let signed = super::super::sessions::sign_session_id(&id, secret).unwrap();
        let header = format!("__Host-BOLTSESSION={signed}");
        assert_eq!(session_id_from_cookies(&header, secret, true), id);
        // Plain mode reads only the bare name.
        assert_ne!(session_id_from_cookies(&header, secret, false), id);
    }

    #[test]
    fn test_media_type_classification() {
        // Exact type, with and without parameters.
        assert!(media_type_is("multipart/form-data", "multipart/form-data"));
        assert!(media_type_is(
            "multipart/form-data; boundary=abc",
            "multipart/form-data"
        ));
        assert!(media_type_is(
            "multipart/form-data;charset=utf-8; boundary=abc",
            "multipart/form-data"
        ));
        // Case and surrounding whitespace do not change the media type.
        assert!(media_type_is(
            "Multipart/Form-Data; boundary=abc",
            "multipart/form-data"
        ));
        assert!(media_type_is(
            " multipart/form-data ; boundary=abc",
            "multipart/form-data"
        ));
        // A longer subtype that merely starts with the expected name is
        // a different media type, with or without parameters.
        assert!(!media_type_is(
            "multipart/form-data-ish",
            "multipart/form-data"
        ));
        assert!(!media_type_is(
            "multipart/form-data-ish; boundary=abc",
            "multipart/form-data"
        ));
        // The type name inside a parameter value is not the media type.
        assert!(!media_type_is(
            "text/plain; boundary=multipart/form-data",
            "multipart/form-data"
        ));
        assert!(!media_type_is("", "multipart/form-data"));
        // The urlencoded form type follows the same rule.
        assert!(media_type_is(
            "application/x-www-form-urlencoded; charset=UTF-8",
            "application/x-www-form-urlencoded"
        ));
        assert!(!media_type_is(
            "application/x-www-form-urlencoded-ish",
            "application/x-www-form-urlencoded"
        ));
    }

    #[test]
    fn test_normalize_content_type_removes_separator_whitespace() {
        assert_eq!(
            normalize_content_type("multipart/form-data ; boundary=abc"),
            "multipart/form-data; boundary=abc"
        );
        assert_eq!(
            normalize_content_type(" multipart/form-data;boundary = abc ; charset = utf-8 "),
            "multipart/form-data; boundary=abc; charset=utf-8"
        );
        // Already-normal and parameter-free values pass through.
        assert_eq!(
            normalize_content_type("multipart/form-data; boundary=abc"),
            "multipart/form-data; boundary=abc"
        );
        assert_eq!(normalize_content_type("text/plain"), "text/plain");
        // Inner spaces of a quoted value are data, not separators.
        assert_eq!(
            normalize_content_type("multipart/form-data; boundary=\"a b\""),
            "multipart/form-data; boundary=\"a b\""
        );
    }

    #[actix_web::test]
    async fn test_spaced_multipart_header_parses_after_normalization() {
        use futures_util::StreamExt as _;

        // The classifier accepts the spaced header, but the mime
        // parser behind Multipart::new rejects it: the raw header
        // yields a parse error, the normalized one yields the
        // field. Production passes the normalized header.
        let body =
            "--abc\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n--abc--\r\n";
        let make_stream = || {
            futures_util::stream::once(async move {
                Ok::<_, actix_web::error::PayloadError>(actix_web::web::Bytes::from_static(
                    body.as_bytes(),
                ))
            })
        };
        let headers_with = |value: &str| {
            let mut headers = actix_web::http::header::HeaderMap::new();
            headers.insert(
                actix_web::http::header::CONTENT_TYPE,
                actix_web::http::header::HeaderValue::from_str(value).expect("header value"),
            );
            headers
        };

        let spaced = "multipart/form-data ; boundary=abc";
        assert!(media_type_is(spaced, "multipart/form-data"));
        let mut raw = actix_multipart::Multipart::new(&headers_with(spaced), make_stream());
        assert!(
            matches!(raw.next().await, Some(Err(_))),
            "raw spaced header must fail the mime parser"
        );

        let normalized = normalize_content_type(spaced);
        let mut multipart =
            actix_multipart::Multipart::new(&headers_with(&normalized), make_stream());
        let field = multipart
            .next()
            .await
            .expect("one field")
            .expect("field parses");
        assert_eq!(field.name(), Some("field"));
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
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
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
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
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
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];

        let app = aw_test::init_service(build_test_app(routes)).await;

        let req = aw_test::TestRequest::get().uri("/api").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let request_id = resp.headers().get("x-request-id");
        assert!(request_id.is_some());
        let id_str = request_id.unwrap().to_str().unwrap();
        assert_ne!(id_str, "");
        // Default format is the process-tagged counter, not a UUID:
        // a 12-hex-char tag, a dash, then the counter in hex.
        assert!(uuid::Uuid::parse_str(id_str).is_err());
        let (tag, counter) = id_str
            .split_once('-')
            .expect("tagged request id carries a dash");
        assert_eq!(tag.len(), 12);
        assert!(tag.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(u64::from_str_radix(counter, 16).is_ok());
    }

    #[actix_web::test]
    async fn test_integration_x_request_id_uuid_header() {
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
            body_schema: None,
            params_schema: None,
            response_schemas: Vec::new(),
        }];

        let mut state = build_test_app_state();
        state.request_id_uuid = true;
        let app = aw_test::init_service(build_test_app_with_state(routes, state)).await;

        let req = aw_test::TestRequest::get().uri("/api").to_request();
        let resp = aw_test::call_service(&app, req).await;

        assert!(resp.status().is_success());
        let request_id = resp.headers().get("x-request-id");
        assert!(request_id.is_some());
        let id_str = request_id.unwrap().to_str().unwrap();
        // Opted-in format is a UUIDv4.
        let parsed = uuid::Uuid::parse_str(id_str).expect("uuid request id parses");
        assert_eq!(parsed.get_version_num(), 4);
    }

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
        assert_eq!(ctx.body, Vec::<u8>::new());
        assert!(ctx.files.is_empty());
        assert_eq!(ctx.session_id, "");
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
    fn test_resolve_client_ip_joins_repeated_xff_lines() {
        // Two forwarded-for lines: the second line carries the
        // newer chain. Walking only the first line would resolve
        // to the older client address.
        let mut headers = HeaderMap::new();
        headers.append(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("198.51.100.9, 10.0.0.9"),
        );
        headers.append(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("203.0.113.7, 10.0.0.8"),
        );
        let proxy_networks = parse_proxy_networks(&["10.0.0.0/8".to_string()]);
        assert_eq!(
            resolve_client_ip("10.0.0.1", &headers, &proxy_networks),
            "203.0.113.7",
            "second line rightmost non-trusted address must win"
        );
        // An untrusted peer still cannot inject forwarded headers.
        assert_eq!(
            resolve_client_ip("8.8.8.8", &headers, &proxy_networks),
            "8.8.8.8"
        );
    }

    #[test]
    fn test_parse_client_ip_keeps_ipv6_loopback() {
        // IPv6 loopback must stay IPv6 so ::1/128 allow-list entries
        // can match; the allow check bridges it to 127.0.0.1 entries.
        assert_eq!(
            parse_client_ip("::1"),
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        );
        assert_eq!(
            parse_client_ip("127.0.0.1"),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            parse_client_ip("203.0.113.7"),
            "203.0.113.7".parse::<std::net::IpAddr>().unwrap()
        );
        // Unknown or garbage input fails closed to unspecified.
        assert_eq!(
            parse_client_ip(""),
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        );
        assert_eq!(
            parse_client_ip("not-an-ip"),
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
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
}
