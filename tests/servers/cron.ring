load "bolt.ring"


new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    $nTicks = 0
    $nNamed = 0
    $nBad = 0
    $nRuntime = 0

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    $nTickJob = every(1, func {
        $nTicks = $nTicks + 1
    })

    cron("named", 1, func {
        $nNamed = $nNamed + 1
    })

    every(1, func {
        $nBad = $nBad + 1
        raise("job failure for testing")
    })

    @get("/counts", func {
        $bolt.json([:ticks = $nTicks, :named = $nNamed, :bad = $nBad, :runtime = $nRuntime])
    })

    @get("/jobs", func {
        $bolt.json($bolt.listJobs())
    })

    @get("/cancel-tick", func {
        $bolt.json([:cancelled = $bolt.cancelJob($nTickJob)])
    })

    @get("/replace-named", func {
        nId = $bolt.cron("named", 1, func {
            $nNamed = $nNamed + 100
        })
        $bolt.json([:id = nId])
    })

    @get("/remove-named", func {
        $bolt.json([:removed = $bolt.removeJob("named")])
    })

    @get("/add-runtime-job", func {
        nId = $bolt.every(1, func {
            $nRuntime = $nRuntime + 1
        })
        $bolt.json([:id = nId])
    })

    @get("/bad-interval", func {
        try
            $bolt.every(0, func { })
            $bolt.json([:raised = 0])
        catch
            $bolt.json([:raised = 1])
        done
    })

    @get("/bad-handler-name", func {
        cName = $bolt.query("name")
        try
            $bolt.every(1, cName)
            $bolt.json([:raised = 0])
        catch
            $bolt.json([:raised = 1])
        done
    })

    @get("/good-handler-name", func {
        nId = $bolt.every(1, "cron_test_tick")
        $bolt.json([:id = nId])
    })
}

func cron_test_tick {
    $nRuntime = $nRuntime + 1
}
