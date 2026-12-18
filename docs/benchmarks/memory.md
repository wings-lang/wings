---
order: 4
---

# Memory and actor density

A local `scheduler_sparse` run measured about 560 B of heap per idle scalar actor at one million actors. This was not paired with BEAM and does not represent one million live sockets.

## Activate and return to idle

Run `scheduler_sparse --trusted ARTIFACT 100000 --activate-all 10` with the counter artifact. `--activate-all` takes an optional round count (1–100, default 1). The probe allocates the PID vector before measuring the heap baseline, samples after spawn, exercises a small subset, then sends `get` to every actor in groups of 32 each round. It drains before sampling again. The JSON field `activation_rounds` records the round count.

In one local Apple Silicon release comparison with two workers and the same artifact, compacting the mailbox and reclaiming older idle chunks reduced the cold sample from 579 to 515 B/actor and the sample after ten rounds from 1,220 to 518 B/actor. Both runs refunded all reservations on shutdown. These are `WingsAllocator` usable heap deltas, not RSS, quota reservations or a paired BEAM comparison.

## Metrics and pending requests

- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - `scheduler_asks` (`examples/ask-load.wings`, 2,000 asks pending across 10 owners and their children): immediate replies complete at `~606k asks/s`, delayed replies reach `1,819` pending asks at the sampled peak, and `5 ms` timeouts all report `Timeout` (the drain takes `~8.7 s` because children still run the already-queued work). These runs do not measure per-ask latency or timeout lag; there is no stage timestamp for them yet.
  - `scheduler_asks` now drives up to 16,000 pending asks (the request table holds 16,384): all 16,000 complete in each scenario, with up to `5,809` asks pending at once in the delayed-reply case. The earlier 2,047 per-account ceiling is gone (see [Configuration and limits](../applications/limits.md)).

## Heap-bearing actors and payload transfer

- `scheduler_heap_memory` (`examples/heap-actor-probe.wings` vs. `examples/counter.wings`) tracks `WingsAllocator` heap delta, OS RSS/footprint, VM quota usage, and wakeup latency across create, burst (`str`, `[int]`, `map<int, str>`), clear/drain, reactivation, and exit. In one local Apple Silicon release run with 1,000 actors and 8 burst rounds, heap-bearing actors grew from `1,136 B/actor` at creation to `4,359 B/actor` after burst, compacted back down to `1,514 B/actor` after clearing state (reclaiming ~83% of the burst delta via idle heap hibernation), and refunded to `0` VM bytes on exit.
- `scheduler_payload_transfer` (`examples/string-values.wings`) measures repeated large-payload (`>= 256 B`) delivery/echo latency, allocator delta, and JSON serialization overhead separately from internal buffer sharing.
