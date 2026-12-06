load "bolt.ring"

# Regression fixture (template path/include/autoescape).
# NOTE: $bolt.renderFile() renders AND sends the response itself.
cDir = sysget("BOLT_TEST_DIR") + "/templates_sec/"

new Bolt() {
    port = number(sysget("BOLT_TEST_PORT"))

    @get("/health", func { $bolt.send("ok") })

    @get("/j2", func {
        $bolt.renderFile(cDir + "greet.jinja2", [:name = $bolt.query("name")])
    })

    @get("/inc", func {
        $bolt.renderFile(cDir + "inc.jinja2", [:x = "1"])
    })

    @get("/inc-abs", func {
        $bolt.renderFile(cDir + "inc_abs.jinja2", [:x = "1"])
    })

    @get("/inc-dbg", func {
        try
            $bolt.renderFile(cDir + "inc.jinja2", [:x = "1"])
        catch
            $bolt.json([:err = cCatchError])
        done
    })

    @get("/inc-trav", func {
        $bolt.renderFile(cDir + "inc_trav.jinja2", [:x = "1"])
    })

    @get("/parent", func {
        $bolt.renderFile(cDir + "parent.jinja2", [:x = "<b>"])
    })

    @get("/trav", func {
        try
            $bolt.renderFile($bolt.query("p"), [:x = "1"])
        catch
            $bolt.htmlWithStatus(400, "blocked")
        done
    })
}
