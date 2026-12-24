---
order: 1
---

# Benchmark methodology

Wings aims to **achieve both higher sustained throughput and lower whole-machine memory footprint than BEAM under identical stateful workloads**. Functional correctness does not imply benchmark completion; every claim must report workload parameters, host environment, and tail-latency bounds.

## Reference Workloads & Correctness Suites

The repository maintains semantically equivalent Wings and Erlang/OTP workloads under `scripts/` and `crates/wings-runtime/examples/`:

1. **State & Protocol Equivalence**: Covers single/multi-actor counters, legal two-sender interleavings, 64 KiB `bytes` TCP framing & pipelining (`verify_tcp_bytes.py`), concurrent request cancellation, divide-by-zero faults, and out-of-process supervision soak tests (`verify_recovery_soak.py`, `verify_failure_soak.py`).
2. **Scheduled Open-Loop Throughput & Service Latency (`measure_open_loop.py`)**:
   - Uses a fixed-schedule open-loop generator (preventing closed-loop clients from masking queueing delay), reporting end-to-end latency (`observed - planned`), true service latency (`observed - sent`), and generator schedule slip alongside `mailbox_full` rejections, timeouts, and process-tree memory samples.
   - Evaluates `mixed` (sparse active sessions) and `hot-queue` (single-recipient high contention) across 5 alternating paired runs (30s warmup + 60s measurement each).
3. **Preemptive Fairness & Heartbeat Tail Latency (`measure_fairness.py`)**: Injects bursty lightweight heartbeat requests alongside compute-saturated actors, verifying p99 / p999 heartbeat latency, zero timeouts, and full resource reclamation.
4. **Bounded Fault Injection**: Runs real system-allocator `null` injection (`verify_allocation_failures.py`) and infinite-loop atomic yield regressions (`verify_atomic_progress.py`) inside isolated child processes bounded by `RLIMIT_CPU`, wall-clock timeouts, and disabled core dumps.

## Paired CI workloads

The manual `.github/workflows/benchmark.yml` workflow compares Wings and Erlang/OTP across `hot-queue`, `sparse-256` (10,000 actors), `mixed-4k` (1,000 actors), and `fairness` (101 actors).

- Linux x86-64: `ubuntu-24.04`, `cgroup v2` hard CPU quota `cpu.max = 20000 10000`, `cpu.max.burst = 0`, Erlang/OTP 28.
- macOS AArch64: `macos-15`, Erlang/OTP 29.

Each case defaults to 3 alternating pairs with a 3s warmup and 5s sample. The two CI runs linked below used **5 pairs** each.

[Linux results](linux.md) · [macOS results](macos.md) · [Actor density](memory.md)

## Longer runs and sign-off

The four paired workloads use a 30s warmup and a 60s sample per runtime, alternating Wings and BEAM over five pairs. Choose the environment according to the question:

| Environment | How to run | What the result tells you |
|---|---|---|
| Local Linux or macOS | From the repository root, run `python3 scripts/run_soak.py --output target/soak-local` with a new output directory. | Check for regressions on the same machine. Record background load and power settings. |
| Shared Linux runner | In `benchmark.yml`, set `platform=linux`, `warmup_seconds=30`, `sample_seconds=60`, `repetitions=5` and `cpu_quota_us=20000`. | Compare under the same CPU budget. The quota does not reserve physical cores or establish [worker scaling](profiling.md). |
| Dedicated physical host | Run the local command on an isolated host or select its self-hosted runner label in `soak.yml`. Set `cpu_quota_us` for Linux. | Use only dedicated runs for bare-metal sign-off. The default `ubuntu-24.04` runner in `soak.yml` is shared. |

`run_soak.py` builds release binaries and artifacts, runs the four comparisons, then runs failure and recovery tests and lock diagnostics. The comparisons always require Erlang/OTP. `--compare-beam` adds BEAM to the failure and recovery tests and requires OTP 29. The Linux workflow sets the `cgroup v2` quota; `--cpu-quota-us` on the local driver only checks an existing quota.

**Read the reports before declaring a pass.** The driver lists reports in `summary.json` but does not enforce the paired gates. Check `mvp_dual_gate_passed` in each of the four performance `report.json` files. Unlike `soak.yml`, `benchmark.yml` checks these gates for ordinary paired runs. Lock diagnostics do not count as performance evidence.

**TODO:** Include the host type and separate results for execution, correctness and paired performance in the soak summary. Identify skipped or missing cases so a partial run cannot count as a full pass.

## Measurement boundaries

- Wings is still in `0.0.x` pre-release evolution; current benchmark numbers reflect the four micro-workloads above under bounded 3–5s windows (`WINGS_BENCH_WINDOW`) rather than a final release sign-off.
- Under the Linux hard quota, `hot-queue` millisecond maxima are largely CPU-quota throttling. In a 10 s warmup + 30 s sample run (5 repetitions), Wings was throttled in 28 to 47 of about 4,140 cgroup periods (BEAM: 1 to 3) and its maxima were 1.3 to 2.8 ms against BEAM's 0.4 to 1.4 ms. With the cgroup's throttle counters read every 10 ms (`cpu_throttle` and `slowest_vs_throttle` in the report), 42 of the 50 slowest Wings replies (84%) fell in a 10 ms interval with throttling, against 1.4% of ordinary replies (every 50th; 415 of 30,000). Execution slices (maxima 1.4 to 28 µs) and GC pauses (zero) are ruled out. The cgroup also holds the load generator and the measuring Python process, and a reading interval says the quota was exhausted somewhere in it, not which thread stopped, so this does not show the runtime itself was throttled; it shows the slow replies coincide with the quota being hit. The `sparse-256` and `mixed-4k` maxima (150 to 390 µs) do not: 2% and 0% of their slowest replies fall in a throttled interval, and what causes them is not known. Wings runs more threads than BEAM inside the same 2 vCPU quota in `hot-queue`; that is a plausible reason for the difference in throttling, not a measured one.
- Shared virtualized `macos-15` runners (3 vCPUs) can show millisecond-scale tail spikes in both runtimes due to host scheduling jitter. Both benchmark workflows are manual; routine `ci.yml` runs incremental correctness checks only.
- `WingsAllocator` and `native_memory_ledger` report exact Rust heap requested/usable/fragmentation bytes alongside OS PSS/physical footprint, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata outside the Rust allocator is observed at whole-process granularity.
