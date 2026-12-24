-------------------------- MODULE QuotaLiveness --------------------------
(*
  TLA+ liveness model for the single-account sharded `requests` quota.

  A request that cannot be admitted waits and retries through the same
  fast-local, batch-refill, exact-central and drain-retry path as
  `try_add_requests` / `drain_credits` in
  `crates/wings-runtime/src/resources/counters.rs`. Holders eventually release
  their tickets through the shard-deposit or central-refund path.

  Assumptions checked by this model:
  - Who retries: the waiting request owner (each thread has one request and
    retries until it acquires).
  - When capacity remains sufficient: every request fits in the account by
    itself (`BaseOverhead + Request[t] <= Limit`); holders release fairly, so
    capacity that is occupied by another request becomes available again.
  - Scheduling fairness: weak fairness for every thread's action group, so a
    continuously enabled retry, drain step, deposit or release eventually runs.

  The property checked is that every thread eventually acquires its ticket and
  that a waiting request eventually succeeds. Multi-level conservation remains
  modeled by `MultiLevelShardedQuota.tla`; this model isolates retry/release
  liveness so TLC can check the temporal property.
*)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    Threads,        \* Set of worker threads (e.g., {1, 2})
    NumShards,      \* Number of credit shards per account (e.g., 2)
    ThreadShard,    \* Function [Threads -> 1..NumShards]
    Request,        \* Function [Threads -> 1..MaxDelta] fixed request size
    BaseOverhead,   \* Non-releasable account baseline overhead
    Limit,          \* Account ceiling on `requests`
    Batch,          \* CREDIT_BATCH_REQUESTS
    MaxDelta        \* Maximum per-operation request size

Shards == 1..NumShards
MaxCredit == 2 * Batch

\* Helper constants for .cfg bindings.
ThreeThreadsTwoShards == (1 :> 1) @@ (2 :> 1) @@ (3 :> 2)
ThreeRequests == (1 :> 1) @@ (2 :> 2) @@ (3 :> 1)

ASSUME
    /\ NumShards \in Nat \ {0}
    /\ ThreadShard \in [Threads -> Shards]
    /\ Request \in [Threads -> 1..MaxDelta]
    /\ BaseOverhead \in Nat
    /\ Limit \in Nat
    /\ BaseOverhead <= Limit
    /\ Batch \in Nat \ {0}
    /\ MaxDelta \in Nat \ {0}
    /\ \A t \in Threads : BaseOverhead + Request[t] <= Limit

VARIABLES
    central,            \* Central counter
    shard,              \* [Shards -> Nat] cached credit per shard
    held,               \* Active tickets by request size: [1..MaxDelta -> Nat]
    pc,                 \* [Threads -> ControlState]
    drainIdx,           \* [Threads -> 1..(NumShards + 1)]
    acquired,           \* [Threads -> BOOLEAN] ticket granted at least once
    inFlightDeposit,    \* [Threads -> Nat] batch/refund awaiting shard deposit
    inFlightDrain,      \* [Threads -> Nat] swapped shard credit awaiting central subtract
    inFlightSubCentral  \* [Threads -> Nat] overflow/large refund awaiting central subtract

vars == <<
    central, shard, held, pc, drainIdx, acquired,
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

RetainedCredit(total) == IF total > MaxCredit THEN Batch ELSE total

Init ==
    /\ central = BaseOverhead
    /\ shard = [s \in Shards |-> 0]
    /\ held = [d \in 1..MaxDelta |-> 0]
    /\ pc = [t \in Threads |-> "idle"]
    /\ drainIdx = [t \in Threads |-> 1]
    /\ acquired = [t \in Threads |-> FALSE]
    /\ inFlightDeposit = [t \in Threads |-> 0]
    /\ inFlightDrain = [t \in Threads |-> 0]
    /\ inFlightSubCentral = [t \in Threads |-> 0]

\* ---------------------------------------------------------------------------
\* Acquire path
\* ---------------------------------------------------------------------------

StartAcquire(t) ==
    /\ pc[t] = "idle"
    /\ pc' = [pc EXCEPT ![t] = "try_local"]
    /\ UNCHANGED <<central, shard, held, drainIdx, acquired,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

FastLocal(t) ==
    /\ pc[t] = "try_local"
    /\ LET s == ThreadShard[t]
           d == Request[t]
       IN /\ shard[s] >= d
          /\ shard' = [shard EXCEPT ![s] = @ - d]
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ acquired' = [acquired EXCEPT ![t] = TRUE]
          /\ pc' = [pc EXCEPT ![t] = "holding"]
          /\ UNCHANGED <<central, drainIdx, inFlightDeposit, inFlightDrain,
                         inFlightSubCentral>>

