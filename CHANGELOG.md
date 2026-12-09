# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking Changes

- **Base64 decode errors**: `base64Decode()`/`base64UrlDecode()` now raise on invalid input or non-UTF-8 output instead of returning an empty string. Callers that treated `""` as "bad input" must catch the error.
- **JWT verification now requires `exp`**: `jwt_verify()`/`jwt_decode()` reject correctly-signed tokens that lack an `exp` claim (previously accepted as never-expiring), validate `nbf`, and use an explicit 30s clock-skew leeway. Tokens produced by `jwt_encode()`/`jwt_encode_exp()` always include `exp` and are unaffected.
- **CSRF auto-verification covers all non-safe methods**: custom verbs (e.g. `PURGE`, `PROPFIND`) now require a valid CSRF token; only `GET`/`HEAD`/`OPTIONS`/`TRACE` are exempt. CSRF tokens dated more than 60s in the future are rejected.
- **Signed-cookie secrets must be ≥ 32 bytes**: `signCookie`/`verifyCookie` raise on shorter secrets instead of SHA-256-stretching them.
- **`.env` loading is pre-listen only**: `Env.loadEnv()`/`loadFile()`/`new Env()` raise after `bolt_listen` starts, like `setVar`.
- **Template autoescaping is on for every extension** (`.jinja2` and unknown extensions previously rendered unescaped), and `{% include %}` is confined to the template's directory.
- **Cookie defaults hardened**: `setCookie()`/`deleteCookie()` now send `HttpOnly; SameSite=Lax`, and `Secure` is appended automatically under TLS or `forceSecureCookies()` (use `setCookieEx()` to opt out).
- **`corsOrigin()` auto-enables CORS**; wildcard CORS is restricted to standard methods/headers instead of any-method/any-header.
- **WebSocket Origin check is exact-hostname**: subdomain origins are no longer accepted and an empty `Host` fails closed; WS client IPs now resolve through the proxy whitelist like HTTP.
- **Post-start configuration raises**: CSRF, proxy-whitelist, IP allow/deny, WebSocket connection limits, request timeout, session and cache setters refuse changes while the server is listening.
- **JWT default TTL**: `jwt_encode()` now applies a default 3600-second TTL when `expires_in` is omitted. Previously, omitting `expires_in` produced a token with no `exp` claim (never expires). Explicitly pass `expires_in` to control token lifetime. Explicit TTLs that are zero, negative, NaN, or infinite are now rejected with an error instead of saturating to 0 (immediate expiry).
- **CSRF query-string removed**: `_csrf` is no longer accepted via the GET query string. Tokens must be sent via the `X-CSRF-Token` header or the `_csrf` form field. Query-string CSRF tokens leak via server logs, browser history, and referrer headers.
- **AES ciphertext format change**: String keys (anything that is not a raw 32-byte key) are now stretched with Argon2id (m=19MiB, t=2, p=1) using a random 16-byte salt prepended to the output. Ciphertexts produced with string keys by older versions will not decrypt. Raw 32-byte keys continue to use the legacy `nonce || ciphertext` format. **Security limitation:** any 32-byte string key, including a 32-character password, is treated as a raw key and skips Argon2id, so it gets no KDF work factor. Use a randomly generated raw key or a longer/shorter password to ensure stretching applies. A future format version should stretch all string keys; the legacy raw-key format needs an explicit opt-in.
- **Bcrypt passwords are limited to 71 bytes**: `hash.bcrypt()` raises an error and `hash.verifyBcrypt()` never verifies (returns 0) for a password of 72 bytes or more, instead of silently truncating it. Accounts whose passwords are 72 bytes or longer, including accounts whose hashes were created by an older truncating implementation or imported from another system, cannot log in after the upgrade. Recovery is a password reset: the application must offer a reset flow (send a one-time reset token to the account's registered email address, or have an administrator reset the password in the admin console), and the user sets a new password of at most 71 bytes, or re-registers with Argon2. `verifyBcrypt()` answers 0 for an over-long password exactly like a wrong password, so the application cannot tell the two apart; do not rely on login failure to detect affected accounts, offer the reset flow to any user who reports that a previously working password no longer works.
- **WebSocket origin validation**: Origin check requires the exact host and effective port, not substring or hostname-only containment. `example.com` no longer matches `example.com.attacker.tld`, and `example.com:8443` no longer matches `example.com:443` (different origin).
- **`X-Request-Id` is now a process-tagged counter by default**: the global monotonic request counter prefixed with a 48-bit per-process tag (~50ns/req) replaces the per-request UUIDv4 (~262ns/req). Measured ~7–9% higher throughput than UUID mode in `wrk` testing on a contended 2-core box (the ~2% microbenchmark estimate was a lower bound); the gain is contention-dependent. IDs are unique per process (the counter resets to 1 on restart) and carry a 48-bit random process tag, so uniqueness across instances/restarts is probabilistic, not guaranteed. Call `requestIdUuid()` before listen to use UUIDv4 IDs instead. `$bolt.requestId()` always matches the header.
- **Numeric config upper bounds (u32::MAX)**: `rateLimit()`/`routeRateLimit()` now reject `max_requests` or `window_seconds` above 4294967295 - `2^32` previously truncated through the u32 quota cast and silently became a **1-request burst**; `sseMaxSubscribers()` rejects values above 4294967295 (previously saturated to `usize::MAX`, disabling the cap); `jwtEncodeExp()` rejects TTLs above 4294967295 seconds (~136 years), which previously overflowed the `exp` claim.

### Fixed (security - continued)

- **Upload symlink refusal at open time**: `file_save` now opens the target with `O_NOFOLLOW` on Unix (reparse-point check on Windows), so a symlink swapped in between the path check and the open is refused by the kernel instead of followed.
- **Upload hard-link refusal**: a target with multiple hard links is refused before truncation or writing on Unix and Windows, so an outside hard-linked name cannot be modified through the upload.
- **Template includes never follow symlinks**: includes are opened through a directory-fd walk (`openat` with `O_NOFOLLOW` per component) on Unix, so a symlink component inside an include path is refused even if swapped in after the confinement check. Platforms without `openat` now disable includes instead of using a check-then-open fallback.
- **OpenAPI schema refs are inline-safe**: local `$ref` pointers (including percent-encoded pointers and `$anchor`/`$id` fragments) are inlined into generated parameter/body/response schemas; unresolvable, cyclic, or over-budget expansions omit that schema instead of emitting a dangling reference, and exponential expansion is capped.
- **Callback panic boundary**: every Ring-facing callback is wrapped in `catch_unwind`; a Rust panic inside a callback becomes a Ring error instead of aborting the process.

- **Follow-up fixes**: `@use()` middleware now actually runs; `routeRateLimit()`/constraints apply to every route sharing a handler name (and raise if none matches); TLS refuses empty cert/key paths instead of serving plaintext; WebSocket Origin checks compare effective ports; IPv4-mapped IPv6 clients keep per-address rate keys and the global limiter aggregates IPv6 /64; cookies are percent-decoded again; invalid route patterns raise before listen (no Actix worker panic); CSRF secrets require 32 bytes; multipart limits refuse post-start changes; proxy CIDRs are validated at the setter; error-handler names are validated identifiers; Actix read timeout is capped at 60s; fractional config counts/TTLs are rejected; `rateLimit(0, …)` denies all; `free()` is idempotent; `datetime.diff` saturates; WS connect/disconnect handlers time out after 5s; CHANGELOG Origin claim corrected.

- **Error handlers now run during error handling**: the generated `ringvm_errorhandler` wrapper previously referenced the handler as a bare name (a Ring variable reference, R24), so `@error` only ever ran via the post-hoc fallback when a route produced no response. The handler is now called with parentheses, and Ring's stuck `lActiveError` flag is cleared before each dispatch (C shim; upstream Ring issue drafted). Effects: `cCatchError` inside `@error` now carries the ORIGINAL error (previously the wrapper's own R24); handler side effects are visible to code after the failing line; the handler runs even when the errored handler continues and responds.
- **JSON boolean markers are process-random**: raw user input equal to the old fixed `__JSON_TRUE__`/`__JSON_FALSE__` strings can no longer be coerced into booleans.
- **JWT claim validation**: `jwtEncode()` rejects invalid JSON claim data (previously silently encoded `{}`) and rejects caller-supplied registered claims (`exp`, `iat`, `nbf`, `aud`, `iss`) that would collide with encoder-added claims.
- **Unified access control**: static file routes, SSE streams, and the docs UI assets (`/docs/*`) now enforce IP allow/deny lists like ordinary routes (previously bypassed). Ring middleware still does not run for SSE/docs (documented).
- **CRLF injection rejected cleanly**: `setHeader()`/`redirect()` answer 400 on CR/LF/NUL in names/values/URLs instead of storing them and 500-ing at send time.
- **Log redaction extended**: compound keys (`access_token`, `refresh_token`, `id_token`, `client_secret`) and query-string secrets (`?code=`, `&api_key=`, ...) are redacted; surrounding query parameters are preserved.
- **Deterministic shutdown**: the VM thread is joined before `bolt_listen` returns (previously only on the NEXT listen), eliminating the stop-and-restart VM race; the `VmPtr` SAFETY invariant is documented.
- **Panic isolation is effective**: release profile uses `panic=unwind`, so `catch_unwind` around handler dispatch actually isolates handler panics (previously `panic=abort` made it dead code).
- **Rate limiter fail-closed**: single-CAS packed window+count state (no lost-increment race) and a configurable fail-closed cap (`setRateLimitCap`).
- **Input validation**: ports must be integers 1–65535 (no u16 wrap), statuses 200–599 (final responses only; 1xx and 600–999 are rejected), timeouts positive and ≤ 1 year (no Instant overflow).
- **Reentrancy-safe error raises**: no `ring_error!` fires while a lock guard or `&mut HttpServer` alias is live (Ring re-enters user bytecode synchronously via `ringvm_errorhandler`).
- **Argon2 KDF cache**: bounded (1024-entry) cache of derived keys avoids repeating Argon2id for legitimate re-decryption; does NOT mitigate random-salt floods - rate-limit endpoints decrypting untrusted input.
- **Session locks**: parking_lot (no poisoning) + atomic get-or-create (no lost writes under concurrency).
- **WebSocket/SSE lifecycle**: abort flag reset per event, abort-aware sends, atomic room/count removal, guaranteed Close frames, timed-out work skipped, SSE subscriber slots released on 404.
- **Handler-supplied response headers validated**: invalid header names/values in `ResponseBody::Bytes` responses and invalid `Set-Cookie` values are now dropped instead of turning into a 500 at send time; case-insensitive header comparison.
- **OpenAPI `$ref` inlining**: local `$ref` pointers in route schemas are inlined when generating the OpenAPI document (parameters, request bodies, and responses), so strict root-relative resolvers never meet a dangling `#/$defs/...` reference. Sibling keywords next to a `$ref` intersect with the referenced schema (emitted as `allOf` on collision) instead of overwriting it. References that cannot be resolved locally (external files, cycles) are omitted from the generated document, along with the schema that contained them; generation never fails over them.
- **OpenAPI `$ref` percent-decoding**: local `$ref` fragments in route schemas are percent-decoded before lookup when generating the OpenAPI document, so a reference like `#/$defs/a%20b` resolves to the `a b` definition and inlines instead of dangling. Runtime validation already handled these references correctly; only the generated document was wrong.
- **Upload writes are dirfd-anchored**: on Unix the destination is opened relative to the working-directory handle with `O_NOFOLLOW` on every component, closing the canonicalize-then-open race; a target with a trailing slash is rejected instead of overwriting a file.

