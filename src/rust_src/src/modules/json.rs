// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! JSON encoding/decoding for Ring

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
//!
//! Booleans are represented in Ring lists by the sentinel strings
//! `JSON_TRUE`/`JSON_FALSE` (random per process). A literal
//! string equal to a sentinel is escaped by prefixing it with a backslash.
//! Decoding backslash-prefixes sentinel strings so re-encoding round-trips
//! them as literals; `bolt_json_is_true` only accepts the raw sentinel, so
//! escaped strings never pass as booleans.
//!
//! The sentinel values are SECRETS. Any string equal to a
//! sentinel placed in a Ring list encodes as a JSON boolean, so leaking a
//! sentinel (logging it, echoing `jsonTrue()`/`jsonFalse()` in a response)
//! lets whoever learns it forge booleans in encoded output. Treat them
//! like keys: never print, log, or return them to clients.

// ring_func! expands to code that calls the crate's free functions; glob keeps every helper in scope.
#[allow(
    clippy::wildcard_imports,
    reason = "ring_func! expansions and tests require all ring-lang-rs helpers in scope"
)]
use ring_lang_rs::*;
use serde_json::{Map, Value};

// Convert Ring list to serde_json Value
const MAX_JSON_DEPTH: usize = 128;

/// Sentinel representing JSON `true` in Ring lists. The
/// marker is RANDOM per process, so raw user input (query strings, JSON
/// bodies) can never collide with it and be coerced into a boolean. The
/// old fixed strings `__JSON_TRUE__`/`__JSON_FALSE__` are ordinary strings.
/// Crate-private; the value is a secret (see the
/// module doc) and must not be reachable through the public API.
pub(crate) static JSON_TRUE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("__BOLT_TRUE_{}__", uuid::Uuid::new_v4()));
/// Sentinel representing JSON `false` in Ring lists (random per process).
pub(crate) static JSON_FALSE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("__BOLT_FALSE_{}__", uuid::Uuid::new_v4()));

/// If `s` is exactly `k` backslashes followed by a boolean sentinel,
/// return `(k, sentinel)`; otherwise `None`.
///
/// The escape must be symmetric. Encoding strips one
/// backslash level (k>=1 means "literal string with k-1 backslashes"),
/// decoding adds one level, so JSON strings that themselves start with
/// backslash+sentinel round-trip unchanged.
fn sentinel_suffix(s: &str) -> Option<(usize, &'static str)> {
    let backslashes = s.bytes().take_while(|b| *b == b'\\').count();
    let rest = &s[backslashes..];
    if rest == JSON_TRUE.as_str() {
        Some((backslashes, JSON_TRUE.as_str()))
    } else if rest == JSON_FALSE.as_str() {
        Some((backslashes, JSON_FALSE.as_str()))
    } else {
        None
    }
}

/// bolt_json_encode(ring_list) → json_string
/// Converts a Ring list to JSON string
bolt_func!(bolt_json_encode, |p| {
    ring_check_paracount!(p, 1);

    if !ring_api_islist(p, 1) {
        ring_error!(p, "Expected a list");
        return;
    }

    let list = ring_api_getlist(p, 1);
    match ring_list_to_json(list) {
        Ok(value) => {
            let json_str = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string());
            ring_ret_string!(p, &json_str);
        }
        Err(e) => {
            ring_error!(p, &e);
        }
    }
});

/// bolt_json_decode(json_string) → ring_list
/// Parses JSON string to Ring list
bolt_func!(bolt_json_decode, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let json_str = ring_get_string!(p, 1);

    match serde_json::from_str::<Value>(json_str) {
        Ok(value) => {
            let list = ring_api_newlist(p);
            match json_to_ring_list(list, &value, 0) {
                Ok(()) => ring_ret_list!(p, list),
                Err(e) => ring_error!(p, &e),
            }
        }
        Err(_) => {
            ring_api_retlist(p, ring_api_newlist(p));
        }
    }
});

