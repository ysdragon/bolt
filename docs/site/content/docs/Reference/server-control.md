---
title: "Server Control"
weight: 25
summary: "Start and stop the server"
---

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

### $bolt.free()
Release the server object. Safe to call more than once: the DSL wrapper nulls `pHandle` after the first release. Call only after the server has stopped (`bolt_listen` returned); the handle is unusable afterwards. Typical apps create one server per process, so skipping this leaks a bounded amount only. The low-level `bolt_free(cpointer)` does not null the caller's cpointer, so call it exactly once.

Call `stop()` from a handler to shut down. A shutdown initiated inside a handler does not permit freeing the server from that handler flow: the handler runs while `bolt_listen` is still active, and `bolt_free` refuses with an error while the server is running or still stopping. The server is released only after `bolt_listen` returns, once execution is past the server block on the main flow (call `free()` there on the server instance, or let the process exit reclaim it), so this example has no trailing `free()` call. Guard the shutdown route: verify authorization before calling `stop()`, and use POST so the shutdown cannot be triggered by a plain link or crawler. The JWT secret must be a private, deployment-specific value of at least 32 bytes, read from the environment; keep it out of source control. Check the secret at startup: a missing or short secret makes `jwtVerify` raise an error inside the handler on every shutdown request, so the misconfiguration stays silent instead of failing loudly; refuse to start without a valid one. Only a token carrying a `role` claim of `admin` may shut the server down; issue such a token with `jwtEncodeExp` including `:role = "admin"`.

```ring
env = new Env()
cSecret = env.getVar("JWT_SECRET")
if cSecret = ""
    raise("JWT_SECRET must be set; refusing to use a public default")
ok
if len(cSecret) < 32
    raise("JWT_SECRET must be at least 32 bytes")
ok

new Bolt() {
    port = 3000
    @post("/shutdown", func {
        cAuth = $bolt.header("Authorization")
        if cAuth = "" or not substr(cAuth, "Bearer ")
            $bolt.unauthorized()
            return
        ok
        cToken = substr(cAuth, 8)
        if !$bolt.jwtVerify(cToken, cSecret)
            $bolt.unauthorized()
            return
        ok
        aClaims = $bolt.jwtDecode(cToken, cSecret)
        if aClaims = NULL
            $bolt.forbidden()
            return
        ok
        if aClaims[:role] != "admin"
            $bolt.forbidden()
            return
        ok
        $bolt.stop()
    })
}
# bolt_listen has returned here; the server may now be released
# with free() on the instance, or reclaimed at process exit.
```