LocalMiss(t) ==
    /\ pc[t] = "try_local"
    /\ shard[ThreadShard[t]] < Request[t]
    /\ pc' = [pc EXCEPT ![t] = "try_batch"]
    /\ UNCHANGED <<central, shard, held, drainIdx, acquired,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

BatchSuccess(t) ==
    /\ pc[t] = "try_batch"
    /\ LET d == Request[t]
       IN /\ d <= Batch
          /\ central + d + Batch <= Limit
          /\ central' = central + d + Batch
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ acquired' = [acquired EXCEPT ![t] = TRUE]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t] = Batch]
          /\ pc' = [pc EXCEPT ![t] = "deposit"]
          /\ UNCHANGED <<shard, drainIdx, inFlightDrain, inFlightSubCentral>>

BatchFail(t) ==
    /\ pc[t] = "try_batch"
    /\ LET d == Request[t]
       IN /\ (d > Batch \/ central + d + Batch > Limit)
          /\ pc' = [pc EXCEPT ![t] = "try_exact"]
          /\ UNCHANGED <<central, shard, held, drainIdx, acquired,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral>>

ExactSuccess(t) ==
    /\ pc[t] = "try_exact"
    /\ LET d == Request[t]
       IN /\ central + d <= Limit
          /\ central' = central + d
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ acquired' = [acquired EXCEPT ![t] = TRUE]
          /\ pc' = [pc EXCEPT ![t] = "holding"]
          /\ UNCHANGED <<shard, drainIdx, inFlightDeposit, inFlightDrain,
                         inFlightSubCentral>>

ExactFail(t) ==
    /\ pc[t] = "try_exact"
    /\ central + Request[t] > Limit
    /\ pc' = [pc EXCEPT ![t] = "drain_swap"]
    /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
    /\ UNCHANGED <<central, shard, held, acquired,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

DrainSwap(t) ==
    /\ pc[t] = "drain_swap"
    /\ drainIdx[t] <= NumShards
    /\ LET i == drainIdx[t]
           taken == shard[i]
       IN IF taken > 0 THEN
              /\ shard' = [shard EXCEPT ![i] = 0]
              /\ inFlightDrain' = [inFlightDrain EXCEPT ![t] = taken]
              /\ pc' = [pc EXCEPT ![t] = "drain_sub"]
              /\ UNCHANGED <<central, held, drainIdx, acquired,
                             inFlightDeposit, inFlightSubCentral>>
          ELSE
              /\ drainIdx' = [drainIdx EXCEPT ![t] = @ + 1]
              /\ pc' = [pc EXCEPT ![t] = IF i = NumShards THEN "retry_central" ELSE "drain_swap"]
              /\ UNCHANGED <<central, shard, held, acquired,
                             inFlightDeposit, inFlightDrain, inFlightSubCentral>>

DrainSubCentral(t) ==
    /\ pc[t] = "drain_sub"
    /\ LET i == drainIdx[t]
           amt == inFlightDrain[t]
       IN /\ central' = central - amt
          /\ inFlightDrain' = [inFlightDrain EXCEPT ![t] = 0]
          /\ drainIdx' = [drainIdx EXCEPT ![t] = i + 1]
          /\ pc' = [pc EXCEPT ![t] = IF i = NumShards THEN "retry_central" ELSE "drain_swap"]
          /\ UNCHANGED <<shard, held, acquired, inFlightDeposit, inFlightSubCentral>>

RetryCentralSuccess(t) ==
    /\ pc[t] = "retry_central"
    /\ LET d == Request[t]
       IN /\ central + d <= Limit
          /\ central' = central + d
          /\ held' = [held EXCEPT ![d] = @ + 1]
          /\ acquired' = [acquired EXCEPT ![t] = TRUE]
          /\ pc' = [pc EXCEPT ![t] = "holding"]
          /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
          /\ UNCHANGED <<shard, inFlightDeposit, inFlightDrain, inFlightSubCentral>>

RetryCentralFail(t) ==
    /\ pc[t] = "retry_central"
    /\ central + Request[t] > Limit
    /\ pc' = [pc EXCEPT ![t] = "waiting"]
    /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
    /\ UNCHANGED <<central, shard, held, acquired,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

