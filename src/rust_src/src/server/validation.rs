// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Request validation FFI functions

#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]

use super::{HttpServer, MAX_VALIDATION_DETAILS};
use crate::HTTP_SERVER_TYPE;
use ring_lang_rs::{
    ring_api_getcpointer, ring_check_cpointer, ring_check_paracount, ring_check_string,
    ring_get_string, ring_ret_number, ring_ret_string,
};
use std::collections::HashMap;

/// Most pattern text, in bytes, kept in the runtime regex cache.
///
/// Patterns can come from request data in `validateRegex`/`validateParam`,
/// so an unbounded cache would be a memory-growth vector: the pattern
/// strings themselves are stored as keys, and each compiled form adds
/// more. The regex crate exposes no compiled-size accessor, so the
/// budget counts pattern bytes as a proxy; compiled size tracks
/// pattern length for ordinary patterns, and each single pattern is
/// separately capped by the builder size limits below. One MiB of
/// pattern text is the same order as one maximum-size compiled
/// pattern, while still holding thousands of ordinary patterns.
const MAX_RUNTIME_REGEX_CACHE_BYTES: usize = 1_048_576;

/// Runtime regex cache: compiled patterns by source text, plus the
/// total pattern bytes held. A `None` value records a pattern that
/// failed to compile, so invalid or oversized patterns are not
/// recompiled on every call.
struct RegexCache {
    entries: HashMap<String, Option<regex::Regex>>,
    pattern_bytes: usize,
}

static VALIDATE_REGEX_CACHE: std::sync::OnceLock<std::sync::Mutex<RegexCache>> =
    std::sync::OnceLock::new();

/// Compile and cache a user-supplied regex with size limits.
///
/// Returns `None` for an invalid or too-large pattern (callers fail
/// closed). Failures are cached too: a pattern that cannot compile
/// keeps returning `None` without another compile attempt, until the
/// cache clears at its byte budget.
fn compile_cached_regex(pattern: &str) -> Option<regex::Regex> {
    let cache = VALIDATE_REGEX_CACHE.get_or_init(|| {
        std::sync::Mutex::new(RegexCache {
            entries: HashMap::new(),
            pattern_bytes: 0,
        })
    });
    {
        // On poison, fail closed instead of silently
        // continuing with a possibly inconsistent cache.
        let guard = cache.lock().ok()?;
        if let Some(cached) = guard.entries.get(pattern) {
            return cached.clone();
        }
    }
    let compiled = regex::RegexBuilder::new(pattern)
        .size_limit(1_000_000)
        .dfa_size_limit(1_000_000)
        .build()
        .ok();
    let mut guard = cache.lock().ok()?;
    // Another thread may have cached this pattern while this one
    // compiled; keep the existing entry and its byte accounting.
    if let Some(cached) = guard.entries.get(pattern) {
        return cached.clone();
    }
    // A single pattern larger than the whole budget is never
    // cached; it recompiles per call, which beats evicting the
    // entire cache for one pattern.
    if pattern.len() <= MAX_RUNTIME_REGEX_CACHE_BYTES {
        // Clear at the budget instead of pinning the earliest
        // patterns for the life of the process.
        if guard.pattern_bytes + pattern.len() > MAX_RUNTIME_REGEX_CACHE_BYTES {
            guard.entries.clear();
            guard.pattern_bytes = 0;
        }
        guard.pattern_bytes += pattern.len();
        guard.entries.insert(pattern.to_string(), compiled.clone());
    }
    compiled
}

// ========================================
// JSON Schema Validation
// ========================================

/// Parse schema text and compile it into a validator.
///
/// The error message names which step failed so callers can surface it
/// directly to the Ring program that supplied the schema.
pub(crate) fn compile_json_schema(schema_text: &str) -> Result<jsonschema::Validator, String> {
    let schema_value: serde_json::Value =
        serde_json::from_str(schema_text).map_err(|e| format!("schema is not valid JSON: {e}"))?;
    jsonschema::validator_for(&schema_value)
        .map_err(|e| format!("schema is not a valid JSON Schema: {e}"))
}

/// Check that schema text is valid JSON and a valid JSON Schema.
///
/// Used at registration time so a bad schema fails where it is declared
/// instead of at server startup or first request.
///
/// # Errors
///
/// Returns a message naming the parse or schema problem.
pub(crate) fn check_json_schema(schema_text: &str) -> Result<(), String> {
    compile_json_schema(schema_text).map(|_| ())
}

