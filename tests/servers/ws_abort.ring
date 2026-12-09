load "bolt.ring"

# Regression fixture: an aborted WS event must not
# leak its abort state into the next event.
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    @get("/health", func { $bolt.send("ok") })

    @ws("/ws", func { }, func {
        # main handler aborts its OWN event
        $bolt.wsEventAbort()
        $bolt.wsSendTo($bolt.wsClientId(), "should-not-arrive")
    }, func { })

    @ws("/ws2", func { }, func {
        $bolt.wsSendTo($bolt.wsClientId(), "second-ok")
    }, func { })
}
