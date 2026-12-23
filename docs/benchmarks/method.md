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

## Measurement boundaries

- Wings is still in `0.0.x` pre-release evolution; current benchmark numbers reflect the four micro-workloads above under bounded 3–5s windows (`WINGS_BENCH_WINDOW`) rather than a final release sign-off.
- Under the Linux hard quota, `hot-queue` millisecond maxima are largely CPU-quota throttling. In a 10 s warmup + 30 s sample run (5 repetitions), Wings was throttled in 28 to 47 of about 4,140 cgroup periods (BEAM: 1 to 3) and its maxima were 1.3 to 2.8 ms against BEAM's 0.4 to 1.4 ms. With the cgroup's throttle counters read every 10 ms (`cpu_throttle` and `slowest_vs_throttle` in the report), 42 of the 50 slowest Wings replies (84%) fell in a 10 ms interval with throttling, against 1.4% of ordinary replies (every 50th; 415 of 30,000). Execution slices (maxima 1.4 to 28 µs) and GC pauses (zero) are ruled out. The cgroup also holds the load generator and the measuring Python process, and a reading interval says the quota was exhausted somewhere in it, not which thread stopped, so this does not show the runtime itself was throttled; it shows the slow replies coincide with the quota being hit. The `sparse-256` and `mixed-4k` maxima (150 to 390 µs) do not: 2% and 0% of their slowest replies fall in a throttled interval, and what causes them is not known. Wings runs more threads than BEAM inside the same 2 vCPU quota in `hot-queue`; that is a plausible reason for the difference in throttling, not a measured one.
- Manual benchmark CI uses bounded 3–5s windows (`WINGS_BENCH_WINDOW`) on shared cloud VMs; shared virtualized `macos-15` runners (3 vCPUs) can experience hypervisor scheduling jitter that induces millisecond-scale tail spikes in both Wings and BEAM, so dedicated bare-metal 30s warmup + 60s sample × 5-pair runs remain the authoritative sign-off. Routine `ci.yml` runs incremental correctness checks only, and `.github/workflows/benchmark.yml` is manual-only.
- `scripts/run_soak.py` automates the dedicated 30s warmup + 60s sample × 5-pair suite: it builds release binaries and artifacts, then runs the open-loop cases, fairness, failure/recovery soaks, and lock diagnostics. `.github/workflows/soak.yml` is its manual workflow entry; use a self-hosted bare-metal runner label for authoritative sign-off. The workflow applies the Linux `cgroup v2` quota when `cpu_quota_us` is set.
- `WingsAllocator` and `native_memory_ledger` report exact Rust heap requested/usable/fragmentation bytes alongside OS PSS/physical footprint, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata outside the Rust allocator is observed at whole-process granularity.
