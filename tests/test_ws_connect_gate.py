"""Connect gate: the handshake upgrades only when the connect handler
runs cleanly. A before middleware that aborts the connect event, or a
connect handler or before middleware that answers with a rejection
response such as forbidden, refuses the upgrade with that response's
status, while a connect handler that raises, a before middleware that
raises, or an enqueue or timeout failure refuses it with 503. Refused
connects leave the slot free for later clients."""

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


async def _connect_rejection(url):
    """Return (status, headers dict, body bytes) for a refused upgrade."""
    try:
        async with websockets.connect(url) as ws:
            await ws.close()
            return 101, {}, b""
    except Exception as exc:
        response = getattr(exc, "response", None)
        if response is None:
            raise
        headers = {k.lower(): v for k, v in response.headers.items()}
        return response.status_code, headers, bytes(response.body)


@pytest.mark.websocket
def test_connect_ok_upgrades(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/ok"))) == 101


@pytest.mark.websocket
def test_connect_handler_error_refuses_upgrade(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/boom"))) == 503


@pytest.mark.websocket
def test_aborted_connect_refuses_upgrade_with_forbidden(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/gated"))) == 403


@pytest.mark.websocket
def test_connect_handler_response_rejection_refuses_upgrade(bolt_server):
    status, _headers, body = asyncio.run(
        _connect_rejection(_ws_url(bolt_server, "/ws/deny"))
    )
    assert status == 429
    assert body == b"Too many connection attempts, try again later"


@pytest.mark.websocket
def test_connect_rejection_carries_custom_header(bolt_server):
    status, headers, _body = asyncio.run(
        _connect_rejection(_ws_url(bolt_server, "/ws/denyheader"))
    )
    assert status == 403
    assert headers.get("x-deny-reason") == "not-allowed"


@pytest.mark.websocket
def test_connect_file_rejection_serves_file(bolt_server):
    status, headers, body = asyncio.run(
        _connect_rejection(_ws_url(bolt_server, "/ws/filedeny"))
    )
    assert status == 200
    assert body == b"Hello from static file!"
    assert "text/plain" in headers.get("content-type", "")


@pytest.mark.websocket
def test_middleware_response_rejection_refuses_upgrade(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/mwdeny"))) == 403


@pytest.mark.websocket
def test_middleware_error_refuses_upgrade_with_unavailable(bolt_server):
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/mwboom"))) == 503


@pytest.mark.websocket
def test_refused_connect_frees_the_slot(bolt_server, client):
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/boom")))
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/gated")))
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/deny")))
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/mwdeny")))
    asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/mwboom")))
    assert asyncio.run(_connect_status(_ws_url(bolt_server, "/ws/ok"))) == 101
    deadline = time.time() + 5
    while True:
        r = client.get("/ws/stats")
        assert r.status_code == 200
        if unwrap(r.json())["connections"] == 0:
            return
        assert time.time() < deadline, "connection count did not drain"
        time.sleep(0.1)
