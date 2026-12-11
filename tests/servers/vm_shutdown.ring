load "bolt.ring"
new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))
    @get("/health", func { $bolt.send("ok") })
    @get("/slow", func {
        # Signal entry through a file: handler execution is serialized
        # on the VM thread, so a second request could never observe a
        # flag while this handler is running.
        cMarker = sysget("BOLT_TEST_MARKER")
        if cMarker != ""
            write(cMarker, "entered")
        ok
        # Stay in flight until the test creates the release file, so
        # SIGTERM is guaranteed to arrive mid-handler. The poll is
        # bounded so the handler cannot hang forever. The bound must
        # be huge because syssleep() is a no-op where the libc headers
        # do not define _POSIX_C_SOURCE >= 199309L (Ring os_e.c falls
        # through to returning 0 there: musl and FreeBSD builds); on
        # those platforms only the release-file check ends the loop,
        # while elsewhere syssleep(50) paces checks to 50 ms.
        cRelease = sysget("BOLT_TEST_RELEASE")
        nTries = 0
        nReleased = 0
        while nTries < 50000000 and nReleased = 0
            if cRelease != ""
                if fexists(cRelease)
                    nReleased = 1
                ok
            ok
            if nReleased = 0
                syssleep(50)
                nTries = nTries + 1
            ok
        end
        cDone = sysget("BOLT_TEST_DONE")
        if cDone != ""
            write(cDone, "done")
        ok
        $bolt.send("slow-done")
    })
}
