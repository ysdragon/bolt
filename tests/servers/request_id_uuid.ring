load "bolt.ring"

# Opt-in UUIDv4 request ids (globally unique across processes/restarts).
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    requestIdUuid()

    @get("/health", func { $bolt.send("ok") })

    @get("/id", func {
        $bolt.json([:id = $bolt.requestId()])
    })
}
