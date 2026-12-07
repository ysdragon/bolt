load "bolt.ring"

aMarks = []

new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @ws("/ws/first", "", :shared_msg, "")
    @ws("/ws/second", "", :shared_msg, "")
    before("mark_second")

    @get("/marks", func {
        $bolt.json([:marks = len(aMarks)])
    })
}

func shared_msg
    id = $bolt.wsClientId()
    msg = $bolt.wsEventMessage()
    $bolt.wsSendTo(id, "echo:" + msg)

func mark_second
    add(aMarks, "second")
