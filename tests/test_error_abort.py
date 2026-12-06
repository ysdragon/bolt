from conftest import unwrap


def _counts(client):
    r = client.get("/counts")
    assert r.status_code == 200
    return unwrap(r.json())


def test_before_error_skips_handler(client):
    before = _counts(client)
    r = client.get("/guarded")
    assert r.status_code == 200, f"status {r.status_code}"
    data = unwrap(r.json())
    assert data.get("error") == "handled", data
    after = _counts(client)
    assert after["handler"] == before["handler"], (
        f"handler ran after a guard error: {before} -> {after}"
    )
    assert after["errors"] == before["errors"] + 1, (
        f"error handler must run exactly once: {before} -> {after}"
    )


def test_handler_error_skips_after_middleware(client):
    before = _counts(client)
    r = client.get("/boom")
    assert r.status_code == 200, f"status {r.status_code}"
    data = unwrap(r.json())
    assert data.get("error") == "handled", data
    after = _counts(client)
    assert after["after"] == before["after"], (
        f"after middleware ran after a handler error: {before} -> {after}"
    )
    assert after["errors"] == before["errors"] + 1, (
        f"error handler must run exactly once: {before} -> {after}"
    )


def test_passerror_recovery_still_works(client):
    before = _counts(client)
    r = client.get("/recover")
    assert r.status_code == 200, f"status {r.status_code}"
    data = unwrap(r.json())
    after = _counts(client)
    assert after["errors"] == before["errors"] + 1, (
        f"error handler did not fire: {before} -> {after}"
    )
    assert data.get("errors_seen") == after["errors"], (
        f"handler did not resume after passerror: {data} vs {after}"
    )
