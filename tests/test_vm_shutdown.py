import os
import signal
import subprocess
import sys
import threading
import time

import httpx
import pytest

pytestmark = pytest.mark.skipif(
    sys.platform == "win32",
    reason="needs POSIX process-group SIGTERM semantics",
)


def test_listen_returns_after_vm_thread_stops(tmp_path):
    # After SIGTERM mid-handler, the process must exit cleanly and promptly:
    # run_server must join the VM thread instead of racing it. The /slow
    # handler blocks on a release file the test controls (bounded poll in
    # the handler), so it is guaranteed in flight when SIGTERM arrives;
    # the test then releases it and requires the handler to have run to
    # completion (done marker) before exit. The in-flight response itself
    # is not delivered: shutdown closes the connection once the handler
    # returns, so delivery is not asserted.
    port = 8971
    env = os.environ.copy()
    env["BOLT_TEST_PORT"] = str(port)
    marker = tmp_path / "entered.txt"
    release = tmp_path / "release.txt"
    done = tmp_path / "done.txt"
    env["BOLT_TEST_MARKER"] = str(marker)
    env["BOLT_TEST_RELEASE"] = str(release)
    env["BOLT_TEST_DONE"] = str(done)
    bolt_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    script = os.path.join(bolt_root, "tests", "servers", "vm_shutdown.ring")
    ring_cmd = os.environ.get("RING_CMD", "ring")
    log_path = tmp_path / "server.log"
    log_file = open(log_path, "wb")

    def read_log():
        try:
            return log_path.read_text(errors="replace")
        except OSError:
            return "<server log unavailable>"

    proc = subprocess.Popen(
        [ring_cmd, script], env=env,
        stdout=log_file, stderr=subprocess.STDOUT,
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
        assert ready, f"server never became ready\n{read_log()}"
        # Fire a slow request, then SIGTERM while the handler is in flight.
        slow_result = {}

        def fetch_slow():
            try:
                resp = httpx.get(f"http://127.0.0.1:{port}/slow", timeout=10)
                slow_result["status"] = resp.status_code
                slow_result["text"] = resp.text
            except Exception as exc:  # recorded and asserted below
                slow_result["error"] = repr(exc)

        slow_thread = threading.Thread(target=fetch_slow, daemon=True)
        slow_thread.start()
        # Wait until the handler is actually inside its release poll; a
        # fixed sleep can fire SIGTERM before /slow starts and pass on an
        # idle server. The handler signals through a marker file because
        # VM execution is serialized: a second request cannot run while
        # /slow is in flight.
        entered = False
        for _ in range(100):
            if marker.exists():
                entered = True
                break
            time.sleep(0.05)
        assert entered, f"slow handler never entered\n{read_log()}"
        os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        # Wait until the server has actually taken the SIGTERM branch
        # before releasing the handler; releasing on a fixed delay
        # could let the handler finish before shutdown starts and
        # pass without proving shutdown waits for it.
        shutdown_seen = False
        for _ in range(100):
            if "[bolt] Received SIGTERM, shutting down..." in read_log():
                shutdown_seen = True
                break
            if proc.poll() is not None:
                break
            time.sleep(0.05)
        assert shutdown_seen, f"shutdown branch never logged\n{read_log()}"
        # The process must still be running with the handler blocked:
        # graceful shutdown waits for the in-flight handler.
        assert proc.poll() is None, (
            f"server exited before the handler was released\n{read_log()}"
        )
        # Release the handler only after SIGTERM, so graceful shutdown
        # must wait for it to finish before bolt_listen returns.
        release.write_text("release")
        try:
            rc = proc.wait(timeout=15)  # must not hang
        except subprocess.TimeoutExpired:
            raise AssertionError(f"server did not exit after SIGTERM\n{read_log()}")
        # Graceful shutdown must return from bolt_listen and exit 0; -15
        # means the process was killed before the handler ran.
        assert rc == 0, f"unexpected exit {rc}\n{read_log()}"
        # The handler must have completed before the process exited: it
        # writes the done marker only after the release, so the marker
        # proves shutdown waited for it.
        assert done.exists(), f"slow handler did not complete before exit\n{read_log()}"
        slow_thread.join(timeout=5)
        # If a response did arrive before the connection closed, it must
        # be the handler's own; a disconnect is the expected outcome.
        if "status" in slow_result:
            assert slow_result["status"] == 200 and "slow-done" in slow_result.get("text", ""), (
                f"unexpected slow response: {slow_result}\n{read_log()}"
            )
    finally:
        try:
            if proc.poll() is None:
                os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
        except ProcessLookupError:
            pass
        log_file.close()
