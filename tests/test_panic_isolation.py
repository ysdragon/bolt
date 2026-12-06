"""Regression (panic strategy + session lock poisoning)."""

from conftest import unwrap


def test_sessions_survive_many_requests(client):
    for _ in range(20):
        r = client.get("/sess")
        assert r.status_code == 200
        assert unwrap(r.json())["v"] == "v"
    assert client.get("/safe").status_code == 200


def test_session_lock_survives_panicking_handler(client):
    # setSession queues a pending response (the session cookie) and
    # stores the value server-side, then the handler raises. A
    # response set before a VM error is partial and is discarded, so
    # the request fails with 500 instead of returning the queued
    # cookie response. What matters is that the session value
    # survives and the server stays healthy.
    r = client.get("/sess-panic")
    assert r.status_code == 500
    r = client.get("/sess")
    assert r.status_code == 200
    assert unwrap(r.json())["v"] == "v"
