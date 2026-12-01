"""Regression: static file routes enforce IP allow/deny."""


def test_static_respects_ip_blacklist(client):
    assert client.get("/api").status_code == 403
    # Pre-fix the Files service returned 200 regardless of the blacklist.
    assert client.get("/public/hello.txt").status_code == 403


def test_static_head_also_blocked(client):
    assert client.head("/public/hello.txt").status_code == 403
