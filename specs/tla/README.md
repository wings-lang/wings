# Wings Concurrency Protocol TLA+ Specifications

Offline TLA+ models for checking concurrent runtime protocols with TLC. These specifications are **not** part of the Cargo build, runtime dependencies, or PR/daily CI gates; run TLC manually whenever the corresponding protocol changes.

## Specifications

1. **`ShardedRequests.tla` / `ShardedRequests.cfg`**
   - Models the single-account sharded credit cache for `requests` in `crates/wings-runtime/src/resources/counters.rs` (`try_add_requests`, `deposit_requests_credit`, `sub_requests`, and `drain_credits`).
   - Splits `drain_credits()` per shard into separate `swap(0)` and `sub_requests_central` atomic steps, allows multiple threads to share a shard (`Threads = {1, 2, 3}`, `NumShards = 2`), and covers local debits, batch refills, overflow refunds, direct central debits, drain-retry, and cross-thread releases.
2. **`MultiLevelShardedQuota.tla` / `MultiLevelShardedQuota.cfg`**
   - Extends the sharded credit protocol to two shared levels (`Tenant -> Runtime`) matching `reserve_dim_status` and `refund_dim_all` in `crates/wings-runtime/src/resources/mod.rs`, including upper-level rejection rollback at `Tenant` after `Runtime` denies admission.
3. **`WakeBitmap.tla` / `WakeBitmap.cfg`**
   - Models `WorkerWakeHub` (`parked_mask`), `ready_mask`, producer enqueue/publish/wake, worker local pop / cross-worker steal, `clear_ready_if_empty` Dekker recheck, and `mark_parked` + unconditional recheck + unpark token (`crates/wings-runtime/src/scheduler/wake.rs` and `scheduler/mod.rs`).
4. **`MonitorLifecycle.tla` / `MonitorLifecycle.cfg`**
   - Models `MonitorArena` in `crates/wings-runtime/src/scheduler/monitors.rs`: monitor registration against live or already-retired targets (including self-monitors), actor retirement detaching watchers into pending deliveries and cancelling owned monitors, and pending delivery under mailbox backpressure or owner retirement.
5. **`AskLifecycle.tla` / `AskLifecycle.cfg`**
   - Models `ReplySlot` in `crates/wings-runtime/src/ingress_requests/mod.rs` and `handle.rs`: packed `(generation, phase)` transitions (`FREE`, `PENDING`, `SCALAR_WRITING`, `SCALAR_READY`, `SLOW_PENDING`, `SLOW_READY`), lock-free scalar fast path vs. mutex slow path, caller wait/timeout/cancel/drop, generation-bumped slot reuse, and stale-generation publisher rejection.

## Checked Invariants

### Sharded Quota (`ShardedRequests`, `MultiLevelShardedQuota`)

For each modeled level, in-flight amounts (`inFlightDeposit`, `inFlightAdmission`, `inFlightDrain`, `inFlightSubCentral`, `inFlightRollback`, `inFlightRelease`) are accounted explicitly by operation phase rather than derived by subtraction:

- **`Conservation`**: `central = BaseOverhead + TotalHeld + TotalShards + TotalInFlight`.
- **`NoOversell`**: `central <= Limit` and `BaseOverhead + TotalHeld <= Limit`.
- **`QuiescentReconciliation`**: when all business tickets are released, all threads are idle, and all shard credits are drained, `TotalInFlight = 0` and `central = BaseOverhead`.
- **`QuiescentRecoverability`**: when no other thread is active and real headroom is sufficient, a new acquire with drain-retry never returns exhausted due to stranded shard credits.

### Scheduler Wake Protocol (`WakeBitmap`)

- **`NoLostWakeup`**: whenever no producer is in flight and every worker is parked with no pending unpark token, all queues are empty and `readyMask` is clear.

### Monitor Lifecycle (`MonitorLifecycle`)

- **`AtMostOnceDelivery`**: every monitor delivers at most one down notification.
- **`NoSelfNotification`**: a self-monitor never delivers a down notification.
- **`NoDeliveryToRetiredOwner`**: a retired owner never receives a down notification.
- **`NoActiveMonitorForRetiredActor`**: no active monitor references a retired owner or target.
- **`QuiescentExactlyOnceAndNoLeaks`**: once pending deliveries drain, every monitor with a retired target and live distinct owner has delivered exactly once, and once all actors retire no active or pending monitors remain.

### Ask Request Lifecycle (`AskLifecycle`)

- **`NoStaleOverwrite`**: no publisher writes into a slot whose generation does not match its token.
- **`AtMostOnceCommit`**: each request generation commits at most one outcome (`reply` or `cancelled`).
- **`FreeSlotClean` / `ActiveSlotHasCharge`**: a `FREE` slot holds no caller, publisher, charge, or residual outcome, while every active slot accounts for its admission charge.
- **`CompletedGenFullyRetired` / `QuiescentNoLeaks`**: once both caller and publisher finish a generation, it has committed once and `gen` has advanced; when no request is in flight, the slot is `FREE` with `chargeHeld = FALSE`.

## Running TLC Manually

Download `tla2tools.jar` from [tlaplus/tlaplus releases](https://github.com/tlaplus/tlaplus/releases) (requires Java 17+):

```sh
for spec in ShardedRequests MultiLevelShardedQuota WakeBitmap MonitorLifecycle AskLifecycle; do
  java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC \
    -workers auto -deadlock \
    -config "specs/tla/${spec}.cfg" \
    "specs/tla/${spec}.tla"
done
```

## Verification Boundary

TLC exhaustively checks reachable states only for the chosen finite parameters and atomic action granularity. It does **not** verify Rust memory orderings, bit-packed counter overflow, GC root analysis, or equivalence between the TLA+ model and the Rust implementation.
