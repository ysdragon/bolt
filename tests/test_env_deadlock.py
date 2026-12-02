"""Regression: env raises must not deadlock when @error calls an env setter.

bolt_env_load/bolt_env_set used to call ring_error! while holding the
ENV_GATE mutex. Ring re-enters user bytecode (ringvm_errorhandler)
synchronously, so an error handler calling an env mutator deadlocked
the VM thread. The request below would hang forever before the fix.
"""

from conftest import unwrap


def test_env_error_handler_does_not_deadlock(client):
    r = client.get("/trigger", timeout=15)
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["done"] == 1
    assert data["tried"] == 1


def test_server_alive_after_env_error(client):
    r = client.get("/trigger", timeout=15)
    assert r.status_code == 200
    r = client.get("/health", timeout=5)
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "ok"
