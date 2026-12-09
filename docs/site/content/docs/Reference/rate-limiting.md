---
title: "Rate Limiting"
date: 2026-05-19
weight: 19
summary: "Per-IP and per-route request rate limiting"
---

### $bolt.rateLimit(nMax, nWindow)
Configure per-IP rate limiting. Each client IP gets its own counter.

```ring
$bolt.rateLimit(100, 60)  # 100 requests per 60 seconds per IP
```

### $bolt.checkRateLimit()
Check if current request is rate limited (returns 1 if allowed, 0 if limited). Rate limiting is per client IP.

```ring
if !$bolt.checkRateLimit()
    $bolt.sendWithStatus(429, "Too many requests")
    return
ok
```

### $bolt.setRateLimitCap(nCap)
Set the tracked-IP cap for the global per-IP limiter. `nCap` must be an integer between 1 and 10,000,000. Default: 200,000. At the cap, requests from new IPs are denied (fail-closed); already-tracked IPs keep their quota and are still counted normally.

```ring
$bolt.setRateLimitCap(50000)
```

The per-IP rate limiter and per-route governor limiters both run periodic cleanup (every 5 minutes) to remove expired entries, preventing unbounded memory growth from unique IP addresses. The per-IP map is hard-capped at 200,000 entries (configurable with `setRateLimitCap()`) with fail-closed behavior under distributed flood: requests from new IPs past the cap are denied; tracked IPs keep their quota. Per-route limiters are hard-capped at 100,000 keys: at the cap, requests on that route are denied until entries expire (tracked keys are not exempt), and a warning is logged when a per-route limiter exceeds the cap. IPv6 clients are aggregated by /64 for per-route keys.
