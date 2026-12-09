load "bolt.ring"


new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    rateLimit(100, 60)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @get("/limited", func {
        $bolt.json([:ok = 1])
    })
    routeRateLimit(3, 60)

    @post("/limited-post", func {
        $bolt.json([:ok = 1])
    })
    routeRateLimit(2, 60)

    @get("/global-limited", func {
        $bolt.json([:ok = 1])
    })
    routeRateLimit(5, 60)

    @get("/limited", func {
        $bolt.json([:ok = true])
    })
    routeRateLimit(3, 60)

    @post("/limited-post", func {
        $bolt.json([:ok = true])
    })
    routeRateLimit(2, 60)

    @get("/global-limited", func {
        $bolt.json([:ok = true])
    })

    @get("/limited-short-window", func {
        $bolt.json([:ok = 1])
    })
    routeRateLimit(2, 2)

    @get("/check-rate-limit", func {
        allowed = $bolt.checkRateLimit()
        $bolt.json([:allowed = allowed])
    })

    @error(func {
        $bolt.jsonWithStatus(500, [:error = true, :custom_error = true, :path = $bolt.path()])
    })

    @get("/cause-error", func {
        raise("intentional error")
    })

    @get("/health-check", func {
        $bolt.json($bolt.healthCheck())
    })

    ipWhitelist("127.0.0.1")
    ipBlacklist("10.0.0.1")
    proxyWhitelist("127.0.0.1")

    @get("/ip-allowed", func {
        $bolt.json([:allowed = true])
    })

    @get("/request/info", func {
        $bolt.json([
            :method = $bolt.method(),
            :path = $bolt.path(),
            :uri = $bolt.uri(),
            :ip = $bolt.clientIp(),
            :requestid = $bolt.requestId(),
            :useragent = $bolt.header("User-Agent")
        ])
    })

    @post("/json-body", func {
        $bolt.json([:parsed = true, :data = $bolt.jsonBody()])
    })

    @get("/ip-blocked", func {
        ip = $bolt.clientIp()
        $bolt.json([:ip = ip])
    })

    @get("/proxy-used", func {
        ip = $bolt.clientIp()
        $bolt.json([:ip = ip])
    })

    @get("/sign-short-secret", func {
        try
            $bolt.setCookieSecret("short")
            $bolt.setSignedCookie("k", "v")
            $bolt.json([:ok = 1])
        catch
            $bolt.json([:ok = 0])
        done
    })

    @get("/bcrypt-long", func {
        # A 72-byte password must be rejected explicitly, and a
        # truncating verifier must not be able to hide behind
        # the old check. The old check verified a 72-byte
        # password against the hash of its 71-byte prefix: a
        # truncating verifier returns 0 for that pair too,
        # because the NUL-terminated 71-byte key differs from
        # the first 72 bytes, so it could never detect
        # truncation coming back.
        #
        # The hash below is a legacy truncating bcrypt hash
        # (cost 5) of a password of 100 "x" characters: under
        # truncation every password that starts with 72 "x"
        # characters shares the same 72-byte key, so any of
        # them would verify against it. The current
        # non-truncating verifier must answer 0 for all of
        # them, exactly as it answers 0 for a plain wrong
        # password, while the 71-byte control still verifies.
        h = new Hash
        cPrefix = copy("a", 71)
        cHash = h.bcrypt(cPrefix)
        nHash71Ok = h.verifyBcrypt(cPrefix, cHash)
        nVerify72 = h.verifyBcrypt(copy("a", 72), cHash)
        nHash72Rejected = 0
        try
            h.bcrypt(copy("a", 72))
        catch
            nHash72Rejected = 1
        done
        cLegacyHash = "$2a$05$......................YgIDy4hFBdVlc/6LHnD9mX488r9cLd2"
        nVerifyLong100 = h.verifyBcrypt(copy("x", 100), cLegacyHash)
        nVerifyLong72 = h.verifyBcrypt(copy("x", 72), cLegacyHash)
        nVerifyLongTail = h.verifyBcrypt(copy("x", 72) + "different-tail", cLegacyHash)
        $bolt.json([
            :hash71_ok = nHash71Ok,
            :verify72 = nVerify72,
            :hash72_rejected = nHash72Rejected,
            :verify_long100 = nVerifyLong100,
            :verify_long72 = nVerifyLong72,
            :verify_long_tail = nVerifyLongTail
        ])
    })
}
