import pytest
from conftest import unwrap


def test_env_get_var(client):
    r = client.get("/env/get-var")
    assert r.status_code == 200
    assert unwrap(r.json())["value"] != ""


def test_env_get_or(client):
    r = client.get("/env/key/HOME")
    assert r.status_code == 200
    assert unwrap(r.json())["value"] != "(not set)"


def test_env_set(client):
    r = client.post("/env/set", json={"key": "BOLT_TEST_VAR", "value": "hello"})
    assert r.status_code == 200
    assert unwrap(r.json())["set"] == 1


def test_env_prestart_load_works(client):
    # Loading BEFORE bolt_listen is allowed; the value must persist.
    r = client.get("/env/preloaded")
    assert r.status_code == 200
    assert unwrap(r.json())["value"] == "loaded_from_file"


def test_env_load_file_blocked_after_start(client):
    # Dotenv loaders mutate environ; refused once listening.
    r = client.get("/env/load-file")
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["blocked"] == 1
    assert "after server has started" in data["error"].lower()


def test_env_load_env_blocked_after_start(client):
    r = client.get("/env/load-env")
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["blocked"] == 1
    assert "after server has started" in data["error"].lower()


def test_env_load_blocked_after_start(client):
    # Env.init() auto-loads .env, so construction itself must fail post-start.
    r = client.get("/env-load-after-start")
    assert unwrap(r.json())["ok"] == -1