### Performance

- **Per-route metadata (`Arc<RouteMeta>`)**: route constraints (with regexes precompiled), before/after middleware and rate limiters are precomputed once at listen time and carried with each request; the three per-request `routes` scans (route constraints, route rate limit, and the VM-thread middleware lookup) are gone, as is the regex-cache mutex lock per constrained param.
- **C-string-free VM calls**: Ring function calls go through a stack buffer with a direct FFI call instead of `CString::new` + `ring_vm_callfunction_str` per middleware/handler call (Ring lowercases the name in place, so the mutable buffer is valid).
- **Lazy request context**: headers are stored as the (cheap, case-insensitive) `HeaderMap` clone instead of a `HashMap<String, String>`; query strings are parsed lazily via `OnceLock`; `$bolt.cookie()` scans the raw `Cookie` header instead of building the cookie map; the resolved client IP is cached per request; the `X-Forwarded-For` walk uses pre-parsed networks instead of re-parsing CIDRs per hop.
- **Fail-fast rate limiting**: route rate limiting now runs before body buffering; per-route keyed limiters (IPv6 keys aggregated by `/64`) replace the single global IP map.
- **Route limiter hygiene**: route limiters are trimmed with `retain_recent()` every 5 minutes with a hard fail-closed cap of 100,000 keys.
- **Config bounds hardened**: `bodyLimit`, multipart field count/size limits, `sessionCapacity`/`sessionTTL`, `cacheCapacity`/`cacheTTL`, `wsMaxConnections`/`wsMaxPerIp`, `wsMessageRateLimit`, and `cacheSet` TTL reject non-finite values and values above `u32::MAX` instead of saturating (rejects `Infinity`, `NaN`, negative, and huge numbers; the TTL cap prevents `Instant` overflow).

