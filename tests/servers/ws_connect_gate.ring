load "bolt.ring"

new Bolt() {
    cPort = sysget("BOLT_TEST_PORT")
    if cPort = "" { cPort = "3000" }
    port = number(cPort)

    @before(:gate_connect)

    @get("/health", func {
        $bolt.json([:status = "ok"])
    })

    @ws("/ws/ok", :ok_connect, "", "")
    @ws("/ws/boom", :boom_connect, "", "")
    @ws("/ws/gated", :gated_connect, "", "")

    @get("/ws/stats", func {
        $bolt.json([:connections = $bolt.wsConnectionCount()])
    })
}

func gate_connect
    if $bolt.wsEventType() = "connect" and $bolt.wsEventPath() = "/ws/gated" {
        $bolt.wsEventAbort()
    }

func ok_connect
    id = $bolt.wsClientId()

func boom_connect
    raise("connect failure for testing")

func gated_connect
    id = $bolt.wsClientId()
