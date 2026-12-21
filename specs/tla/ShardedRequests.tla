-------------------------- MODULE ShardedRequests --------------------------
(*
  TLA+ model of the single-account sharded credit cache for `requests` in
  `crates/wings-runtime/src/resources/counters.rs` (`try_add_requests`,
  `deposit_requests_credit`, `sub_requests`, and `drain_credits`).

  Interleavings modeled explicitly as separate atomic actions:
  - Local shard fast-path debit
  - Batch central refill (`delta + Batch`) followed by shard deposit
  - Shard deposit overflow refund (`sub_requests_central` as a separate step)
  - Direct central debit when batch refill fails or `delta > Batch`
  - Per-shard `drain_credits()`: `swap(0)` and `sub_requests_central` are two
    separate atomic steps per shard, followed by a central retry
  - Cross-thread release: any idle thread may release a held ticket, depositing
    into its own shard (with possible overflow) or subtracting centrally
*)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    Threads,        \* Set of worker threads (e.g., {t1, t2, t3})
    NumShards,      \* Number of credit shards (e.g., 2)
    ThreadShard,    \* Function [Threads -> 1..NumShards], allowing shared shards
    BaseOverhead,   \* Non-releasable account baseline overhead
    Limit,          \* Account ceiling on `requests`
    Batch,          \* CREDIT_BATCH_REQUESTS
    MaxDelta        \* Maximum per-operation request size (1..MaxDelta)

Shards == 1..NumShards
MaxCredit == 2 * Batch

ASSUME
    /\ NumShards \in Nat \ {0}
    /\ ThreadShard \in [Threads -> Shards]
    /\ BaseOverhead \in Nat
    /\ Limit \in Nat
    /\ BaseOverhead <= Limit
    /\ Batch \in Nat \ {0}
    /\ MaxDelta \in Nat \ {0}

VARIABLES
    central,            \* Central counter `used[1]` (requests half)
    shard,              \* [Shards -> Nat] cached credit per shard
    held,               \* Multiset-like count of active tickets: [1..MaxDelta -> Nat]
    pc,                 \* [Threads -> ControlState]
    reqDelta,           \* [Threads -> 0..MaxDelta] current op delta
    drainIdx,           \* [Threads -> 1..(NumShards + 1)] next shard to drain
    soloStart,          \* [Threads -> BOOLEAN] TRUE iff started while all others idle
    falseExhaustion,    \* BOOLEAN latched if a solo acquire with enough headroom fails
    \* Explicit per-thread in-flight amounts (never derived by subtraction!)
    inFlightDeposit,    \* Pre-allocated batch or refunded amount awaiting shard deposit
    inFlightDrain,      \* Amount swapped out of a shard, awaiting sub_requests_central
    inFlightSubCentral  \* Overflow or large refund awaiting sub_requests_central

vars == <<
    central, shard, held, pc, reqDelta, drainIdx, soloStart, falseExhaustion,
    inFlightDeposit, inFlightDrain, inFlightSubCentral
>>

RECURSIVE SumOver(_, _)
SumOver(S, f) ==
    IF S = {} THEN 0
    ELSE LET x == CHOOSE y \in S : TRUE
         IN f[x] + SumOver(S \ {x}, f)

TotalShards == SumOver(Shards, shard)

TotalHeld == SumOver(1..MaxDelta, [d \in 1..MaxDelta |-> d * held[d]])

ThreadInFlight(t) ==
    inFlightDeposit[t] + inFlightDrain[t] + inFlightSubCentral[t]

TotalInFlight == SumOver(Threads, [t \in Threads |-> ThreadInFlight(t)])

AllIdle == \A t \in Threads : pc[t] = "idle"

OthersIdle(t) == \A u \in Threads \ {t} : pc[u] = "idle"

RetainedCredit(total) == IF total > MaxCredit THEN Batch ELSE total

Init ==
    /\ central = BaseOverhead
    /\ shard = [s \in Shards |-> 0]
    /\ held = [d \in 1..MaxDelta |-> 0]
    /\ pc = [t \in Threads |-> "idle"]
    /\ reqDelta = [t \in Threads |-> 0]
    /\ drainIdx = [t \in Threads |-> 1]
    /\ soloStart = [t \in Threads |-> FALSE]
    /\ falseExhaustion = FALSE
    /\ inFlightDeposit = [t \in Threads |-> 0]
    /\ inFlightDrain = [t \in Threads |-> 0]
    /\ inFlightSubCentral = [t \in Threads |-> 0]

\* Helper shard mapping for 3 threads sharing 2 shards (t1, t2 share shard 1; t3 uses shard 2).
SharedTwoShardMap == (1 :> 1) @@ (2 :> 1) @@ (3 :> 2)

\* ---------------------------------------------------------------------------
\* Acquire path: `try_add_requests(delta)`
\* ---------------------------------------------------------------------------

ClearSoloForOthers(t) ==
    [u \in Threads |-> IF u = t THEN soloStart[u] ELSE FALSE]

