"""HTTP-level regressions (HTML/JS escaper breakouts)."""


def test_attribute_context_no_breakout(client):
    # escapeHtml used encode_text (no quote escaping) -> attribute breakout.
    r = client.get("/attr", params={"v": '" onmouseover="alert(1)'})
    assert r.status_code == 200
    assert '" onmouseover' not in r.text, f"attribute breakout: {r.text}"
    assert "&quot;" in r.text or "&#34;" in r.text or "&#x22;" in r.text


def test_js_trailing_backslash_no_breakout(client):
    # A trailing backslash must be doubled so it cannot eat the
    # closing quote of the emitted JS literal.
    r = client.get("/js", params={"v": "\\"})
    assert r.status_code == 200
    assert 'var a = "\\\\";' in r.text, f"trailing backslash breakout: {r.text}"


def test_js_backslash_quote_payload(client):
    # \' payload must not terminate the double-quoted literal early.
    # Correct output: backslash doubled, then quote escaped -> \\\" sequence.
    r = client.get("/js", params={"v": '\\";alert(1);//'})
    assert r.status_code == 200
    assert '\\\\\\";alert(1);//' in r.text, f"unexpected escaping: {r.text}"
    assert 'var b = "ok";' in r.text


def test_js_newline_escaped(client):
    # Raw newlines inside a JS literal are a SyntaxError (DoS) or worse.
    # html-escape 0.3 emits hex escapes (\x0A / \x0D) instead of \n / \r;
    # both are valid JS string escapes that cannot terminate the
    # literal, so accept either form but never a raw line break.
    r = client.get("/js", params={"v": "a\nb\rc"})
    assert r.status_code == 200
    assert ("\\n" in r.text or "\\x0A" in r.text) and (
        "\\r" in r.text or "\\x0D" in r.text
    ), f"newline not escaped: {r.text}"
    script = r.text.split("<script>")[1].split("</script>")[0]
    assert "\n" not in script and "\r" not in script


def test_js_line_separators_escaped(client):
    # U+2028/U+2029 are JS line terminators.
    r = client.get("/js", params={"v": "a\u2028b\u2029c"})
    assert r.status_code == 200
    assert "\u2028" not in r.text and "\u2029" not in r.text
    assert "\\u2028" in r.text and "\\u2029" in r.text


def test_js_script_breakout_neutralized(client):
    r = client.get("/js", params={"v": "</script><script>alert(1)</script>"})
    assert r.status_code == 200
    # only the legitimate closing tag may remain
    assert r.text.count("</script>") == 1, f"script breakout: {r.text}"


def test_js_single_quoted_context(client):
    r = client.get("/js-sq", params={"v": "';alert(1);//"})
    assert r.status_code == 200
    # quote must be backslash-escaped; payload stays inside the literal
    assert "var a = '\\';alert(1);//';" in r.text, f"bad escaping: {r.text}"
    assert "var b = 'ok';" in r.text
