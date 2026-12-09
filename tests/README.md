# Bolt Tests

Integration test suite for the Bolt framework. Each test module spawns a real
Ring server (from `servers/`) and exercises it over HTTP with `httpx`.

## Layout

```
├── conftest.py          # fixtures: server lifecycle, per-module ports, TLS
├── pytest.ini
├── requirements.txt
├── certs/               # self-signed TLS certificates for HTTPS tests
├── static_test/         # static file assets
├── templates/           # minijinja templates for rendering tests
├── servers/             # Ring server fixtures (one per test module)
└── test_*.py            # pytest modules
```

## Running

From this directory (`tests/`):

```bash
pip install -r requirements.txt
python -m pytest
```

Run a single module:

```bash
python -m pytest test_wildcard_routes.py
```

The `ring` command must be on `PATH` (override with `RING_CMD`). Each module
gets its own port (`8801`–`8829`, see `_MODULE_PORTS` in `conftest.py`), so
modules can run in parallel; servers are health-checked via `GET /health`
before tests start.

## Running from a bare clone

The suite does not run from a fresh checkout without setup. The servers `load "bolt.ring"`, and the native library must be
loadable by the Ring binary:

1. Build the Rust library:

   ```bash
   cd src/rust_src
   RING=/path/to/ring cargo build --release
   cd ../..
   ```

   `RING` must point at a Ring source tree (build.rs needs its headers).
   The last line returns the shell to the repository root; the steps
   below assume you are there.

2. Make `load "bolt.ring"` resolve. Either install the package into Ring's
   load path (ringpm-style: a `bolt` folder in Ring's `load` directory
   containing `package.ring`, `src/bolt.ring`, and a `loadlib` call for the
   built library), or point `RING_LOAD` at a directory laid out the same
   way.

3. From the repository root, put the Ring shared library and the built
   Bolt library on `LD_LIBRARY_PATH`:

   ```bash
   export LD_LIBRARY_PATH=/path/to/ring/lib:$PWD/src/rust_src/target/release
   ```

   `cargo test` needs the same `LD_LIBRARY_PATH` and `RING` (build.rs
   panics when `RING` is unset; the unit tests link against `libring`).

4. Unset proxy variables (`http_proxy`, `https_proxy`, `HTTP_PROXY`,
   `HTTPS_PROXY`) if your environment sets them: they break `httpx` URL
   parsing against the local test servers.

Then `cd tests` and run `python -m pytest` as above.

## Writing a Test

1. Add a fixture `servers/<name>.ring` that reads `BOLT_TEST_PORT`,
   registers `@get("/health")`, and exposes the routes under test.
2. Add `test_<name>.py` using the `client` fixture (an `httpx.Client`
   bound to the server) and `unwrap()` to strip Bolt's `{"Ok": ...}` wrapper.
3. Register the module's port in `_MODULE_PORTS` in `conftest.py`.

## Coverage

HTTP methods, routing (params, constraints, prefixes, wildcard/catch-all
segments), middleware, responses, cookies/sessions, auth (JWT, basic),
caching, WebSocket, SSE, uploads, TLS, OpenAPI spec generation, security
(NUL-byte validation, path traversal, limits), environment, logging, panics,
and JSON utilities (booleans, schema validation, templates).
