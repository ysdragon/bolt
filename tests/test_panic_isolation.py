"""Regression (panic strategy + session lock poisoning)."""

from conftest import unwrap


def test_sessions_survive_many_requests(client):
    for _ in range(20):
        r = client.get("/sess")
        assert r.status_code == 200
        assert unwrap(r.json())["v"] == "v"
    assert client.get("/safe").status_code == 200
