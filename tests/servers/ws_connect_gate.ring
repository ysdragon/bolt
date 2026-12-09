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
    @ws("/ws/deny", :deny_connect, "", "")
    @ws("/ws/denyheader", :deny_header_connect, "", "")
    @ws("/ws/filedeny", :file_deny_connect, "", "")
    @ws("/ws/mwdeny", :ok_connect, "", "")
    @ws("/ws/mwboom", :ok_connect, "", "")

    @get("/ws/stats", func {
        $bolt.json([:connections = $bolt.wsConnectionCount()])
    })
}

func gate_connect
    if $bolt.wsEventType() = "connect" and $bolt.wsEventPath() = "/ws/gated" {
        $bolt.wsEventAbort()
    }
    if $bolt.wsEventType() = "connect" and $bolt.wsEventPath() = "/ws/mwdeny" {
        $bolt.forbidden()
    }
    if $bolt.wsEventType() = "connect" and $bolt.wsEventPath() = "/ws/mwboom" {
        raise("middleware failure for testing")
    }

func ok_connect
    id = $bolt.wsClientId()

func boom_connect
    raise("connect failure for testing")

func gated_connect
    id = $bolt.wsClientId()

func deny_connect
    $bolt.sendWithStatus(429, "Too many connection attempts, try again later")

func deny_header_connect
    $bolt.setHeader("X-Deny-Reason", "not-allowed")
    $bolt.forbidden()

func file_deny_connect
    $bolt.sendFile("tests/static_test/hello.txt")
