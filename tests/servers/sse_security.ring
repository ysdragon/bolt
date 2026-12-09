load "bolt.ring"

# Regression fixture: SSE must enforce IP allow/deny lists.
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    ipBlacklist("127.0.0.1")

    @get("/health", func { $bolt.send("ok") })

    @sse("/events")
}
