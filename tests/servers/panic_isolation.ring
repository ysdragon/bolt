load "bolt.ring"

# Regression fixture: session locks must not poison
# and the server must stay healthy across many session requests.
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    @get("/health", func { $bolt.send("ok") })

    @get("/sess", func {
        $bolt.setSession("k", "v")
        $bolt.json([:v = $bolt.getSession("k")])
    })

    @get("/sess-panic", func {
        $bolt.setSession("k", "v")
        raise("intentional session panic")
    })

    @get("/safe", func { $bolt.json([:ok = 1]) })
}
