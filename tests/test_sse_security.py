"""Regression: SSE endpoints enforce IP lists."""


def test_sse_ip_blacklist_enforced(client):
    # The fixture blacklists 127.0.0.1; the SSE stream must be refused.
    r = client.get("/events")
    assert r.status_code == 403


def test_http_also_blocked(client):
    # Sanity: the same blacklist applies to ordinary routes.
    r = client.get("/health")
    assert r.status_code == 403
