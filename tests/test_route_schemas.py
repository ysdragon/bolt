import pytest
from conftest import unwrap


def test_valid_body_reaches_handler(client):
    r = client.post("/users", json={"name": "ada", "age": 36})
    assert r.status_code == 201
    data = unwrap(r.json())
    assert data["name"] == "ada"
    assert data["id"] == 1

    r = client.get("/creates")
    assert unwrap(r.json())["creates"] == 1


def test_invalid_body_returns_400_and_handler_not_called(client):
    r = client.post("/users", json={"name": ""})
    assert r.status_code == 400
    assert r.headers["content-type"].startswith("application/json")
    body = r.json()
    assert body["error"] == "validation failed"
    assert isinstance(body["details"], list)
    assert len(body["details"]) > 0

    r = client.get("/creates")
    assert unwrap(r.json())["creates"] == 0


def test_missing_required_field_returns_400(client):
    r = client.post("/users", json={"age": 36})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_non_json_body_returns_400(client):
    r = client.post(
        "/users",
        content=b"not json",
        headers={"Content-Type": "application/json"},
    )
    assert r.status_code == 400
    body = r.json()
    assert body["error"] == "validation failed"
    assert any("invalid JSON" in d for d in body["details"])


def test_valid_params_reach_handler(client):
    r = client.get("/users/42", params={"verbose": "1"})
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["id"] == "42"
    assert data["verbose"] == "1"


def test_invalid_path_param_returns_400(client):
    r = client.get("/users/abc")
    assert r.status_code == 400
    body = r.json()
    assert body["error"] == "validation failed"
    assert len(body["details"]) > 0


def test_invalid_query_param_returns_400(client):
    r = client.get("/users/42", params={"verbose": "9"})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_route_without_schema_unchanged(client):
    r = client.get("/plain")
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "plain"


def test_openapi_contains_route_schemas(client):
    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()

    post = spec["paths"]["/users"]["post"]
    body_schema = post["requestBody"]["content"]["application/json"]["schema"]
    assert body_schema["properties"]["name"]["minLength"] == 1
    assert body_schema["required"] == ["name"]

    response_schema = post["responses"]["201"]["content"]["application/json"]["schema"]
    assert response_schema["properties"]["id"]["type"] == "integer"

    get = spec["paths"]["/users/{id}"]["get"]
    params = {p["name"]: p for p in get["parameters"]}
    assert params["id"]["in"] == "path"
    assert params["id"]["schema"]["pattern"] == "^[0-9]+$"
    assert params["verbose"]["in"] == "query"
    assert params["verbose"]["schema"]["enum"] == ["0", "1"]

    plain = spec["paths"]["/plain"]["get"]
    assert "requestBody" not in plain
