load "bolt.ring"

new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @error(:recovery_handler)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @get("/boom-meta", func {
        $bolt.setHeader("X-Before", "drop")
        $bolt.setCookie("theme", "dark")
        raise("boom for testing")
    })

    @get("/boom-body", func {
        $bolt.setHeader("X-Before", "drop")
        $bolt.setCookie("theme", "dark")
        raise("boom body for testing")
    })
}

func recovery_handler
    $bolt.setHeader("X-Recovery", "yes")
    $bolt.setCookie("notice", "seen")
    if $bolt.path() = "/boom-body"
        $bolt.json([:recovered = true])
    ok
