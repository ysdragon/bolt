"""Regression tests (timeout bounds, nested listen)."""

from conftest import unwrap


def test_huge_timeout_rejected(client):
    # Pre-fix: 1e21 ms saturates the u64 cast -> Instant overflow downstream.
    data = unwrap(client.get("/huge-timeout").json())
    assert data["rejected"] == 1


def test_zero_timeout_rejected(client):
    data = unwrap(client.get("/zero-timeout").json())
    assert data["rejected"] == 1


def test_valid_timeout_rejected_while_running(client):
    # A valid value is still refused from inside a handler: the timeout
    # is copied into the running server at listen time, so accepting it
    # would silently do nothing.
    data = unwrap(client.get("/valid-timeout").json())
    assert data["ok"] == 0
    assert client.get("/health").status_code == 200


def test_nested_listen_rejected(client):
    # Pre-fix: a second bolt_listen spawns another VM thread on the same VM.
    # The guard must raise a catchable Ring error instead of blocking/UB.
    data = unwrap(client.get("/nested-listen").json())
    assert data["rejected"] == 1
    # Server must still be healthy afterwards.
    assert client.get("/health").status_code == 200


def test_free_while_running_rejected(client):
    # Freeing a running server would be use-after-free; must raise.
    data = unwrap(client.get("/free-while-running").json())
    assert data["rejected"] == 1
    assert client.get("/health").status_code == 200
