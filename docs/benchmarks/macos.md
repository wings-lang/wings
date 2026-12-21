---
order: 3
---

# macOS results

[CI benchmark](https://github.com/wings-lang/wings/actions/runs/48801534350): 5 pairs, bounded sampling windows.

All memory values below use binary mebibytes (`MiB`, `1024²` bytes). Process-tree memory (`PSS` on Linux, `physical footprint` on macOS) includes the Python benchmark driver (~19 MiB baseline); standalone runtime numbers come from `WingsAllocator` peak usable heap and `native_memory_ledger` OS footprint.

## macOS AArch64 (`macos-15` Shared Cloud VM Runner, OTP 29)

| Workload | Scope | Throughput / CPU Rate (Wings vs. BEAM) | Latency p50 / p99 (Wings vs. BEAM) | Process-Tree Peak Footprint (Wings vs. BEAM) | Wings Runtime Heap / OS | Gate (Clean Runs) |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 hot actor, 10,000 RPS | `10,000.0/s` vs. `9,954.2/s` | `2.71 µs / 1,263.0 µs` vs. `2.67 µs / 5,642.1 µs` | `21.42 MiB` vs. `58.16 MiB` (`0.37×`) | `1.02 MiB` / `2.61 MiB` | Fail (`4/5` vs. `0/5`)¹ |
| `sparse-256` | 10,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.21 µs / 1,391.4 µs` vs. `8.92 µs / 106.04 µs` | `38.50 MiB` vs. `91.72 MiB` (`0.42×`) | `21.24 MiB` / `5.95 MiB` | Pass (`5/5` vs. `4/5`) |
| `mixed-4k` | 1,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.88 µs / 1,100.3 µs` vs. `9.38 µs / 69.17 µs` | `24.20 MiB` vs. `60.77 MiB` (`0.40×`) | `6.09 MiB` / `7.38 MiB` | Pass (`5/5` vs. `5/5`) |
| `fairness` | 101 actors, CPU saturation + heartbeat | `1,646.0/s` vs. `45.6/s` (`36.1×`) | `230.21 µs / 6,309.8 µs` vs. `458.71 µs / 9,953.0 µs` | `21.14 MiB` vs. `54.47 MiB` (`0.39×`) | `0.57 MiB` / `1.97 MiB` | Pass (`3/5` vs. `5/5`) |

¹ `Pass` and `Fail` follow the gate's count of clean runs (at least 3 of 5 for each runtime). On the shared 3-vCPU virtualized `macos-15` runner, host scheduling jitter dominates the p99 column: Wings' p50 is at or below BEAM's in every case, but its p99 sits near 1.1 to 1.4 ms in `sparse-256` and `mixed-4k` where BEAM's is 69 to 106 µs, and in `hot-queue` BEAM was refused 1,243 times with no clean run while Wings was refused 7 times (`fairness` Wings: 392 refusals, 3 clean runs). Treat the macOS p99 and refusal counts as a statement about the runner, not about either runtime.

## Local Apple Silicon

- Paired runs (3s warmup / 5s sample × 3 pairs, 3/3 clean runs) pass across `hot-queue` (service p99 `~5.4 µs` vs. `~14.5 µs`), `sparse-256` (`~7.9 µs` vs. `~19.0 µs`), `mixed-4k` (`~11.8 µs` vs. `~20.6 µs`), and `fairness` (CPU completion rate `~1,079.6/s` vs. `~68.2/s`, heartbeat p99 `~218 µs` vs. `~445 µs`). Standalone Apple Silicon runtime memory measures `~20.1 MB` peak usable heap / `~6.0 MB` OS physical footprint on `sparse-256` (10,000 actors) and `~5.9 MB` peak usable heap on `mixed-4k`.
