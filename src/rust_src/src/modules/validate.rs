// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Input validation

// `#[allow]` is required here: clippy::wildcard_imports is evaluated before
// rustc checks lint expectations, so `#[expect]` is always reported unfulfilled.
#![expect(
    clippy::allow_attributes,
    reason = "clippy evaluates wildcard_imports before lint-expectation checks"
)]
// ring_func! generates pub extern fn items whose doc comments are dropped by expansion.
#![expect(
    missing_docs,
    reason = "ring_func! discards doc comments on its generated pub items"
)]

use regex::Regex;
// ring_func! expands to code that calls the crate's free functions; glob keeps every helper in scope.
#[allow(
    clippy::wildcard_imports,
    reason = "ring_func! expansions require all ring-lang-rs helpers in scope"
)]
use ring_lang_rs::*;
use std::sync::LazyLock;

/// bolt_validate_email(str) → 0/1
bolt_func!(bolt_validate_email, |p| {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-zA-Z0-9._%+\-]+@[a-zA-Z0-9](?:[a-zA-Z0-9\-]*[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9\-]*[a-zA-Z0-9])?)*\.[a-zA-Z]{2,}$")
            .expect("valid regex")
    });
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let valid = RE.is_match(s) && !s.contains("..") && s.len() <= 254;
    ring_ret_number!(p, if valid { 1.0 } else { 0.0 });
});

/// bolt_validate_url(str) → 0/1
bolt_func!(bolt_validate_url, |p| {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^https?://[^\s/$.?#].[^\s]*$").expect("valid regex"));
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let valid = RE.is_match(s) && {
        // Reject userinfo in URL (user@host or user:pass@host)
        let after_scheme = s.split("://").nth(1).unwrap_or("");
        let authority = after_scheme.split('/').next().unwrap_or("");
        !authority.contains('@')
    };
    ring_ret_number!(p, if valid { 1.0 } else { 0.0 });
});

/// bolt_validate_ip(str) → 0/1
bolt_func!(bolt_validate_ip, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = s.parse::<std::net::IpAddr>().is_ok();
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_validate_ipv4(str) → 0/1
bolt_func!(bolt_validate_ipv4, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = s.parse::<std::net::Ipv4Addr>().is_ok();
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_validate_ipv6(str) → 0/1
bolt_func!(bolt_validate_ipv6, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = s.parse::<std::net::Ipv6Addr>().is_ok();
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_validate_uuid(str) → 0/1
bolt_func!(bolt_validate_uuid, |p| {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .expect("valid regex")
    });
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    ring_ret_number!(p, if RE.is_match(s) { 1.0 } else { 0.0 });
});

/// bolt_validate_json_string(str) → 0/1
bolt_func!(bolt_validate_json_string, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = serde_json::from_str::<serde_json::Value>(s).is_ok();
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_validate_length(str, min, max) → 0/1
bolt_func!(bolt_validate_length, |p| {
    ring_check_paracount!(p, 3);
    ring_check_string!(p, 1);
    ring_check_number!(p, 2);
    ring_check_number!(p, 3);
    let s = ring_get_string!(p, 1);
    let min_f = ring_get_number!(p, 2);
    let max_f = ring_get_number!(p, 3);
    // Negative/non-finite bounds used to saturate through `as usize`.
    // Fractional bounds (2.9) used to truncate to 2;
    // reject them like every other numeric config in the framework.
    if !min_f.is_finite()
        || !max_f.is_finite()
        || min_f < 0.0
        || max_f < 0.0
        || min_f.fract() != 0.0
        || max_f.fract() != 0.0
    {
        ring_error!(p, "validate: length bounds must be non-negative integers");
        return;
    }
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounds are checked finite and non-negative above; saturating truncation to usize preserves validation semantics"
    )]
    let min = min_f as usize;
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounds are checked finite and non-negative above; saturating truncation to usize preserves validation semantics"
    )]
    let max = max_f as usize;
    let len = s.chars().count();
    ring_ret_number!(p, if len >= min && len <= max { 1.0 } else { 0.0 });
});

/// bolt_validate_range(num, min, max) → 0/1
bolt_func!(bolt_validate_range, |p| {
    ring_check_paracount!(p, 3);
    ring_check_number!(p, 1);
    ring_check_number!(p, 2);
    ring_check_number!(p, 3);
    let num = ring_get_number!(p, 1);
    let min = ring_get_number!(p, 2);
    let max = ring_get_number!(p, 3);
    // Mirror bolt_validate_length and raise on non-finite
    // input instead of silently returning 0 (NaN) or treating infinite
    // bounds as valid.
    if !num.is_finite() || !min.is_finite() || !max.is_finite() {
        ring_error!(p, "validate: range values must be finite numbers");
        return;
    }
    ring_ret_number!(p, if num >= min && num <= max { 1.0 } else { 0.0 });
});

/// bolt_validate_alpha(str) → 0/1
bolt_func!(bolt_validate_alpha, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic());
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_validate_alphanumeric(str) → 0/1
bolt_func!(bolt_validate_alphanumeric, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric());
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_validate_numeric(str) → 0/1
bolt_func!(bolt_validate_numeric, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    let ok = !s.is_empty() && s.parse::<f64>().is_ok_and(f64::is_finite);
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});
