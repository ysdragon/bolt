import asyncio

import pytest
from conftest import unwrap

try:
    import websockets

    HAS_WS = True
except ImportError:
    HAS_WS = False


def test_where_after_static_does_not_bind_to_previous_route(client):
    # The where() call follows @static("/public3"): it must be
    # skipped, not applied to the previous route /where-static/:id.
    r = client.get("/where-static/abc")
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "where-static"

    r = client.get("/where-static/123")
    assert r.status_code == 200


def test_where_after_sse_does_not_bind_to_previous_route(client):
    # The where() call follows @sse("/events2"): it must be
    # skipped, not applied to the previous route /where-sse/:id.
    r = client.get("/where-sse/abc")
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "where-sse"

    r = client.get("/where-sse/123")
    assert r.status_code == 200


def test_before_after_static_does_not_bind_to_previous_route(client):
    # The before() call follows @static("/public4"): it must be
    # skipped, not applied to the previous route /before-static.
    r = client.get("/before-static")
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "before-static"
    assert "X-Targeting-Before" not in r.headers


def test_before_after_docs_does_not_bind_to_previous_route(client):
    # The before() call follows enableDocs(): it must be skipped,
    # not applied to the previous route /docs-target.
    r = client.post("/docs-target", json={})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "docs-target"
    assert "X-Targeting-Before" not in r.headers


def test_rate_limit_after_static_does_not_bind_to_previous_route(client):
    # The routeRateLimit() call follows @static("/public5"): it
    # must be skipped, not applied to the previous route
    # /limit-static, so a second request is not throttled.
    r = client.get("/limit-static")
    assert r.status_code == 200
    r = client.get("/limit-static")
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "limit-static"


@pytest.mark.skipif(not HAS_WS, reason="websockets not installed")
def test_before_after_ws_still_targets_ws_route(bolt_server):
    # The before() call follows @ws("/chat"): unlike the static,
    # SSE and docs cases it must still attach, to the WebSocket
    # route itself, so the guard runs on message events.
    async def _test():
        url = f"ws://{bolt_server.replace('http://', '')}/chat"
        async with websockets.connect(url) as ws:
            await ws.send("hello")
            seen = set()
            try:
                while len(seen) < 2:
                    msg = await asyncio.wait_for(ws.recv(), timeout=3)
                    seen.add(msg)
            except asyncio.TimeoutError:
                pass
            assert "guard-ran" in seen
            assert "hello" in seen

    asyncio.run(_test())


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


def test_schema_after_sse_does_not_attach_to_previous_route(client):
    # The schema() call follows @sse("/events"): it must be skipped,
    # not applied to the previous HTTP route /sse-guarded.
    r = client.post("/sse-guarded", json={})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "sse-guarded"

    r = client.post("/sse-guarded", json={"name": "ada"})
    assert r.status_code == 200

    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    assert "requestBody" not in spec["paths"]["/sse-guarded"]["post"]

    # Clearing the target must not poison the next route: its own
    # schema() still attaches to /after-sse.
    r = client.post("/after-sse", json={})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/after-sse", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "after-sse"
    assert "requestBody" in spec["paths"]["/after-sse"]["post"]


def test_schema_after_static_does_not_attach_to_previous_route(client):
    # The schema() call follows @static("/public2"): it must be
    # skipped, not applied to the previous HTTP route /static-guarded.
    r = client.post("/static-guarded", json={})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "static-guarded"

    r = client.post("/static-guarded", json={"name": "ada"})
    assert r.status_code == 200

    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    assert "requestBody" not in spec["paths"]["/static-guarded"]["post"]

    # Clearing the target must not poison the next route: its own
    # schema() still attaches to /after-static.
    r = client.post("/after-static", json={})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/after-static", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "after-static"
    assert "requestBody" in spec["paths"]["/after-static"]["post"]


def test_schema_after_failed_static_still_binds_to_previous_route(client):
    # An invalid @static mount ("badpath", no leading slash) raises
    # and is caught in the fixture. The failed registration must
    # leave the previous route as the modifier target, so the
    # schema() after it still binds to /bad-static-guarded.
    r = client.post("/bad-static-guarded", json={})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/bad-static-guarded", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "bad-static-guarded"

    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    assert "requestBody" in spec["paths"]["/bad-static-guarded"]["post"]

    # The failed mount must not poison the next route: its own
    # schema() still attaches to /after-bad-static.
    r = client.post("/after-bad-static", json={})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/after-bad-static", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["status"] == "after-bad-static"
    assert "requestBody" in spec["paths"]["/after-bad-static"]["post"]


def test_schema_after_duplicate_route_keeps_first_schema(client):
    # /seq is registered twice, each registration followed by its own
    # schema() call. Only the first registration serves requests, so
    # the second registration and its schema are never reached over
    # HTTP: the first schema (requiring name) is the one enforced,
    # and it is also the one the published document describes.
    r = client.post("/seq", json={"name": "ada"})
    assert r.status_code == 200
    assert unwrap(r.json())["which"] == "first"

    r = client.post("/seq", json={"other": "ada"})
    assert r.status_code == 400
    assert r.json()["error"] == "validation failed"

    r = client.post("/seq", json={})
    assert r.status_code == 400

    r = client.get("/openapi.json")
    assert r.status_code == 200
    spec = r.json()
    schema = spec["paths"]["/seq"]["post"]["requestBody"]["content"]["application/json"]["schema"]
    assert schema["required"] == ["name"]
