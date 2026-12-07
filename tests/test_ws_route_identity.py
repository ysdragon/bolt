"""Route identity for WebSocket before/after: two WS routes share one
message handler, and a before middleware attached after the second
route must run only for that route, not for the first one."""

import asyncio

import pytest
from conftest import unwrap

try:
    import websockets
    HAS_WS = True
except ImportError:
    HAS_WS = False

pytestmark = pytest.mark.skipif(not HAS_WS, reason="websockets not installed")


def _ws_url(bolt_server, path):
    return f"ws://{bolt_server.replace('http://', '')}{path}"


async def _send_one(url, message):
    async with websockets.connect(url) as ws:
        await ws.send(message)
        resp = await asyncio.wait_for(ws.recv(), timeout=3)
        await ws.close()
        return resp


def _marks(client):
    r = client.get("/marks")
    assert r.status_code == 200
    return unwrap(r.json())["marks"]


@pytest.mark.websocket
def test_before_after_second_ws_route_only(bolt_server, client):
    assert _marks(client) == 0
    resp = asyncio.run(_send_one(_ws_url(bolt_server, "/ws/first"), "hello"))
    assert "echo:hello" in resp
    assert _marks(client) == 0
    resp = asyncio.run(_send_one(_ws_url(bolt_server, "/ws/second"), "hello"))
    assert "echo:hello" in resp
    assert _marks(client) == 1
