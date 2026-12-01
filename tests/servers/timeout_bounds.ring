load "bolt.ring"

# Regression fixture:
# - setTimeout must reject values that would overflow Instant/Duration
# - nested bolt_listen (startServer from a handler) must be rejected
new Bolt() {
    port = 8832

    @get("/health", func { $bolt.send("ok") })

    @get("/huge-timeout", func {
        try
            $bolt.setTimeout(999999999999999999999)
            $bolt.json([:rejected = 0])
        catch
            $bolt.json([:rejected = 1])
        done
    })

    @get("/zero-timeout", func {
        try
            $bolt.setTimeout(0)
            $bolt.json([:rejected = 0])
        catch
            $bolt.json([:rejected = 1])
        done
    })

    @get("/valid-timeout", func {
        try
            $bolt.setTimeout(5000)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/nested-listen", func {
        try
            $bolt.startServer()
            $bolt.json([:rejected = 0])
        catch
            $bolt.json([:rejected = 1])
        done
    })

    @get("/free-while-running", func {
        try
            $bolt.free()
            $bolt.json([:rejected = 0])
        catch
            $bolt.json([:rejected = 1])
        done
    })
}
