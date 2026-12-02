// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Request validation FFI functions

#![expect(
    missing_docs,
    reason = "ring_func! generated FFI wrappers are documented at the macro call site"
)]

use super::HttpServer;
use crate::HTTP_SERVER_TYPE;
use ring_lang_rs::{
    ring_api_getcpointer, ring_check_cpointer, ring_check_paracount, ring_check_string, ring_func,
    ring_get_string, ring_ret_number, ring_ret_string,
};
use std::collections::HashMap;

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

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;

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
}
