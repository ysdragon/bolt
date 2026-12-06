"""Regressions (templates: autoescape, include confinement).

Note: absolute renderFile paths remain allowed by design (existing contract,
used by tests/servers/utilities.ring). The security boundary is: no '..'
traversal, no NUL, includes confined to the template's directory, and
autoescape ON for every extension. Never pass user input as a template path.
"""

OUTSIDE_MARKER = "OUTSIDE-SECRET"


def test_jinja2_extension_autoescapes(client):
    # .jinja2 was NOT in the autoescape extension list -> raw HTML.
    r = client.get("/j2", params={"name": "<script>alert(1)</script>"})
    assert r.status_code == 200
    assert "<script>" not in r.text
    assert "&lt;script&gt;" in r.text


def test_include_absolute_path_blocked(client):
    # The template includes a controlled file outside its directory; the
    # confinement must not read it.
    r = client.get("/inc")
    assert OUTSIDE_MARKER not in r.text, f"outside file leaked: {r.text[:200]}"


def test_include_traversal_blocked(client):
    r = client.get("/inc-trav")
    assert OUTSIDE_MARKER not in r.text


def test_legitimate_relative_include_still_works(client):
    # The confinement must not break normal includes; child autoescapes too.
    r = client.get("/parent")
    assert r.status_code == 200
    assert "CHILD-OK" in r.text
    assert "&lt;b&gt;" in r.text
    assert "<b>" not in r.text


def test_traversal_render_blocked(client):
    # Existing '..' guard — regression pin.
    r = client.get("/trav", params={"p": "../../../../etc/passwd"})
    assert "root:" not in r.text
    assert r.status_code == 400
