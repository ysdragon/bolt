import os
import signal
import socket
import subprocess
import sys
import time

import pytest

pytestmark = pytest.mark.skipif(
    sys.platform == "win32",
    reason="needs POSIX process-group SIGTERM semantics",
)


def test_free_after_stop_releases_server(tmp_path):
    # bolt_free must reclaim the boxed server once bolt_listen has
    # returned. Pre-fix there was no free() at all (R14 -> nonzero exit).
    #
    # Readiness is probed with a bare TCP connect, not an HTTP
    # request. Ring runs handler callbacks through
    # ring_vm_callfunction, whose eval loop does not stop at the
    # handler return while the main thread is parked inside
    # bolt_listen: after the first request it continues into the
    # statements after the Bolt brace, so the free() below would be
    # attempted once while the server is still running (and refused
    # by the lifecycle gate) instead of after shutdown. A TCP
    # connect proves the listener is up without dispatching a
    # handler, so the trailing block runs exactly once, on the main
    # thread after SIGTERM stops the server and bolt_listen returns.
    port = 8977
    # Prove the port is free before spawning, so the TCP readiness
    # probe below can only be answered by this child. Without this,
    # a stale listener on the port could make readiness pass while
    # the spawned server fails to bind. Mirrors the port-free proof
    # conftest.py applies to module servers.
    deadline = time.monotonic() + 5
    while True:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                sock.bind(("127.0.0.1", port))
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise AssertionError(
                        f"port {port} already in use before server start"
                    )
        time.sleep(0.1)
    env = os.environ.copy()
    env["BOLT_TEST_PORT"] = str(port)
    script = tmp_path / "free_probe.ring"
    script.write_text(
        'load "bolt.ring"\n'
        'b = new Bolt() {\n'
        f'    port = {port}\n'
        '    @get("/health", func { $bolt.send("ok") })\n'
        '}\n'
        '# bolt_listen has returned here (SIGTERM stopped the server)\n'
        'try\n'
        '    b.free()\n'
        '    b.free()\n'  # idempotent: handle is nulled after the first free
        '    ? "FREED-OK"\n'
        'catch\n'
        '    ? "FREE-FAILED"\n'
        'done\n'
    )
    bolt_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    ring_cmd = os.environ.get("RING_CMD", "ring")
    proc = subprocess.Popen(
        [ring_cmd, str(script)], env=env,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        preexec_fn=os.setsid, cwd=bolt_root,
    )
    try:
        ready = False
        for _ in range(40):
            if proc.poll() is not None:
                _, err = proc.communicate(timeout=5)
                raise AssertionError(
                    "server exited before becoming ready: "
                    f"{err.decode(errors='replace')[:500]}"
                )
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    ready = True
                    break
            except OSError:
                time.sleep(0.25)
        assert ready, "server never became ready"
        os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        out, err = proc.communicate(timeout=15)
        assert proc.returncode == 0, f"exit {proc.returncode}: {err.decode()[:200]}"
        assert b"FREED-OK" in out, f"free() did not run: {out.decode()[:200]}"
    finally:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except ProcessLookupError:
            pass