/// bolt_json_pretty(ring_list) → json_string (formatted)
bolt_func!(bolt_json_pretty, |p| {
    ring_check_paracount!(p, 1);

    if !ring_api_islist(p, 1) {
        ring_error!(p, "Expected a list");
        return;
    }

    let list = ring_api_getlist(p, 1);
    match ring_list_to_json(list) {
        Ok(value) => {
            let json_str =
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_string());
            ring_ret_string!(p, &json_str);
        }
        Err(e) => {
            ring_error!(p, &e);
        }
    }
});

/// bolt_json_true() → JSON true sentinel string
bolt_func!(bolt_json_true, |p| {
    ring_check_paracount!(p, 0);
    ring_ret_string!(p, JSON_TRUE.as_str());
});

/// bolt_json_false() → JSON false sentinel string
bolt_func!(bolt_json_false, |p| {
    ring_check_paracount!(p, 0);
    ring_ret_string!(p, JSON_FALSE.as_str());
});

/// bolt_json_is_true(value) → 1.0 if value is JSON true, else 0.0
///
/// Only the raw (random per-process) true sentinel counts; a
/// backslash-escaped literal sentinel, as produced by `bolt_json_decode`
/// for a JSON string, never passes.
bolt_func!(bolt_json_is_true, |p| {
    ring_check_paracount!(p, 1);
    if ring_api_isstring(p, 1) {
        let s = ring_get_string!(p, 1);
        ring_ret_number!(p, if s == JSON_TRUE.as_str() { 1.0 } else { 0.0 });
    } else {
        ring_ret_number!(p, 0.0);
    }
});

/// bolt_json_is_false(value) → 1.0 if value is JSON false, else 0.0
bolt_func!(bolt_json_is_false, |p| {
    ring_check_paracount!(p, 1);
    if ring_api_isstring(p, 1) {
        let s = ring_get_string!(p, 1);
        ring_ret_number!(p, if s == JSON_FALSE.as_str() { 1.0 } else { 0.0 });
    } else {
        ring_ret_number!(p, 0.0);
    }
});

/// bolt_json_tobool(value) → 1.0 for true, 0.0 for false, error otherwise
bolt_func!(bolt_json_tobool, |p| {
    ring_check_paracount!(p, 1);
    if ring_api_isstring(p, 1) {
        let s = ring_get_string!(p, 1);
        if s == JSON_TRUE.as_str() {
            ring_ret_number!(p, 1.0);
            return;
        }
        if s == JSON_FALSE.as_str() {
            ring_ret_number!(p, 0.0);
            return;
        }
    }
    ring_error!(p, "Not a JSON boolean value.");
});

/// Convert a Ring list into a `serde_json::Value`.
///
/// # Errors
///
/// Returns an error string when the list nesting exceeds [`MAX_JSON_DEPTH`]
/// or a nested item cannot be converted.
pub fn ring_list_to_json(list: RingList) -> Result<Value, String> {
    ring_list_to_json_inner(list, 0)
}

fn ring_list_to_json_inner(list: RingList, depth: usize) -> Result<Value, String> {
    if depth >= MAX_JSON_DEPTH {
        return Err("JSON nesting depth exceeds limit (128)".to_string());
    }

    let size = ring_list_getsize(list);

    if size == 0 {
        return Ok(Value::Array(vec![]));
    }

    // Object form is a list of nested [key, value] pairs only, the
    // shape Ring hash literals and the decoder both produce. A flat
    // list of scalars is always an array, even when a string item
    // starts with ':'.
    let mut is_object = true;
    let mut items: Vec<(String, Value)> = Vec::new();

    let mut i = 1;
    while i <= size {
        let idx = i;
        if ring_list_islist(list, idx) {
            let inner = ring_list_getlist(list, idx);
            let inner_size = ring_list_getsize(inner);

            // Check for [:key, value] format
            if inner_size == 2 && ring_list_isstring(inner, 1) {
                let key = ring_list_getstring_str(inner, 1);
                // Remove : prefix if present
                let clean_key = key.strip_prefix(':').unwrap_or(&key).to_string();

                let val = get_list_item_as_json(inner, 2, depth + 1)?;
                items.push((clean_key, val));
                i += 1;
            } else {
                is_object = false;
                break;
            }
        } else {
            is_object = false;
            break;
        }
    }

    if is_object && !items.is_empty() {
        let map: Map<String, Value> = items.into_iter().collect();
        Ok(Value::Object(map))
    } else {
        // Treat as array
        let mut arr = Vec::new();
        for i in 1..=size {
            arr.push(get_list_item_as_json(list, i, depth + 1)?);
        }
        Ok(Value::Array(arr))
    }
}

