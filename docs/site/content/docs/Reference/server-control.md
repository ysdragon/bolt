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

Call `stop()` from a handler to shut down, then `free()` after the server block returns. Guard the shutdown route: verify authorization before calling `stop()`, and use POST so the shutdown cannot be triggered by a plain link or crawler:

```ring
new Bolt() {
    port = 3000
    @post("/shutdown", func {
        cAuth = $bolt.header("Authorization")
        if cAuth = "" or not substr(cAuth, "Bearer ")
            $bolt.unauthorized()
            return
        ok
        cToken = substr(cAuth, 8)
        if !$bolt.jwtVerify(cToken, "my-secret-key-at-least-32-bytes!!")
            $bolt.unauthorized()
            return
        ok
        $bolt.stop()
    })
}
$bolt.free()
```
