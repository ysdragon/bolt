load "bolt.ring"

# Regression fixture (escaper breakout payloads).
s = new Sanitize

new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    @get("/health", func { $bolt.send("ok") })

    @get("/attr", func {
        cV = $bolt.query("v")
        $bolt.html('<div title="' + s.escapeHtml(cV) + '">x</div>')
    })

    @get("/js", func {
        cV = $bolt.query("v")
        $bolt.html('<script>var a = "' + s.escapeJsDq(cV) + '"; var b = "ok";</script>')
    })

    @get("/js-sq", func {
        cV = $bolt.query("v")
        $bolt.html("<script>var a = '" + s.escapeJs(cV) + "'; var b = 'ok';</script>")
    })
}
