import os
import signal
import subprocess
import threading
import time

import httpx


def test_listen_returns_after_vm_thread_stops(tmp_path):
    # After SIGTERM mid-handler, the process must exit cleanly and promptly:
    # run_server must join the VM thread instead of racing it.
    port = 8971
    env = os.environ.copy()
    env["BOLT_TEST_PORT"] = str(port)
    marker = tmp_path / "entered.txt"
    env["BOLT_TEST_MARKER"] = str(marker)
    bolt_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    script = os.path.join(bolt_root, "tests", "servers", "vm_shutdown.ring")
    ring_cmd = os.environ.get("RING_CMD", "ring")
    proc = subprocess.Popen(
        [ring_cmd, script], env=env,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        preexec_fn=os.setsid, cwd=bolt_root,
    )
    try:
        ready = False
        for _ in range(40):
            try:
                if httpx.get(f"http://127.0.0.1:{port}/health", timeout=1).status_code == 200:
                    ready = True
                    break
            except httpx.HTTPError:
                time.sleep(0.25)
        assert ready, "server never became ready"
        # fire a slow request, then SIGTERM while the handler is in flight
        threading.Thread(
            target=lambda: httpx.get(f"http://127.0.0.1:{port}/slow", timeout=10),
            daemon=True,
        ).start()
        # Wait until the handler is actually inside its loop; a fixed sleep
        # can fire SIGTERM before /slow starts and pass on an idle server.
        # The handler signals through a marker file because VM execution
        # is serialized: a second request cannot run while /slow loops.
        entered = False
        for _ in range(100):
            if marker.exists():
                entered = True
                break
            time.sleep(0.05)
        assert entered, "slow handler never entered"
        os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        rc = proc.wait(timeout=15)  # must not hang
        # Graceful shutdown must return from bolt_listen and exit 0; -15
        # means the process was killed before the handler ran.
        assert rc == 0, f"unexpected exit {rc}"
    finally:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except ProcessLookupError:
            pass
