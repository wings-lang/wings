# Wings Concurrency Protocol TLA+ Specifications

Offline TLA+ models for checking concurrent runtime protocols with TLC. These specifications are **not** part of the Cargo build, runtime dependencies, or PR/daily CI gates; run TLC manually whenever the corresponding protocol changes.

## Specifications

1. **`ShardedRequests.tla` / `ShardedRequests.cfg`**
   - Models the single-account sharded credit cache for `requests` in `crates/wings-runtime/src/resources/counters.rs` (`try_add_requests`, `deposit_requests_credit`, `sub_requests`, and `drain_credits`).
   - Splits `drain_credits()` per shard into separate `swap(0)` and `sub_requests_central` atomic steps, allows multiple threads to share a shard (`Threads = {1, 2, 3}`, `NumShards = 2`), and covers local debits, batch refills, overflow refunds, direct central debits, drain-retry, and cross-thread releases.
2. **`MultiLevelShardedQuota.tla` / `MultiLevelShardedQuota.cfg`**
   - Extends the sharded credit protocol to two shared levels (`Tenant -> Runtime`) matching `reserve_dim_status` and `refund_dim_all` in `crates/wings-runtime/src/resources/mod.rs`, including upper-level rejection rollback at `Tenant` after `Runtime` denies admission.

## Checked Invariants

For each modeled level, in-flight amounts (`inFlightDeposit`, `inFlightAdmission`, `inFlightDrain`, `inFlightSubCentral`, `inFlightRollback`, `inFlightRelease`) are accounted explicitly by operation phase rather than derived by subtraction:

- **`Conservation`**: `central = BaseOverhead + TotalHeld + TotalShards + TotalInFlight`.
- **`NoOversell`**: `central <= Limit` and `BaseOverhead + TotalHeld <= Limit`.
- **`QuiescentReconciliation`**: when all business tickets are released, all threads are idle, and all shard credits are drained, `TotalInFlight = 0` and `central = BaseOverhead`.
- **`QuiescentRecoverability`**: when no other thread is active and real headroom is sufficient, a new acquire with drain-retry never returns exhausted due to stranded shard credits.

## Running TLC Manually

Download `tla2tools.jar` from [tlaplus/tlaplus releases](https://github.com/tlaplus/tlaplus/releases) (requires Java 17+):

```sh
java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC \
  -workers auto -deadlock \
  -config specs/tla/ShardedRequests.cfg \
  specs/tla/ShardedRequests.tla

java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC \
  -workers auto -deadlock \
  -config specs/tla/MultiLevelShardedQuota.cfg \
  specs/tla/MultiLevelShardedQuota.tla
```

## Verification Boundary

TLC exhaustively checks reachable states only for the chosen finite parameters and atomic action granularity. It does **not** verify Rust memory orderings, bit-packed counter overflow, GC root analysis, or equivalence between the TLA+ model and the Rust implementation.
