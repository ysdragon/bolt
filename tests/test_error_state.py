from conftest import unwrap


def test_error_handler_fires_on_every_error(client):
    # Ring's lActiveError used to stay set after the first runtime
    # error, so the error handler never fired again. Its side effect ($nErrors)
    # must be visible on EVERY request, read after passerror resumes execution.
    for i in range(1, 4):
        r = client.get("/boom")
        assert r.status_code == 200, f"call {i}: status {r.status_code}"
        data = unwrap(r.json())
        assert data.get("errors_seen") == i, (
            f"call {i}: error handler did not fire (errors_seen={data.get('errors_seen')}, want {i})"
        )
