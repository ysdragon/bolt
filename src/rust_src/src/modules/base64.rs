// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Base64 encode/decode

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

use base64::Engine;
// ring_func! expands to code that calls the crate's free functions; glob keeps every helper in scope.
#[allow(
    clippy::wildcard_imports,
    reason = "ring_func! expansions require all ring-lang-rs helpers in scope"
)]
use ring_lang_rs::*;

/// Hard cap on base64 inputs, shared by encode and decode.
const MAX_BASE64_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// bolt_base64_encode(str) → string
bolt_func!(bolt_base64_encode, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    if s.len() > MAX_BASE64_INPUT_BYTES {
        ring_error!(p, "base64 encode: input exceeds 16 MiB limit");
        return;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    ring_ret_string!(p, &encoded);
});

/// bolt_base64_decode(str) → string
bolt_func!(bolt_base64_decode, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    if s.len() > MAX_BASE64_INPUT_BYTES {
        ring_error!(p, "base64 decode: input exceeds 16 MiB limit");
        return;
    }
    match base64::engine::general_purpose::STANDARD.decode(s) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => ring_ret_string!(p, &s),
            Err(_) => {
                ring_error!(p, "base64 decode: result is not valid UTF-8");
            }
        },
        // Invalid input used to return "" silently,
        // indistinguishable from decoding an empty string.
        Err(_) => {
            ring_error!(p, "base64 decode: invalid input");
        }
    }
});

/// bolt_base64_url_encode(str) → string (URL-safe)
bolt_func!(bolt_base64_url_encode, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    if s.len() > MAX_BASE64_INPUT_BYTES {
        ring_error!(p, "base64 encode: input exceeds 16 MiB limit");
        return;
    }
    let encoded = base64::engine::general_purpose::URL_SAFE.encode(s.as_bytes());
    ring_ret_string!(p, &encoded);
});

/// bolt_base64_url_decode(str) → string
bolt_func!(bolt_base64_url_decode, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let s = ring_get_string!(p, 1);
    if s.len() > MAX_BASE64_INPUT_BYTES {
        ring_error!(p, "base64 decode: input exceeds 16 MiB limit");
        return;
    }
    match base64::engine::general_purpose::URL_SAFE.decode(s) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => ring_ret_string!(p, &s),
            Err(_) => {
                ring_error!(p, "base64 decode: result is not valid UTF-8");
            }
        },
        // Invalid input used to return "" silently,
        // indistinguishable from decoding an empty string.
        Err(_) => {
            ring_error!(p, "base64 decode: invalid input");
        }
    }
});
