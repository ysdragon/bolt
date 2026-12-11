# Bolt API Reference

Complete API documentation for the Bolt framework.

**String semantics at the Rust boundary:** Ring strings passed to
`bolt_*` functions are treated as NUL-terminated UTF-8. An embedded NUL
truncates the string at that byte before Bolt sees it, so path and template
validators observe only the prefix; never build a path from an untrusted
Ring string. Invalid UTF-8 yields an empty string.

**Server lifecycle:** `new Bolt()` allocates a server object; `bolt_listen`
blocks until shutdown. After it returns, `$bolt.free()` releases the object
(calling it more than once is safe; never while running). The low-level
`bolt_free(cpointer)` does not null the caller's cpointer, so call that
exactly once. One server per process is the typical pattern, so omitting
`free()` leaks only a bounded allocation.

## Table of Contents

- [Server Configuration](#server-configuration)
- [Routing](#routing)
- [Route Modifiers](#route-modifiers)
- [Middleware](#middleware)
- [Request](#request)
- [Response](#response)
- [Headers](#headers)
- [Cookies](#cookies)
- [Sessions](#sessions)
- [File Uploads](#file-uploads)
- [JSON](#json)
- [Templates](#templates)
- [Caching](#caching)
- [WebSocket](#websocket)
- [Server-Sent Events](#server-sent-events)
- [Authentication](#authentication)
- [Security](#security)
- [CORS](#cors)
- [Rate Limiting](#rate-limiting)
- [Validation](#validation)
- [Scheduler](#scheduler)
- [Utilities](#utilities)
- [Health](#health)
- [OpenAPI Documentation](#openapi-documentation)
- [Logging](#logging)
- [Server Control](#server-control)
- [Env Class](#env-class)
- [Hash Class](#hash-class)
- [Validate Class](#validate-class)
- [Crypto Class](#crypto-class)
- [DateTime Class](#datetime-class)
- [Sanitize Class](#sanitize-class)
- [Complete Example](#complete-example)
- [Low-Level Function Index](#low-level-function-index)

---

## Defaults

Security-relevant defaults. Change them explicitly where noted.

| Setting | Default | Notes |
|---|---|---|
| Body size limit | 50 MiB | `setBodyLimit(bytes)` |
| Request timeout | 30 s | `setTimeout(ms)` handler deadline; 504 on expiry; positive, ≤ 1 year; Actix read timeout follows it, capped at 60 s |
| Session TTL | 300 s absolute | `setSessionTTL(secs)`; reads do NOT extend it |
| CSRF auto-verify | off | enable with `csrfAutoVerify()` after `enableCsrf(secret)`; covers all non-safe methods incl. custom verbs |
| Cookies | `HttpOnly; SameSite=Lax` | `Secure` added automatically under TLS or `forceSecureCookies()`; `setCookieEx()` to opt out |
| JWT | `exp` required on verify | `jwtEncode()` defaults to 3600 s TTL; registered claims (`exp/iat/nbf/aud/iss`) rejected in caller data |
| JSON booleans | process-random markers | raw `__JSON_TRUE__`/`__JSON_FALSE__` input stays a string |
| Rate limiting | process-wide | config/state shared across all servers in one process; fail-closed at the cap |
| Request ID | per-process counter | `X-Request-Id` = 12-hex process tag + monotonic counter (~50ns); `requestIdUuid()` opts into global UUIDv4 (~262ns) |
| Error handling | continue + 500 | Ring runtime errors call `@error` during error handling (`cCatchError` = original error), then execution continues after the failing line; no response → 500 |

Framework endpoints and access control:

- `/docs`, `/docs/*`, `/openapi.json` honor IP allow/deny lists. Ring
  `@before`/`@after` middleware does **not** run for them.
- SSE streams honor IP allow/deny lists. Ring middleware does **not** run
  for the stream itself (documented opt-out).
- Static file routes honor IP allow/deny lists, hide dotfiles, serve
  `index.html`, and are confined to the configured directory (canonicalized).
- WebSocket connections enforce exact-hostname **and port** Origin checks and IP lists.

## Server Configuration

### Attributes

```ring
port = 3000              # Server port (default: 3000)
host = "0.0.0.0"         # Bind address (default: "0.0.0.0")
```

### setPort(nValue)
Set the server port.

```ring
setPort(8080)
```

### setHost(cValue)
Set the bind address.

```ring
setHost("127.0.0.1")
```

### setTimeout(nMs)
Set the request handler deadline in milliseconds. Must be a positive, finite number; zero, negative, NaN, or infinite values are rejected. Actix's request-read timeout follows this value but is capped at 60 seconds, so a large handler deadline does not let slow clients pin workers.

```ring
setTimeout(30000)  # 30 seconds
```

**Default:** 30,000ms (30 seconds)

### setBodyLimit(nBytes)
Set maximum request body size in bytes.

```ring
setBodyLimit(50 * 1024 * 1024)  # 50MB
```

**Default:** 52,428,800 bytes (50MB). `nBytes` must be 0–4294967295; out-of-range values raise.

The limit is enforced before the body is buffered, so rejected clients fail fast.

### forceSecureCookies()
Force the `Secure` flag on session cookies even without TLS. Useful behind a TLS-terminating proxy.

```ring
forceSecureCookies()
```

### setSessionCapacity(nMaxEntries)
Set maximum number of session entries.

```ring
setSessionCapacity(50000)  # 50,000 entries
```

**Default:** 10,000 entries. `nMaxEntries` must be 0–4294967295; out-of-range values raise.

### setSessionTTL(nSeconds)
Set session time-to-live in seconds. `nSeconds` must be 0–4294967295; out-of-range values raise.

```ring
setSessionTTL(3600)  # 1 hour
```

**Default:** 300 seconds (5 minutes)

### setCacheCapacity(nCapacity)
Set maximum number of cache entries. `nCapacity` must be 0–4294967295; out-of-range values raise.

```ring
setCacheCapacity(50000)  # 50,000 entries
```

**Default:** 10,000 entries

### setCacheTTL(nSeconds)
Set default cache time-to-live in seconds. `nSeconds` must be 0–4294967295; out-of-range values raise (the TTL is stored as an `Instant` delta, so values that overflow it are rejected).

```ring
setCacheTTL(600)  # 10 minutes
```

**Default:** 300 seconds (5 minutes)

### setMultipartFieldCountLimit(nMaxFields)
Set the maximum number of multipart form fields per request. `nMaxFields` must be 0–4294967295; out-of-range values raise.

```ring
setMultipartFieldCountLimit(500)
```

**Default:** 1,000 fields

### setMultipartFieldSizeLimit(nBytes)
Set the maximum size of a single multipart form field in bytes. `nBytes` must be 0–4294967295; out-of-range values raise.

```ring
setMultipartFieldSizeLimit(5 * 1024 * 1024)  # 5MB per field
```

**Default:** 10,485,760 bytes (10MB)

### enableTls(cCertPath, cKeyPath)
Enable HTTPS with TLS certificates.

```ring
enableTls("cert.pem", "key.pem")
```

### enableCompression() / disableCompression()
Enable or disable response compression (brotli/gzip). Call before listen; calling after the server has started raises an error.

```ring
enableCompression()
```

### enableLogging() / disableLogging()
Enable or disable request logging.

```ring
enableLogging()
```

---

## Routing

### @get(cPath, fHandler)
Register a GET route.

```ring
@get("/users", func {
    $bolt.json([:users = []])
})
```

### @post(cPath, fHandler)
Register a POST route.

```ring
@post("/users", func {
    data = $bolt.jsonBody()
    $bolt.jsonWithStatus(201, [:created = true])
})
```

### @put(cPath, fHandler)
Register a PUT route.

```ring
@put("/users/:id", func {
    $bolt.json([:updated = $bolt.param("id")])
})
```

### @delete(cPath, fHandler)
Register a DELETE route.

```ring
@delete("/users/:id", func {
    $bolt.sendStatus(204)
})
```

### @patch(cPath, fHandler)
Register a PATCH route.

```ring
@patch("/users/:id", func {
    $bolt.json([:patched = true])
})
```

### @head(cPath, fHandler)
Register a HEAD route.

```ring
@head("/health", func {
    $bolt.sendStatus(200)
})
```

### @options(cPath, fHandler)
Register an OPTIONS route.

```ring
@options("/api", func {
    $bolt.setHeader("Allow", "GET, POST, PUT, DELETE")
    $bolt.sendStatus(200)
})
```

### @route(cMethod, cPath, fHandler)
Register a route with custom HTTP method.

```ring
@route("CUSTOM", "/path", func {
    $bolt.send("Custom method")
})
```

### Wildcard / Catch-All Routes

A `*` segment matches the rest of the URL path (including `/`), enabling
catch-all routes such as SPA fallbacks, proxies, or custom 404 handlers.

```ring
# Named wildcard - capture the matched tail
@get("/files/*path", func {
    # /files/a/b/c.txt → path = "a/b/c.txt"
    $bolt.json([:path = $bolt.param("path")])
})

# Anonymous wildcard - match anything, no param captured
@get("/*", func {
    $bolt.html(renderTemplate("index.html"))
})
```

A wildcard must be the **last** segment. Named wildcards (`*path`) are
accessible via `$bolt.param("path")`; anonymous wildcards (`*`) are not
exposed as a parameter.

### addRoute(cMethod, cPath, fHandler)
Register a route (used internally by `@route` and the method-specific helpers).

### @static(cUrlPath, cDirPath)
Serve static files from a directory.

```ring
@static("/public", "./static")
@static("/assets", "/var/www/assets")
```

### @error(fHandler)
Register a global error handler.

```ring
@error(func {
    $bolt.serverError("Something went wrong")
})
```

Every Ring-facing callback also runs behind a panic boundary: if Rust code inside a callback panics, the panic is caught, logged to stderr as `[bolt] internal error in Ring callback: ...`, and reported to the VM as a Ring `internal error` instead of unwinding through the VM and aborting the process. A handler that hits this path behaves like any other Ring runtime error (the `@error` handler runs, and a request with no response gets 500).

---

## Route Modifiers

Route modifiers act on the last route registered on the server in this
process. A failed registration leaves the target untouched, and a
registration that is not an HTTP app route clears it, except `@ws` with
a message handler: after `@static`, `@sse`, or `enableDocs()` every
modifier is skipped, because there is no route to modify. After `@ws`
with a message handler, `before()` and `after()` target that
WebSocket route only, matched by its path as well as its message
handler, so sharing a message handler across routes does not spread
the middleware to the earlier routes, while `where()`, `whereAll()`,
`routeRateLimit()`, and the schema modifiers (`describe()`, `tag()`,
`schema()`, `schemaParams()`, `schemaResponse()`) are skipped. A `@ws`
without a message handler clears the target. Only one
live server per process is supported, so the last-route target is kept
in process state, not per server instance.

Routes that share a named HTTP handler are matched together by
`before()`, `after()`, `where()`, `whereAll()`, and
`routeRateLimit()`: each of them looks up routes by handler name, so
it applies to every route registered with that handler, not only the
last one. `routeRateLimit()` replaces any earlier limit on those
routes, while `before()`, `after()`, and `where()` add to what is
already there (middleware and constraints accumulate). The schema
modifiers (`describe()`, `tag()`, `schema()`, `schemaParams()`,
`schemaResponse()`) are different: they match one route by method and
path, so they affect only the last registered route.

That handler-name matching also reaches WebSocket routes: when a
WebSocket route and a later HTTP route share handler `h`, calling
`before()` or `after()` on the HTTP route adds the middleware to the
WebSocket route too, because its connect, message, or disconnect
handler is `h`. The middleware then runs on WebSocket messages and
can abort them. Only `before()` and `after()` called right after
`@ws` target that WebSocket route by path as well as by handler, so
to scope middleware to one WebSocket route, attach it right after
its `@ws` registration.

Because the target is process state, a static mount, SSE endpoint, or
docs entry registered on any server instance clears it for every
instance: in a process with more than one server, a mount on one
instance drops a pending modifier for another instance's route. Run
one live server per process.

### where(cParamName, cPattern)
Add regex constraint to route parameter. When several routes share the
handler name, the constraint is added to every one of them.

```ring
@get("/users/:id", func { ... })
where("id", "[0-9]+")  # id must be numeric
```

### whereAll(aConstraints)
Add multiple constraints at once.

```ring
@get("/posts/:year/:month", func { ... })
whereAll([
    ["year", "[0-9]{4}"],
    ["month", "[0-9]{2}"]
])
```

### describe(cDescription)
Add description for OpenAPI docs.

```ring
@get("/users", func { ... })
describe("Get all users")
```

### tag(cTag)
Add tag for OpenAPI docs (can be called multiple times).

```ring
@get("/users", func { ... })
tag("Users")
tag("Admin")
```

### prefix(cPrefix) / endPrefix()
Group routes under a common prefix.

```ring
prefix("/api/v1")
    @get("/users", func { ... })     # /api/v1/users
    @get("/posts", func { ... })     # /api/v1/posts
endPrefix()
```

### before(cMiddlewareName)
Add a before middleware to the last registered route. When several
routes share the handler name, the middleware is added to every one
of them.

```ring
@get("/api/data", func { ... })
before("authMiddleware")
```

### after(cMiddlewareName)
Add an after middleware to the last registered route. When several
routes share the handler name, the middleware is added to every one
of them.

```ring
@get("/api/data", func { ... })
after("logMiddleware")
```

### routeRateLimit(nMax, nWindow)
Add rate limiting to the last registered route. When several routes
share the handler name, the limit is set on every one of them,
replacing any earlier limit. Same bounds as `rateLimit()`: `nMax` 0–4294967295, `nWindow` positive and ≤ 4294967295; out-of-range values raise.

```ring
@get("/api/data", func { ... })
routeRateLimit(100, 60)
```

---

## Middleware

### @before(fHandler)
Register a handler to run before every request.

```ring
@Before(func {
    $bolt.setHeader("X-Request-Time", "" + $bolt.unixtimeMs())
})
```

### @after(fHandler)
Register a handler to run after every request.

```ring
@after(func {
    $bolt.log("Request completed: " + $bolt.path())
})
```

### @use(cMiddlewareName)
Register named middleware by name.

```ring
@use("auth")
```

---

## Request

### $bolt.method()
Get HTTP method.

```ring
m = $bolt.method()  # "GET", "POST", etc.
```

### $bolt.path()
Get request path (route pattern).

```ring
p = $bolt.path()  # "/users/:id"
```

### $bolt.uri()
Get raw request URI (actual path including query string).

```ring
u = $bolt.uri()  # "/users/123?tab=profile"
```

### $bolt.param(cName)
Get URL parameter.

```ring
# Route: /users/:id
id = $bolt.param("id")
```

### $bolt.query(cName)
Get query string parameter (first value if multi-valued).

```ring
# URL: /search?q=hello&page=1
q = $bolt.query("q")        # "hello"
page = $bolt.query("page")  # "1"
```

### $bolt.queryAll(cName)
Get all values for a query parameter as a list. Useful for `?tag=rust&tag=web` patterns.

```ring
# URL: /search?tag=rust&tag=web
tags = $bolt.queryAll("tag")  # ["rust", "web"]
```

### $bolt.header(cName)
Get request header.

```ring
auth = $bolt.header("Authorization")
contentType = $bolt.header("Content-Type")
```

### $bolt.body()
Get raw request body as string (lossy UTF-8 - binary bytes replaced with U+FFFD).

```ring
raw = $bolt.body()
```

### $bolt.bodyBase64()
Get raw request body as base64-encoded string (binary-safe).

```ring
encoded = $bolt.bodyBase64()
```

### $bolt.base64Decode(cStr)
Decode a base64-encoded string. Raises an error on invalid base64 or when the decoded bytes are not valid UTF-8 (it no longer returns an empty string for bad input).

```ring
decoded = $bolt.base64Decode("aGVsbG8gd29ybGQ=")  # "hello world"
```

### $bolt.base64Encode(cStr)
Encode a string as base64.

```ring
encoded = $bolt.base64Encode("hello world")  # "aGVsbG8gd29ybGQ="
```

### $bolt.jsonBody()
Parse request body as JSON.

```ring
data = $bolt.jsonBody()
name = data[:name]
```

### $bolt.formField(cName)
Get form field value from multipart form data (first value if multi-valued).

```ring
username = $bolt.formField("username")
password = $bolt.formField("password")
```

### $bolt.formFieldAll(cName)
Get all values for a form field as a list. Useful for checkbox arrays and multi-select inputs.

```ring
# <input type="checkbox" name="hobby" value="reading">
# <input type="checkbox" name="hobby" value="coding">
hobbies = $bolt.formFieldAll("hobby")  # ["reading", "coding"]
```

### $bolt.requestId()
Get unique request ID.

```ring
id = $bolt.requestId()  # "550e8400-e29b-41d4-a716-446655440000"
```

### $bolt.clientIp()
Get client IP address.

```ring
ip = $bolt.clientIp()  # "192.168.1.100"
```

---

## Response

### $bolt.send(cContent)
Send text response (200 OK).

```ring
$bolt.send("Hello World")
```

All response statuses must be integers between 200 and 599 (final responses only). A status outside that range, or a non-integer, raises an error instead of being sent.

### $bolt.sendStatus(nStatus)
Send status code only.

```ring
$bolt.sendStatus(204)  # No Content
```

### $bolt.sendWithStatus(nStatus, cContent)
Send text with custom status.

```ring
$bolt.sendWithStatus(201, "Created")
```

### $bolt.html(cContent)
Send HTML response (200 OK). Sets `Content-Type: text/html; charset=utf-8`.

```ring
$bolt.html("<h1>Hello World</h1>")
```

### $bolt.htmlWithStatus(nStatus, cContent)
Send HTML with custom status.

```ring
$bolt.htmlWithStatus(200, "<h1>OK</h1>")
```

### $bolt.json(aData)
Send JSON response.

```ring
$bolt.json([:name = "John", :age = 30])
```

### $bolt.jsonWithStatus(nStatus, aData)
Send JSON with custom status.

```ring
$bolt.jsonWithStatus(201, [:id = 1, :created = true])
```

### $bolt.sendFile(cFilePath)
Send file with auto-detected MIME type.

```ring
$bolt.sendFile("./files/report.pdf")
```

### $bolt.sendFileAs(cFilePath, cContentType)
Send file with explicit MIME type.

```ring
$bolt.sendFileAs("./files/data.bin", "application/octet-stream")
```

### $bolt.sendBinary(cBase64Data)
Send binary data as response.

```ring
$bolt.sendBinary(base64Data)
```

### $bolt.sendBinaryAs(cBase64Data, cContentType)
Send binary data with a custom content type.

```ring
$bolt.sendBinaryAs(base64Data, "image/png")
```

### $bolt.redirect(cUrl)
302 temporary redirect.

```ring
$bolt.redirect("/login")
```

### $bolt.redirectPermanent(cUrl)
301 permanent redirect.

```ring
$bolt.redirectPermanent("/new-url")
```

### $bolt.notFound()
Send 404 Not Found.

```ring
$bolt.notFound()
```

### $bolt.badRequest(cMessage)
Send 400 Bad Request.

```ring
$bolt.badRequest("Invalid input")
```

### $bolt.serverError(cMessage)
Send 500 Internal Server Error.

```ring
$bolt.serverError("Something went wrong")
```

### $bolt.unauthorized()
Send 401 Unauthorized.

```ring
$bolt.unauthorized()
```

### $bolt.forbidden()
Send 403 Forbidden.

```ring
$bolt.forbidden()
```

---

## Headers

### $bolt.setHeader(cName, cValue)
Set response header.

```ring
$bolt.setHeader("X-Custom", "value")
$bolt.setHeader("Content-Type", "text/plain")
```

### $bolt.etag(cContent)
Generate an ETag hash for content.

```ring
$bolt.etag(body)
```

---

## Cookies

### $bolt.setCookie(cName, cValue)
Set a cookie with default path (`/`).

```ring
$bolt.setCookie("user", "john")
```

### $bolt.setCookieEx(cName, cValue, cOptions)
Set cookie with custom options.

```ring
$bolt.setCookieEx("token", "abc123", "Path=/; Max-Age=3600; HttpOnly; Secure")
```

### $bolt.cookie(cName)
Get cookie value.

```ring
user = $bolt.cookie("user")
```

### $bolt.deleteCookie(cName)
Delete a cookie.

```ring
$bolt.deleteCookie("user")
```

### setCookieSecret(cSecret)
Set secret for signed cookies.

```ring
setCookieSecret("my-cookie-secret-key-32-bytes!!!")
```

### $bolt.setSignedCookie(cName, cValue)
Set a signed cookie. Requires `setCookieSecret()` to be called first.

```ring
$bolt.setSignedCookie("session", "data")
```

### $bolt.getSignedCookie(cName)
Get and verify signed cookie. Returns empty string if invalid.

```ring
data = $bolt.getSignedCookie("session")
```

---

## Sessions

### $bolt.setSession(cKey, cValue)
Set session value.

```ring
$bolt.setSession("user_id", "123")
$bolt.setSession("role", "admin")
```

### $bolt.getSession(cKey)
Get session value.

```ring
userId = $bolt.getSession("user_id")
```

### $bolt.deleteSession(cKey)
Delete session key.

```ring
$bolt.deleteSession("user_id")
```

### $bolt.clearSession()
Clear all session data.

```ring
$bolt.clearSession()
```

### $bolt.regenerateSession()
Regenerate session ID, migrate data, and invalidate the old session. Prevents session fixation attacks. Call after login or privilege escalation.

```ring
$bolt.regenerateSession()
```

### $bolt.setFlash(cKey, cValue)
Set flash message (one-time session data).

```ring
$bolt.setFlash("success", "User created!")
```

### $bolt.getFlash(cKey)
Get and clear flash message.

```ring
msg = $bolt.getFlash("success")
```

### $bolt.hasFlash(cKey)
Check if flash message exists.

```ring
if $bolt.hasFlash("error")
    # ...
ok
```

---

## File Uploads

### $bolt.filesCount()
Get number of uploaded files.

```ring
count = $bolt.filesCount()
```

### $bolt.file(nIndex)
Get uploaded file by index (1-based). Returns a list with `:name`, `:field`, `:type`, `:size`.

```ring
f = $bolt.file(1)
? f[:name]   # "photo.jpg"
? f[:field]  # "avatar"
? f[:type]   # "image/jpeg"
? f[:size]   # 102400
```

### $bolt.files()
Get all uploaded files as a list of file lists.

```ring
aFiles = $bolt.files()
for f in aFiles
    ? f[:name]
next
```

### $bolt.fileByField(cName)
Get first file matching a form field name.

```ring
f = $bolt.fileByField("avatar")
? f[:name]
```

### $bolt.fileSave(nIndex, cPath)
Save uploaded file to disk. Returns 1 on success.

```ring
f = $bolt.file(1)
$bolt.fileSave(1, "./uploads/" + f[:name])
```

**Security contract:** path traversal (`..`) and absolute paths are rejected. The parent directory is canonicalized and confined to the working directory. On Unix the write is anchored to an open handle on the working directory and each parent component is opened relative to that handle without following symlinks, so an ancestor directory swapped for a symlink after the confinement check is refused instead of followed. On Windows the target is opened without following it and checked for being a reparse point before any bytes are written; because there is no handle-relative path walk on Windows, the working directory tree must not be writable by untrusted users. Targets with multiple hard links are also refused before truncation or writing, so an outside hard-linked name cannot be modified through the upload.

**Example: Handle file upload**
```ring
@post("/upload", func {
    if $bolt.filesCount() > 0
        for i = 1 to $bolt.filesCount()
            f = $bolt.file(i)
            $bolt.fileSave(i, "./uploads/" + f[:name])
        next
        $bolt.json([:uploaded = $bolt.filesCount()])
    else
        $bolt.badRequest("No files uploaded")
    ok
})
```

---

## JSON

### $bolt.jsonEncode(aList)
Encode list/object to JSON string.

```ring
str = $bolt.jsonEncode([:name = "John"])  # '{"name":"John"}'
```

Only a list of nested `[key, value]` pairs (the shape Ring hash literals produce) is encoded as an object. A flat list is encoded as an array, even when an item starts with `:`.

### $bolt.jsonDecode(cJson)
Decode JSON string to list/object.

```ring
data = $bolt.jsonDecode('{"name":"John"}')
? data[:name]  # John
```

### $bolt.jsonPretty(aList)
Encode to pretty-printed JSON.

```ring
str = $bolt.jsonPretty([:name = "John"])
```

### JSON Booleans

Ring has no native boolean type. Use `jsonTrue()` / `jsonFalse()` to create
values that encode as JSON `true` / `false` instead of numbers.

```ring
# Creating JSON booleans
data = [
    :active   = $bolt.jsonTrue(),
    :disabled = $bolt.jsonFalse(),
    :count    = 1   # regular number, NOT a boolean
]
? $bolt.jsonEncode(data)
# {"active":true,"count":1,"disabled":false}
```

Decoded JSON booleans are sentinel strings. Test them with `jsonIsTrue()` /
`jsonIsFalse()`, or convert to a number with `jsonToBool()`.

```ring
data = $bolt.jsonDecode('{"enabled": true, "muted": false, "score": 1}')
? $bolt.jsonIsTrue(data[:enabled])   # 1
? $bolt.jsonIsFalse(data[:muted])    # 1
? $bolt.jsonToBool(data[:enabled])   # 1
? $bolt.jsonToBool(data[:muted])     # 0
```

Booleans round-trip correctly through encode/decode:

```ring
original = '{"active": true, "disabled": false, "count": 1}'
restored = $bolt.jsonEncode($bolt.jsonDecode(original))
# {"active":true,"count":1,"disabled":false}
```

### $bolt.jsonTrue()
Returns a JSON `true` value.

### $bolt.jsonFalse()
Returns a JSON `false` value.

### $bolt.jsonIsTrue(xValue)
Returns `1` if the value is JSON `true`, `0` otherwise.

### $bolt.jsonIsFalse(xValue)
Returns `1` if the value is JSON `false`, `0` otherwise.

### $bolt.jsonToBool(xValue)
Converts a JSON boolean to a Ring number (`1` or `0`). Errors if the value is not a boolean.

---

## Templates

### $bolt.render(cTemplate, aData)
Render inline template string and send as response.

```ring
@get("/", func {
    $bolt.render("<h1>{{ title }}</h1>", [:title = "Hello"])
})
```

### $bolt.renderTemplate(cTemplate, aData)
Render template string and return the result (does not send).

```ring
html = $bolt.renderTemplate("<h1>{{ title }}</h1>", [:title = "Hello"])
```

### $bolt.renderFile(cFilepath, aData)
Render template from file and send as response.

```ring
@get("/", func {
    $bolt.renderFile("templates/home.html", [:user = "John"])
})
```

**Security contract:**
- Autoescaping is ON for every template extension (HTML escaping of all
  `{{ value }}` output). Use MiniJinja's `|safe` filter only for trusted HTML.
- `{% include %}` names are confined to the template's own directory:
  absolute names, `..`, NUL bytes, and symlink or reparse-point components
  are rejected. On platforms without `openat` (Windows), includes are
  read by name behind the same checks: the canonicalized file must stay
  under the canonicalized template directory, and on Windows the opened
  file handle's final path is verified to stay under the base before any
  bytes are read. Keep template directories under trusted deployment
  control: includes can load any file placed inside them.
- `..` components and NUL bytes in `cFilepath` are rejected. Absolute paths
  are allowed by design - **never pass user input as the template path**.

**Template Syntax (MiniJinja):**
```html
<h1>{{ title }}</h1>

{% for item in items %}
    <li>{{ item.name }}</li>
{% endfor %}

{% if user %}
    <p>Welcome, {{ user }}!</p>
{% endif %}
```

---

## Caching

### $bolt.cacheSet(cKey, cValue)
Store value in cache (no expiry).

```ring
$bolt.cacheSet("user:123", $bolt.jsonEncode(userData))
```

### $bolt.cacheSetTTL(cKey, cValue, nTTL)
Store value in cache with a TTL in seconds.

```ring
$bolt.cacheSetTTL("user:123", data, 300)  # Expires in 5 minutes
```

### $bolt.cacheGet(cKey)
Retrieve value from cache. Returns empty string if not found.

```ring
data = $bolt.cacheGet("user:123")
if data != ""
    user = $bolt.jsonDecode(data)
ok
```

### $bolt.cacheDelete(cKey)
Delete cache entry.

```ring
$bolt.cacheDelete("user:123")
```

### $bolt.cacheClear()
Clear entire cache.

```ring
$bolt.cacheClear()
```

---

## WebSocket

### @ws(cPath, fOnConnect, fOnMessage, fOnDisconnect)
Register event-driven WebSocket endpoint with callbacks. Pass `""` for any callback you don't need.

```ring
@ws("/chat",
    func {
        id = $bolt.wsClientId()
        $bolt.wsRoomJoin("chat", id)
        $bolt.wsSendTo(id, "Welcome!")
    },
    func {
        id = $bolt.wsClientId()
        msg = $bolt.wsEventMessage()
        $bolt.wsRoomBroadcast("chat", "[" + id + "] " + msg)
    },
    func {
        $bolt.wsBroadcast("User left: " + $bolt.wsClientId())
    }
)
```

### Event Context (use inside callbacks)

```ring
$bolt.wsClientId()        # Current client's UUID
$bolt.wsEventType()       # "connect", "message", or "disconnect"
$bolt.wsEventMessage()    # Message text (on_message only)
$bolt.wsEventIsBinary()   # 1 if binary message, 0 otherwise
$bolt.wsEventBinary()     # Binary data as base64 string
$bolt.wsEventPath()       # WebSocket route path
$bolt.wsParam(cName)      # Route parameter from WebSocket event
$bolt.wsEventAbort()      # Abort the current event (before middleware only)
```

`wsEventAbort()` stops the current WebSocket event from a before middleware: the event handler and after middleware do not run for that event. The abort flag resets on the next event.

A refused WebSocket connect never upgrades. A before middleware that aborts the connect answers 403, a connect handler or before middleware that answers with a rejection response gets that response's status, and a handler or middleware error, an enqueue failure, or a timeout answers 503. A connect handler that aborts its own event still upgrades.

### Per-Client Send

```ring
$bolt.wsSendTo(cClientId, cMessage)             # Send text to specific client
$bolt.wsSendBinaryTo(cClientId, cBase64Data)    # Send binary to specific client
$bolt.wsCloseClient(cClientId)                   # Close a client's connection
$bolt.wsClientList()                             # List of connected client IDs
```

### Rooms

```ring
$bolt.wsRoomJoin(cRoom, cClientId)              # Join a room
$bolt.wsRoomLeave(cRoom, cClientId)             # Leave a room
$bolt.wsRoomBroadcast(cRoom, cMessage)          # Send text to all in room
$bolt.wsRoomBroadcastBinary(cRoom, cBase64Data) # Send binary to all in room
$bolt.wsRoomMembers(cRoom)                       # List of client IDs in room
$bolt.wsRoomCount(cRoom)                         # Number of clients in room
```

### Global Broadcast

```ring
$bolt.wsBroadcast(cMessage)     # Send to ALL connected clients
$bolt.wsConnectionCount()       # Total active connections
$bolt.wsDroppedCount()          # Messages dropped due to VM channel overflow
```

### Connection Limits

```ring
setWsMaxConnections(500)        # Max total WebSocket connections (default: 1000)
setWsMaxPerIp(5)                # Max connections per IP (default: 10; IPv6 aggregated by /64)
setWsMessageRateLimit(50)       # Max messages per second per client (default: 100; 0 disables)
```

All three values must be 0–4294967295; out-of-range values raise. Connections past a limit are refused at upgrade time. The message rate limit paces delivery to the handler (idle time does not bank burst credit). `wsDroppedCount()` counts messages dropped because the VM work channel was full, not rate-limited ones.

---

## Server-Sent Events

### @sse(cPath)
Register SSE endpoint for clients to subscribe.

```ring
@sse("/events")
```

When enabled, SSE admission counts against the global per-IP rate limiter (`$bolt.rateLimit()`): each subscriber connection is admitted through the same tracked-identity table that `$bolt.checkRateLimit()` uses, so rapid reconnects cannot churn connections without bound. A rate-limited subscriber receives a 429 Too Many Requests response from `handle_sse`, distinct from the 503 returned when the `sseMaxSubscribers` limit is reached. Until `$bolt.rateLimit()` enables the limiter, SSE connections neither consume quota nor populate the table. Because the table is finite (see `setRateLimitCap()`), a flood of distinct SSE client identities can fill it; while it is full, previously untracked HTTP clients are denied by `checkRateLimit()` until expired entries are reclaimed by the periodic cleanup. This fail-closed behavior is intentional. Size the cap with SSE traffic in mind when both features are used.

### $bolt.sseFilterParams(cPath)
Enable param-based event filtering for an SSE route. When enabled, subscribers only receive events whose params match their route params. Off by default.

```ring
@sse("/channel/:name")
sseFilterParams("/channel/:name")
```

### $bolt.sseMaxSubscribers(nMax)
Set the maximum concurrent SSE subscribers per route. When the limit is reached, new subscribers receive a 503 response with a `Retry-After` header. Default: 1000. `nMax` must be 0–4294967295; out-of-range values raise (0 leaves the default unchanged).

```ring
sseMaxSubscribers(500)
```

### $bolt.sseBroadcast(cPath, cData)
Send data event to all subscribers.

```ring
$bolt.sseBroadcast("/events", "New notification!")
```

### $bolt.sseBroadcastEvent(cPath, cEventName, cData)
Send named event to all subscribers.

```ring
$bolt.sseBroadcastEvent("/events", "update", '{"count": 42}')
```

### $bolt.sseBroadcastParams(cPath, cData, aParams)
Send a data event only to subscribers whose route params match `aParams` (requires `sseFilterParams()` on the route). Returns the number of clients notified, or -1 on error.

```ring
$bolt.sseBroadcastParams("/channel/:name", "Goal!", [:name = "sports"])
```

### $bolt.sseBroadcastEventParams(cPath, cEventName, cData, aParams)
Send a named event only to subscribers whose route params match `aParams` (requires `sseFilterParams()` on the route). Returns the number of clients notified, or -1 on error.

```ring
$bolt.sseBroadcastEventParams("/channel/:name", "score", '{"home": 2}', [:name = "sports"])
```

**Client-side:**
```javascript
const es = new EventSource('/events');
es.onmessage = (e) => console.log(e.data);
es.addEventListener('update', (e) => console.log(e.data));
```

---

## Authentication

### $bolt.jwtEncode(aData, cSecret)
Create JWT token. Secret must be at least 32 bytes. Applies a default 3600-second TTL.

```ring
token = $bolt.jwtEncode([:user_id = 123, :role = "admin"], "my-secret-key-at-least-32-bytes!!")
```

### $bolt.jwtEncodeExp(aData, cSecret, nExpires)
Create JWT with expiration (seconds from now). Secret must be at least 32 bytes. `nExpires` must be positive and at most 4294967295 (~136 years); out-of-range values raise.

```ring
token = $bolt.jwtEncodeExp([:user_id = 123], "my-secret-key-at-least-32-bytes!!", 3600)  # 1 hour
```

### $bolt.jwtDecode(cToken, cSecret)
Decode and verify JWT, returns payload.

```ring
data = $bolt.jwtDecode(token, "secret")
if data != NULL
    userId = data[:user_id]
ok
```

### $bolt.jwtVerify(cToken, cSecret)
Verify JWT validity (returns 1 or 0).

```ring
if $bolt.jwtVerify(token, "secret")
    # Valid token
ok
```

### $bolt.basicAuthDecode(cHeader)
Decode Basic Auth header. Returns a list with `:username` and `:password`, or NULL if invalid.

```ring
auth = $bolt.header("Authorization")  # "Basic dXNlcjpwYXNz"
creds = $bolt.basicAuthDecode(auth)
if creds != NULL
    user = creds[:username]
    pass = creds[:password]
ok
```

### $bolt.basicAuthEncode(cUsername, cPassword)
Encode Basic Auth credentials.

```ring
auth = $bolt.basicAuthEncode("user", "pass")  # "Basic dXNlcjpwYXNz"
```

---

## Security

### enableCsrf(cSecret)
Enable CSRF protection. Must be called before defining routes. The secret is used to HMAC-sign session-bound tokens and must be at least 32 bytes.

```ring
enableCsrf("my-csrf-secret-0123456789abcdefgh")
```

### $bolt.csrfToken()
Generate a session-bound CSRF token (format: `session_id.timestamp.hmac`). Also sets a session cookie if the client doesn't already have one. The cookie is named `BOLTSESSION` over plain HTTP, or `__Host-BOLTSESSION` with the `Secure` flag over TLS (or when `forceSecureCookies()` is called).

```ring
token = $bolt.csrfToken()
# Include in form: <input type="hidden" name="_csrf" value="{{ token }}">
```

### $bolt.csrfAutoVerify()
Enable automatic CSRF token verification for state-changing requests (POST, PUT, DELETE, PATCH). Requires `enableCsrf()` to be called first. When enabled, Bolt checks for a valid CSRF token in the `X-CSRF-Token` header or `_csrf` form field. Requests without a valid token receive a 403 response.

```ring
enableCsrf("my-csrf-secret-0123456789abcdefgh")
csrfAutoVerify()
```

### $bolt.verifyCsrf(cToken)
Manually verify a CSRF token. Checks session binding, HMAC signature, and 1-hour expiry. Returns 1 if valid, 0 otherwise. Use this when you need custom CSRF logic instead of `csrfAutoVerify()`.

```ring
if $bolt.verifyCsrf($bolt.formField("_csrf"))
    # Valid request
ok
```

### $bolt.sha256(cData)
Generate SHA-256 hash.

```ring
hash = $bolt.sha256("password123")
```

### ipWhitelist(cIp)
Add IP or CIDR to whitelist.

```ring
ipWhitelist("192.168.1.100")
ipWhitelist("10.0.0.0/8")
```

### ipBlacklist(cIp)
Add IP or CIDR to blacklist.

```ring
ipBlacklist("1.2.3.4")
```

### proxyWhitelist(cIp)
Add IP to the proxy whitelist.

```ring
proxyWhitelist("10.0.0.1")
```

---

## CORS

### enableCors() / disableCors()
Enable or disable CORS.

```ring
enableCors()
```

### corsOrigin(cOrigin)
Set allowed origin (auto-enables CORS).

```ring
corsOrigin("https://example.com")
corsOrigin("*")  # Allow all origins
```

---

## Rate Limiting

### $bolt.rateLimit(nMax, nWindow)
Configure per-IP rate limiting. Each client IP gets its own counter. `nMax` must be 0–4294967295 and `nWindow` positive and at most 4294967295; out-of-range values raise.

```ring
$bolt.rateLimit(100, 60)  # 100 requests per 60 seconds per IP
```

### $bolt.checkRateLimit()
Check if current request is rate limited (returns 1 if allowed, 0 if limited). Rate limiting is per client IP.

```ring
if !$bolt.checkRateLimit()
    $bolt.sendWithStatus(429, "Too many requests")
    return
ok
```

### $bolt.setRateLimitCap(nCap)
Set the tracked-IP cap for the global per-IP limiter. `nCap` must be an integer between 1 and 10,000,000. Default: 200,000. At the cap, requests from new IPs are denied (fail-closed); already-tracked IPs keep their quota and are still counted normally.

```ring
$bolt.setRateLimitCap(50000)
```

Only the per-route limiter (`routeRateLimit()`) runs before the request body is read: clients it rejects never force the server to buffer their payload. The global limiter is different: `$bolt.rateLimit()` only configures it, and `$bolt.checkRateLimit()` is evaluated when your `@before` handler runs, which is after the request body has been buffered. A global check therefore does not save the buffering cost; use `routeRateLimit()` on routes where rejecting before buffering matters.

Each route keeps its own keyed limiter. IPv6 clients are aggregated by /64 so rotating source addresses within an allocation can neither evade the limit nor grow the limiter map without bound. A route limiter is hard-capped at 100,000 keys: at the cap, requests on that route are denied until entries expire (tracked keys are not exempt). A warning is logged when the cap is reached. Limiters are trimmed in the background every 5 minutes.

---

## Validation

### $bolt.validateJson(cJson, cSchema)
Validate JSON against JSON Schema (returns 1 if valid).

```ring
schema = '{
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "age": {"type": "integer", "minimum": 0}
    },
    "required": ["name"]
}'

if $bolt.validateJson($bolt.body(), schema)
    # Valid
ok
```

### $bolt.validateJsonErrors(cJson, cSchema)
Get validation errors as a decoded list (at most 20 errors, the same cap as route schema details).

```ring
errors = $bolt.validateJsonErrors($bolt.body(), schema)
if errors != ""
    $bolt.badRequest(errors)
ok
```

### $bolt.validateParam(cParamName, cPattern)
Validate URL parameter against regex.

```ring
if !$bolt.validateParam("id", "[0-9]+")
    $bolt.badRequest("Invalid ID format")
ok
```

### $bolt.matchRegex(cValue, cPattern)
Match value against regex (returns 1 or 0).

```ring
if $bolt.matchRegex(email, "^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\\.[a-zA-Z]{2,}$")
    # Valid email
ok
```

### Route Schemas

Attach JSON Schemas to the last registered route. Schemas are checked at registration; an invalid schema raises an error, and a schema that does not compile fails server start. Routes without schemas are unchanged.

#### schema(cJson)
Validate the JSON request body. A body that is not valid JSON, or that fails the schema, returns `400` with `{"error":"validation failed","details":[...]}` (details capped at 20) and the handler is not called. Also becomes the OpenAPI `requestBody`.

Body schemas are JSON-only: every non-multipart request body (including form-urlencoded and empty bodies) is parsed as JSON and returns `400` if parsing fails. Multipart requests skip body-schema validation (their form fields and files are not JSON), while parameter schemas still apply to them.

```ring
@post("/users", func { ... })
schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')
```

#### schemaParams(cJson)
Validate merged path and query parameters (all values are strings; path values win on name clashes in the merged object that is checked first). Failures return `400` with details. Also appears in OpenAPI parameters.

When a query key repeats (`?verbose=0&verbose=1`), every value is checked, not just the first. Repeated values are validated in every combination: each combination of one value per repeated key is checked as a whole, up to 256 combinations per request. A request whose repeated values combine into more than 256 possibilities is rejected with `400` and the detail `too many combinations of repeated query parameter values to validate (limit 256)` instead of being partially checked. A query value that shares a name with a path parameter is still validated as a candidate value and still counts toward the 256 combination cap, even though the path value wins in the merged object checked first.

```ring
@get("/users/:id", func { ... })
schemaParams('{"type":"object","properties":{"id":{"type":"string","pattern":"^[0-9]+$"}}}')
```

#### schemaResponse(nStatus, cJson)
Document a response schema in the OpenAPI document. Documentation only; responses are not validated at runtime. Re-declaring a status replaces it. `nStatus` must be an integer between 200 and 599 (the same range runtime responses are restricted to); out-of-range values raise.

```ring
@post("/users", func { ... })
schemaResponse(201, '{"type":"object","properties":{"id":{"type":"integer"}}}')
```

---

## Scheduler

Interval jobs that invoke Ring handlers on a timer. Handlers run on the VM thread, so a long job delays request handling like a long request handler. Job errors are recorded per job and never crash the server. The first run happens after one full interval.

Intervals are best-effort under load. If the VM work queue is full when a job ticks, that run is skipped (recorded in the job's `lastError`, see `listJobs()`) and the job waits for its next interval; skipped runs are not retried and missed ticks are not caught up. Do not rely on the scheduler for exact timing or guaranteed delivery.

### every(nSeconds, fHandler)
Register an anonymous interval job. Returns the job id. The interval must be a positive integer number of seconds.

```ring
every(60, func {
    # runs every minute
})
```

### cron(cName, nSeconds, fHandler)
Register a named interval job. Returns the job id. Registering the same name again replaces the old job.

```ring
cron("cleanup", 300, func {
    # runs every 5 minutes
})
```

### cancelJob(nId)
Cancel a job by id. Returns 1 if cancelled, 0 if not found.

### removeJob(cName)
Remove a named job. Returns 1 if removed, 0 if not found.

### listJobs()
List all jobs as a list of `[:id, :name, :interval, :runs, :lastError]` lists. `lastError` holds the most recent run's error (empty after a successful run).

```ring
jobs = listJobs()
```

---

## Utilities

### $bolt.uuid()
Generate UUID v4.

```ring
id = $bolt.uuid()  # "550e8400-e29b-41d4-a716-446655440000"
```

### $bolt.unixtime()
Get current Unix timestamp (seconds).

```ring
ts = $bolt.unixtime()  # 1706889600
```

### $bolt.unixtimeMs()
Get current Unix timestamp (milliseconds).

```ring
ts = $bolt.unixtimeMs()  # 1706889600123
```

### $bolt.urlEncode(cStr)
URL-encode a string.

```ring
encoded = $bolt.urlEncode("hello world")  # "hello%20world"
```

### $bolt.urlDecode(cStr)
URL-decode a string.

```ring
decoded = $bolt.urlDecode("hello%20world")  # "hello world"
```

### $bolt.base64Encode(cStr)
Encode a string as base64.

```ring
encoded = $bolt.base64Encode("hello world")  # "aGVsbG8gd29ybGQ="
```

### $bolt.base64Decode(cStr)
Decode a base64-encoded string. Raises an error on invalid base64 or when the decoded bytes are not valid UTF-8 (it no longer returns an empty string for bad input).

```ring
decoded = $bolt.base64Decode("aGVsbG8gd29ybGQ=")  # "hello world"
```

### $bolt.base64UrlEncode(cStr)
Encode a string as URL-safe base64 (replaces `+` with `-`, `/` with `_`).

```ring
encoded = $bolt.base64UrlEncode("hello world")  # "aGVsbG8gd29ybGQ="
```

### $bolt.base64UrlDecode(cStr)
Decode a URL-safe base64-encoded string. Raises an error on invalid input or non-UTF-8 output.

```ring
decoded = $bolt.base64UrlDecode("aGVsbG8gd29ybGQ=")  # "hello world"
```

---

## Health

### $bolt.healthCheck()
Perform health check (returns status data).

```ring
@get("/health", func {
    $bolt.send($bolt.healthCheck())
})
```

---

## OpenAPI Documentation

### enableDocs()
Enable Swagger UI at `/docs`.

```ring
enableDocs()
```

### setDocsInfo(cTitle, cVersion, cDescription)
Set API documentation metadata.

```ring
setDocsInfo("My API", "1.0.0", "API for managing users")
```

### setOpenApiSpec(cSpecJson)
Set custom OpenAPI specification.

```ring
spec = $bolt.jsonEncode([:openapi = "3.1.0", ...])
setOpenApiSpec(spec)
```

### homepage()
Add a default homepage at `/` displaying server info and registered routes. Only adds the route if `/` is not already defined.

```ring
homepage()
```

---

## Logging

### $bolt.log(cMessage)
Write to server log at default level.

```ring
$bolt.log("User logged in: " + userId)
```

### $bolt.logWithLevel(cMessage, cLevel)
Write to server log at a specific level.

```ring
$bolt.logWithLevel("Disk space low", "warn")
$bolt.logWithLevel("Connection failed", "error")
```

### $bolt.setLogLevel(cLevel)
Set the minimum log level.

```ring
$bolt.setLogLevel("warn")  # Only warn and error will be logged  # Only warn and error will be logged
```

---

## Server Control

### startServer()
Start the server (called automatically by braceEnd).

```ring
startServer()  # Usually not needed
```

### $bolt.stop()
Stop the server gracefully.

```ring
$bolt.stop()
```

---

## Env Class

The `Env` class manages environment variables and `.env` files.

```ring
env = new Env()
```

### env.loadEnv()
Load `.env` file from the current directory. Called automatically on `init()`.

```ring
env.loadEnv()
```

### env.loadFile(cPath)
Load environment variables from a specific file.

```ring
env.loadFile("/etc/myapp/env")
```

### env.getVar(cKey)
Get an environment variable value. Returns empty string if not found.

```ring
dbUrl = env.getVar("DATABASE_URL")
```

### env.getOr(cKey, cDefault)
Get an environment variable with a default fallback.

```ring
port = env.getVar("PORT")
if port = "" port = "3000" ok

# Or more concisely:
port = env.getOr("PORT", "3000")
```

### env.setVar(cKey, cValue)
Set an environment variable. Rejects keys containing `=` or NUL bytes, and values containing NUL bytes.

```ring
env.setVar("APP_ENV", "production")
```

---

## Hash Class

The `Hash` class provides secure password hashing with Argon2, bcrypt, and scrypt.

```ring
hash = new Hash
```

### hash.argon2(cPassword)
Hash a password using Argon2id. Returns a PHC-formatted hash string.

```ring
hashed = hash.argon2("mypassword")
```

### hash.verifyArgon2(cPassword, cHash)
Verify a password against an Argon2 hash. Returns 1 if valid, 0 otherwise.

```ring
if hash.verifyArgon2("mypassword", storedHash)
    # Password correct
ok
```

### hash.bcrypt(cPassword)
Hash a password using bcrypt. Passwords must be at most 71 bytes: the bcrypt key material is 72 bytes including the terminating NUL byte, so a password of 72 bytes or more raises an error instead of being truncated.

```ring
hashed = hash.bcrypt("mypassword")
```

### hash.verifyBcrypt(cPassword, cHash)
Verify a password against a bcrypt hash. A password of 72 bytes or more never verifies, matching the hashing limit above.

```ring
if hash.verifyBcrypt("mypassword", storedHash)
    # Password correct
ok
```

### hash.scrypt(cPassword)
Hash a password using scrypt.

```ring
hashed = hash.scrypt("mypassword")
```

### hash.verifyScrypt(cPassword, cHash)
Verify a password against a scrypt hash.

```ring
if hash.verifyScrypt("mypassword", storedHash)
    # Password correct
ok
```

---

## Validate Class

The `Validate` class provides input validation for common data types.

```ring
v = new Validate
```

### v.email(cStr)
Validate an email address format.

```ring
if v.email("test@example.com") { ... }
```

### v.url(cStr)
Validate a URL format.

```ring
if v.url("https://example.com") { ... }
```

### v.ip(cStr)
Validate an IP address (v4 or v6).

```ring
if v.ip("192.168.1.1") { ... }
```

### v.ipv4(cStr)
Validate an IPv4 address.

```ring
if v.ipv4("10.0.0.1") { ... }
```

### v.ipv6(cStr)
Validate an IPv6 address.

```ring
if v.ipv6("::1") { ... }
```

### v.uuid(cStr)
Validate a UUID format.

```ring
if v.uuid("550e8400-e29b-41d4-a716-446655440000") { ... }
```

### v.jsonString(cStr)
Validate that a string is valid JSON.

```ring
if v.jsonString('{"key": "value"}') { ... }
```

### v.length(cStr, nMin, nMax)
Validate string length within a range.

```ring
if v.length(username, 3, 20) { ... }
```

### v.range(nNum, nMin, nMax)
Validate a number within a range.

```ring
if v.range(age, 0, 150) { ... }
```

### v.alpha(cStr)
Validate that a string contains only alphabetic characters.

```ring
if v.alpha(name) { ... }
```

### v.alphanumeric(cStr)
Validate that a string contains only alphanumeric characters.

```ring
if v.alphanumeric(username) { ... }
```

### v.numeric(cStr)
Validate that a string contains only numeric characters.

```ring
if v.numeric(zipCode) { ... }
```

---

## Crypto Class

The `Crypto` class provides AES-256-GCM encryption and HMAC-SHA256.

```ring
crypto = new Crypto
```

### crypto.aesEncrypt(cPlaintext, cKey)
Encrypt plaintext using AES-256-GCM. A raw 32-byte key is used directly; any other string key is stretched with Argon2id using a random salt. Returns base64-encoded ciphertext with IV and tag.

```ring
encrypted = crypto.aesEncrypt("secret data", "0123456789abcdef0123456789abcdef")
```

### crypto.aesDecrypt(cCiphertext, cKey)
Decrypt AES-256-GCM ciphertext. Key must match the one used for encryption. Returns base64-encoded plaintext (decode with `bolt_base64_decode()`). Raises an error on wrong key, corrupted data, or invalid base64.

```ring
cB64 = crypto.aesDecrypt(encrypted, "0123456789abcdef0123456789abcdef")
decrypted = bolt_base64_decode(cB64)
```

### crypto.hmacSha256(cMessage, cKey)
Compute HMAC-SHA256 signature. Returns hex-encoded signature.

```ring
sig = crypto.hmacSha256("message", "secret-key")
```

### crypto.hmacVerify(cMessage, cKey, cSignature)
Verify an HMAC-SHA256 signature. Returns 1 if valid, 0 otherwise.

```ring
if crypto.hmacVerify("message", "secret-key", sig)
    # Signature valid
ok
```

---

## DateTime Class

The `DateTime` class provides timestamp operations, formatting, and arithmetic.

```ring
dt = new DateTime
```

### dt.now()
Get the current local datetime string in ISO format.

```ring
cNow = dt.now()  # "2026-05-02T14:30:00"
```

### dt.nowUtc()
Get the current UTC datetime string in ISO format.

```ring
cUtc = dt.nowUtc()
```

### dt.timestamp()
Get the current Unix timestamp in seconds.

```ring
ts = dt.timestamp()
```

### dt.timestampMs()
Get the current Unix timestamp in milliseconds.

```ring
tsMs = dt.timestampMs()
```

### dt.formatDate(nTimestamp, cFormat)
Format a Unix timestamp to a string. Returns 0 on invalid timestamp or format.

```ring
cDate = dt.formatDate(ts, "%Y-%m-%d %H:%M:%S")  # "2026-05-02 14:30:00"
```

### dt.parseDate(cDateStr, cFormat)
Parse a datetime string to a Unix timestamp. Returns 0 on parse failure. When the format contains a timezone-offset directive (`%z`, `%:z`, `%#z`), the input is parsed as offset-aware and normalized to UTC; otherwise it is parsed as naive and assumed UTC.

```ring
ts = dt.parseDate("2026-05-02 14:30:00", "%Y-%m-%d %H:%M:%S")
```

### dt.diff(nTs1, nTs2)
Calculate the difference between two timestamps in seconds.

```ring
diff = dt.diff(ts1, ts2)
```

### dt.addDays(nTimestamp, nDays)
Add days to a timestamp.

```ring
future = dt.addDays(ts, 7)  # 7 days from now
```

### dt.addHours(nTimestamp, nHours)
Add hours to a timestamp.

```ring
future = dt.addHours(ts, 24)  # 24 hours from now
```

---

## Sanitize Class

The `Sanitize` class provides HTML and XSS sanitization.

```ring
s = new Sanitize
```

### s.html(cInput)
Sanitize HTML by stripping dangerous tags, keeping safe ones.

```ring
safe = s.html('<script>alert("xss")</script><p>Safe</p>')
# Returns: "<p>Safe</p>"
```

### s.strict(cInput)
Strictly sanitize HTML by stripping all tags.

```ring
text = s.strict('<b>Bold</b> <script>evil()</script>')
# Returns: "Bold evil()"
```

### s.escapeHtml(cInput)
Escape HTML special characters to entities (`& < > " ' /`). Safe for both
HTML body text and quoted attribute values.

```ring
escaped = s.escapeHtml('<div class="test">Hello & goodbye</div>')
# Returns: "&lt;div class=&quot;test&quot;&gt;Hello &amp; goodbye&lt;&#x2F;div&gt;"
```

### s.escapeAttr(cInput)
Escape string for safe use in HTML attribute values (including unquoted).

```ring
escaped = s.escapeAttr('x onerror=alert(1)')
# Returns: "x onerror&#x3D;alert(1)"
```

### s.escapeJs(cInput)
Escape string for safe use in single-quoted JavaScript string literals.
Backslashes are doubled, quotes escaped, `</script`/`<!--` neutralized, and
line terminators (LF, CR, U+2028, U+2029) emitted as escape sequences.

```ring
escaped = s.escapeJs("hello 'world'" + nl + "newline")
# Returns: "hello \'world\' \x0A newline"
```

### s.escapeJsDq(cInput)
Escape string for safe use in double-quoted JavaScript string literals.
Same guarantees as `escapeJs` (backslash doubling, line-terminator escaping).

```ring
escaped = s.escapeJsDq('hello "world"')
# Returns: hello \"world\"
```

### s.escapeUrl(cInput)
URL-encode string for safe embedding in URL query values.

```ring
encoded = s.escapeUrl("hello world&foo=bar")
# Returns: "hello%20world%26foo%3Dbar"
```

---

## Complete Example

```ring
load "bolt.ring"

new Bolt() {
    port = 3000
    
    # Configuration
    setBodyLimit(10 * 1024 * 1024)
    setTimeout(30000)
    enableCors()
    corsOrigin("*")
    enableCompression()
    enableLogging()
    
    # OpenAPI docs
    setDocsInfo("User API", "1.0.0", "User management API")
    enableDocs()
    
    # Middleware
    @before(func {
        $bolt.setHeader("X-Request-Id", $bolt.requestId())
    })
    
    # Routes
    prefix("/api/v1")
    
        @get("/users", func {
            $bolt.json([:users = []])
        })
        describe("Get all users")
        tag("Users")
        
        @get("/users/:id", func {
            $bolt.json([:id = $bolt.param("id")])
        })
        where("id", "[0-9]+")
        describe("Get user by ID")
        tag("Users")
        
        @post("/users", func {
            data = $bolt.jsonBody()
            $bolt.jsonWithStatus(201, [:created = true, :data = data])
        })
        describe("Create new user")
        tag("Users")
        
    endPrefix()
    
    # Static files
    @static("/public", "./static")
    
    # Health check
    @get("/health", func {
        $bolt.json([:status = "ok", :time = $bolt.unixtime()])
    })
}
```

---

## Low-Level Function Index

Every function registered with the Ring VM by the native library, with the DSL entry point that wraps it. Application code should use the DSL; the low-level names are listed so the full surface is auditable and so stack traces and error messages can be mapped back to documented behavior. Signatures use Ring types: `server` is the server handle held by the `Bolt` object.

### Server functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_new()` | `init` | HttpServer |
| `bolt_listen(server, port)` | `startServer` | starts server (blocks!) |
| `bolt_set_host(server, host)` | `setHost`, `startServer` | set IP address to listen on |
| `bolt_stop(server)` | `stop` | trigger graceful shutdown |
| `bolt_free(server)` | `free` | number (1) - release the server object after stop. Call exactly once: the raw function cannot null the caller's cpointer, so a second raw call is a use-after-free. Prefer `$bolt.free()`, which is safe to call more than once. |
| `bolt_route(server, method, path, handler_name)` | `addRoute` | register HTTP route |
| `bolt_static(server, url_path, dir_path)` | `@static` | serve static files from directory |
| `bolt_use(server, middleware_name)` | `@use` | register global middleware |
| `bolt_cors(server, enabled)` | `enableCors`, `disableCors` | enable/disable CORS |
| `bolt_cors_origin(server, origin)` | `corsOrigin` | add allowed origin |
### Response functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_respond(server, status, body)` | `send`, `html`, `htmlWithStatus`, `sendWithStatus`, `notFound`, `badRequest`, `serverError`, `unauthorized`, `forbidden` | send HTTP response |
| `bolt_respond_json(server, status, data)` | `json`, `jsonWithStatus` | send JSON response - data can be list or json string |
| `bolt_respond_file(server, file_path, content_type?)` | `sendFile`, `sendFileAs` | send file as response |
| `bolt_respond_redirect(server, url, permanent?)` | `redirect`, `redirectPermanent` | send redirect response |
| `bolt_respond_status(server, status)` | `sendStatus` | send status-only response |
| `bolt_respond_binary(server, data_base64, content_type?)` | `sendBinary`, `sendBinaryAs` | send raw binary response |
### Request info functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_req_request_id(server)` | `requestId` | string (process-tagged counter hex by default; UUIDv4 when `requestIdUuid()` was set before listen). |
| `bolt_req_method(server)` | `method` | string |
| `bolt_req_path(server)` | `path` | string |
| `bolt_req_uri(server)` | `uri` | string |
| `bolt_req_param(server, name)` | `param` | string |
| `bolt_req_query(server, name)` | `query` | string |
| `bolt_req_query_all(server, name)` | `queryAll` | list of all values for query param |
| `bolt_req_header(server, name)` | `header` | string |
| `bolt_req_body(server)` | `body`, `jsonBody` | string (lossy UTF-8: binary bytes replaced with U+FFFD) For binary-safe access, use bolt_req_body_base64 instead. |
| `bolt_req_body_base64(server)` | `bodyBase64` | string (base64 encoded, binary-safe) |
| `bolt_req_form_field(server, name)` | `formField` | value from form body (urlencoded or multipart) |
| `bolt_req_form_field_all(server, name)` | `formFieldAll` | list of all values for form field |
| `bolt_req_client_ip(server)` | `clientIp` | client IP string |
| `bolt_req_cookie(server, name)` | `cookie` | cookie value |
### Cookie functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_set_cookie(server, name, value, options, opt_out_secure?)` | `setCookie`, `setCookieEx`, `deleteCookie` | set response cookie; the opt-out flag skips the automatic Secure flag |
| `bolt_sign_cookie(value, secret)` | `setSignedCookie` | signed value using cookie crate Requires a secret of at least 32 bytes. |
| `bolt_verify_cookie(signed_value, secret)` | `getSignedCookie` | original value or "" Requires a secret of at least 32 bytes. |
### File upload functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_req_files_count(server)` | `filesCount` | number of uploaded files |
| `bolt_req_file(server, index)` | `file` | Ring list [:name, :field, :type, :size] |
| `bolt_req_files(server)` | `files` | Ring list of file lists |
| `bolt_req_file_by_field(server, field_name)` | `fileByField` | Ring list for first matching file |
| `bolt_req_file_save(server, index, path)` | `fileSave` | 1 on success |
### Session functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_session_set(server, key, value)` | `setSession` | set session value |
| `bolt_session_get(server, key)` | `getSession` | value |
| `bolt_session_delete(server, key)` | `deleteSession` | delete session key |
| `bolt_session_clear(server)` | `clearSession` | clear all session data |
| `bolt_session_regenerate(server)` | `regenerateSession` | regenerate session ID (prevents fixation) |
### Compression

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_compression(server, enabled)` | `enableCompression`, `disableCompression` | enable/disable gzip compression |
### Custom headers

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_set_header(server, name, value)` | `setHeader` | set response header |
### Template engine

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_render_template(server, template, data)` | `render`, `renderTemplate` | render template string with MiniJinja |
| `bolt_render_file(server, filepath, data)` | `renderFile` | render template file with MiniJinja |
### JWT Authentication

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_jwt_encode(data, secret, expires_in_seconds)` | `jwtEncode`, `jwtEncodeExp` | token  (data can be list or json string)  WARNING: when `expires_in_seconds` is omitted, a default TTL of 3600 seconds is applied. |
| `bolt_jwt_decode(token, secret)` | `jwtDecode` | json data or empty on error |
| `bolt_jwt_verify(token, secret)` | `jwtVerify` | 1 if valid, 0 if invalid |

Both `bolt_jwt_decode` and `bolt_jwt_verify` raise a Ring error when the
secret is shorter than 32 bytes.
### Logging

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_logging(enabled)` | `enableLogging`, `disableLogging` | enable/disable request logging |
| `bolt_log(message, level?)` | `log`, `logWithLevel` | log a message with optional level (debug/info/warn/error) |
| `bolt_set_log_level(level)` | `setLogLevel` | set minimum log level (debug/info/warn/error) |
### Rate Limiting

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_rate_limit(max_requests, window_seconds)` | `rateLimit` | configure rate limiting |
| `bolt_set_rate_limit_cap(n)` | `setRateLimitCap` | set the tracked-IP cap (1..=10_000_000). |
| `bolt_check_rate_limit([server])` | `checkRateLimit` | 1 if allowed, 0 if rate limited |
| `bolt_route_rate_limit(server, handler_name, max_requests, window_seconds)` | `routeRateLimit` | set per-route rate limit |
### Error Handler

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_set_error_handler(server, handler_name)` | `@error` | register a global error handler |
### Per-Route Middleware

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_route_before(server, handler_name, middleware_name)` | `before` | add per-route before middleware |
| `bolt_route_after(server, handler_name, middleware_name)` | `after` | add per-route after middleware |
| `bolt_ws_route_before(server, handler_name, middleware_name, path)` | `before` | add per-route before middleware to one WebSocket route |
| `bolt_ws_route_after(server, handler_name, middleware_name, path)` | `after` | add per-route after middleware to one WebSocket route |
### Basic Auth

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_basic_auth_decode(auth_header)` | `basicAuthDecode` | json with username and password |
| `bolt_basic_auth_encode(username, password)` | `basicAuthEncode` | "Basic xxx" header value |
### Hashing & UUID

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_hash_sha256(data)` | `sha256` | hex hash |
| `bolt_uuid()` | `uuid` | generate UUID v4 |
### TLS/HTTPS

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_tls(server, cert_path, key_path)` | `enableTls` | enable HTTPS |
### WebSocket

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_ws_route(server, path, on_connect, on_message, on_disconnect)` | `@ws` | register WebSocket route |
| `bolt_ws_broadcast(server, message)` | `wsBroadcast` | send to all WebSocket connections |
| `bolt_ws_connection_count(server)` | `wsConnectionCount` | number of active WebSocket connections |
### WebSocket Client IDs & Per-Client Send

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_ws_client_id(server)` | `wsClientId` | current WS event's client ID |
| `bolt_ws_event_type(server)` | `wsEventType` | "connect", "message", or "disconnect" |
| `bolt_ws_event_message(server)` | `wsEventMessage` | current WS message text |
| `bolt_ws_event_is_binary(server)` | `wsEventIsBinary` | 1 if binary message, 0 otherwise |
| `bolt_ws_event_binary(server)` | `wsEventBinary` | binary data as base64 string |
| `bolt_ws_event_path(server)` | `wsEventPath` | WS route path |
| `bolt_ws_param(server, name)` | `wsParam` | get WS route path parameter |
| `bolt_ws_send_to(server, client_id, message)` | `wsSendTo` | send text to specific client |
| `bolt_ws_send_binary_to(server, client_id, base64_data)` | `wsSendBinaryTo` | send binary to specific client |
| `bolt_ws_close_client(server, client_id)` | `wsCloseClient` | close a specific client connection |
| `bolt_ws_client_list(server)` | `wsClientList` | JSON array of connected client IDs WARNING: Returns ALL connected client IDs. |
### WebSocket Rooms

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_ws_room_join(server, room, client_id)` | `wsRoomJoin` | join a room |
| `bolt_ws_room_leave(server, room, client_id)` | `wsRoomLeave` | leave a room |
| `bolt_ws_room_broadcast(server, room, message)` | `wsRoomBroadcast` | send text to all clients in a room |
| `bolt_ws_room_broadcast_binary(server, room, base64_data)` | `wsRoomBroadcastBinary` | send binary to all clients in a room |
| `bolt_ws_room_members(server, room)` | `wsRoomMembers` | JSON array of client IDs in a room |
| `bolt_ws_room_count(server, room)` | `wsRoomCount` | number of clients in a room |
### WS Connection Limits

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_ws_max_connections(server, max)` | `setWsMaxConnections` | set max total WebSocket connections |
| `bolt_ws_max_per_ip(server, max)` | `setWsMaxPerIp` | set max WebSocket connections per IP |
### WS Rate Limit & Event Abort

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_ws_message_rate_limit(server, rate)` | `setWsMessageRateLimit` | set per-client WS message rate limit (msgs/sec, 0=disable) |
| `bolt_ws_event_abort(server)` | `wsEventAbort` | abort current WS event from before middleware |
| `bolt_ws_dropped_count(server)` | `wsDroppedCount` | number of dropped WS messages |
### Caching

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_cache_set(server, key, value, ttl_seconds)` | `cacheSet`, `cacheSetTTL` | cache a value |
| `bolt_cache_get(server, key)` | `cacheGet` | cached value or empty string |
| `bolt_cache_delete(server, key)` | `cacheDelete` | remove from cache |
| `bolt_cache_clear(server)` | `cacheClear` | clear all cache |
### Server Configuration

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_set_timeout(server, ms)` | `setTimeout` | set the handler deadline. |
| `bolt_set_body_limit(server, bytes)` | `setBodyLimit` | set max body size |
| `bolt_force_secure_cookies(server, enabled)` | `forceSecureCookies` | force Secure flag on session cookies even without TLS |
| `bolt_request_id_uuid(server, enabled)` | `requestIdUuid` | use UUIDv4 X-Request-Id values (globally unique across processes/restarts) instead of the default cheap hex counter. |
| `bolt_set_multipart_field_count_limit(server, max_fields)` | `setMultipartFieldCountLimit` | set max multipart fields |
| `bolt_set_multipart_field_size_limit(server, bytes)` | `setMultipartFieldSizeLimit` | set max bytes per multipart field |
| `bolt_set_session_capacity(server, max_entries)` | `setSessionCapacity` | set session cache max capacity |
| `bolt_set_session_ttl(server, seconds)` | `setSessionTTL` | set session TTL in seconds |
| `bolt_set_cache_capacity(server, max_entries)` | `setCacheCapacity` | set cache max capacity |
| `bolt_set_cache_ttl(server, seconds)` | `setCacheTTL` | set cache default TTL in seconds |
| `bolt_ip_whitelist(server, ip)` | `ipWhitelist` | add IP to whitelist |
| `bolt_ip_blacklist(server, ip)` | `ipBlacklist` | add IP to blacklist |
| `bolt_proxy_whitelist(server, ip)` | `proxyWhitelist` | add trusted proxy IP |
### CSRF Protection

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_enable_csrf(server, secret)` | `enableCsrf` | enable CSRF protection |
| `bolt_csrf_auto_verify(server)` | `csrfAutoVerify` | enable automatic CSRF verification for state-changing methods |
| `bolt_csrf_token(server)` | `csrfToken` | generate signed CSRF token (session_id.timestamp.hmac) |
| `bolt_verify_csrf(server, token)` | `verifyCsrf` | 1 if valid (checks session_id + HMAC + 1h expiry) |
| `bolt_health_status(server)` | `healthCheck` | JSON health status |
### Scheduled jobs

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_cron_every(server, seconds, handler_name)` | `every` | job id |
| `bolt_cron_named(server, name, seconds, handler_name)` | `cron` | job id |
| `bolt_cron_cancel(server, id)` | `cancelJob` | 1 when a job was cancelled, else 0 |
| `bolt_cron_remove(server, name)` | `removeJob` | 1 when a job was removed, else 0 |
| `bolt_cron_list(server)` | `listJobs` | list of job lists with :id, :name, :interval, :runs and :lastError entries |
### JSON Schema Validation

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_validate_json(json_str, schema_str)` | `validateJson` | 1 if valid, 0 if not |
| `bolt_validate_json_errors(json_str, schema_str)` | `validateJsonErrors` | JSON array of errors |
### ETag

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_etag(content)` | `etag` | generate ETag hash |
### SSE (broadcast pattern)

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_sse_route(server, path, handler)` | `@sse` | add SSE route |
| `bolt_sse_broadcast(server, path, data[, params])` | `sseBroadcast`, `sseBroadcastParams` | number of clients notified (-1 on error) |
| `bolt_sse_broadcast_event(server, path, event_name, data[, params])` | `sseBroadcastEvent`, `sseBroadcastEventParams` | number of clients notified (-1 on error) |
| `bolt_sse_filter_params(server, path)` | `sseFilterParams` | enable param-based event filtering for an SSE route |
| `bolt_sse_max_subscribers(server, max)` | `sseMaxSubscribers` | set max concurrent SSE subscribers per route |
### Global Middleware

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_before(server, handler)` | `@before` | add before middleware (runs before each request) |
| `bolt_after(server, handler)` | `@after` | add after middleware (runs after each request) |
### OpenAPI

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_openapi_spec(server, spec_json)` | `setOpenApiSpec` | set OpenAPI spec JSON |
| `bolt_openapi_route(server)` | `enableDocs` | enable OpenAPI docs (spec generated at server start) |
| `bolt_openapi_info(server, title, version, description)` | `setDocsInfo` | set OpenAPI metadata |
| `bolt_route_describe(server, method, path, description)` | `describe` | set route description |
| `bolt_route_tag(server, method, path, tag)` | `tag` | add tag to route |
| `bolt_add_constraint(server, handler_name, param_name, pattern)` | `where` | add route param constraint |
| `bolt_route_body_schema(server, method, path, schema_json)` | `schema` | set the request body JSON Schema on the route with that method and path. |
| `bolt_route_params_schema(server, method, path, schema_json)` | `schemaParams` | set the path and query params JSON Schema on the route with that method and path. |
| `bolt_route_response_schema(server, method, path, status, schema_json)` | `schemaResponse` | declare a response JSON Schema for one status code on the route with that method and path, used by the generated OpenAPI document. |
### Route Constraints (Regex validation)

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_validate_param(server, param_name, regex_pattern)` | `validateParam` | validate a route param against regex |
| `bolt_validate_regex(value, regex_pattern)` | `matchRegex` | validate any string against regex |
### URL Encoding & Time

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_urlencode(string)` | `urlEncode` | encoded_string |
| `bolt_urldecode(string)` | `urlDecode` | decoded_string |
| `bolt_unixtime()` | `unixtime` | current Unix timestamp in seconds |
| `bolt_unixtime_ms()` | `unixtimeMs` | current Unix timestamp in milliseconds |
### Base64

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_base64_encode(str)` | `base64Encode` | string |
| `bolt_base64_decode(str)` | `base64Decode` | string |
| `bolt_base64_url_encode(str)` | `base64UrlEncode` | string (URL-safe) |
| `bolt_base64_url_decode(str)` | `base64UrlDecode` | string |
### JSON functions

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_json_encode(ring_list)` | `jsonEncode` | json_string Converts a Ring list to JSON string |
| `bolt_json_decode(json_string)` | `wsClientList`, `wsRoomMembers`, `jsonBody`, `jsonDecode`, `validateJsonErrors`, `jwtDecode`, `basicAuthDecode` | ring_list Parses JSON string to Ring list |
| `bolt_json_pretty(ring_list)` | `jsonPretty` | json_string (formatted) |
| `bolt_json_true()` | `jsonTrue` | JSON true sentinel string |
| `bolt_json_false()` | `jsonFalse` | JSON false sentinel string |
| `bolt_json_is_true(value)` | `jsonIsTrue` | 1.0 if value is JSON true, else 0.0 Only the raw (random per-process) true sentinel counts; a backslash-escaped literal sentinel, as produced by `bolt_json_decode` for a JSON string, never passes. |
| `bolt_json_is_false(value)` | `jsonIsFalse` | 1.0 if value is JSON false, else 0.0 |
| `bolt_json_tobool(value)` | `jsonToBool` | 1.0 for true, 0.0 for false, error otherwise |
### Environment (.env)

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_env_load()` | `Env.init`, `Env.loadEnv` | number (1 on success, 0 if .env not found): load .env from current directory |
| `bolt_env_load_file(path)` | `Env.loadFile` | number (1 on success): load specific .env file |
| `bolt_env_get(key)` | `Env.getVar` | string: get env var (empty string if not found) |
| `bolt_env_set(key, value)` | `Env.setVar` | number (1 on success): set env var (only before bolt_listen is called) |
| `bolt_env_get_or(key, default)` | `Env.getOr` | string: get with fallback |
### Password hashing

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_hash_argon2(password)` | `Hash.argon2` | string - hash with argon2id, return PHC string |
| `bolt_verify_argon2(password, hash)` | `Hash.verifyArgon2` | number (0/1) |
| `bolt_hash_bcrypt(password)` | `Hash.bcrypt` | string - hash with bcrypt (default cost) |
| `bolt_verify_bcrypt(password, hash)` | `Hash.verifyBcrypt` | number (0/1) |
| `bolt_hash_scrypt(password)` | `Hash.scrypt` | string - hash with scrypt |
| `bolt_verify_scrypt(password, hash)` | `Hash.verifyScrypt` | number (0/1) |
### Validation

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_validate_email(str)` | `Validate.email` | 0/1 |
| `bolt_validate_url(str)` | `Validate.url` | 0/1 |
| `bolt_validate_ip(str)` | `Validate.ip` | 0/1 |
| `bolt_validate_ipv4(str)` | `Validate.ipv4` | 0/1 |
| `bolt_validate_ipv6(str)` | `Validate.ipv6` | 0/1 |
| `bolt_validate_uuid(str)` | `Validate.uuid` | 0/1 |
| `bolt_validate_json_string(str)` | `Validate.jsonString` | 0/1 |
| `bolt_validate_length(str, min, max)` | `Validate.length` | 0/1 |
| `bolt_validate_range(num, min, max)` | `Validate.range` | 0/1 |
| `bolt_validate_alpha(str)` | `Validate.alpha` | 0/1 |
| `bolt_validate_alphanumeric(str)` | `Validate.alphanumeric` | 0/1 |
| `bolt_validate_numeric(str)` | `Validate.numeric` | 0/1 |
### Crypto (AES-GCM + HMAC)

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_aes_encrypt(plaintext, key)` | `Crypto.aesEncrypt` | string (base64 encoded [salt] nonce+ciphertext)  String keys (anything but a raw 32-byte key) are stretched with Argon2id using a random 16-byte salt prepended to the output: `salt(16) \|\| nonce(12) \|\| ciphertext`. |
| `bolt_aes_decrypt(ciphertext_b64, key)` | `Crypto.aesDecrypt` | string (base64 encoded plaintext)  Reads the salt prefix when the key is a string key (see `bolt_aes_encrypt`). |
| `bolt_hmac_sha256(message, key)` | `Crypto.hmacSha256` | string (hex) |
| `bolt_hmac_verify(message, key, signature_hex)` | `Crypto.hmacVerify` | 0/1 |
### DateTime

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_datetime_now()` | `DateTime.now` | string (ISO 8601 local) |
| `bolt_datetime_now_utc()` | `DateTime.nowUtc` | string (ISO 8601 UTC) |
| `bolt_datetime_timestamp()` | `DateTime.timestamp` | number (unix seconds) |
| `bolt_datetime_timestamp_ms()` | `DateTime.timestampMs` | number (unix millis) |
| `bolt_datetime_format(timestamp, format_str)` | `DateTime.formatDate` | string (0 on invalid timestamp or format) |
| `bolt_datetime_parse(date_str, format_str)` | `DateTime.parseDate` | number (timestamp, 0 on failure) |
| `bolt_datetime_diff(ts1, ts2)` | `DateTime.diff` | number (seconds between, ts1 - ts2) |
| `bolt_datetime_add_days(timestamp, days)` | `DateTime.addDays` | number (0 on invalid input or overflow) |
| `bolt_datetime_add_hours(timestamp, hours)` | `DateTime.addHours` | number (0 on invalid input or overflow) |
### Sanitize

| Function | DSL entry point | Behavior |
|---|---|---|
| `bolt_sanitize_html(input)` | `Sanitize.html` | string (strips dangerous tags, keeps safe ones) |
| `bolt_sanitize_strict(input)` | `Sanitize.strict` | string (strips ALL HTML) |
| `bolt_escape_html(input)` | `Sanitize.escapeHtml` | string (escapes for HTML body context) |
| `bolt_escape_attr(input)` | `Sanitize.escapeAttr` | string (safe for HTML attribute values, including unquoted) |
| `bolt_escape_js(input)` | `Sanitize.escapeJs` | string (safe for single- or double-quoted JavaScript string literals; NOT for backtick template literals) |
| `bolt_escape_js_dq(input)` | `Sanitize.escapeJsDq` | string (safe for single- or double-quoted JavaScript string literals; NOT for backtick template literals) |
| `bolt_escape_url(input)` | `Sanitize.escapeUrl` | string (URL-encode for safe embedding in URL query values) |
