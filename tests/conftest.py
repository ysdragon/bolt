import os
import signal
import socket
import ssl
import subprocess
import time

import pytest
import httpx

TEST_DIR = os.path.dirname(os.path.abspath(__file__))
BOLT_ROOT = os.path.abspath(os.path.join(TEST_DIR, ".."))
SERVERS_DIR = os.path.join(TEST_DIR, "servers")

_MODULE_PORTS = {
    "test_http_methods": 8801,
    "test_routing": 8802,
    "test_middleware": 8803,
    "test_response": 8804,
    "test_cookies_sessions": 8805,
    "test_auth": 8806,
    "test_caching": 8807,
    "test_websocket": 8808,
    "test_sse": 8809,
    "test_uploads": 8810,
    "test_utilities": 8811,
    "test_security": 8812,
    "test_docs_homepage": 8813,
    "test_static_files": 8814,
    "test_cors_compression": 8815,
    "test_logging": 8816,
    "test_advanced_ws": 8817,
    "test_environment": 8819,
    "test_tls": 8820,
    "test_security_edge": 8821,
    "test_ws_limits": 8822,
    "test_sse_limits": 8823,
    "test_limits": 8824,
    "test_panics": 8825,
    "test_error_paths": 8826,
    "test_wildcard_routes": 8827,
    "test_json_booleans": 8828,
    "test_openapi_wildcards": 8829,
    "test_error_state": 8831,
    "test_timeout_bounds": 8832,
    "test_sanitizer_regressions": 8833,
    "test_template_security": 8834,
    "test_panic_isolation": 8835,
    "test_server_config": 8836,
    "test_cors_auto": 8837,
    "test_sse_security": 8838,
    "test_static_security": 8830,
    "test_docs_security": 8839,
    "test_request_id": 8840,
    "test_request_id_uuid": 8841,
    "test_route_limit_shared": 8842,
    "test_env_deadlock": 8843,
    "test_callback_panic": 8844,
    "test_route_schemas": 8845,
    "test_cron": 8846,
    "test_error_abort": 8847,
    "test_secure_cookies": 8848,
    "test_error_recovery_meta": 8849,
    "test_ws_connect_gate": 8850,
    "test_ws_route_identity": 8851,
}


# Modules whose server fixture blacklists 127.0.0.1 on purpose, so the
# readiness probe itself gets a 403. Only these may treat 403 as ready.
_DENY_LOOPBACK_MODULES = {
    "test_docs_security",
    "test_sse_security",
    "test_static_security",
}


def _port_for_module(module_name: str) -> int:
    short = module_name.split(".")[-1]
    return _MODULE_PORTS.get(short, 8899)


def _assert_port_free(port: int) -> None:
    # Prove the port is free before spawning the child, so a later
    # readiness response can only come from that child. Without this,
    # a stale server already listening on the port could answer the
    # probe (including with 403) while the child fails to bind.
    # SO_REUSEADDR keeps the proof honest against a live listener
    # (binding over an active listener still fails) while tolerating
    # TIME_WAIT sockets left by the previous test's server, which
    # would otherwise report the port as busy after a clean stop.
    # The previous server may also need a moment to release the
    # port, so retry briefly before failing.
    deadline = time.monotonic() + 5
    while True:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                sock.bind(("127.0.0.1", port))
                return
            except OSError as exc:
                if time.monotonic() >= deadline:
                    pytest.fail(
                        f"Port {port} is already in use before server start: {exc}"
                    )
        time.sleep(0.1)


@pytest.fixture(scope="session")
def ring_cmd():
    return os.environ.get("RING_CMD", "ring")


def _spawn_kwargs():
    # POSIX: a new session per server so teardown can signal the
    # whole group. Windows has no setsid/preexec_fn; a new process
    # group plus terminate()/kill() is the equivalent path below.
    if os.name == "nt":
        return {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    return {"preexec_fn": os.setsid}


def _signal_server(proc, force=False):
    # The signal constant is selected inside the platform branch:
    # SIGKILL does not exist on Windows, so evaluating it at a call
    # site would raise AttributeError before this helper runs.
    if os.name == "nt":
        if force:
            proc.kill()
        else:
            proc.terminate()
        return
    os.killpg(
        os.getpgid(proc.pid), signal.SIGKILL if force else signal.SIGTERM
    )


def _stop_server(proc):
    _signal_server(proc)
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        _signal_server(proc, force=True)
        proc.wait()


@pytest.fixture
def bolt_server(ring_cmd, request):
    module_name = request.module.__name__
    short_name = module_name.split(".")[-1]
    server_name = short_name.removeprefix("test_")
    server_file = os.path.join(SERVERS_DIR, f"{server_name}.ring")
    if not os.path.exists(server_file):
        pytest.skip(f"Server file not found: {server_file}")

    port = _port_for_module(module_name)
    _assert_port_free(port)
    env = os.environ.copy()
    env["BOLT_TEST_PORT"] = str(port)
    env["BOLT_TEST_DIR"] = TEST_DIR
    # Environment tests read HOME; Windows has no HOME by default.
    if os.name == "nt" and not env.get("HOME"):
        env["HOME"] = env.get("USERPROFILE", TEST_DIR)

    proc = subprocess.Popen(
        [ring_cmd, server_file],
        cwd=BOLT_ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        **_spawn_kwargs(),
    )

    base_url = f"http://127.0.0.1:{port}"
    use_tls = "tls" in short_name
    if use_tls:
        base_url = f"https://127.0.0.1:{port}"

    ctx = None
    if use_tls:
        ctx = ssl.create_default_context()
        ctx.load_verify_locations(os.path.join(TEST_DIR, "certs", "cert.pem"))
        ctx.check_hostname = False

    # 200 = normal. 403 counts as ready only for fixtures that
    # deliberately block the probe's own loopback address. The port
    # was proven free before spawn and the child must still be alive,
    # so the response is the child's, not a foreign listener's.
    ready_statuses = (200, 403) if short_name in _DENY_LOOPBACK_MODULES else (200,)
    started = False
    for _ in range(40):
        try:
            r = httpx.get(
                f"{base_url}/health", timeout=1, verify=ctx or True, trust_env=False
            )
            if r.status_code in ready_statuses:
                started = True
                break
        except (httpx.ConnectError, httpx.ReadTimeout):
            pass
        if proc.poll() is not None:
            out = proc.stdout.read().decode(errors="replace")
            err = proc.stderr.read().decode(errors="replace")
            pytest.fail(f"Server exited early:\nSTDOUT:\n{out}\nSTDERR:\n{err}")
        time.sleep(0.25)

    if not started:
        _signal_server(proc, force=True)
        pytest.fail(f"Server at {base_url} never became ready")

    if proc.poll() is not None:
        out = proc.stdout.read().decode(errors="replace")
        err = proc.stderr.read().decode(errors="replace")
        pytest.fail(
            f"Server exited after becoming ready:\nSTDOUT:\n{out}\nSTDERR:\n{err}"
        )

    yield base_url

    _stop_server(proc)


@pytest.fixture
def client(bolt_server):
    with httpx.Client(
        base_url=bolt_server, follow_redirects=False, trust_env=False
    ) as c:
        yield c


def unwrap(data):
    """Bolt's json() wraps responses in {"Ok": ...}. Unwrap for assertions."""
    if isinstance(data, dict) and "Ok" in data and len(data) == 1:
        return data["Ok"]
    return data
