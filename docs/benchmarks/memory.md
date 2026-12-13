---
order: 4
---

# Memory and actor density

A local `scheduler_sparse` run measured about 560 B of heap per idle scalar actor at one million actors. This was not paired with BEAM and does not represent one million live sockets.

## Activate and return to idle

For scalar actors, run `scheduler_sparse --trusted ARTIFACT 100000 --activate-all` with the counter artifact. The PID vector is allocated before the heap baseline. The probe samples after spawn, exercises a small active subset, sends `get` to every actor in groups of 32, then drains before sampling again. On one local Apple Silicon release run with two workers, the cold sample was 579 B/actor. With the same corrected baseline, the post-activation sample went from 1,220 B/actor before one-shot tail release to 582 B/actor after it. These are `WingsAllocator` usable heap deltas, not RSS, quota reservations or a paired BEAM comparison.

## Metrics and pending requests

- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - `scheduler_asks` (`examples/ask-load.wings`, 2,000 asks pending across 10 owners and their children): immediate replies complete at `~606k asks/s`, delayed replies reach `1,819` pending asks at the sampled peak, and `5 ms` timeouts all report `Timeout` (the drain takes `~8.7 s` because children still run the already-queued work). These runs do not measure per-ask latency or timeout lag; there is no stage timestamp for them yet.
  - `scheduler_asks` now drives up to 16,000 pending asks (the request table holds 16,384): all 16,000 complete in each scenario, with up to `5,809` asks pending at once in the delayed-reply case. The earlier 2,047 per-account ceiling is gone (see [Configuration and limits](../applications/limits.md)).
