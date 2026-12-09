"""Regression (WS abort flag leak across events)."""

import asyncio

import websockets


def _uri(port, path):
    return f"ws://127.0.0.1:{port}{path}"


def test_abort_does_not_leak_to_next_event(bolt_server):
    port = int(bolt_server.rsplit(":", 1)[1])

    async def go():
        async with websockets.connect(_uri(port, "/ws")) as ws1:
            await ws1.send("trigger")
            # aborted event: no reply expected
            try:
                msg = await asyncio.wait_for(ws1.recv(), timeout=0.5)
                if isinstance(msg, bytes):
                    msg = msg.decode(errors="replace")
                assert "should-not-arrive" not in msg
            except asyncio.TimeoutError:
                pass
        async with websockets.connect(_uri(port, "/ws2")) as ws2:
            await ws2.send("trigger")
            msg = await asyncio.wait_for(ws2.recv(), timeout=3)
            if isinstance(msg, bytes):
                msg = msg.decode(errors="replace")
            assert "second-ok" in msg  # fails if abort flag leaked

    asyncio.run(go())
