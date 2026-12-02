// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Stateless utility FFI functions

#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]
#![expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "Ring f64 ABI boundary: domain values are range-checked at setters; other casts are widening or documented saturating conversions"
)]

use ring_lang_rs::{
    ring_check_paracount, ring_check_string, ring_func, ring_get_string, ring_ret_number,
    ring_ret_string,
};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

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
