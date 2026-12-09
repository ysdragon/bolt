"""Error-recovery metadata: when a handler stages ordinary headers and
cookies and then raises, and the error handler writes only recovery
metadata, the 500 fallback must carry the recovery metadata and drop
the pre-error metadata."""


def test_recovery_keeps_only_recovery_metadata(client):
    r = client.get("/boom-meta")
    assert r.status_code == 500
    assert r.headers.get("x-recovery") == "yes"
    assert r.headers.get("x-before") is None
    cookies = r.headers.get_list("set-cookie")
    assert any(c.startswith("notice=seen") for c in cookies), cookies
    assert not any(c.startswith("theme=") for c in cookies), cookies
    assert b"Internal Server Error" in r.content


def test_recovery_body_drops_pre_error_metadata(client):
    r = client.get("/boom-body")
    assert r.status_code == 200
    assert r.headers.get("x-recovery") == "yes"
    assert r.headers.get("x-before") is None
    assert r.headers.get("content-type", "").startswith("application/json")
    assert r.json() == {"recovered": True}
    cookies = r.headers.get_list("set-cookie")
    assert any(c.startswith("notice=seen") for c in cookies), cookies
    assert not any(c.startswith("theme=") for c in cookies), cookies


def test_recovery_text_respond_keeps_default_content_type(client):
    r = client.get("/boom-text")
    assert r.status_code == 200
    assert r.headers.get("x-recovery") == "yes"
    assert r.headers.get("content-type", "").startswith("text/plain")
    assert "text/html" not in r.headers.get("content-type", "")
    assert r.text == "recovered text"


def test_recovery_text_respond_keeps_recovery_written_content_type(client):
    r = client.get("/boom-text-typed")
    assert r.status_code == 200
    assert r.headers.get("content-type", "").startswith("text/csv")
    assert r.text == "recovered text"