/// bolt_validate_json(json_str, schema_str) → 1 if valid, 0 if not
bolt_func!(bolt_validate_json, |p| {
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

/// Collect validation error messages for one instance.
///
/// Capped at [`MAX_VALIDATION_DETAILS`], the same bound the route
/// schema path applies, so a schema with many failing rules cannot
/// produce an unbounded error list here either.
fn validation_error_messages(
    validator: &jsonschema::Validator,
    instance: &serde_json::Value,
) -> Vec<String> {
    validator
        .iter_errors(instance)
        .take(MAX_VALIDATION_DETAILS)
        .map(|e| e.to_string())
        .collect()
}

/// bolt_validate_json_errors(json_str, schema_str) → JSON array of errors
bolt_func!(bolt_validate_json_errors, |p| {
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
                let errors = validation_error_messages(&validator, &json);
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
bolt_func!(bolt_validate_param, |p| {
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
bolt_func!(bolt_validate_regex, |p| {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache under test is process-global, so cache tests run
    /// one at a time; each also uses pattern strings unique to
    /// itself so entries left by an earlier test cannot satisfy a
    /// later test's assertions by accident.
    static CACHE_TEST_LOCK: std::sync::LazyLock<parking_lot::Mutex<()>> =
        std::sync::LazyLock::new(|| parking_lot::Mutex::new(()));

    #[test]
    fn test_regex_cache_concurrent_reads() {
        let _guard = CACHE_TEST_LOCK.lock();
        let patterns: Vec<String> = (0..5).map(|i| format!(r"^f4reads{i}\d+$")).collect();

        std::thread::scope(|scope| {
            for _ in 0..10 {
                scope.spawn(|| {
                    for (i, pattern) in patterns.iter().enumerate() {
                        let re = compile_cached_regex(pattern).expect("valid pattern compiles");
                        assert!(
                            re.is_match(&format!("f4reads{i}123")),
                            "Pattern '{pattern}' failed to match"
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn test_regex_cache_concurrent_compilation() {
        let _guard = CACHE_TEST_LOCK.lock();

        std::thread::scope(|scope| {
            for i in 0..20 {
                scope.spawn(move || {
                    let pattern = format!(r"^f4comp{i}$");
                    let re = compile_cached_regex(&pattern).expect("valid pattern compiles");
                    assert!(re.is_match(&format!("f4comp{i}")));
                });
            }
        });
    }

    #[test]
    fn test_regex_cache_caches_failures() {
        let _guard = CACHE_TEST_LOCK.lock();

        // An invalid pattern fails closed and the failure is
        // cached, so repeat calls return None without recompiling.
        let invalid = "^[f4invalid($";
        assert!(compile_cached_regex(invalid).is_none());
        assert!(compile_cached_regex(invalid).is_none());

        // A pattern whose compiled form exceeds the builder size
        // limit is cached as a failure the same way.
        let oversized = "x".repeat(500_000);
        assert!(compile_cached_regex(&oversized).is_none());
        assert!(compile_cached_regex(&oversized).is_none());

        let cache = VALIDATE_REGEX_CACHE.get().expect("cache initialized");
        let guard = cache.lock().expect("cache lock");
        assert!(
            matches!(guard.entries.get(invalid), Some(None)),
            "invalid pattern must be cached as a failure"
        );
        assert!(
            matches!(guard.entries.get(&oversized), Some(None)),
            "oversized pattern must be cached as a failure"
        );
    }

    #[test]
    fn test_validation_error_messages_are_capped() {
        // One failing rule per array item would produce a hundred
        // errors; the collected list stops at the same cap the
        // route schema path uses.
        let validator = compile_json_schema(r#"{"type":"array","items":{"type":"string"}}"#)
            .expect("schema compiles");
        let instance = serde_json::json!((0..100).collect::<Vec<i32>>());
        let errors = validation_error_messages(&validator, &instance);
        assert_eq!(errors.len(), MAX_VALIDATION_DETAILS);

        let valid = serde_json::json!(["a", "b"]);
        assert_eq!(
            validation_error_messages(&validator, &valid),
            Vec::<String>::new()
        );
    }

    #[test]
    fn test_regex_cache_clears_at_byte_budget() {
        let _guard = CACHE_TEST_LOCK.lock();

        // Distinct long patterns: each is about 4 KiB of pattern
        // text, so a few hundred of them exceed the byte budget
        // and force the clear-at-budget eviction.
        let long_pattern = |i: usize| format!("^{}{}$", "x".repeat(4096), i);
        let first = long_pattern(0);
        assert!(compile_cached_regex(&first).is_some());
        for i in 1..400 {
            assert!(compile_cached_regex(&long_pattern(i)).is_some());
        }

        let cache = VALIDATE_REGEX_CACHE.get().expect("cache initialized");
        let guard = cache.lock().expect("cache lock");
        assert!(
            guard.pattern_bytes <= MAX_RUNTIME_REGEX_CACHE_BYTES,
            "pattern bytes {} exceed the budget",
            guard.pattern_bytes
        );
        assert!(
            !guard.entries.contains_key(&first),
            "earliest pattern must be evicted when the cache clears at the budget"
        );
    }
}
