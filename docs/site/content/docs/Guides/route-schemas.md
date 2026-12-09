---
title: "Route Schemas"
date: 2026-12-04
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

Local `$ref` pointers in a schema are inlined into the generated document. A schema that contains a `$ref` which cannot be resolved locally (a cyclic reference, an external reference, or an expansion past the size budget) is omitted from the generated document instead of carrying a dangling reference. Runtime validation is unaffected: the schema still validates requests exactly as declared.

### Notes

- Schemas are checked when registered; invalid JSON or an invalid schema raises an error immediately.
- A schema that does not compile fails server start with a clear message.
- Routes without schemas behave exactly as before.
- Body schemas are JSON-only: every non-multipart request body (including form-urlencoded and empty bodies) is parsed as JSON and returns `400` if parsing fails. Multipart requests skip body-schema validation (their form fields and files are not JSON), while parameter schemas still apply to them.
- When a query key repeats (`?verbose=0&verbose=1`), every value is checked against the parameter schema, not just the first.
- Repeated values are validated in every combination: each combination of one value per repeated key is checked as a whole, up to 256 combinations per request. A request whose repeated values combine into more than 256 possibilities is rejected with `400` and the detail `too many combinations of repeated query parameter values to validate (limit 256)` instead of being partially checked.
