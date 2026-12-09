import time

from conftest import unwrap


def _counts(client):
    r = client.get("/counts")
    assert r.status_code == 200
    return unwrap(r.json())


def _jobs(client):
    r = client.get("/jobs")
    assert r.status_code == 200
    return unwrap(r.json())


def _wait_until(check, timeout=8.0, interval=0.2):
    deadline = time.time() + timeout
    result = check()
    while not result and time.time() < deadline:
        time.sleep(interval)
        result = check()
    return result


def test_job_fires_repeatedly(client):
    assert _wait_until(lambda: _counts(client)["ticks"] >= 2), _counts(client)


def test_cancel_job_stops_runs(client):
    assert _wait_until(lambda: _counts(client)["ticks"] >= 1), _counts(client)

    r = client.get("/cancel-tick")
    assert unwrap(r.json())["cancelled"] == 1

    # Cancelling again reports that the job is already gone.
    r = client.get("/cancel-tick")
    assert unwrap(r.json())["cancelled"] == 0

    # Wait a full interval so a tick queued before the cancel has run,
    # then prove no further ticks arrive.
    time.sleep(2.3)
    before = _counts(client)["ticks"]
    time.sleep(2.3)
    after = _counts(client)["ticks"]
    assert after == before, f"ticks kept rising after cancel: {before} -> {after}"


def test_error_job_does_not_kill_server(client):
    assert _wait_until(lambda: _counts(client)["bad"] >= 1), _counts(client)

    r = client.get("/health")
    assert r.status_code == 200

    jobs = _jobs(client)
    errored = [j for j in jobs if j["lastError"] != ""]
    assert errored, f"no job recorded an error: {jobs}"
    assert errored[0]["runs"] >= 1

    # Observe a healthy run *after* the error was recorded, not just a
    # tick that happened before the failing job ran.
    ticks_after_error = _counts(client)["ticks"]
    assert _wait_until(
        lambda: _counts(client)["ticks"] > ticks_after_error
    ), _counts(client)


def test_named_job_replacement(client):
    assert _wait_until(lambda: _counts(client)["named"] >= 1), _counts(client)
    before = _counts(client)["named"]

    r = client.get("/replace-named")
    assert unwrap(r.json())["id"] > 0

    # The replacement handler adds 100 per run instead of 1.
    assert _wait_until(lambda: _counts(client)["named"] - before >= 100), _counts(client)

    named_jobs = [j for j in _jobs(client) if j["name"] == "named"]
    assert len(named_jobs) == 1, named_jobs


def test_remove_named_job(client):
    assert _wait_until(lambda: _counts(client)["named"] >= 1), _counts(client)

    r = client.get("/remove-named")
    assert unwrap(r.json())["removed"] == 1

    r = client.get("/remove-named")
    assert unwrap(r.json())["removed"] == 0

    time.sleep(2.3)
    before = _counts(client)["named"]
    time.sleep(2.3)
    after = _counts(client)["named"]
    assert after == before, f"named kept rising after remove: {before} -> {after}"
    assert all(j["name"] != "named" for j in _jobs(client))


def test_list_jobs_shape(client):
    jobs = _jobs(client)
    assert len(jobs) >= 3, jobs
    for job in jobs:
        assert set(job) >= {"id", "name", "interval", "runs", "lastError"}, job
        assert job["interval"] == 1, job
        assert job["id"] > 0, job
    names = [j["name"] for j in jobs]
    assert "named" in names, jobs
    ids = [j["id"] for j in jobs]
    assert ids == sorted(ids), jobs


def test_runtime_added_job_fires(client):
    r = client.get("/add-runtime-job")
    assert unwrap(r.json())["id"] > 0
    assert _wait_until(lambda: _counts(client)["runtime"] >= 1, timeout=6.0), _counts(client)


def test_invalid_interval_raises(client):
    r = client.get("/bad-interval")
    assert r.status_code == 200
    assert unwrap(r.json())["raised"] == 1


def test_invalid_handler_names_raise(client):
    for name in ("bad name", "9lives", "my-handler", ""):
        r = client.get("/bad-handler-name", params={"name": name})
        assert r.status_code == 200
        assert unwrap(r.json())["raised"] == 1, name


def test_valid_handler_name_registers_and_fires(client):
    r = client.get("/good-handler-name")
    assert unwrap(r.json())["id"] > 0
    assert _wait_until(lambda: _counts(client)["runtime"] >= 1, timeout=6.0), _counts(client)
