load "bolt.ring"
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))
    @get("/health", func { $bolt.send("ok") })
    @get("/slow", func {
        nT = clock()
        while (clock() - nT) < 300000
        end
        $bolt.send("slow-done")
    })
}
