---
title: "Route Modifiers"
date: 2026-05-19
weight: 3
summary: "Parameter constraints, descriptions, tags, prefixes, and per-route middleware"
---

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

### Wildcard / Catch-All Segments

A `*` segment in a route pattern matches the remainder of the URL path:

```ring
# Named - capture via $bolt.param
@get("/files/*path", func { ... })      # /{path:.*}

# Anonymous - match only, no param
@get("/*", func { ... })                # /{_:.*}
```

Wildcards must be the last path segment.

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

### schema(cJson)
Validate the JSON request body against a JSON Schema. Invalid bodies return `400` with `{"error":"validation failed","details":[...]}` before the handler runs. Every non-multipart body is parsed as JSON, so form-urlencoded and empty bodies also fail when a body schema is declared; multipart requests skip the body schema but still validate parameters. Also appears as the OpenAPI `requestBody`.

```ring
@post("/users", func { ... })
schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')
```

### schemaParams(cJson)
Validate merged path and query parameters against a JSON Schema (object; all values are strings). Invalid parameters return `400` with details. Also appears in OpenAPI parameters.

```ring
@get("/users/:id", func { ... })
schemaParams('{"type":"object","properties":{"id":{"type":"string","pattern":"^[0-9]+$"}}}')
```

### schemaResponse(nStatus, cJson)
Document a response schema in the OpenAPI document. Documentation only; responses are not validated at runtime.

```ring
@post("/users", func { ... })
schemaResponse(201, '{"type":"object","properties":{"id":{"type":"integer"}}}')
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
replacing any earlier limit.

```ring
@get("/api/data", func { ... })
routeRateLimit(100, 60)
```
