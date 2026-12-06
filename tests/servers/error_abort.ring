load "bolt.ring"
new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)
    $nHandler = 0
    $nErrors = 0
    $nAfter = 0
    @get("/health", func { $bolt.json([:status = "ok"]) })
    # The guard raises before the handler runs. Dispatch must stop
    # there: the handler counter stays put and the error handler
    # answers instead.
    @get("/guarded", func {
        $nHandler = $nHandler + 1
        $bolt.json([:handler = $nHandler])
    })
    before("failingGuard")
    # The handler raises. Dispatch must skip the after middleware
    # and let the error handler answer.
    @get("/boom", func {
        raise("handler failure for testing")
    })
    after("countAfter")
    # passerror resumes inside the handler after the error line, so
    # the handler still answers with the error count it observed.
    @get("/recover", func {
        x = 1 / 0
        $bolt.json([:errors_seen = $nErrors])
    })
    @get("/counts", func {
        $bolt.json([:handler = $nHandler, :errors = $nErrors, :after = $nAfter])
    })
    @error(func {
        $nErrors = $nErrors + 1
        $bolt.json([:error = "handled", :errors = $nErrors])
    })
}

func failingGuard() {
    raise("guard failure for testing")
}

func countAfter() {
    $nAfter = $nAfter + 1
}
