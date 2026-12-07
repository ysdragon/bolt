import pytest
from conftest import unwrap


def test_openapi_named_wildcard_path_param(client):
    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    assert "/files/{path:.*}" in spec["paths"]
    params = spec["paths"]["/files/{path:.*}"]["get"]["parameters"]
    assert any(p["name"] == "path" and p["in"] == "path" and p.get("required")
               for p in params)


def test_openapi_mixed_wildcard_path_params(client):
    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    path_key = "/users/{id}/settings/{section:.*}"
    assert path_key in spec["paths"]
    params = spec["paths"][path_key]["get"]["parameters"]
    names = {p["name"] for p in params if p["in"] == "path"}
    assert names == {"id", "section"}


def test_openapi_duplicate_param_name_publishes_first_only(client):
    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    assert "/u/{id}" in spec["paths"]
    assert "/u/{name}" not in spec["paths"]
    params = spec["paths"]["/u/{id}"]["get"]["parameters"]
    names = {p["name"] for p in params if p["in"] == "path"}
    assert names == {"id"}
    # The POST registered under the second spelling merges under the
    # first spelling instead of publishing a second path key, and
    # its path parameter is named after the first spelling.
    post = spec["paths"]["/u/{id}"]["post"]
    assert post["summary"] == "POST /u/{id}"
    post_params = post["parameters"]
    assert {p["name"] for p in post_params if p["in"] == "path"} == {"id"}
    # Serving matches the document: the first registration wins.
    r = client.get("/u/42")
    assert r.status_code == 200
    assert r.json() == {"id": "42"}
    r = client.post("/u/42")
    assert r.status_code == 200
    assert r.json() == {"name": "42"}