### Added

#### Server Core

- **Per-route JSON Schemas**: `schema()` validates the JSON request body at runtime (400 with `{"error":"validation failed","details":[...]}` on failure, handler not called), `schemaParams()` validates merged path and query parameters, and `schemaResponse()` documents a response. All three feed the generated OpenAPI document (requestBody, parameters, responses). Schemas are checked at registration, and a schema that does not compile fails server start. Routes without schemas are unchanged. Repeated query values are validated in every combination of one value per repeated key, up to 256 combinations per request; a request past that cap fails closed with 400 (`too many combinations of repeated query parameter values to validate (limit 256)`) instead of being partially checked.
- **Built-in scheduler**: `every(seconds, handler)` and `cron(name, seconds, handler)` register interval jobs that run on the VM thread; `cancelJob()`, `removeJob()`, and `listJobs()` manage them at runtime. Job errors are recorded per job and never crash the server.
- Initial server framework with routing, middleware, WebSocket, SSE, caching, sessions, CSRF protection, and OpenAPI spec generation.
- Default homepage route that renders a styled HTML page displaying Bolt name, version, description, and all registered routes. Skipped if `/` is already defined.
- Support for custom HTTP methods in route registration.
- Wildcard / catch-all route segments: `*name` (named, accessible via `$bolt.param`) and `*` (anonymous) as the last path segment, mapped to actix `{name:.*}` / `{_:.*}`.
- JSON boolean support: `jsonTrue()`, `jsonFalse()`, `jsonIsTrue()`, `jsonIsFalse()`, `jsonToBool()`. Booleans now round-trip correctly through encode/decode using sentinel strings.
- `index.html` resolution for static file routes.
- Platform-specific guidance for port-in-use errors.
- Template fuel limits via minijinja fuel feature (100k instruction cap on template rendering).
- Raw request URI exposed via `bolt_req_uri` and `uri` field on `RequestContext`, distinct from the matched route pattern.
- WebSocket close frame with optional code and reason fields forwarded to actix-ws close frames.
- Support for multiple TLS private key formats - tries PKCS#8, RSA (PKCS#1), and EC (SEC1) in sequence.
- `bolt_escape_js_dq` for escaping JavaScript in double-quoted string contexts (complements `bolt_escape_js` for single-quoted contexts).
- Default `ringvm_errorhandler` registered when no `@error()` handler is set, preventing Ring runtime errors from killing the server process. Unhandled errors return 500 Internal Server Error instead of crashing.
- VM thread handle stored in `VM_THREAD` and joined on next `bolt_listen` to prevent two threads racing on the same non-thread-safe Ring VM.
- `Done(None)` (handler error, VM alive) now returns 500 Internal Server Error; `ChannelDown` (VM thread gone) returns 503 Service Unavailable - previously both returned 503.
- Request timeout via `tokio::time::timeout` around VM send+response_wait, returning 504 Gateway Timeout on deadline expiry.