WaitRetry(t) ==
    /\ pc[t] = "waiting"
    /\ pc' = [pc EXCEPT ![t] = "try_local"]
    /\ UNCHANGED <<central, shard, held, drainIdx, acquired,
                   inFlightDeposit, inFlightDrain, inFlightSubCentral>>

Deposit(t) ==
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
                 /\ UNCHANGED <<central, held, drainIdx, acquired, inFlightDrain>>
             ELSE
                 /\ pc' = [pc EXCEPT ![t] = "holding"]
                 /\ UNCHANGED <<central, held, drainIdx, acquired,
                                inFlightDrain, inFlightSubCentral>>

SubCentralDone(t) ==
    /\ pc[t] = "sub_central"
    /\ central' = central - inFlightSubCentral[t]
    /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = 0]
    /\ pc' = [pc EXCEPT ![t] = "holding"]
    /\ UNCHANGED <<shard, held, drainIdx, acquired, inFlightDeposit, inFlightDrain>>

\* ---------------------------------------------------------------------------
\* Release path
\* ---------------------------------------------------------------------------

ReleaseStart(t) ==
    /\ pc[t] = "holding"
    /\ LET d == Request[t]
       IN /\ held' = [held EXCEPT ![d] = @ - 1]
          /\ IF d <= MaxCredit THEN
                 /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t] = d]
                 /\ pc' = [pc EXCEPT ![t] = "rel_deposit"]
                 /\ UNCHANGED inFlightSubCentral
             ELSE
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = d]
                 /\ pc' = [pc EXCEPT ![t] = "rel_sub"]
                 /\ UNCHANGED inFlightDeposit
          /\ UNCHANGED <<central, shard, drainIdx, acquired, inFlightDrain>>

RelDeposit(t) ==
    /\ pc[t] = "rel_deposit"
    /\ LET s == ThreadShard[t]
           amt == inFlightDeposit[t]
           total == shard[s] + amt
           keep == RetainedCredit(total)
           overflow == total - keep
       IN /\ shard' = [shard EXCEPT ![s] = keep]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t] = 0]
          /\ IF overflow > 0 THEN
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = overflow]
                 /\ pc' = [pc EXCEPT ![t] = "rel_sub"]
                 /\ UNCHANGED <<central, held, drainIdx, acquired, inFlightDrain>>
             ELSE
                 /\ pc' = [pc EXCEPT ![t] = "done"]
                 /\ UNCHANGED <<central, held, drainIdx, acquired,
                                inFlightDrain, inFlightSubCentral>>

RelSubCentral(t) ==
    /\ pc[t] = "rel_sub"
    /\ central' = central - inFlightSubCentral[t]
    /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t] = 0]
    /\ pc' = [pc EXCEPT ![t] = "done"]
    /\ UNCHANGED <<shard, held, drainIdx, acquired, inFlightDeposit, inFlightDrain>>

ThreadStep(t) ==
    \/ StartAcquire(t)
    \/ FastLocal(t)
    \/ LocalMiss(t)
    \/ BatchSuccess(t)
    \/ BatchFail(t)
    \/ ExactSuccess(t)
    \/ ExactFail(t)
    \/ DrainSwap(t)
    \/ DrainSubCentral(t)
    \/ RetryCentralSuccess(t)
    \/ RetryCentralFail(t)
    \/ WaitRetry(t)
    \/ Deposit(t)
    \/ SubCentralDone(t)
    \/ ReleaseStart(t)
    \/ RelDeposit(t)
    \/ RelSubCentral(t)

Next == \E t \in Threads : ThreadStep(t)

Fairness == \A t \in Threads : WF_vars(ThreadStep(t))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---------------------------------------------------------------------------
\* Invariants and liveness properties
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ central \in Nat
    /\ \A s \in Shards : shard[s] \in Nat
    /\ \A d \in 1..MaxDelta : held[d] \in Nat
    /\ \A t \in Threads :
           /\ drainIdx[t] \in 1..(NumShards + 1)
           /\ inFlightDeposit[t] \in Nat
           /\ inFlightDrain[t] \in Nat
           /\ inFlightSubCentral[t] \in Nat

Conservation ==
    central = BaseOverhead + TotalHeld + TotalShards + TotalInFlight

NoOversell ==
    /\ central <= Limit
    /\ BaseOverhead + TotalHeld <= Limit

EventuallyAllAcquire == <> (\A t \in Threads : acquired[t])

WaitingEventuallyAcquires ==
    \A t \in Threads : (pc[t] = "waiting") ~> acquired[t]


=============================================================================
