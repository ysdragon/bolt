load "bolt.ring"

testDir = sysget("BOLT_TEST_DIR")
env = new Env()
# Pre-start loading is allowed and must keep working.
env.loadFile(testDir + "/test.env")

new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @get("/env/get-var", func {
        val = env.getVar("HOME")
        $bolt.json([:key = "HOME", :value = val])
    })

    @get("/env/preloaded", func {
        $bolt.json([:value = env.getOr("TEST_ENV_VAR", "(not found)")])
    })

    @get("/env/load-file", func {
        try
            env.loadFile(testDir + "/test.env")
            $bolt.json([:value = env.getOr("TEST_ENV_VAR", "(not found)"), :blocked = 0])
        catch
            $bolt.json([:blocked = 1, :error = cCatchError])
        done
    })

    @post("/env/set", func {
        data = $bolt.jsonBody()
        sysset(data[:key], data[:value])
        $bolt.json([:set = 1])
    })

    @get("/env/key/:name", func {
        name = $bolt.param("name")
        value = env.getOr(name, "(not set)")
        $bolt.json([:key = name, :value = value])
    })

    @get("/env/load-env", func {
        try
            env.loadEnv()
            $bolt.json([:home = env.getVar("HOME"), :blocked = 0])
        catch
            $bolt.json([:blocked = 1, :error = cCatchError])
        done
    })

    @get("/env-load-after-start", func {
        n = 0
        try
            oEnv = new Env()
            n = oEnv.loadEnv()
        catch
            n = -1
        done
        $bolt.json([:ok = n])
    })
}
