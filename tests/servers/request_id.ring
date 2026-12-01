load "bolt.ring"

# Default request-id mode: hex of the global monotonic counter (cheap).
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    @get("/health", func { $bolt.send("ok") })

    @get("/id", func {
        $bolt.json([:id = $bolt.requestId()])
    })
}
