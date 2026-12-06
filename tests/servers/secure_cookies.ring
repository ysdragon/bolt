load "bolt.ring"


new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    forceSecureCookies()

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @get("/ordinary", func {
        $bolt.setCookie("ordinary", "1")
        $bolt.send("ok")
    })

    @get("/optout", func {
        $bolt.setCookieEx("optout", "2", "Path=/; Max-Age=3600")
        $bolt.send("ok")
    })

    @get("/explicit-secure", func {
        $bolt.setCookieEx("explicit", "3", "Path=/; Secure")
        $bolt.send("ok")
    })
}
