import os
import signal
import subprocess
import time

import httpx


def test_free_after_stop_releases_server(tmp_path):
    # bolt_free must reclaim the boxed server once bolt_listen has
    # returned. Pre-fix there was no free() at all (R14 -> nonzero exit).
    port = 8977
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
        'b.free()\n'
        'b.free()\n'  # idempotent: handle is nulled after the first free
        '? "FREED-OK"\n'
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
            try:
                if httpx.get(f"http://127.0.0.1:{port}/health", timeout=1).status_code == 200:
                    ready = True
                    break
            except httpx.HTTPError:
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