#### Security

- Context-aware HTML escape functions using the `html_escape` crate: `bolt_escape_html`, `bolt_escape_attr`, `bolt_escape_js`, `bolt_escape_url`.
- Input size limits on base64 decode (16 MiB) and JSON nesting depth (128).
- Environment variable mutation prevention after server start via `bolt_env_set`; allowlist restrictions removed from `bolt_env_get`.
- Minimum 32-byte JWT secrets enforced with required `exp` claim.
- Rate limit parameter validation with atomic CAS for window reset.
- WebSocket origin validation with IP whitelist/blacklist enforcement; bounded channels with `try_send`.
- Path traversal, absolute path, and NUL byte rejection in uploads, templates, and `respond_file`.
- Auto-escaping enabled in minijinja templates.
- SSE event name and log message sanitization (control characters stripped).
- Unicode-aware length validation in `bolt_validate_length`; non-finite numeric values rejected.
- Default `Content-Type` set to `text/plain`; headers preserved across `respond_redirect`, `respond_file`, and `respond_status`.
- Session IDs signed with HMAC-SHA256 to prevent fixation attacks; `__Host-` prefixed session cookies over TLS; `force_secure_cookies` option and proper session clear.
- Multipart field count and per-field size limits.
- Security headers: `X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`, `Permissions-Policy`, HSTS over TLS.
- Canonicalized static file paths to prevent symlink directory traversal.
- Error propagation replacing `process::exit` in `bolt_listen`; `Result` return from `run_server`.
- Actix payload limit (100 MiB) and template cache limit (1000 entries).
- After-middleware skipped when request is already aborted.
- Error handler and middleware target route name validation.
- Thread-safe session access via `Arc<Mutex<HashMap>>`; silent error returns replaced with proper `ring_error!` messages.
- PBKDF2-HMAC-SHA256 (600k iterations) for AES-GCM key derivation.
- Full SHA-256 HMAC for CSRF tokens instead of truncated 16-char signature; `SameSite=Lax` and conditional `Secure` flags on session cookies.
- `bolt_session_regenerate` to prevent session fixation attacks.
- Panic safety via `catch_unwind` wrapping request handler execution; poisoned `RwLock` recovery in template cache.
- `body_size_limit` made thread-safe via `Arc<AtomicUsize>`.
- Per-instance CSRF secret storage replacing global `OnceLock`, enabling independent server configurations.
- AES key handling: SHA-256 hash keys that are not exactly 32 bytes instead of silently truncating.
- Middleware abort support so before-handlers can short-circuit request processing when a response is already set.
- Cache and session data preserved across server restarts by migrating entries to new cache instances.
- Early log skip when logging is disabled.
- WebSocket text messages no longer trimmed, preserving original payload.
- Middleware abort support for before-handler short-circuiting.
- Email/URL validation regexes hardened against consecutive dots, authority `@`, and length limits.
- Strict UTF-8 for base64 decode results; `f64`→`i64` overflow boundary fixed.
- Atomic session regeneration via remove+insert instead of get+insert+invalidate.
- SSE `id`/`retry` fields added; PII redaction in logs; full 32-byte ETag hashes.
- Regex cache lock scope narrowed in constraint checking.
- `keep_alive` separated from `client_request_timeout`.
- User OpenAPI spec sanitized (servers/externalDocs stripped, descriptions escaped).
- Template cache mtime precision improved from seconds to milliseconds.
- Constant-time CSRF verification via the `subtle` crate, replacing direct string equality checks.
- Rate limiting refactored from global `AtomicU64` counters to per-client `DashMap<IpRateEntry>` tracking.
- Request query and form field types changed from `HashMap<String, String>` to `HashMap<String, Vec<String>>` for multi-value support.
- Session cookies hardened with HMAC-signed session IDs, `__Host-` prefix conditional on TLS, and `SameSite=Lax`.
- Per-route SSE subscriber caps via `DashMap<String, usize>` with automatic decrement on `SseStream` drop.
- OpenAPI endpoint gated behind IP allowlist/blacklist.
- `bolt_force_secure_cookies` for enforcing secure session cookies.
- `bolt_ws_dropped_count` metric for WebSocket backpressure monitoring.
- `valid_jwt_ttl` rejects zero, negative, NaN, and infinite TTL values.
- `valid_env_pair` rejects `=` and NUL bytes in env keys and NUL bytes in env values before calling `std::env::set_var` (prevents panic under `panic=abort`).
- Upload index validation rejects non-finite or sub-1.0 values before integer conversion (prevents saturation to index 0).
- Per-route rate-limit window validation: `window_seconds` must be strictly positive (prevents division-by-zero in quota period calculation).
- Request timeout rejection of non-positive or non-finite milliseconds in `bolt_set_timeout`.
- Rate limit map hard cap at 200,000 IPs with fail-open behavior under distributed flood; warns once when cap is reached, re-arms after cleanup.
- Log redaction regex hardened: multi-token quantifier replaced with single-token match to prevent log-line erasure; chained auth schemes (`Bearer token: ...`) handled correctly.
- JSON boolean sentinel escaping: literal strings equal to `__JSON_TRUE__`/`__JSON_FALSE__` are backslash-prefixed on decode and unescaped on encode, so they round-trip as strings instead of being coerced to booleans.
- Datetime format validation: invalid `strftime` patterns return 0 instead of panicking; timezone offset directives (`%z`, `%:z`, `%::z`, `%:::z`, `%#z`) detected via parsed items, with `%%` escapes honored; `datetime_parse` normalizes offset-aware inputs to UTC.
- `add_days`/`add_hours` use `checked_add_signed` to prevent silent overflow on extreme inputs.
- SSE `data` field splitting now handles bare `\r` (CR without LF) to prevent raw CR injection into the wire format.
- WebSocket close frame forwarded with `code: None, reason: None` on `AggregatedMessage::Close` (previously silently dropped).

