"""Regressions (templates: autoescape, include confinement).

Note: absolute renderFile paths remain allowed by design (existing contract,
used by tests/servers/utilities.ring). The security boundary is: no '..'
traversal, no NUL, includes confined to the template's directory, and
autoescape ON for every extension. Never pass user input as a template path.
"""

import os

OUTSIDE_MARKER = "OUTSIDE-SECRET"

_TEST_DIR = os.path.dirname(os.path.abspath(__file__))
_OUTSIDE_FILE = os.path.join(_TEST_DIR, "templates_sec_outside.txt")
_INC_TEMPLATE = os.path.join(_TEST_DIR, "templates_sec", "inc.jinja2")


def test_jinja2_extension_autoescapes(client):
    # .jinja2 was NOT in the autoescape extension list -> raw HTML.
    r = client.get("/j2", params={"name": "<script>alert(1)</script>"})
    assert r.status_code == 200
    assert "<script>" not in r.text
    assert "&lt;script&gt;" in r.text


def test_include_absolute_path_blocked(client):
    # The template includes a controlled file outside its directory by
    # absolute path; the confinement must not read it. The template file
    # is rewritten for this test and restored afterwards.
    with open(_INC_TEMPLATE) as f:
        original = f.read()
    try:
        with open(_INC_TEMPLATE, "w") as f:
            f.write('INC:{%% include "%s" %%}\n' % _OUTSIDE_FILE)
        r = client.get("/inc")
    finally:
        with open(_INC_TEMPLATE, "w") as f:
            f.write(original)
    assert r.status_code == 200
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
