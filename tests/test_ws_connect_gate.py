"""Connect gate: the handshake upgrades only when the connect handler
runs cleanly. A connect handler that raises, or a before middleware
that aborts the connect event, must refuse the upgrade (503) and
leave the slot free for later clients."""

import asyncio
import time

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


async def _connect_status(url):
    try:
        async with websockets.connect(url) as ws:
            await ws.close()
            return 101
    except Exception as exc:
        status = getattr(exc, "status_code", None)
        if status is None:
            response = getattr(exc, "response", None)
            status = getattr(response, "status_code", None)
        return status


@pytest.mark.websocket
def test_connect_ok_upgrades(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/ok"))) == 101


@pytest.mark.websocket
def test_connect_handler_error_refuses_upgrade(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/boom"))) == 503


@pytest.mark.websocket
def test_aborted_connect_refuses_upgrade(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/gated"))) == 503


@pytest.mark.websocket
def test_refused_connect_frees_the_slot(bolt_server, client):
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/boom")))
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/gated")))
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/ok"))) == 101
    deadline = time.time() + 5
    while True:
        r = client.get("/ws/stats")
        assert r.status_code == 200
        if unwrap(r.json())["connections"] == 0:
            return
        assert time.time() < deadline, "connection count did not drain"
        time.sleep(0.1)
