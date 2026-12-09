load "bolt.ring"

oEnv = new Env()
$nTried = 0

new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    # Regression (round-3 CODE 1): after listen the env gate is closed,
    # so loadEnv() raises ring_error!. The @error handler below calls
    # setVar(), another ENV_GATE mutator. If the raise happens while
    # ENV_GATE is held, the handler deadlocks on the non-reentrant
    # mutex and this request (and the whole VM thread) hangs forever.
    @get("/trigger", func {
        oEnv.loadEnv()
        $bolt.json([:done = 1, :tried = $nTried])
    })

    @error(func {
        if $nTried = 0 {
            $nTried = 1
            oEnv.setVar("REPRO_KEY", "x")
        }
    })
}