fn get_list_item_as_json(list: RingList, index: u32, depth: usize) -> Result<Value, String> {
    if ring_list_isstring(list, index) {
        let s = ring_list_getstring_str(list, index);
        // Backslash-prefix escaping (see module doc): k backslashes +
        // sentinel encodes as a literal string with k-1 backslashes;
        // k=0 is the boolean itself.
        if let Some((backslashes, sentinel)) = sentinel_suffix(&s) {
            if backslashes == 0 {
                return Ok(Value::Bool(sentinel == JSON_TRUE.as_str()));
            }
            return Ok(Value::String(format!(
                "{}{sentinel}",
                "\\".repeat(backslashes - 1)
            )));
        }
        Ok(Value::String(s))
    } else if ring_list_isnumber(list, index) {
        let n = ring_list_getdouble(list, index);
        #[expect(
            clippy::as_conversions,
            clippy::cast_precision_loss,
            reason = "i64::MIN is exact in f64; i64::MAX rounds up to 2^63 and no f64 lies between 2^63-1024 and 2^63, so the range check is exact"
        )]
        let (min, max) = (i64::MIN as f64, i64::MAX as f64);
        if n.fract() == 0.0 && n >= min && n < max {
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                reason = "range check above guarantees n fits in i64; truncating a whole number is lossless"
            )]
            let as_int = n as i64;
            Ok(Value::Number(serde_json::Number::from(as_int)))
        } else {
            Ok(serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number))
        }
    } else if ring_list_islist(list, index) {
        let inner = ring_list_getlist(list, index);
        ring_list_to_json_inner(inner, depth)
    } else {
        Ok(Value::Null)
    }
}

// Convert serde_json Value to Ring list
fn json_to_ring_list(list: RingList, value: &Value, depth: usize) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                // Use ring_list_addstring which properly handles Ring's internal format
                // Key should be just the name without colon for Ring's hash access
                let item = ring_list_newlist(list);
                // Add key as string (Ring will handle hash access)
                ring_list_addstring_str(item, key);
                add_json_value_to_list(item, val, depth + 1)?;
            }
        }
        Value::Array(arr) => {
            for val in arr {
                add_json_value_to_list(list, val, depth + 1)?;
            }
        }
        _ => {
            add_json_value_to_list(list, value, depth + 1)?;
        }
    }
    Ok(())
}