#### WebSocket

- Global and per-IP connection limits with per-client message rate limiting.
- `AggregatedMessageStream` for continuation frames; ping/pong handling; close handshake.
- Fire-and-forget `on_message` via `try_send`; VM priority drain (HTTP backlog before WS backlog).
- `wsEventAbort()` support for cancelling events from before middleware.
- WebSocket origin validation with IP whitelist/blacklist enforcement; bounded channels.
- WS drop counter for backpressure monitoring.
- WebSocket client existence validated before room join operations.
- Rate limiter guarded against empty client IP strings.
- H1 half-closed connections disabled; `peer_addr` defaults to empty string instead of `"unknown"`.
- Per-IP WebSocket connection quotas and per-client message throttling exposed to the Ring API.
- `$bolt_last_route` now correctly assigned in WebSocket route registration.

#### SSE

- Subscriber-side param filtering with subset matching.
- `sseMaxSubscribers()` for per-route subscriber caps with 503 fallback.
- Broadcast functions accept Ring list directly (no manual JSON encoding): `sseBroadcastParams` and `sseBroadcastEventParams`.
- SSE `id`/`retry` fields added.
- Per-route SSE subscriber caps via `DashMap` with automatic decrement on drop.
- `bolt_sse_filter_params` for optional SSE subscriber parameter filtering.

