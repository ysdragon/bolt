import time
import pytest
from conftest import unwrap


def test_rate_limit_within_limit(client):
    for _ in range(3):
        r = client.get("/limited")
        assert r.status_code == 200


def test_rate_limit_exceeded(client):
    for _ in range(3):
        client.get("/limited")
    r = client.get("/limited")
    assert r.status_code == 429


def test_rate_limit_post(client):
    for _ in range(2):
        r = client.post("/limited-post")
        assert r.status_code == 200
    r = client.post("/limited-post")
    assert r.status_code == 429


def test_global_rate_limit(client):
    for _ in range(5):
        r = client.get("/global-limited")
        assert r.status_code == 200
    r = client.get("/global-limited")
    assert r.status_code == 429


def test_check_rate_limit(client):
    r = client.get("/check-rate-limit")
    assert r.status_code == 200
    assert "allowed" in unwrap(r.json())


def test_rate_limit_window_reset(client):
    for _ in range(2):
        client.get("/limited-short-window")
    r = client.get("/limited-short-window")
    assert r.status_code == 429
    time.sleep(3)
    r = client.get("/limited-short-window")
    assert r.status_code == 200


def test_custom_error_handler(client):
    r = client.get("/cause-error")
    assert r.status_code == 500
    data = unwrap(r.json())
    assert data.get("custom_error") == 1
    assert data.get("error") == 1


def test_health_check(client):
    r = client.get("/health-check")
    assert r.status_code == 200


def test_ip_whitelist_localhost(client):
    r = client.get("/ip-allowed")
    assert r.status_code == 200


def test_request_info(client):
    r = client.get("/request/info", headers={"User-Agent": "pytest"})
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["method"] == "GET"
    assert data["path"] == "/request/info"
    assert data["uri"] != ""
    assert data["requestid"] != ""
    assert data["useragent"] == "pytest"


def test_json_body(client):
    r = client.post("/json-body", json={"name": "test"})
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["parsed"] == 1
    assert data["data"]["name"] == "test"


def test_ip_blacklist_blocks_ip(bolt_server):
    import httpx
    r = httpx.get(f"{bolt_server}/ip-blocked", headers={"X-Forwarded-For": "10.0.0.1"})
    assert r.status_code == 403


def test_proxy_whitelist_without_header_uses_peer(bolt_server):
    import httpx
    r = httpx.get(f"{bolt_server}/proxy-used")
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["ip"] in ("127.0.0.1", "::1")


def test_signed_cookie_rejects_short_secret(client):
    # Cookie secrets must be >= 32 bytes (no SHA-256 stretching).
    r = client.get("/sign-short-secret")
    assert r.status_code == 200
    assert unwrap(r.json())["ok"] == 0


def test_bcrypt_long_password_consistency(client):
    # 71 bytes is the bcrypt maximum (72-byte key material includes
    # the terminating NUL byte); longer input is rejected, never
    # truncated, on both hashing and verification.
    #
    # The old form of this test only checked that a 72-byte
    # password did not verify against the hash of its 71-byte
    # prefix. That pair also fails under a truncating verifier,
    # because the NUL-terminated 71-byte key differs from the
    # first 72 bytes, so the test could never catch truncation
    # coming back. These assertions can:
    #
    # - hashing a 72-byte password must raise (explicit
    #   rejection, not a silent truncation), and verifying a
    #   72-byte password must answer 0;
    # - the legacy truncating hash of a 100-character password
    #   must not verify for any password sharing its first 72
    #   bytes (100 chars, exactly 72 chars, or 72 chars plus a
    #   different tail): a truncating verifier would answer 1
    #   for all of them, since it only ever sees those 72 bytes.
    r = client.get("/bcrypt-long")
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["hash71_ok"] == 1
    assert data["hash72_rejected"] == 1
    assert data["verify72"] == 0
    assert data["verify_long100"] == 0
    assert data["verify_long72"] == 0
    assert data["verify_long_tail"] == 0