\* 1. Fast path: debit local shard directly.
AcquireFastLocal(t, d) ==
    /\ pc[t] = "idle"
    /\ d \in 1..MaxDelta
    /\ LET s == ThreadShard[t]
       IN /\ shard[s] >= d
          /\ shard' = [shard EXCEPT ![s] = @ - d]
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ soloStart' = ClearSoloForOthers(t)
          /\ UNCHANGED <<central, pc, reqDelta, drainIdx, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 2. Miss on local shard: enter slow path.
AcquireMissStart(t, d) ==
    /\ pc[t] = "idle"
    /\ d \in 1..MaxDelta
    /\ shard[ThreadShard[t]] < d
    /\ pc' = [pc EXCEPT ![t] = "try_batch"]
    /\ reqDelta' = [reqDelta EXCEPT ![t] = d]
    /\ soloStart' = [u \in Threads |->
           IF u = t THEN OthersIdle(t) /\ (BaseOverhead + TotalHeld + d <= Limit)
           ELSE FALSE]
    /\ UNCHANGED <<central, shard, held, drainIdx, falseExhaustion,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 2a. Batch refill succeeds: charge `delta + Batch` centrally, grant ticket immediately,
\*     and carry `Batch` in `inFlightDeposit` until `DepositCredit` runs.
TryBatchSuccess(t) ==
    /\ pc[t] = "try_batch"
    /\ LET d == reqDelta[t]
       IN /\ d <= Batch
          /\ central + d + Batch <= Limit
          /\ central' = central + d + Batch
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t] = Batch]
          /\ pc' = [pc EXCEPT ![t] = "deposit"]
          /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
          /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]
          /\ UNCHANGED <<shard, drainIdx, falseExhaustion, inFlightDrain, inFlightSubCentral>>

\* 2b. Batch refill skipped (`d > Batch`) or central full for `d + Batch`: try exact central.
TryBatchFail(t) ==
    /\ pc[t] = "try_batch"
    /\ LET d == reqDelta[t]
       IN /\ (d > Batch \/ central + d + Batch > Limit)
          /\ pc' = [pc EXCEPT ![t] = "try_exact"]
          /\ UNCHANGED <<central, shard, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 3a. Direct central debit succeeds.
TryExactSuccess(t) ==
    /\ pc[t] = "try_exact"
    /\ LET d == reqDelta[t]
       IN /\ central + d <= Limit
          /\ central' = central + d
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ pc' = [pc EXCEPT ![t] = "idle"]
          /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
          /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]
          /\ UNCHANGED <<shard, drainIdx, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 3b. Direct central debit fails: enter `drain_credits()` loop from shard 1.
TryExactFail(t) ==
    /\ pc[t] = "try_exact"
    /\ central + reqDelta[t] > Limit
    /\ pc' = [pc EXCEPT ![t] = "drain_swap"]
    /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
    /\ UNCHANGED <<central, shard, held, reqDelta, soloStart, falseExhaustion,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 4a. Drain step 1 for shard `i`: `swap(0)` (separate from `sub_requests_central`).
DrainSwap(t) ==
    /\ pc[t] = "drain_swap"
    /\ drainIdx[t] <= NumShards
    /\ LET i == drainIdx[t]
           taken == shard[i]
       IN IF taken > 0 THEN
              /\ shard' = [shard EXCEPT ![i] = 0]
              /\ inFlightDrain' = [inFlightDrain EXCEPT ![t] = taken]
              /\ pc' = [pc EXCEPT ![t] = "drain_sub"]
              /\ UNCHANGED <<central, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                             inFlightDeposit, inFlightSubCentral>>
          ELSE
              /\ drainIdx' = [drainIdx EXCEPT ![t] = @ + 1]
              /\ pc' = [pc EXCEPT ![t] = IF i = NumShards THEN "retry_central" ELSE "drain_swap"]
              /\ UNCHANGED <<central, shard, held, reqDelta, soloStart, falseExhaustion,
                             inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 4b. Drain step 2 for shard `i`: subtract swapped amount from `central`.
DrainSubCentral(t) ==
    /\ pc[t] = "drain_sub"
    /\ LET amt == inFlightDrain[t]
           i == drainIdx[t]
       IN /\ central' = central - amt
          /\ inFlightDrain' = [inFlightDrain EXCEPT ![t] = 0]
          /\ drainIdx' = [drainIdx EXCEPT ![t] = i + 1]
          /\ pc' = [pc EXCEPT ![t] = IF i = NumShards THEN "retry_central" ELSE "drain_swap"]
          /\ UNCHANGED <<shard, held, reqDelta, soloStart, falseExhaustion,
                         inFlightDeposit, inFlightSubCentral>>

