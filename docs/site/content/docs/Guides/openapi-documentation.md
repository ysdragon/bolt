---
title: "OpenAPI Documentation"
date: 2026-05-19
weight: 19
summary: "Auto-generated Swagger UI and API documentation"
---

### Auto-Generated Docs

```ring
new Bolt() {
    port = 3000
    
    # Set API info
    setDocsInfo("User API", "2.0.0", "API for managing users")
    
    # Enable Swagger UI at /docs
    enableDocs()
    
    # Document routes
    @get("/users", func {
        $bolt.json([:users = []])
    })
    describe("List all users")
    tag("Users")
    
    @get("/users/:id", func {
        $bolt.json([:id = $bolt.param("id")])
    })
    where("id", "[0-9]+")
    describe("Get user by ID")
    tag("Users")
    
    @post("/users", func {
        data = $bolt.jsonBody()
        $bolt.jsonWithStatus(201, [:id = 1])
    })
    describe("Create new user")
    tag("Users")
}
```

Visit `http://localhost:3000/docs` for interactive Swagger UI.

### Route Schemas in the Spec

Routes can declare JSON Schemas with `schema()`, `schemaParams()`, and `schemaResponse()`. The generated document includes them as the operation `requestBody`, parameter schemas, and declared responses. Body and parameter schemas also validate requests at runtime. See [Route Schemas](../route-schemas/) for details.

```ring
@post("/users", func {
    data = $bolt.jsonBody()
    $bolt.jsonWithStatus(201, [:id = 1])
})
describe("Create new user")
tag("Users")
schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')
schemaResponse(201, '{"type":"object","properties":{"id":{"type":"integer"}}}')
```

### Default Homepage

Add an auto-generated homepage at `/` that displays server info and links to the API docs:

```ring
new Bolt() {
    port = 3000

    setDocsInfo("My API", "1.0.0", "My awesome API")
    enableDocs()
    homepage()  # Adds "/" with server info (skips if "/" already defined)

    # Your routes...
}
```

### Schema References in the Generated Document

Local `$ref` pointers in route schemas (into `$defs` or `definitions`) are inlined when the OpenAPI document is generated, for body, parameter, and response schemas alike, so strict root-relative resolvers never meet a dangling `#/$defs/...` reference. Fragments are percent-decoded before lookup, so `#/$defs/a%20b` resolves to the `a b` definition. Sibling keywords next to a `$ref` intersect with the referenced schema (emitted as `allOf` on collision) instead of overwriting it. References that cannot be resolved locally (external files, cycles) are omitted from the generated document, along with the schema that contained them; for `schemaParams()` properties, the affected parameter is omitted instead. Generation never fails over them.
