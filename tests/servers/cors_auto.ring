load "bolt.ring"

# Regression fixture: corsOrigin() alone must enable CORS.
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    corsOrigin("https://app.example")

    @get("/health", func { $bolt.send("ok") })

    @get("/cors-probe", func {
        $bolt.json([:ok = 1])
    })
}
