load "bolt.ring"

# Fixture for test_callback_panic.py. The /panic-callback route calls
# bolt_test_panic(), a test-only Rust callback that panics on purpose.
# The panic boundary must turn it into a Ring error, which the
# try/catch here catches and turns into a 500 with caught=1.
# bolt_test_panic exists only in builds with the test-hooks Cargo
# feature; the pytest module skips unless BOLT_TEST_HOOKS=1.
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    @get("/health", func { $bolt.send("ok") })

    @get("/hook", func {
        $bolt.json([:available = isfunction("bolt_test_panic")])
    })

    @get("/panic-callback", func {
        try
            bolt_test_panic()
            $bolt.json([:caught = 0])
        catch
            $bolt.jsonWithStatus(500, [:caught = 1])
        done
    })

    @get("/safe", func { $bolt.json([:ok = 1]) })
}
