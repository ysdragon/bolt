load "bolt.ring"


new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    setBodyLimit(100)
    setTimeout(30000)
    forceSecureCookies()
    setMultipartFieldCountLimit(5)
    setMultipartFieldSizeLimit(1024)
    setSessionCapacity(100)
    setSessionTTL(3600)
    setCacheCapacity(100)
    setCacheTTL(300)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @post("/body-check", func {
        $bolt.json([:received = $bolt.body()])
    })

    @post("/body-oversized", func {
        $bolt.json([:received = $bolt.body()])
    })

    @post("/multipart-limit", func {
        $bolt.json([:fields = $bolt.formField("field1"), :files = $bolt.filesCount()])
    })

    @get("/session/config-test", func {
        $bolt.setSession("test_key", "test_value")
        val = $bolt.getSession("test_key")
        $bolt.json([:key = "test_key", :value = val])
    })

    @get("/cache/config-test", func {
        $bolt.cacheSet("cfg_key", "cfg_value")
        val = $bolt.cacheGet("cfg_key")
        $bolt.json([:key = "cfg_key", :value = val])
    })

    @get("/json-decode", func {
        result = $bolt.jsonDecode('{"name":"bolt","version":1}')
        $bolt.json([:decoded = result])
    })

    @get("/render-template-return", func {
        result = $bolt.renderTemplate("Hello {{ name }}!", [:name = "World"])
        $bolt.send(result)
    })

    @get("/openapi-spec", func {
        $bolt.setOpenApiSpec('{"openapi":"3.0.0","info":{"title":"Custom","version":"2.0.0"}}')
        $bolt.json([:set = true])
    })

    @get("/request/info", func {
        $bolt.json([
            :method = $bolt.method(),
            :path = $bolt.path(),
            :ip = $bolt.clientIp()
        ])
    })

    @get("/cache/capacity-test", func {
        for i = 1 to 150 {
            $bolt.cacheSet("key_" + i, "value_" + i)
        }
        count = 0
        for i = 1 to 150 {
            if $bolt.cacheGet("key_" + i) != "" { count++ }
        }
        $bolt.json([:capacity = count])
    })

    @get("/session/capacity-test", func {
        for i = 1 to 150 {
            $bolt.setSession("session_key_" + i, "value_" + i)
        }
        val = $bolt.getSession("session_key_100")
        $bolt.json([:found = val != ""])
    })

    # Security/session/cache configuration must raise once
    # the server is listening.
    @get("/enable-csrf-after-start", func {
        try
            $bolt.enableCsrf(copy("x", 32))
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/csrf-auto-after-start", func {
        try
            $bolt.csrfAutoVerify()
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/proxy-whitelist-after-start", func {
        try
            $bolt.proxyWhitelist("10.0.0.0/8")
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/session-capacity-after-start", func {
        try
            $bolt.setSessionCapacity(500)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/session-ttl-after-start", func {
        try
            $bolt.setSessionTTL(60)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/cache-capacity-after-start", func {
        try
            $bolt.setCacheCapacity(500)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/cache-ttl-after-start", func {
        try
            $bolt.setCacheTTL(60)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/multipart-fields-after-start", func {
        try
            $bolt.setMultipartFieldCountLimit(7)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/multipart-size-after-start", func {
        try
            $bolt.setMultipartFieldSizeLimit(2048)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    # forceSecureCookies() must add Secure to plain setCookie.
    @get("/force-secure-cookie", func {
        $bolt.setCookie("sec", "v")
        $bolt.send("ok")
    })

    # Post-start requestIdUuid() must raise.
    @get("/request-id-uuid-after-start", func {
        try
            $bolt.requestIdUuid()
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    # Out-of-range numeric config must raise, not truncate
    # or saturate (2^32 used to wrap to a 1-request rate-limit burst).
    @get("/rate-limit-huge-rejected", func {
        try
            $bolt.rateLimit(4294967296, 60)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/sse-max-huge-rejected", func {
        try
            $bolt.sseMaxSubscribers(4294967296)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/jwt-ttl-huge-rejected", func {
        try
            $bolt.jwtEncodeExp([:x = 1], "01234567890123456789012345678901", 4294967296)
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })
}
