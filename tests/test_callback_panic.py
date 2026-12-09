"""End-to-end proof of the Ring callback panic boundary.

The /panic-callback route calls bolt_test_panic(), a test-only Rust
callback that panics on purpose, inside a Ring try/catch. The boundary
must turn that panic into a Ring error (caught=1, HTTP 500) instead of
unwinding through the VM's C frames, and the server must keep
answering afterwards.

Requires a library built with the test-hooks Cargo feature:

    cargo build --release --features test-hooks

and BOLT_TEST_HOOKS=1 in the environment; otherwise this module skips.
"""

import os

import pytest

from conftest import unwrap

pytestmark = pytest.mark.skipif(
    os.environ.get("BOLT_TEST_HOOKS") != "1",
    reason="needs a test-hooks build and BOLT_TEST_HOOKS=1",
)


def test_test_hooks_are_actually_loaded(client):
    r = client.get("/hook")
    assert r.status_code == 200
    assert unwrap(r.json())["available"] == 1


def test_callback_panic_becomes_ring_error(client):
    r = client.get("/panic-callback")
    assert r.status_code == 500
    assert unwrap(r.json())["caught"] == 1


def test_server_survives_callback_panic(client):
    assert client.get("/panic-callback").status_code == 500
    assert client.get("/health").status_code == 200
    r = client.get("/safe")
    assert r.status_code == 200
    assert unwrap(r.json())["ok"] == 1


def test_callback_panic_is_repeatable(client):
    for _ in range(3):
        r = client.get("/panic-callback")
        assert r.status_code == 500
        assert unwrap(r.json())["caught"] == 1
    assert client.get("/health").status_code == 200
