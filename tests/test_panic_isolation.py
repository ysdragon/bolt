"""Regression (panic strategy + session lock poisoning)."""

from conftest import unwrap


def test_sessions_survive_many_requests(client):
    for _ in range(20):
        r = client.get("/sess")
        assert r.status_code == 200
        assert unwrap(r.json())["v"] == "v"
    assert client.get("/safe").status_code == 200


def test_session_lock_survives_panicking_handler(client):
    # setSession already queued a response (the session cookie), so the
    # raise returns that pending response instead of a 500. What matters
    # is that the session value survives and the server stays healthy.
    r = client.get("/sess-panic")
    assert r.status_code == 200
    r = client.get("/sess")
    assert r.status_code == 200
    assert unwrap(r.json())["v"] == "v"
