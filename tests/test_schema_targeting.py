from conftest import unwrap


def test_schema_after_normal_route_attaches(client):
    r = client.post("/normal", json={})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/normal", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "normal"


def test_schema_after_ws_does_not_attach_to_previous_route(client):
    # The schema() call follows @ws("/chat"): it must be skipped,
    # not applied to the previous HTTP route /guarded.
    r = client.post("/guarded", json={})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "guarded"

    r = client.post("/guarded", json={"name": "ada"})
    assert r.status_code == 200


def test_schema_after_docs_does_not_select_docs_entry(client):
    # The schema() call follows enableDocs(): it must be skipped.
    # (Before the fix, the docs entry was selected and the server
    # failed to start because no GET /docs route exists in Rust.)
    r = client.post("/docs-target", json={})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "docs-target"

    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    assert "requestBody" not in spec["paths"]["/docs-target"]["post"]


def test_schema_after_duplicate_route_keeps_first_schema(client):
    # /seq is registered twice. The second schema() must land on
    # the second registration, not replace the first route's schema.
    r = client.post("/seq", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["which"] == "first"

    r = client.post("/seq", json={"other": "ada"})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/seq", json={})
    assert r.status_code == 400
