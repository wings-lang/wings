---
order: 2
---

# Testing and verification

## Incremental Development Checks

The AOT smoke check requires Node.js 22 or later for the [Rooms and Agent gateway](../applications/gateway.md). No npm install is needed for this check.

`python3 scripts/verify_incremental.py` selects checks for staged, unstaged, deleted, renamed, and untracked files. `--base <ref>` also includes committed changes since the merge-base; an invalid base fails rather than silently skipping changes. `--plan` prints the task graph, `--all` selects all incremental checks, and `--no-cache` forces fresh execution. None of these options runs release or performance acceptance.

- Rust changes select the owning crate and transitive workspace dependents using Cargo metadata, then run formatting, dependency isolation, all-target scoped Clippy, and library/binary/integration test harnesses under the existing CPU/wall/core limits. Changed example targets also run their harnesses; other examples are compile-checked, with all-target execution reserved for release. No individual tests within a selected harness are filtered out.
- Changes affecting compilation or execution run bounded smoke tests for counters, sessions, TCP/HTTP serving and recovery. Smoke checks run `wings check --deny-warnings` on `examples/standard` and every `examples/*.wings` source so warnings fail CI. `verify_scalar_aot.py --check-regressions` also checks list message roots, live records at heap capacity and allocation failure recovery in isolated child processes.
- The full scalar suite runs before release and daily on `main` in `.github/workflows/nightly.yml` (Linux and macOS, release profile). A default-branch failure opens a GitHub issue with job logs. Subsequent failures update the issue. A successful run on both platforms closes it. Subscribe to repository issue notifications to receive alerts.
- Script/workflow changes run Python regression tests; documentation/site changes build the website. Unknown paths conservatively expand to every incremental check. Tasks run serially, and a local lock prevents overlapping scheduler runs.
- Successful local task evidence is keyed by relevant file contents, deletions, file modes, dependencies, runner scripts, lockfiles, tool versions, platform, Cargo configuration, and an environment digest. Failed/interrupted tasks are not cached; edits during execution make the run inconclusive. Cache files and reports live under ignored `target/incremental-validation/` and are local convenience evidence, not trusted release attestations.
- Routine pull requests and pushes to `main` run the same scheduler on Linux with `--no-cache`. The `incremental` check replaces daily full native/MSRV/site jobs. Pages publishing remains separate. Full dual-platform, MSRV, doctest, and AOT verification is manual through `.github/workflows/release.yml` before publishing; BEAM comparisons are manual through `benchmark.yml`. Incremental success never means release or performance acceptance.

## Virtual Time & Deterministic Testing

`wings-runtime` supports test-mode logical clocks and bounded deterministic trace recording through `SchedulerConfig`:

- Set `SchedulerConfig { virtual_time: true, .. }` to freeze timers (`send_after`), request deadlines (`ask` / `hostcall_async`), supervision restart windows, and `clock.monotonic_ms` at logical `0ms`. Advance logical time explicitly with `SchedulerHandle::advance_time(delta)` and synchronize idle actors with `SchedulerHandle::wait_quiescent(timeout)`. Calling `advance_time` outside `virtual_time` mode returns an error.
- Set `SchedulerConfig { trace_capacity: N, .. }` (bounded up to `MAX_TRACE_EVENTS`) to record scheduling choices, timer firings, request timeouts, host inputs, and logical time steps. Compare runs via `DeterministicTrace::verify_replay(&other)`: incomplete (truncated) or divergent traces fail with `TraceReplayError` instead of passing silently.
- `wings test` starts each case with virtual time enabled: while a case is pending, an idle scheduler advances the logical clock to the next pending timer or request deadline via `SchedulerHandle::advance_to_next_deadline()`. `send_after` timers and `.ask` timeouts in a test case therefore complete without real sleeping. `wings-runtime serve --virtual-time 1` enables the same mode on the stdio protocol, and `--trace-out <path>` / `--trace-capacity <1..=65536>` exports the bounded deterministic trace for `wings test --replay <file>`.

## Pre-Release Verification Commands

```sh
# 1. Formatting, lints, and workspace unit/integration tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# 2. Resource-bounded workspace test runner
python3 scripts/verify_workspace.py --output target/workspace-validation/debug

# 3. Bounded smoke and full end-to-end native AOT verification (Debug & Release)
cargo build --locked -p wings-compiler -p wings-runtime --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target"
WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py

cargo build --release --locked -p wings-compiler -p wings-runtime --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target" --profile release
WINGS_PROFILE=release WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py
```
