"""Pre-listen configuration must reject unsafe/invalid values loudly."""

import os
import subprocess
import sys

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
    # The harness's library path comes first: in CI it points at the
    # freshly built engine, which must win over the committed prebuilt
    # shipped in lib/<os>/<arch>. That prebuilt is only refreshed
    # manually and lags the source, so an older engine would accept
    # configs the current source rejects. The prebuilt and Ring lib
    # dirs stay as fallbacks for local runs without a fresh build.
    # Both LD_LIBRARY_PATH and DYLD_LIBRARY_PATH are set (each loader
    # ignores the other's), and on Windows the engine is found via the
    # inherited PATH instead.
    ring_home = os.environ.get("RING", os.path.expanduser("~/ring"))
    platform_lib = {"win32": ("windows", "amd64"), "darwin": ("macos", "arm64")}.get(
        sys.platform, ("linux", "amd64")
    )
    lib_dirs = [
        env[var] for var in ("LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH") if env.get(var)
    ]
    lib_dirs += [
        os.path.join(BOLT_ROOT, "lib", *platform_lib),
        os.path.join(ring_home, "lib"),
    ]
    lib_path = os.pathsep.join(lib_dirs)
    env["LD_LIBRARY_PATH"] = lib_path
    env["DYLD_LIBRARY_PATH"] = lib_path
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
