load "bolt.ring"

# Regression fixture: static routes must enforce IP lists.
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    ipBlacklist("127.0.0.1")

    @get("/health", func { $bolt.send("ok") })

    @get("/api", func {
        $bolt.json([:ok = 1])
    })

    @static("/public", "tests/static_test")
}
