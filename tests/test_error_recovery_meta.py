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