\* 5a. Final central retry after drain succeeds.
RetryCentralSuccess(t) ==
    /\ pc[t] = "retry_central"
    /\ LET d == reqDelta[t]
       IN /\ central + d <= Limit
          /\ central' = central + d
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ pc' = [pc EXCEPT ![t] = "idle"]
          /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
          /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
          /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]
          /\ UNCHANGED <<shard, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* 5b. Final central retry fails -> returns exhausted.
\*     If this thread ran solo with sufficient headroom, latch `falseExhaustion`.
RetryCentralExhausted(t) ==
    /\ pc[t] = "retry_central"
    /\ central + reqDelta[t] > Limit
    /\ falseExhaustion' = (falseExhaustion \/ (soloStart[t] /\ OthersIdle(t)))
    /\ pc' = [pc EXCEPT ![t] = "idle"]
    /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
    /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
    /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<central, shard, held,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

\* ---------------------------------------------------------------------------
\* Deposit & Refund paths: `deposit_requests_credit` and `sub_requests`
\* ---------------------------------------------------------------------------

\* Cross-thread release: any idle thread may release any held ticket of size `d`.
ReleaseStart(t, d) ==
    /\ pc[t] = "idle"
    /\ d \in 1..MaxDelta
    /\ held[d] > 0
    /\ held' = [held EXCEPT ![d] = @ - 1]
    /\ soloStart' = ClearSoloForOthers(t)
    /\ IF d <= MaxCredit THEN
           /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t] = d]
           /\ pc' = [pc EXCEPT ![t] = "deposit"]
           /\ UNCHANGED <<central, shard, reqDelta, drainIdx, falseExhaustion,
                          inFlightDrain, inFlightSubCentral>>
       ELSE
           /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = d]
           /\ pc' = [pc EXCEPT ![t] = "sub_central"]
           /\ UNCHANGED <<central, shard, reqDelta, drainIdx, falseExhaustion,
                          inFlightDeposit, inFlightDrain>>

\* `deposit_requests_credit`: CAS updates shard to `keep`; any overflow goes to
\* `inFlightSubCentral` to be subtracted from `central` in a separate step.
DepositCredit(t) ==
    /\ pc[t] = "deposit"
    /\ LET s == ThreadShard[t]
           amt == inFlightDeposit[t]
           total == shard[s] + amt
           keep == RetainedCredit(total)
           overflow == total - keep
       IN /\ shard' = [shard EXCEPT ![s] = keep]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t] = 0]
          /\ IF overflow > 0 THEN
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = overflow]
                 /\ pc' = [pc EXCEPT ![t] = "sub_central"]
             ELSE
                 /\ pc' = [pc EXCEPT ![t] = "idle"]
                 /\ UNCHANGED inFlightSubCentral
          /\ UNCHANGED <<central, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightDrain>>

\* `sub_requests_central`: subtract overflow or large refund from `central`.
SubCentral(t) ==
    /\ pc[t] = "sub_central"
    /\ central' = central - inFlightSubCentral[t]
    /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = 0]
    /\ pc' = [pc EXCEPT ![t] = "idle"]
    /\ UNCHANGED <<shard, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                   inFlightDeposit, inFlightDrain>>

Next ==
    \E t \in Threads :
        \/ \E d \in 1..MaxDelta : AcquireFastLocal(t, d)
        \/ \E d \in 1..MaxDelta : AcquireMissStart(t, d)
        \/ TryBatchSuccess(t)
        \/ TryBatchFail(t)
        \/ TryExactSuccess(t)
        \/ TryExactFail(t)
        \/ DrainSwap(t)
        \/ DrainSubCentral(t)
        \/ RetryCentralSuccess(t)
        \/ RetryCentralExhausted(t)
        \/ \E d \in 1..MaxDelta : ReleaseStart(t, d)
        \/ DepositCredit(t)
        \/ SubCentral(t)

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* Invariants (First-round checks from RELIABILITY-TODO.md P2)
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ central \in Nat
    /\ \A s \in Shards : shard[s] \in Nat
    /\ \A d \in 1..MaxDelta : held[d] \in Nat
    /\ \A t \in Threads :
           /\ inFlightDeposit[t] \in Nat
           /\ inFlightDrain[t] \in Nat
           /\ inFlightSubCentral[t] \in Nat

\* 1. Safety: Conservation equation + non-negativity + ceiling never exceeded.
Conservation ==
    central = BaseOverhead + TotalHeld + TotalShards + TotalInFlight

NoOversell ==
    /\ central <= Limit
    /\ BaseOverhead + TotalHeld <= Limit

\* 2. Quiescent reconciliation: when all tickets are released, no ops in flight,
\*    and all shards drained, central equals BaseOverhead.
QuiescentReconciliation ==
    (TotalHeld = 0 /\ AllIdle /\ TotalShards = 0) =>
        (TotalInFlight = 0 /\ central = BaseOverhead)

\* 3. Quiescent recoverability: a solo acquire with drain-retry when real
\*    headroom is sufficient must never return exhausted due to stranded credits.
QuiescentRecoverability == ~falseExhaustion

=============================================================================
