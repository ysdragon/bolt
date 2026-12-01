load "bolt.ring"


new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    # Two routes intentionally reuse one named handler. routeRateLimit()
    # applies to the last route definition; it must cover both routes, not
    # just the first one with this handler name.
    @get("/a", "shared_limit_handler")
    @get("/b", "shared_limit_handler")
    routeRateLimit(1, 60)
}

func shared_limit_handler {
    $bolt.send("ok")
}
