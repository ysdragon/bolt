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

    before("wsTargetingGuard")

    @post("/docs-target", func {
        $bolt.json([:status = "docs-target"])
    })

    enableDocs()
    setDocsInfo("Targeting API", "1.0.0", "API for schema targeting tests")

    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    before("setTargetingHeader")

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

    @get("/where-static/:id", func {
        $bolt.json([:status = "where-static"])
    })

    @static("/public3", "tests/static_test")

    where("id", "[0-9]+")

    @get("/where-sse/:id", func {
        $bolt.json([:status = "where-sse"])
    })

    @sse("/events2")

    where("id", "[0-9]+")

    @get("/before-static", func {
        $bolt.json([:status = "before-static"])
    })

    @static("/public4", "tests/static_test")

    before("setTargetingHeader")

    @get("/limit-static", func {
        $bolt.json([:status = "limit-static"])
    })

    @static("/public5", "tests/static_test")

    routeRateLimit(1, 60)

    @post("/bad-static-guarded", func {
        $bolt.json([:status = "bad-static-guarded"])
    })

    # An invalid static mount raises and is caught here. The
    # failed registration must leave the previous route as the
    # modifier target, so the schema() below still binds to
    # /bad-static-guarded instead of being skipped.
    try
        @static("badpath", "tests/static_test")
    catch
        ? "bad static mount rejected as expected"
    done

    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')

    @post("/after-bad-static", func {
        $bolt.json([:status = "after-bad-static"])
    })
    schema('{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1}}}')
}

func chat_on_message()
    $bolt.wsSendTo($bolt.wsClientId(), $bolt.wsEventMessage())

func setTargetingHeader()
    $bolt.setHeader("X-Targeting-Before", "applied")

func wsTargetingGuard()
    $bolt.wsSendTo($bolt.wsClientId(), "guard-ran")
