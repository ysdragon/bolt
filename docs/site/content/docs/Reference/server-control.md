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

```ring
$bolt.stop()
$bolt.free()
```
