load "bolt.ring"
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))
    @get("/health", func { $bolt.send("ok") })
    @get("/slow", func {
        # Signal entry through a file: handler execution is serialized
        # on the VM thread, so a second request could never observe a
        # flag while this loop is running.
        cMarker = sysget("BOLT_TEST_MARKER")
        if cMarker != ""
            write(cMarker, "entered")
        ok
        nT = clock()
        while (clock() - nT) < 2000000
        end
        $bolt.send("slow-done")
    })
}
