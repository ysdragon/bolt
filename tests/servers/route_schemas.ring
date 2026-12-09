load "bolt.ring"


new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    $nCreates = 0

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    enableDocs()
    setDocsInfo("Schema API", "1.0.0", "API for route schema tests")

    @post("/users", func {
        $nCreates = $nCreates + 1
        data = $bolt.jsonBody()
        $bolt.jsonWithStatus(201, [:id = 1, :name = data[:name]])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1},"age":{"type":"integer","minimum":0}}}')
    schemaResponse(201, '{"type":"object","properties":{"id":{"type":"integer"},"name":{"type":"string"}}}')

    @get("/users/:id", func {
        $bolt.json([:id = $bolt.param("id"), :verbose = $bolt.query("verbose")])
    })
    schemaParams('{"type":"object","required":["id"],"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"type":"string","enum":["0","1"]}}}')

    @post("/upload", func {
        $bolt.json([:status = "uploaded"])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/upload-params", func {
        $bolt.json([:status = "uploaded", :verbose = $bolt.query("verbose")])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')
    schemaParams('{"type":"object","properties":{"verbose":{"type":"string","enum":["0","1"]}}}')

    @get("/creates", func {
        $bolt.json([:creates = $nCreates])
    })

    @get("/plain", func {
        $bolt.json([:status = "plain"])
    })

    @get("/ref-users/:id", func {
        $bolt.json([:id = $bolt.param("id"), :verbose_all = $bolt.queryAll("verbose")])
    })
    schemaParams('{"type":"object","required":["id"],"$defs":{"flag":{"type":"string","enum":["0","1"]}},"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"$ref":"#/$defs/flag"}}}')

    @get("/defs-users/:id", func {
        $bolt.json([:id = $bolt.param("id"), :verbose_all = $bolt.queryAll("verbose")])
    })
    schemaParams('{"type":"object","required":["id"],"definitions":{"flag":{"type":"string","enum":["0","1"]}},"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"$ref":"#/definitions/flag"}}}')

    @get("/pct-users/:id", func {
        $bolt.json([:id = $bolt.param("id"), :verbose_all = $bolt.queryAll("verbose")])
    })
    schemaParams('{"type":"object","required":["id"],"$defs":{"a b":{"type":"string","enum":["0","1"]}},"properties":{"id":{"type":"string","pattern":"^[0-9]+$"},"verbose":{"$ref":"#/$defs/a%20b"}}}')

    @get("/items", func {
        $bolt.json([:x_all = $bolt.queryAll("x")])
    })
    schemaParams('{"type":"object","additionalProperties":{"type":"string","enum":["0","1"]}}')

    @get("/flags", func {
        $bolt.json([:x_a_all = $bolt.queryAll("x_a")])
    })
    schemaParams('{"type":"object","patternProperties":{"^x_":{"type":"string","enum":["0","1"]}}}')

    @get("/things/:id", func {
        $bolt.json([:id = $bolt.param("id"), :a_all = $bolt.queryAll("a"), :b = $bolt.query("b")])
    })
    schemaParams('{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"a":{"enum":["0","1"]},"b":{"type":"string"}},"if":{"properties":{"a":{"const":"0"}}},"then":{"required":["b"]}}')
}