#### Ring API

- `$bolt.bodyBase64()` for binary-safe request body access (base64-encoded, no UTF-8 lossy conversion).
- `$bolt.uri()` returning the actual request path with query string, distinct from `$bolt.path()` which yields the matched route pattern.
- `$bolt.queryAll()` and `$bolt.formFieldAll()` for retrieving all values of multi-valued parameters.
- `$bolt.csrfAutoVerify()` for automatic CSRF token verification on state-changing HTTP methods.
- `$bolt.regenerateSession()` for session ID rotation after authentication or privilege changes.
- `$bolt.forceSecureCookies()` exposed to enforce secure session cookies; accepts an explicit enabled flag.
- WS drop count and SSE param filter APIs exposed.
- `ring_list_to_json` exposed as a public FFI helper for converting Ring lists to JSON strings.
- Native ring lists accepted as input in JWT encode and JSON respond functions.
- Native ring lists accepted for template data instead of JSON strings.

#### Sanitize Class

- `escapeHtmlBody`, `escapeAttr`, `escapeJs`, `escapeUrl` methods exposing low-level context-specific encoding routines for HTML body, attribute, JavaScript, and URL contexts.

#### OpenAPI

- Path parameters extracted from route paths (e.g., `/users/{id}/posts/{pid}`) and emitted as required path parameters in the generated spec.
- User-provided `servers`/`externalDocs` stripped from spec; descriptions escaped.

#### Package & Build

- Main entry point with styled ASCII banner displaying package metadata, version, description, author credit, and GitHub URL.
- Package manifest defining version 1.0.0, cross-platform native library targets, Rust source module listings, and setup/remove/run commands.
- Example scripts and documentation files included in the distribution manifest.
- Package list loaded before `bolt.ring` during initialization.

#### CI/CD

- Cross-platform compilation and artifact publishing for Alpine (musl), FreeBSD, macOS, Ubuntu, and Windows across amd64, arm64, and i386 architectures.
- GitHub Actions workflow for Hugo documentation site deployment to GitHub Pages.
- Deployment restricted to `docs/site` path changes.
- Library update job trigger relaxed to run on all non-cancelled events regardless of branch.

#### Examples

