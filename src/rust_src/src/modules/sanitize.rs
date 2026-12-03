// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! HTML/XSS sanitization via ammonia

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

// ring_func! expands to code that calls the crate's free functions; glob keeps every helper in scope.
#[allow(
    clippy::wildcard_imports,
    reason = "ring_func! expansions require all ring-lang-rs helpers in scope"
)]
use ring_lang_rs::*;

/// bolt_sanitize_html(input) → string (strips dangerous tags, keeps safe ones)
bolt_func!(bolt_sanitize_html, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let clean = ammonia::clean(input);
    ring_ret_string!(p, &clean);
});

/// bolt_sanitize_strict(input) → string (strips ALL HTML)
bolt_func!(bolt_sanitize_strict, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let clean = ammonia::Builder::new()
        .tags(std::collections::HashSet::new())
        .clean(input)
        .to_string();
    ring_ret_string!(p, &clean);
});

/// HTML body AND quoted-attribute safe (quotes must escape).
/// `encode_safe` escapes & < > " ' / — safe for body and quoted attributes.
pub(crate) fn bolt_escape_html_str(input: &str) -> String {
    html_escape::encode_safe(input).to_string()
}

/// Escape for embedding in a JavaScript string literal (single- or
/// double-quoted) inside a `<script>` element.
///
/// Both quote variants use
/// `encode_script_quoted_text`, which escapes BOTH quote characters.
/// The previous single/double-specific encoders each escaped only
/// their own quote, so using the wrong variant for the embedding
/// context (or refactoring the JS quotes later) allowed breakout.
///
/// Limitation: this is NOT safe for backtick template literals
/// (backticks and `${...}` are not escaped) or for JS code contexts
/// outside string literals.
fn escape_js_common(input: &str) -> String {
    // 1) double backslashes FIRST (html-escape's script encoders don't),
    // 2) let the encoder handle quotes / </script / <!--,
    // 3) escape line terminators LAST (their backslashes must not re-double).
    let doubled = input.replace('\\', "\\\\");
    let encoded = html_escape::encode_script_quoted_text(&doubled);
    encoded
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub(crate) fn bolt_escape_js_str(input: &str) -> String {
    escape_js_common(input)
}

pub(crate) fn bolt_escape_js_dq_str(input: &str) -> String {
    escape_js_common(input)
}

/// bolt_escape_html(input) → string (escapes for HTML body context)
bolt_func!(bolt_escape_html, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let escaped = bolt_escape_html_str(input);
    ring_ret_string!(p, &escaped);
});

/// bolt_escape_attr(input) → string (safe for HTML attribute values, including unquoted)
bolt_func!(bolt_escape_attr, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let escaped = html_escape::encode_unquoted_attribute(input).to_string();
    ring_ret_string!(p, &escaped);
});

/// bolt_escape_js(input) → string (safe for single- or double-quoted JavaScript string literals; NOT for backtick template literals)
bolt_func!(bolt_escape_js, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let escaped = bolt_escape_js_str(input);
    ring_ret_string!(p, &escaped);
});

/// bolt_escape_js_dq(input) → string (safe for single- or double-quoted JavaScript string literals; NOT for backtick template literals)
bolt_func!(bolt_escape_js_dq, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let escaped = bolt_escape_js_dq_str(input);
    ring_ret_string!(p, &escaped);
});

/// bolt_escape_url(input) → string (URL-encode for safe embedding in URL query values)
bolt_func!(bolt_escape_url, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);
    let input = ring_get_string!(p, 1);
    let encoded = urlencoding::encode(input);
    ring_ret_string!(p, &encoded);
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_html_escapes_quotes() {
        let out = bolt_escape_html_str(r#"" onmouseover="alert(1)"#);
        assert!(!out.contains('"'), "quote survived: {out}");
        assert!(
            out.contains("&quot;") || out.contains("&#34;"),
            "got: {out}"
        );
    }

    #[test]
    fn test_escape_html_matches_documented_example() {
        // Pins the exact output documented in docs/API.md (s.escapeHtml).
        let out = bolt_escape_html_str(r#"<div class="test">Hello & goodbye</div>"#);
        assert_eq!(
            out,
            "&lt;div class=&quot;test&quot;&gt;Hello &amp; goodbye&lt;&#x2F;div&gt;"
        );
    }

    #[test]
    fn test_escape_js_dq_trailing_backslash() {
        // A trailing '\' must not eat the closing quote of the JS literal.
        let out = bolt_escape_js_dq_str("\\");
        assert_eq!(out, "\\\\", "backslash must double: {out:?}");
    }

    #[test]
    fn test_escape_js_dq_backslash_quote() {
        let out = bolt_escape_js_dq_str("a\\\"b");
        // every quote must be preceded by an ODD number of backslashes
        let bytes = out.as_bytes();
        for (i, b) in bytes.iter().enumerate() {
            if *b == b'"' {
                let mut n = 0;
                let mut j = i;
                while j > 0 && bytes[j - 1] == b'\\' {
                    n += 1;
                    j -= 1;
                }
                assert!(n % 2 == 1, "unescaped quote in {out:?}");
            }
        }
    }

    #[test]
    fn test_escape_js_newlines_and_line_seps() {
        let escapers: [fn(&str) -> String; 2] = [bolt_escape_js_str, bolt_escape_js_dq_str];
        for f in escapers {
            let out = f("a\nb\rc\u{2028}d\u{2029}e");
            assert!(
                !out.contains('\n') && !out.contains('\r'),
                "raw newline: {out:?}"
            );
            assert!(
                !out.contains('\u{2028}') && !out.contains('\u{2029}'),
                "raw line sep: {out:?}"
            );
            assert!(out.contains("\\n") && out.contains("\\r"), "got: {out:?}");
        }
    }

    #[test]
    fn test_escape_js_script_breakout_still_neutralized() {
        let escapers: [fn(&str) -> String; 2] = [bolt_escape_js_str, bolt_escape_js_dq_str];
        for f in escapers {
            assert!(!f("</script><script>alert(1)</script>").contains("</script>"));
        }
    }

    #[test]
    fn test_escape_js_both_quotes_escaped_in_both_variants() {
        // The single-quote variant must also escape
        // double quotes and vice versa, so either output is safe in
        // either JS string context.
        let escapers: [fn(&str) -> String; 2] = [bolt_escape_js_str, bolt_escape_js_dq_str];
        for f in escapers {
            let out = f(r#"a'b"c"#);
            assert!(out.contains(r"\'"), "single quote unescaped: {out:?}");
            assert!(out.contains(r#"\""#), "double quote unescaped: {out:?}");
            assert!(!out.contains("a'b"), "raw single quote survived: {out:?}");
            assert!(!out.contains("b\"c"), "raw double quote survived: {out:?}");
        }
    }

    #[test]
    fn test_escape_js_mixed_case_script_breakout() {
        let escapers: [fn(&str) -> String; 2] = [bolt_escape_js_str, bolt_escape_js_dq_str];
        for f in escapers {
            let out = f("</ScRiPt><script>alert(1)</script>");
            assert!(
                !out.to_ascii_lowercase().contains("</script>"),
                "mixed-case breakout survived: {out:?}"
            );
        }
    }
}
