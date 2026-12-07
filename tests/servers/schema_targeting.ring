load "bolt.ring"

new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @post("/normal", func {
        $bolt.json([:status = "normal"])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/guarded", func {
        $bolt.json([:status = "guarded"])
    })

    @ws("/chat", "", :chat_on_message, "")

    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/docs-target", func {
        $bolt.json([:status = "docs-target"])
    })

    enableDocs()
    setDocsInfo("Targeting API", "1.0.0", "API for schema targeting tests")

    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/seq", func {
        $bolt.json([:which = "first"])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/seq", func {
        $bolt.json([:which = "second"])
    })
    schema('{"type":"object","required":["other"],"properties":{"other":{"type":"string","minLength":1}}}')

    @post("/sse-guarded", func {
        $bolt.json([:status = "sse-guarded"])
    })

    @sse("/events")

    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/after-sse", func {
        $bolt.json([:status = "after-sse"])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/static-guarded", func {
        $bolt.json([:status = "static-guarded"])
    })

    @static("/public2", "tests/static_test")

    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/after-static", func {
        $bolt.json([:status = "after-static"])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')
}

func chat_on_message()
    ? "chat message"
