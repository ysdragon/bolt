// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Static file serving and IP access checks

// ring_func! expands to public extern "C" items whose generated span cannot carry
// per-invocation attributes; the source-side `///` comments above each invocation
// document the same FFI entry points for readers.
#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]

use super::{AppState, HttpServer, parse_client_ip, resolve_client_ip};
use crate::HTTP_SERVER_TYPE;
use actix_web::{HttpRequest, HttpResponse, web};
use ring_lang_rs::{
    ring_api_getcpointer, ring_check_cpointer, ring_check_paracount, ring_check_string, ring_error,
    ring_get_string, ring_ret_number,
};

/// Static file route
#[derive(Debug, Clone)]
pub struct StaticRoute {
    /// Url path.
    pub url_path: String,
    /// Dir path.
    pub dir_path: String,
}

/// IP-list guard for `SwaggerUi` asset routes under /docs/
/// (the /docs redirect and /openapi.json self-check via `check_openapi_ip`).
/// Applied in the outer middleware chain; a no-op for non-/docs/ paths, so
/// it is safe to wrap unconditionally even when docs are disabled.
pub(crate) async fn docs_ip_guard<B: actix_web::body::MessageBody + 'static>(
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

pub(crate) fn check_openapi_ip(req: &HttpRequest, state: &AppState) -> Option<HttpResponse> {
    let peer_addr = req
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let client_ip_str = resolve_client_ip(&peer_addr, req.headers(), &state.proxy_networks);

    if state.ip_whitelist.is_empty() && state.ip_blacklist.is_empty() {
        return None;
    }

    let parsed_ip = parse_client_ip(&client_ip_str);

    if !is_ip_allowed(parsed_ip, &state.ip_whitelist, &state.ip_blacklist) {
        return Some(HttpResponse::Forbidden().body("Forbidden"));
    }

    None
}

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

// ========================================
// Static Files, Middleware, CORS
// ========================================

/// bolt_static(server, url_path, dir_path) → serve static files from directory
bolt_func!(bolt_static, |p| {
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

#[cfg(test)]
mod tests {
    use super::super::test_support::{build_test_app_state, test_handle_request_direct};
    use super::*;
    use actix_web::App;
    use actix_web::test as aw_test;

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

    #[test]
    fn test_ip_allowed_empty_lists_allow_all() {
        // With no whitelist and no blacklist every address passes,
        // for both address families.
        for text in ["203.0.113.7", "192.168.1.50", "2001:db8::1", "::1"] {
            let ip: std::net::IpAddr = text.parse().unwrap();
            assert!(is_ip_allowed(ip, &[], &[]), "{text} must pass empty lists");
        }
    }

    #[test]
    fn test_ip_allowed_loopback_entries() {
        let v6_loopback: std::net::IpAddr = "::1".parse().unwrap();
        let v4_loopback: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let v6_entry: Vec<ipnetwork::IpNetwork> = vec!["::1/128".parse().unwrap()];
        let v4_entry: Vec<ipnetwork::IpNetwork> = vec!["127.0.0.1/32".parse().unwrap()];
        let other_entry: Vec<ipnetwork::IpNetwork> = vec!["192.168.1.0/24".parse().unwrap()];

        // IPv6 loopback matches its own entry directly and the IPv4
        // loopback entry through the loopback bridge.
        assert!(is_ip_allowed(v6_loopback, &v6_entry, &[]));
        assert!(is_ip_allowed(v6_loopback, &v4_entry, &[]));
        assert!(!is_ip_allowed(v6_loopback, &other_entry, &[]));
        // IPv4 loopback matches its own entry; an IPv6-only entry
        // does not cover it.
        assert!(is_ip_allowed(v4_loopback, &v4_entry, &[]));
        assert!(!is_ip_allowed(v4_loopback, &v6_entry, &[]));
        // The bridge applies to blacklists too.
        assert!(!is_ip_allowed(v6_loopback, &[], &v6_entry));
        assert!(!is_ip_allowed(v6_loopback, &[], &v4_entry));
        assert!(is_ip_allowed(v6_loopback, &[], &other_entry));
    }
}
