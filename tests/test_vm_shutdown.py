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
    script = tmp_path / "stop_probe.ring"
    script.write_text(
        'load "bolt.ring"\n'
        'new Bolt() {\n'
        f'    port = {port}\n'
        '    @get("/health", func { $bolt.send("ok") })\n'
        '    @get("/slow", func {\n'
        '        nT = clock()\n'
        '        while (clock() - nT) < 2000000\n'
        '        end\n'
        '        $bolt.send("done")\n'
        '    })\n'
        '}\n'
    )
    bolt_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    proc = subprocess.Popen(
        ["ring", str(script)], env=env,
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
        time.sleep(0.3)
        os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        rc = proc.wait(timeout=15)  # must not hang; must not abort (rc != -6)
        assert rc in (0, -15), f"unexpected exit {rc}"
    finally:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except ProcessLookupError:
            pass
