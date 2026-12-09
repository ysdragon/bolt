// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Server configuration types and setter FFI

#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Ring f64 ABI boundary: domain values are range-checked at setters; other casts are widening or documented saturating conversions"
)]

use ipnetwork::IpNetwork;
use ring_lang_rs::{
    ring_api_getcpointer, ring_api_isnumber, ring_api_paracount, ring_check_cpointer,
    ring_check_number, ring_check_paracount, ring_check_paracount_range, ring_check_string,
    ring_error, ring_get_number, ring_get_string, ring_ret_number,
};

use super::HttpServer;
use crate::HTTP_SERVER_TYPE;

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

/// Validate a Ring `f64` count/size before casting to a non-negative integer.
///
/// `f64 as u64` saturates: NaN and negatives become 0, +inf becomes
/// `u64::MAX`. Without this guard a config call such as `bodyLimit(Infinity)`
/// silently disables a limit. The upper bound keeps every downstream cast
/// (`usize`, `u64`, `Duration`) lossless.
pub(crate) fn valid_config_count(value: f64) -> bool {
    value.is_finite() && (0.0..=f64::from(u32::MAX)).contains(&value) && value.fract() == 0.0
}

/// Integral, in-range port check (no silent u16 wrap).
pub(crate) fn valid_port(p: f64) -> bool {
    p.is_finite() && p >= 1.0 && p <= 65535.0 && p.fract() == 0.0
}

/// Timeout check in milliseconds. A value below 1 would truncate
/// to 0 in the u64 cast and time out every request, so values of
/// at least 1 and at most one year are accepted; a fractional
/// value at or above 1 truncates to whole milliseconds in the
/// cast, which is the behavior callers had before fractional
/// values were rejected outright. The cap is wider than
/// `u32::MAX`, so `valid_config_count` cannot be reused here.
pub(crate) fn valid_timeout_ms(value: f64) -> bool {
    value.is_finite() && value >= 1.0 && value <= 31_557_600_000.0
}

/// bolt_set_host(server, host) → set IP address to listen on
bolt_func!(bolt_set_host, |p| {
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

/// bolt_cors(server, enabled) → enable/disable CORS
bolt_func!(bolt_cors, |p| {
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
bolt_func!(bolt_cors_origin, |p| {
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
// Compression & Headers
// ========================================

/// bolt_compression(server, enabled) → enable/disable gzip compression
bolt_func!(bolt_compression, |p| {
    // The flag is copied into the app at listen time, so changing
    // it while the server runs would silently have no effect.
    // Refuse post-start reconfiguration like the other setters.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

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

/// bolt_tls(server, cert_path, key_path) → enable HTTPS
bolt_func!(bolt_tls, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
        ring_error!(
            p,
            "configuration cannot change after the server has started"
        );
        return;
    }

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
// Server Configuration
// ========================================

/// bolt_set_timeout(server, ms) → set the handler deadline. Actix's
/// request-read timeout follows this value, capped at 60s in run.rs.
bolt_func!(bolt_set_timeout, |p| {
    // The timeout is copied into AppState at listen time, so changing
    // it while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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

    let ms_f = ring_get_number!(p, 2);
    // A zero, negative, non-finite or sub-millisecond value would
    // become a 0 ms handler deadline after the u64 cast, instantly
    // timing out every VM-served request (actix's read timeout
    // derives from this value too, capped at 60s in run.rs).
    // Reject it explicitly instead. A fractional value at or
    // above 1 ms truncates to whole milliseconds in the cast.
    // The one year cap also keeps huge values from saturating the u64
    // cast and overflowing Instant and Duration arithmetic downstream.
    if !valid_timeout_ms(ms_f) {
        if ms_f.is_finite() && ms_f > 31_557_600_000.0 {
            ring_error!(p, "timeout: milliseconds must not exceed one year");
        } else {
            ring_error!(p, "timeout: milliseconds must be a positive number");
        }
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
bolt_func!(bolt_set_body_limit, |p| {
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
bolt_func!(bolt_set_multipart_field_count_limit, |p| {
    // Multipart limits are copied into AppState at listen time; changing
    // them while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_set_multipart_field_size_limit, |p| {
    // Multipart limits are copied into AppState at listen time; changing
    // them while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_set_session_capacity, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_force_secure_cookies, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
        server.config.force_secure_cookies = enabled;
    }

    ring_ret_number!(p, 1.0);
});

/// bolt_request_id_uuid(server, enabled) → use UUIDv4 X-Request-Id values
/// (globally unique across processes/restarts) instead of the default
/// cheap hex counter. Pre-listen configuration only.
bolt_func!(bolt_request_id_uuid, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_set_session_ttl, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_set_cache_capacity, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_set_cache_ttl, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_ip_whitelist, |p| {
    // The IP lists are copied into AppState at listen time, so changing
    // them while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_ip_blacklist, |p| {
    // The IP lists are copied into AppState at listen time, so changing
    // them while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_proxy_whitelist, |p| {
    // Refuse post-start reconfiguration.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_ws_max_connections, |p| {
    // The limit is copied into AppState at listen time, so changing
    // it while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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
bolt_func!(bolt_ws_max_per_ip, |p| {
    // The limit is copied into AppState at listen time, so changing
    // it while the server runs would silently have no effect.
    if super::SERVER_STARTED.load(std::sync::atomic::Ordering::SeqCst) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn test_valid_config_count_requires_integers() {
        assert!(valid_config_count(0.0));
        assert!(valid_config_count(1024.0));
        assert!(!valid_config_count(1.5));
        assert!(!valid_config_count(-1.0));
        assert!(!valid_config_count(f64::NAN));
        assert!(!valid_config_count(f64::INFINITY));
    }

    #[test]
    fn test_valid_timeout_ms_truncates_fractional_milliseconds() {
        assert!(valid_timeout_ms(1.0));
        assert!(valid_timeout_ms(30000.0));
        assert!(valid_timeout_ms(31_557_600_000.0));
        // A fractional value at or above 1 ms truncates to whole
        // milliseconds in the u64 cast at the setter.
        assert!(valid_timeout_ms(1500.5));
        assert_eq!(1500.5_f64 as u64, 1500);
        assert!(valid_timeout_ms(1.5));
        // Below 1 ms the cast would produce a 0 ms deadline.
        assert!(!valid_timeout_ms(0.5));
        assert!(!valid_timeout_ms(0.0));
        assert!(!valid_timeout_ms(-1.0));
        assert!(!valid_timeout_ms(31_557_600_001.0));
        assert!(!valid_timeout_ms(f64::NAN));
        assert!(!valid_timeout_ms(f64::INFINITY));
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
}
