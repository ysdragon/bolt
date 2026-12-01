load "bolt.ring"
new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)
    $nErrors = 0
    @get("/health", func { $bolt.json([:status = "ok"]) })
    # The error handler increments $nErrors; passerror resumes execution at the
    # line AFTER the error, which reads $nErrors. If the error handler fails to
    # fire on a later request (stuck lActiveError), the count stalls.
    @get("/boom", func {
        x = 1 / 0
        $bolt.json([:errors_seen = $nErrors])
    })
    @error(func {
        $nErrors = $nErrors + 1
    })
}
