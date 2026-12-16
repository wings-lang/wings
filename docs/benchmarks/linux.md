---
order: 2
---

# Linux results

[Run #48770397166](https://github.com/wings-lang/wings/actions/runs/48770397166) · `a4888a7` · 5 pairs, bounded CI windows.

All memory values below use binary mebibytes (`MiB`, `1024²` bytes). Process-tree memory (`PSS` on Linux, `physical footprint` on macOS) includes the Python benchmark driver (~19 MiB baseline); standalone VM numbers come from `WingsAllocator` peak usable heap and `native_memory_ledger` OS footprint.

## Linux x86-64 (`ubuntu-24.04`, `cgroup v2` 2.0-vCPU Hard Quota, OTP 28)

| Workload | Scope | Throughput / CPU Rate (Wings vs. BEAM) | Latency p50 / p99 (Wings vs. BEAM) | Process-Tree Peak PSS (Wings vs. BEAM) | Wings VM Heap / OS | Gate (Clean Runs) |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 hot actor, 10,000 RPS | `10,000.0/s` vs. `10,000.0/s` | `2.12 µs / 4.39 µs` vs. `1.70 µs / 9.73 µs` | `16.82 MiB` vs. `59.14 MiB` (`0.28×`) | `0.89 MiB` / `2.42 MiB` | Pass (`5/5` vs. `5/5`) |
| `sparse-256` | 10,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `2.79 µs / 6.34 µs` vs. `3.30 µs / 9.50 µs` | `41.11 MiB` vs. `96.68 MiB` (`0.43×`) | `21.39 MiB` / `23.27 MiB` | Pass (`5/5` vs. `5/5`) |
| `mixed-4k` | 1,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `3.20 µs / 6.40 µs` vs. `3.48 µs / 10.27 µs` | `24.50 MiB` vs. `66.50 MiB` (`0.37×`) | `6.03 MiB` / `4.31 MiB` | Pass (`5/5` vs. `5/5`) |
| `fairness` | 101 actors, CPU saturation + heartbeat | `2,206.6/s` vs. `61.2/s` (`36.1×`) | `108.26 µs / 250.16 µs` vs. `253.90 µs / 640.38 µs` | `20.19 MiB` vs. `60.26 MiB` (`0.33×`) | `0.51 MiB` / `2.18 MiB` | Pass (`5/5` vs. `5/5`) |

[Measurement boundaries](method.md)
