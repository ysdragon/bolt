---
title: "Scheduler"
date: 2026-12-04
weight: 22
summary: "Interval jobs that run Ring handlers on a timer"
---

### Registering Jobs

`every()` runs a handler every N seconds. `cron()` does the same with a name, so the job can be replaced or removed later:

```ring
new Bolt() {
    port = 3000

    every(60, func {
        # runs every minute
    })

    cron("cleanup", 300, func {
        # runs every 5 minutes
    })

    @get("/", func {
        $bolt.send("Hello from Bolt!")
    })
}
```

Both return a numeric job id. The first run happens after one full interval.

### Managing Jobs at Runtime

```ring
jobId = every(10, func { ... })
cancelJob(jobId)        # stop by id, returns 1 if cancelled
removeJob("cleanup")    # stop by name, returns 1 if removed
jobs = listJobs()       # [[:id=1, :name="cleanup", :interval=300, :runs=4, :lastError=""]]
```

Registering a named job with a name that already exists replaces the old job.

### Error Handling

If a job handler raises an error, the error is recorded in the job's `lastError` field (see `listJobs()`) and the server keeps running. A successful run clears `lastError`.

### Notes

- Intervals are best-effort under load. If the VM work queue is full when a job ticks, that run is skipped (recorded in the job's `lastError`, see `listJobs()`) and the job waits for its next interval; skipped runs are not retried and missed ticks are not caught up. Do not rely on the scheduler for exact timing or guaranteed delivery.
- Job handlers run on the VM thread, the same thread that serves requests. A long-running job delays request handling, just like a long request handler. Keep jobs short.
- Jobs do not run before/after middleware, and request getters (`$bolt.param()`, `$bolt.body()`, and similar) have no current request inside a job.
- The interval must be a positive integer number of seconds.
- Jobs are in-memory only; they do not survive a restart.