- Intermediate tutorial suite (examples 07–19) covering cookie/session management, middleware, file uploads, template rendering, form handling, error pages, route grouping, OpenAPI docs, logging, input validation, and environment variables.
- Advanced tutorial suite (examples 20–43) covering WebSocket, SSE, JWT authentication, CORS, CSRF, TLS/HTTPS, route constraints, compression, caching, JSON Schema validation, password hashing, AES encryption, HTML sanitization, and custom OpenAPI specs.

#### Tests

- Comprehensive integration test suite with 25+ pytest modules, 27+ Ring server fixtures, TLS certificates, and per-module port allocation covering HTTP methods, routing, middleware, security, caching, WebSocket, SSE, uploads, and edge cases.
- Integration tests for wildcard/catch-all routes (`test_wildcard_routes`): named and anonymous wildcard matching, param extraction, docs endpoints surviving catch-alls, and OpenAPI path-param emission for wildcard segments (`test_openapi_wildcards`).
- Integration tests for JSON boolean sentinels (`test_json_booleans`): real boolean encoding, predicate helpers on both branches, and encode/decode round-trip.

#### Documentation Site

- Hextra-powered Hugo documentation site with three sections (Getting Started, Guides, API Reference) spanning 60+ pages covering routing, middleware, authentication, WebSocket, SSE, caching, security, templates, and utility classes.
- Custom CSS for benchmark tables, dark-mode support, Tailwind build output, favicon set, Hugo layouts/shortcodes, and a homepage with hero section and feature grid.

#### Documentation

- Comprehensive API reference (`docs/API.md`) and usage guide (`docs/USAGE.md`).
- `$bolt.uri()` endpoint documentation with refined `$bolt.path()` examples showing route pattern output vs resolved paths.
- `$bolt.bodyBase64()` reference with clarification that `$bolt.body()` replaces non-UTF-8 bytes with U+FFFD replacement characters.
- `queryAll()`, `formFieldAll()`, `csrfAutoVerify()`, `sseMaxSubscribers()` reference docs; per-IP rate limiting clarified; ReDoS protection documented with `size_limit` and `dfa_size_limit`.
- Secure cookie behavior, WS drop counter, and SSE param filter documentation.
- WebSocket quotas, SSE param filters, and event abort reference documentation.
- `regenerateSession()` usage documented across API reference, sessions reference, and cookies-sessions guide.
- Context-specific escaping methods documented for html, attr, js, and url contexts.
- CSRF and basic auth examples updated to match the new session-bound CSRF token API and corrected `basicAuthEncode` output.
- Compression algorithm references updated from deflate to brotli.
- Benchmark results updated with dedicated server results (AMD Ryzen 9 9950X, 32 CPUs, 128 GiB RAM, Ubuntu 26.04); revised test configuration (16 threads, 1000 connections, 30s duration), added Flask, reordered by throughput, and recalculated all ratios.
- Ring version requirement updated to 1.27.
- Basic usage examples added: hello world, HTTP methods, route params, request/response, JSON API, and static files.
- README updated with badges, feature catalog, framework comparison benchmarks, and Express.js-style quick start snippets.
- Note added about final development stages.
- Rust doc comments standardized across server and core modules (unicode arrows, return type annotations).

### Changed

#### Style

- Hash comments replaced with double-slash comments in utility scripts (`src/utils/color.ring`, `install.ring`, `uninstall.ring`).

#### Server

