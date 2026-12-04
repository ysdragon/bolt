---
title: "Route Schemas"
weight: 21
summary: "Per-route JSON Schema validation with OpenAPI generation"
---

### Validating Request Bodies

Attach a JSON Schema to a route with `schema()`. Requests whose JSON body fails the schema are rejected with `400` and a JSON error body before your handler runs:

```ring
new Bolt() {
    port = 3000

    @post("/users", func {
        data = $bolt.jsonBody()
        $bolt.jsonWithStatus(201, [:id = 1, :name = data[:name]])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1},"age":{"type":"integer","minimum":0}}}')
}
```

A request with a missing or invalid `name` gets:

```json
{"error":"validation failed","details":["\"name\" is a required property"]}
```

A body that is not valid JSON is also rejected with `400`.

### Validating Parameters

`schemaParams()` validates path and query parameters together. All parameter values are strings, so use `type: "string"` with `pattern` or `enum`:

```ring
@get("/users/:id", func {
    $bolt.json([:id = $bolt.param("id")])
})
schemaParams('{"type":"object","properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"type":"string","enum":["0","1"]}}}')
```

### Documenting Responses

`schemaResponse()` declares the schema of a response for the OpenAPI document. It does not validate responses at runtime:

```ring
@post("/users", func {
    $bolt.jsonWithStatus(201, [:id = 1])
})
schemaResponse(201, '{"type":"object","properties":{"id":{"type":"integer"}}}')
```

### OpenAPI Integration

When docs are enabled with `enableDocs()`, route schemas appear in the generated OpenAPI document automatically: the body schema becomes the operation `requestBody`, parameter schemas are attached to path parameters and added as query parameters, and declared responses are listed with their schemas.

### Notes

- Schemas are checked when registered; invalid JSON or an invalid schema raises an error immediately.
- A schema that does not compile fails server start with a clear message.
- Routes without schemas behave exactly as before.
- A body schema implies a JSON body; a multipart request to such a route fails JSON parsing and returns `400`.
