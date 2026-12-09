---
title: "OpenAPI Documentation"
date: 2026-05-19
weight: 23
summary: "Swagger UI, API metadata, custom specs, and auto-generated homepage"
---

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

### Schema References

Local `$ref` pointers in route schemas (into `$defs` or `definitions`) are inlined when the OpenAPI document is generated, for body, parameter, and response schemas alike. Fragments are percent-decoded before lookup, so `#/$defs/a%20b` resolves to the `a b` definition. Sibling keywords next to a `$ref` intersect with the referenced schema (emitted as `allOf` on collision) instead of overwriting it. References that cannot be resolved locally (external files, cycles) are omitted from the generated document, along with the schema that contained them; generation never fails over them.