fn add_json_value_to_list(list: RingList, value: &Value, depth: usize) -> Result<(), String> {
    if depth >= MAX_JSON_DEPTH {
        return Err("JSON nesting depth exceeds limit (128)".to_string());
    }
    match value {
        Value::Null => {
            ring_list_addstring_str(list, "");
        }
        Value::Bool(b) => {
            ring_list_addstring_str(
                list,
                if *b {
                    JSON_TRUE.as_str()
                } else {
                    JSON_FALSE.as_str()
                },
            );
        }
        Value::Number(n) => {
            // A number with no f64 form is an
            // error, not a silent 0.0.
            let value = n
                .as_f64()
                .ok_or_else(|| format!("JSON number {n} has no f64 representation"))?;
            ring_list_adddouble(list, value);
        }
        Value::String(s) => {
            // Backslash-prefix sentinels so they survive a re-encode as
            // literals. Add one level for strings that
            // already start with backslash+sentinel, so they round-trip
            // unchanged instead of losing a backslash per cycle.
            if let Some((backslashes, sentinel)) = sentinel_suffix(s) {
                ring_list_addstring_str(
                    list,
                    &format!("{}{sentinel}", "\\".repeat(backslashes + 1)),
                );
            } else {
                ring_list_addstring_str(list, s);
            }
        }
        Value::Array(arr) => {
            let inner = ring_list_newlist(list);
            for item in arr {
                add_json_value_to_list(inner, item, depth + 1)?;
            }
        }
        Value::Object(map) => {
            let inner = ring_list_newlist(list);
            for (key, val) in map {
                let pair = ring_list_newlist(inner);
                ring_list_addstring_str(pair, key);
                add_json_value_to_list(pair, val, depth + 1)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(list: RingList) -> String {
        serde_json::to_string(&ring_list_to_json(list).unwrap()).unwrap()
    }

    fn decode(json: &str) -> RingList {
        let value: Value = serde_json::from_str(json).unwrap();
        let list = ring_list_new(0);
        json_to_ring_list(list, &value, 0).unwrap();
        list
    }

    #[test]
    fn test_flat_colon_strings_encode_as_array() {
        // A flat list of strings is an array even when an item starts
        // with ':'; only nested [key, value] pairs form an object.
        let list = ring_list_new(0);
        ring_list_addstring_str(list, ":red");
        ring_list_addstring_str(list, "blue");
        assert_eq!(encode(list), r#"[":red","blue"]"#);
    }

    #[test]
    fn test_nested_pairs_encode_as_object() {
        // The nested [key, value] pair form (Ring hash literals and
        // the decoder output) still encodes as an object.
        let list = ring_list_new(0);
        let pair = ring_list_newlist(list);
        ring_list_addstring_str(pair, "color");
        ring_list_addstring_str(pair, "red");
        assert_eq!(encode(list), r#"{"color":"red"}"#);
    }

    #[test]
    fn test_encode_boolean_true() {
        let list = ring_list_new(0);
        let pair = ring_list_newlist(list);
        ring_list_addstring_str(pair, "active");
        ring_list_addstring_str(pair, JSON_TRUE.as_str());
        assert_eq!(encode(list), r#"{"active":true}"#);
    }

    #[test]
    fn test_encode_boolean_false() {
        let list = ring_list_new(0);
        let pair = ring_list_newlist(list);
        ring_list_addstring_str(pair, "disabled");
        ring_list_addstring_str(pair, JSON_FALSE.as_str());
        assert_eq!(encode(list), r#"{"disabled":false}"#);
    }

    #[test]
    fn test_encode_boolean_in_array() {
        let list = ring_list_new(0);
        ring_list_addstring_str(list, JSON_TRUE.as_str());
        ring_list_addstring_str(list, JSON_FALSE.as_str());
        assert_eq!(encode(list), r"[true,false]");
    }

    #[test]
    fn test_decode_boolean_true() {
        let list = decode(r#"{"active":true}"#);
        let inner = ring_list_getlist(list, 1);
        assert!(ring_list_isstring(inner, 2));
        assert_eq!(ring_list_getstring_str(inner, 2), JSON_TRUE.as_str());
    }

    #[test]
    fn test_decode_boolean_false() {
        let list = decode(r#"{"disabled":false}"#);
        let inner = ring_list_getlist(list, 1);
        assert_eq!(ring_list_getstring_str(inner, 2), JSON_FALSE.as_str());
    }

    #[test]
    fn test_decode_boolean_in_array() {
        let list = decode(r"[true,false]");
        assert_eq!(ring_list_getstring_str(list, 1), JSON_TRUE.as_str());
        assert_eq!(ring_list_getstring_str(list, 2), JSON_FALSE.as_str());
    }

    #[test]
    fn test_round_trip_boolean() {
        let original = r#"{"active":true,"disabled":false,"count":1}"#;
        let list = decode(original);
        let restored = encode(list);
        // Compare as parsed JSON values (key order may differ due to serde_json's
        // BTreeMap, but booleans and numbers are preserved).
        let a: Value = serde_json::from_str(original).unwrap();
        let b: Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn test_round_trip_backslash_sentinel_strings() {
        // JSON strings equal to a sentinel, or to
        // backslash+sentinel, must round-trip as literal strings (the
        // old decode lost one backslash per cycle).
        for literal in [
            JSON_TRUE.as_str().to_string(),
            format!("\\{}", JSON_TRUE.as_str()),
            format!("\\\\{}", JSON_FALSE.as_str()),
        ] {
            let original = serde_json::to_string(&serde_json::json!([literal])).unwrap();
            let list = decode(&original);
            let restored = encode(list);
            let a: Value = serde_json::from_str(&original).unwrap();
            let b: Value = serde_json::from_str(&restored).unwrap();
            assert_eq!(a, b, "round-trip changed {literal:?}");
        }
    }

    #[test]
    fn test_encode_number_not_boolean() {
        let list = ring_list_new(0);
        let pair = ring_list_newlist(list);
        ring_list_addstring_str(pair, "count");
        ring_list_adddouble(pair, 1.0);
        assert_eq!(encode(list), r#"{"count":1}"#);
    }

    #[test]
    fn test_sentinel_string_escaped_as_literal() {
        let list = ring_list_new(0);
        ring_list_addstring_str(list, &format!("\\{}", JSON_TRUE.as_str()));
        assert_eq!(encode(list), format!(r#"["{}"]"#, JSON_TRUE.as_str()));
    }

    #[test]
    fn test_sentinel_literal_round_trip() {
        // serde_json maps are key-sorted, so single-key objects avoid order
        // assumptions. Markers are random per process.
        for marker in [JSON_TRUE.as_str(), JSON_FALSE.as_str()] {
            let raw = format!(r#"{{"text":"{marker}"}}"#);
            let escaped = format!("\\{marker}");
            let list = decode(&raw);
            let inner = ring_list_getlist(list, 1);
            assert_eq!(ring_list_getstring_str(inner, 2), escaped);
            let restored = encode(list);
            let a: Value = serde_json::from_str(&raw).unwrap();
            let b: Value = serde_json::from_str(&restored).unwrap();
            assert_eq!(a, b);
        }
    }

    #[test]
    fn test_old_fixed_sentinels_are_plain_strings() {
        // The OLD fixed markers must now decode as ordinary
        // strings (no backslash prefix, never boolean).
        for old in ["__JSON_TRUE__", "__JSON_FALSE__"] {
            let raw = format!(r#"{{"a":"{old}"}}"#);
            let list = decode(&raw);
            let inner = ring_list_getlist(list, 1);
            assert_eq!(ring_list_getstring_str(inner, 2), old);
        }
    }

    #[test]
    fn test_double_backslash_round_trip() {
        // Escaping is level-counted and symmetric.
        // `\\<marker>` (two backslashes) in a Ring list encodes as the
        // literal string `\<marker>` (one level stripped); three
        // backslashes encode as `\\<marker>`. Decoding adds one level
        // back, so both directions round-trip.
        let list = ring_list_new(0);
        ring_list_addstring_str(list, &format!("\\\\{}", JSON_TRUE.as_str()));
        assert_eq!(encode(list), format!(r#"["\\{}"]"#, JSON_TRUE.as_str()));

        let list = ring_list_new(0);
        ring_list_addstring_str(list, &format!("\\\\\\{}", JSON_TRUE.as_str()));
        assert_eq!(encode(list), format!(r#"["\\\\{}"]"#, JSON_TRUE.as_str()));
    }

    #[test]
    fn test_decoded_string_sentinel_never_is_true() {
        let raw = format!(r#"{{"a":"{}"}}"#, JSON_TRUE.as_str());
        let list = decode(&raw);
        let inner = ring_list_getlist(list, 1);
        let s = ring_list_getstring_str(inner, 2);
        assert_ne!(s, JSON_TRUE.as_str());
        assert_eq!(s, format!("\\{}", JSON_TRUE.as_str()));
    }
}