- Custom destructor removed in favor of unmanaged pointer (`Box::into_raw`/`from_raw`) for `HttpServer`.
- Server fields renamed to idiomatic names with legacy aliases for backward compatibility.
- Dead code removed: unused `HTTP_REQUEST_TYPE`/`HTTP_RESPONSE_TYPE` identifiers, unused `methods`/`headers` fields from `CorsConfig`, unused `sse_shutdown_tx` channel, query extractor from route handlers.
- Duplicated SSE params parsing extracted into `extract_sse_params` helper; duplicated file-to-list conversion extracted into `add_file_to_list!` macro.
- `MAX_TEMPLATE_CACHE` hoisted to module level; `expire_after_update` delegates to `expire_after_create` in cache expiry.
- Redundant JSON encoding removed in response and JWT helpers on the Ring side.
- Intermediate `bolt_json_encode` call eliminated in `render`, `renderFile`, and `renderTemplate` - native Rust layer now accepts ring lists directly.
- Form body parsing and header normalization restructured: `form_urlencoded` crate added for `application/x-www-form-urlencoded` decoding; header keys lowercased at collection time for O(1) lookup; session cookie construction delegates to the `cookie` crate parser.
- Unused `request_id` variable removed from test setup.
- `process::exit` replaced with error propagation in `bolt_listen`; `run_server` returns `Result`.
- After-middleware skipped when request is aborted.
- Error handler and middleware target route names validated.
- CORS config simplified: wildcard origin (`*`) treated as allow-any.
- `wsRouteBefore`/`wsRouteAfter` removed in favor of unified `routeBefore`/`routeAfter` with `(handler_name, middleware)` tuples for WS routes.
- IP allow/deny check moved before body buffering (cheap rejection of forbidden IPs).
- Cookie priority: `__Host-BOLTSESSION` preferred over `BOLTSESSION`.

#### Performance

- Manual TTL tracking and background cleanup thread (60-second polling) eliminated by leveraging moka's built-in `Expiry` trait with `BoltCacheExpiry` struct.
- Template cache mtime precision improved from seconds to milliseconds.

### Fixed

- Ring runtime errors (e.g., `0 + "abc"` type errors) no longer kill the server process when no `@error()` handler is registered.
- VM thread handle not joined on server restart (could race on the same non-thread-safe Ring VM).
- WebSocket origin validation bypass via domain suffix tricks (`example.com.attacker.tld`).
- Rate-limit division-by-zero when `window_seconds` was 0 (quota period calculation).
- `std::env::set_var` panic on keys containing `=` or NUL bytes (fatal under `panic=abort`).
- Upload index saturation to 0 on NaN/negative input (could return wrong file).
- SSE raw CR injection via bare `\r` in data field.
- JWT immediate-expiry tokens from NaN/negative `expires_in` saturating to 0 via float→u64 cast.
- Datetime overflow on extreme `add_days`/`add_hours` inputs (silent wraparound to wrong timestamps).
- Email validation regex now allows dots in local part but rejects consecutive dots (`..`).
- JSON sentinel strings (`__JSON_TRUE__`/`__JSON_FALSE__`) now round-trip correctly through decode→encode instead of being coerced to booleans.
- Race conditions in WebSocket connection counting - global and per-IP counters now increment before handshake and roll back on failure.
- Per-client rate limiting now correctly uses the request handle instead of a global check.
- IO protocol errors handled silently in the WebSocket message loop.
- Rate limit interval integer division fixed (caused panic at rates >1000/sec); now uses microseconds with `.max(1)`.
- Deprecated `from_slice` calls updated to `from` in aes-gcm constructors.
- Non-32-byte AES keys SHA-256 hashed instead of silently truncated.
- PBKDF2-HMAC-SHA256 replaced with SHA-256 digest for non-32-byte AES keys; `pbkdf2` dependency removed.
- `ring_list_to_json` errors now properly propagated in JWT encoding, JSON response, and template rendering paths.
- JWT `exp` claim made optional instead of required.
- `bolt_force_secure_cookies` updated to accept an explicit enabled flag.
- NUL byte injection prevention: file paths validated in `fileSave`, `sendFile`, `sendFileAs`, and `renderFile` methods; returns error status when NUL bytes detected.
- Catch-all routes (`/*`, `/*name`) are now registered after framework endpoints and static file mounts, so they no longer shadow `/docs`, `/openapi.json`, or static files. Known limitation: plain leading params (e.g. `/:id`) still shadow docs endpoints. Covered by Rust unit tests and `test_wildcard_routes`.
- File upload switched from `create_new` to `create` + `truncate` to allow overwriting existing files.
- Cache expiry fallback behavior corrected; header key casing preserved.
- JSON encoding returns errors on depth limit exceeded.
- `.env` file loading returns an error on failure instead of silently ignoring.
- Missing `ws_message_rate_limit` and `proxy_whitelist` fields added to server test fixture.
- Form field added to request struct initializations in tests.
- CORS config tests aligned with simplified struct fields.

### Removed

- Axum and Ring HTTPLib entries from benchmark comparisons.
- `forceSecureCookies` setter - replaced by automatic TLS-aware Secure cookie handling.
- Allowlist restrictions on `bolt_env_get`.
