"""Pre-listen configuration must reject unsafe/invalid values loudly."""

import os
import subprocess

BOLT_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def test_invalid_config_raises_before_listen(tmp_path):
    script = r'''
load "bolt.ring"
b = new Bolt()

try
    b.enableTls("", "")
    ? "TLS-ACCEPTED"
catch
    ? "TLS-REJECTED"
done

try
    b.enableCsrf("short")
    ? "CSRF-ACCEPTED"
catch
    ? "CSRF-REJECTED"
done

try
    b.proxyWhitelist("not-a-cidr")
    ? "PROXY-ACCEPTED"
catch
    ? "PROXY-REJECTED"
done

try
    b.addRoute("GET", "/:", "dummy_handler")
    ? "ROUTE-ACCEPTED"
catch
    ? "ROUTE-REJECTED"
done
'''
    env = os.environ.copy()
    # Derive the Ring lib dir from the RING env
    # var (same convention as build.rs) instead of hardcoding ~/ring.
    # The harness's LD_LIBRARY_PATH comes first: in CI it points at
    # the freshly built engine, which must win over the committed
    # prebuilt in lib/linux/amd64. That prebuilt is only refreshed
    # manually and lags the source, so an older engine would accept
    # configs the current source rejects. The prebuilt and Ring lib
    # dirs stay as fallbacks for local runs without a fresh build.
    ring_home = os.environ.get("RING", os.path.expanduser("~/ring"))
    lib_dirs = []
    if env.get("LD_LIBRARY_PATH"):
        lib_dirs.append(env["LD_LIBRARY_PATH"])
    lib_dirs += [
        os.path.join(BOLT_ROOT, "lib", "linux", "amd64"),
        os.path.join(ring_home, "lib"),
    ]
    env["LD_LIBRARY_PATH"] = os.pathsep.join(lib_dirs)
    script_path = tmp_path / "invalid_config.ring"
    script_path.write_text(script)
    ring_cmd = os.environ.get("RING_CMD", "ring")
    proc = subprocess.run(
        [ring_cmd, str(script_path)],
        cwd=BOLT_ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    out = proc.stdout + proc.stderr
    assert proc.returncode == 0, out
    for marker in (
        "TLS-REJECTED",
        "CSRF-REJECTED",
        "PROXY-REJECTED",
        "ROUTE-REJECTED",
    ):
        assert marker in out, f"{marker} missing:\n{out}"
