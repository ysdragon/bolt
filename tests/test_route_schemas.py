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


def test_repeated_query_param_invalid_later_value_returns_400(client):
    # The handler can read every value, so a valid first value must
    # not let an invalid later value past the schema.
    r = client.get("/users/42?verbose=0&verbose=9")
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_repeated_query_param_all_valid_reaches_handler(client):
    r = client.get("/users/42?verbose=0&verbose=1")
    assert r.status_code == 200
    data = unwrap(r.json())
    assert data["id"] == "42"


def test_multipart_skips_body_schema(client):
    # Body schemas describe JSON bodies. A multipart request carries
    # form fields and files instead, so it must reach the handler
    # instead of failing JSON parsing.
    r = client.post("/upload", files={"name": (None, "ada")})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "uploaded"


def test_multipart_skips_body_schema_but_validates_params(client):
    # Through the real request path: a multipart body is not JSON, so the
    # body schema is skipped, but parameter validation still applies.
    r = client.post(
        "/upload-params",
        params={"verbose": "1"},
        files={"name": (None, "ada")},
    )
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "uploaded"

    r = client.post(
        "/upload-params",
        params={"verbose": "9"},
        files={"name": (None, "ada")},
    )
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_upload_route_still_validates_json_body(client):
    r = client.post("/upload", json={"name": ""})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/upload", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "uploaded"


def test_route_without_schema_unchanged(client):
    r = client.get("/plain")
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "plain"


def test_params_schema_ref_into_defs(client):
    # The server starting at all proves a $ref into $defs no longer
    # fails startup. Repeated values must still be checked against
    # the referenced schema.
    r = client.get("/ref-users/42", params={"verbose": "1"})
    assert r.status_code == 200
    assert unwrap(r.json())["verbose_all"] == ["1"]

    r = client.get("/ref-users/42?verbose=0&verbose=1")
    assert r.status_code == 200
    assert unwrap(r.json())["verbose_all"] == ["0", "1"]

    r = client.get("/ref-users/42?verbose=0&verbose=9")
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_params_schema_ref_into_definitions(client):
    # Same as the $defs case, with the draft-07 definitions spelling.
    r = client.get("/defs-users/42", params={"verbose": "1"})
    assert r.status_code == 200
    assert unwrap(r.json())["verbose_all"] == ["1"]

    r = client.get("/defs-users/42?verbose=0&verbose=1")
    assert r.status_code == 200
    assert unwrap(r.json())["verbose_all"] == ["0", "1"]

    r = client.get("/defs-users/42?verbose=0&verbose=9")
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_params_schema_additional_properties_repeated_values(client):
    # Keys governed by additionalProperties must have every repeated
    # value checked, not just the first.
    r = client.get("/items?x=0&x=1")
    assert r.status_code == 200
    assert unwrap(r.json())["x_all"] == ["0", "1"]

    r = client.get("/items?x=0&x=9")
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


def test_params_schema_pattern_properties_repeated_values(client):
    # Keys governed by patternProperties must have every repeated
    # value checked, not just the first.
    r = client.get("/flags?x_a=0&x_a=1")
    assert r.status_code == 200
    assert unwrap(r.json())["x_a_all"] == ["0", "1"]

    r = client.get("/flags?x_a=0&x_a=9")
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"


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


def test_params_schema_if_then_repeated_values(client):
    # A cross-field rule must judge every repeated value: a later
    # value that triggers the rule must not slip past just because
    # the first value does not.
    r = client.get("/things/7", params={"a": "1"})
    assert r.status_code == 200

    r = client.get("/things/7", params={"a": "0"})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.get("/things/7?a=0&b=x")
    assert r.status_code == 200

    r = client.get("/things/7?a=1&a=0")
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.get("/things/7?a=0&a=1")
    assert r.status_code == 400

    r = client.get("/things/7?a=1&a=0&b=x")
    assert r.status_code == 200
    assert unwrap(r.json())["a_all"] == ["1", "0"]


def test_openapi_parameter_ref_is_inlined(client):
    # The params schema for /ref-users references $defs; the
    # generated document must carry the resolved schema, not a
    # reference it cannot resolve.
    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()

    get = spec["paths"]["/ref-users/{id}"]["get"]
    params = {p["name"]: p for p in get["parameters"]}
    assert params["verbose"]["schema"]["enum"] == ["0", "1"]
    assert "$ref" not in params["verbose"]["schema"]


def test_openapi_percent_encoded_ref_is_inlined(client):
    # The params schema for /pct-users references the $defs key
    # "a b" through a percent-encoded fragment (#/$defs/a%20b).
    # Runtime validation already resolves it; the generated
    # document must inline the same schema instead of carrying
    # the encoded reference.
    r = client.get("/pct-users/42", params={"verbose": "1"})
    assert r.status_code == 200

    r = client.get("/pct-users/42", params={"verbose": "9"})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()

    get = spec["paths"]["/pct-users/{id}"]["get"]
    params = {p["name"]: p for p in get["parameters"]}
    assert params["verbose"]["schema"]["enum"] == ["0", "1"]
    assert "$ref" not in params["verbose"]["schema"]
