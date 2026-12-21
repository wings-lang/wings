----------------------- MODULE MultiLevelShardedQuota -----------------------
(*
  TLA+ model of multi-level (`Tenant -> Runtime`) concurrent sharded quota
  admission, drain-retry, cross-thread release, and upper-level rejection
  rollback, matching `crates/wings-runtime/src/resources/counters.rs` and
  `reserve_dim_status` / `refund_dim_all` in `resources/mod.rs`.

  Every level maintains its own central counter and per-shard credit cache.
  `inFlight*` variables are tracked per thread and per level across distinct
  lifecycle phases (never derived by subtracting from `central`):
  - `inFlightDeposit`: pre-allocated batch or refund awaiting shard deposit
  - `inFlightAdmission`: debited at Tenant, awaiting Runtime admission
  - `inFlightDrain`: swapped out of a shard, awaiting central subtraction
  - `inFlightSubCentral`: overflow or large refund awaiting central subtraction
  - `inFlightRollback`: Tenant debit awaiting rollback after Runtime rejection
  - `inFlightRelease`: released ticket awaiting refund at a level
*)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    Threads,        \* Set of worker threads (e.g., {1, 2})
    NumShards,      \* Number of credit shards per level (e.g., 2)
    ThreadShard,    \* Function [Threads -> 1..NumShards]
    BaseOverhead,   \* Function [Levels -> Nat]
    Limit,          \* Function [Levels -> Nat]
    Batch,          \* Per-level refill batch size
    MaxDelta        \* Maximum request size (1..MaxDelta)

Levels == {"Tenant", "Runtime"}
Shards == 1..NumShards
MaxCredit == 2 * Batch

\* Helper constants for .cfg bindings.
TwoThreadSharedShard == (1 :> 1) @@ (2 :> 1)
ThreeThreadTwoShards == (1 :> 1) @@ (2 :> 1) @@ (3 :> 2)
DefaultBaseOverhead == ("Tenant" :> 0) @@ ("Runtime" :> 1)
\* Runtime limit (3) is tighter than Tenant (4) so Runtime rejections & rollbacks occur.
TightRuntimeLimit == ("Tenant" :> 4) @@ ("Runtime" :> 3)

ASSUME
    /\ NumShards \in Nat \ {0}
    /\ ThreadShard \in [Threads -> Shards]
    /\ \A l \in Levels : BaseOverhead[l] \in Nat /\ Limit[l] \in Nat /\ BaseOverhead[l] <= Limit[l]
    /\ Batch \in Nat \ {0}
    /\ MaxDelta \in Nat \ {0}

VARIABLES
    central,            \* [Levels -> Nat]
    shard,              \* [Levels -> [Shards -> Nat]]
    held,               \* [1..MaxDelta -> Nat] active tickets (charged to both levels)
    pc,                 \* [Threads -> ControlState]
    curLvl,             \* [Threads -> Levels] level currently operated on
    reqDelta,           \* [Threads -> 0..MaxDelta]
    drainIdx,           \* [Threads -> 1..(NumShards + 1)]
    soloStart,          \* [Threads -> BOOLEAN]
    falseExhaustion,    \* BOOLEAN
    \* Explicit per-thread, per-level in-flight accounting
    inFlightDeposit,
    inFlightAdmission,
    inFlightDrain,
    inFlightSubCentral,
    inFlightRollback,
    inFlightRelease

vars == <<
    central, shard, held, pc, curLvl, reqDelta, drainIdx, soloStart, falseExhaustion,
    inFlightDeposit, inFlightAdmission, inFlightDrain, inFlightSubCentral,
    inFlightRollback, inFlightRelease
>>

RECURSIVE SumOver(_, _)
SumOver(S, f) ==
    IF S = {} THEN 0
    ELSE LET x == CHOOSE y \in S : TRUE
         IN f[x] + SumOver(S \ {x}, f)

TotalShards(l) == SumOver(Shards, shard[l])

TotalHeld == SumOver(1..MaxDelta, [d \in 1..MaxDelta |-> d * held[d]])

ThreadLevelInFlight(t, l) ==
    inFlightDeposit[t][l]
    + inFlightAdmission[t][l]
    + inFlightDrain[t][l]
    + inFlightSubCentral[t][l]
    + inFlightRollback[t][l]
    + inFlightRelease[t][l]

TotalInFlight(l) == SumOver(Threads, [t \in Threads |-> ThreadLevelInFlight(t, l)])

AllIdle == \A t \in Threads : pc[t] = "idle"

OthersIdle(t) == \A u \in Threads \ {t} : pc[u] = "idle"

RetainedCredit(total) == IF total > MaxCredit THEN Batch ELSE total

ClearSoloForOthers(t) ==
    [u \in Threads |-> IF u = t THEN soloStart[u] ELSE FALSE]

ZeroPerLevel == [l \in Levels |-> 0]

Init ==
    /\ central = BaseOverhead
    /\ shard = [l \in Levels |-> [s \in Shards |-> 0]]
    /\ held = [d \in 1..MaxDelta |-> 0]
    /\ pc = [t \in Threads |-> "idle"]
    /\ curLvl = [t \in Threads |-> "Tenant"]
    /\ reqDelta = [t \in Threads |-> 0]
    /\ drainIdx = [t \in Threads |-> 1]
    /\ soloStart = [t \in Threads |-> FALSE]
    /\ falseExhaustion = FALSE
    /\ inFlightDeposit = [t \in Threads |-> ZeroPerLevel]
    /\ inFlightAdmission = [t \in Threads |-> ZeroPerLevel]
    /\ inFlightDrain = [t \in Threads |-> ZeroPerLevel]
    /\ inFlightSubCentral = [t \in Threads |-> ZeroPerLevel]
    /\ inFlightRollback = [t \in Threads |-> ZeroPerLevel]
    /\ inFlightRelease = [t \in Threads |-> ZeroPerLevel]

\* ---------------------------------------------------------------------------
\* Start multi-level acquire: begin at Tenant
\* ---------------------------------------------------------------------------

StartAcquire(t, d) ==
    /\ pc[t] = "idle"
    /\ d \in 1..MaxDelta
    /\ pc' = [pc EXCEPT ![t] = "acq_local"]
    /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
    /\ reqDelta' = [reqDelta EXCEPT ![t] = d]
    /\ soloStart' = [u \in Threads |->
           IF u = t THEN
               OthersIdle(t)
               /\ (\A l \in Levels : BaseOverhead[l] + TotalHeld + d <= Limit[l])
           ELSE FALSE]
    /\ UNCHANGED <<central, shard, held, drainIdx, falseExhaustion,
                   inFlightDeposit, inFlightAdmission, inFlightDrain,
                   inFlightSubCentral, inFlightRollback, inFlightRelease>>

\* Complete a successful level debit at `l` (either Tenant -> Runtime, or Runtime -> commit).
\* If `l = "Tenant"`, move `d` into `inFlightAdmission[t]["Tenant"]` and proceed to Runtime.
\* If `l = "Runtime"`, promote Tenant's `inFlightAdmission` + Runtime's `d` into `held[d]`.
FinishLevelAcquire(t, l, d, nextPc) ==
    IF l = "Tenant" THEN
        /\ inFlightAdmission' = [inFlightAdmission EXCEPT ![t]["Tenant"] = d]
        /\ curLvl' = [curLvl EXCEPT ![t] = "Runtime"]
        /\ pc' = [pc EXCEPT ![t] = nextPc]
        /\ UNCHANGED <<held, reqDelta, soloStart>>
    ELSE
        /\ inFlightAdmission' = [inFlightAdmission EXCEPT ![t]["Tenant"] = 0]
        /\ held' = [held EXCEPT ![d] = @ + 1]
        /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
        /\ pc' = [pc EXCEPT ![t] = nextPc]
        /\ reqDelta' = [reqDelta EXCEPT ![t] = IF nextPc = "idle" THEN 0 ELSE d]
        /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]

\* Local shard fast-path debit at `curLvl[t]`.
AcqLocalSuccess(t) ==
    /\ pc[t] = "acq_local"
    /\ LET l == curLvl[t]
           s == ThreadShard[t]
           d == reqDelta[t]
       IN /\ shard[l][s] >= d
          /\ shard' = [shard EXCEPT ![l][s] = @ - d]
          /\ FinishLevelAcquire(t, l, d, IF l = "Tenant" THEN "acq_local" ELSE "idle")
          /\ UNCHANGED <<central, drainIdx, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral,
                         inFlightRollback, inFlightRelease>>

AcqLocalMiss(t) ==
    /\ pc[t] = "acq_local"
    /\ shard[curLvl[t]][ThreadShard[t]] < reqDelta[t]
    /\ pc' = [pc EXCEPT ![t] = "acq_batch"]
    /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, drainIdx, soloStart, falseExhaustion,
                   inFlightDeposit, inFlightAdmission, inFlightDrain,
                   inFlightSubCentral, inFlightRollback, inFlightRelease>>

\* Batch refill at `curLvl[t]`: debit `d + Batch` centrally; deposit `Batch` in next step.
AcqBatchSuccess(t) ==
    /\ pc[t] = "acq_batch"
    /\ LET l == curLvl[t]
           d == reqDelta[t]
       IN /\ d <= Batch
          /\ central[l] + d + Batch <= Limit[l]
          /\ central' = [central EXCEPT ![l] = @ + d + Batch]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t][l] = Batch]
          /\ IF l = "Tenant" THEN
                 /\ inFlightAdmission' = [inFlightAdmission EXCEPT ![t]["Tenant"] = d]
                 /\ pc' = [pc EXCEPT ![t] = "acq_deposit_tenant"]
                 /\ UNCHANGED <<held, curLvl, reqDelta, soloStart>>
             ELSE
                 /\ inFlightAdmission' = [inFlightAdmission EXCEPT ![t]["Tenant"] = 0]
                 /\ held' = [held EXCEPT ![d] = @ + 1]
                 /\ pc' = [pc EXCEPT ![t] = "acq_deposit_runtime"]
                 /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
                 /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]
                 /\ UNCHANGED curLvl
          /\ UNCHANGED <<shard, drainIdx, falseExhaustion,
                         inFlightDrain, inFlightSubCentral, inFlightRollback, inFlightRelease>>

AcqBatchFail(t) ==
    /\ pc[t] = "acq_batch"
    /\ LET l == curLvl[t]
           d == reqDelta[t]
       IN /\ (d > Batch \/ central[l] + d + Batch > Limit[l])
          /\ pc' = [pc EXCEPT ![t] = "acq_exact"]
          /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightDeposit, inFlightAdmission, inFlightDrain,
                         inFlightSubCentral, inFlightRollback, inFlightRelease>>

\* Deposit batch credit after Tenant refill, then continue to Runtime (or overflow sub first).
AcqDepositTenant(t) ==
    /\ pc[t] = "acq_deposit_tenant"
    /\ LET s == ThreadShard[t]
           amt == inFlightDeposit[t]["Tenant"]
           total == shard["Tenant"][s] + amt
           keep == RetainedCredit(total)
           overflow == total - keep
       IN /\ shard' = [shard EXCEPT !["Tenant"][s] = keep]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t]["Tenant"] = 0]
          /\ IF overflow > 0 THEN
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Tenant"] = overflow]
                 /\ pc' = [pc EXCEPT ![t] = "acq_overflow_tenant"]
                 /\ UNCHANGED curLvl
             ELSE
                 /\ curLvl' = [curLvl EXCEPT ![t] = "Runtime"]
                 /\ pc' = [pc EXCEPT ![t] = "acq_local"]
                 /\ UNCHANGED inFlightSubCentral
          /\ UNCHANGED <<central, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightAdmission, inFlightDrain, inFlightRollback, inFlightRelease>>

AcqOverflowTenant(t) ==
    /\ pc[t] = "acq_overflow_tenant"
    /\ central' = [central EXCEPT !["Tenant"] = @ - inFlightSubCentral[t]["Tenant"]]
    /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Tenant"] = 0]
    /\ curLvl' = [curLvl EXCEPT ![t] = "Runtime"]
    /\ pc' = [pc EXCEPT ![t] = "acq_local"]
    /\ UNCHANGED <<shard, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                   inFlightDeposit, inFlightAdmission, inFlightDrain,
                   inFlightRollback, inFlightRelease>>

\* Deposit batch credit after Runtime refill (ticket already committed in `held`).
AcqDepositRuntime(t) ==
    /\ pc[t] = "acq_deposit_runtime"
    /\ LET s == ThreadShard[t]
           amt == inFlightDeposit[t]["Runtime"]
           total == shard["Runtime"][s] + amt
           keep == RetainedCredit(total)
           overflow == total - keep
       IN /\ shard' = [shard EXCEPT !["Runtime"][s] = keep]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t]["Runtime"] = 0]
          /\ IF overflow > 0 THEN
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Runtime"] = overflow]
                 /\ pc' = [pc EXCEPT ![t] = "sub_central_done"]
             ELSE
                 /\ pc' = [pc EXCEPT ![t] = "idle"]
                 /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
                 /\ UNCHANGED inFlightSubCentral
          /\ IF overflow > 0 THEN UNCHANGED curLvl ELSE TRUE
          /\ UNCHANGED <<central, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightAdmission, inFlightDrain, inFlightRollback, inFlightRelease>>

\* Direct central debit.
AcqExactSuccess(t) ==
    /\ pc[t] = "acq_exact"
    /\ LET l == curLvl[t]
           d == reqDelta[t]
       IN /\ central[l] + d <= Limit[l]
          /\ central' = [central EXCEPT ![l] = @ + d]
          /\ FinishLevelAcquire(t, l, d, IF l = "Tenant" THEN "acq_local" ELSE "idle")
          /\ UNCHANGED <<shard, drainIdx, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral,
                         inFlightRollback, inFlightRelease>>

AcqExactFail(t) ==
    /\ pc[t] = "acq_exact"
    /\ central[curLvl[t]] + reqDelta[t] > Limit[curLvl[t]]
    /\ pc' = [pc EXCEPT ![t] = "drain_swap"]
    /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
    /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, soloStart, falseExhaustion,
                   inFlightDeposit, inFlightAdmission, inFlightDrain,
                   inFlightSubCentral, inFlightRollback, inFlightRelease>>

\* Per-shard `drain_credits()` at `curLvl[t]`: swap(0) and sub_central are two steps.
DrainSwap(t) ==
    /\ pc[t] = "drain_swap"
    /\ drainIdx[t] <= NumShards
    /\ LET l == curLvl[t]
           i == drainIdx[t]
           taken == shard[l][i]
       IN IF taken > 0 THEN
              /\ shard' = [shard EXCEPT ![l][i] = 0]
              /\ inFlightDrain' = [inFlightDrain EXCEPT ![t][l] = taken]
              /\ pc' = [pc EXCEPT ![t] = "drain_sub"]
              /\ UNCHANGED <<central, held, curLvl, reqDelta, drainIdx, soloStart, falseExhaustion,
                             inFlightDeposit, inFlightAdmission, inFlightSubCentral,
                             inFlightRollback, inFlightRelease>>
          ELSE
              /\ drainIdx' = [drainIdx EXCEPT ![t] = @ + 1]
              /\ pc' = [pc EXCEPT ![t] = IF i = NumShards THEN "retry_central" ELSE "drain_swap"]
              /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, soloStart, falseExhaustion,
                             inFlightDeposit, inFlightAdmission, inFlightDrain,
                             inFlightSubCentral, inFlightRollback, inFlightRelease>>

DrainSubCentral(t) ==
    /\ pc[t] = "drain_sub"
    /\ LET l == curLvl[t]
           i == drainIdx[t]
           amt == inFlightDrain[t][l]
       IN /\ central' = [central EXCEPT ![l] = @ - amt]
          /\ inFlightDrain' = [inFlightDrain EXCEPT ![t][l] = 0]
          /\ drainIdx' = [drainIdx EXCEPT ![t] = i + 1]
          /\ pc' = [pc EXCEPT ![t] = IF i = NumShards THEN "retry_central" ELSE "drain_swap"]
          /\ UNCHANGED <<shard, held, curLvl, reqDelta, soloStart, falseExhaustion,
                         inFlightDeposit, inFlightAdmission, inFlightSubCentral,
                         inFlightRollback, inFlightRelease>>

RetryCentralSuccess(t) ==
    /\ pc[t] = "retry_central"
    /\ LET l == curLvl[t]
           d == reqDelta[t]
       IN /\ central[l] + d <= Limit[l]
          /\ central' = [central EXCEPT ![l] = @ + d]
          /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
          /\ FinishLevelAcquire(t, l, d, IF l = "Tenant" THEN "acq_local" ELSE "idle")
          /\ UNCHANGED <<shard, falseExhaustion,
                         inFlightDeposit, inFlightDrain, inFlightSubCentral,
                         inFlightRollback, inFlightRelease>>

\* Final retry fails: if at Tenant, return exhausted; if at Runtime, roll back Tenant!
RetryCentralExhausted(t) ==
    /\ pc[t] = "retry_central"
    /\ LET l == curLvl[t]
           d == reqDelta[t]
       IN /\ central[l] + d > Limit[l]
          /\ falseExhaustion' = (falseExhaustion \/ (soloStart[t] /\ OthersIdle(t)))
          /\ drainIdx' = [drainIdx EXCEPT ![t] = 1]
          /\ soloStart' = [soloStart EXCEPT ![t] = FALSE]
          /\ IF l = "Tenant" THEN
                 /\ pc' = [pc EXCEPT ![t] = "idle"]
                 /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
                 /\ UNCHANGED <<curLvl, inFlightAdmission, inFlightRollback>>
             ELSE
                 \* Runtime rejected: move Tenant's inFlightAdmission to inFlightRollback.
                 /\ inFlightAdmission' = [inFlightAdmission EXCEPT ![t]["Tenant"] = 0]
                 /\ inFlightRollback' = [inFlightRollback EXCEPT ![t]["Tenant"] = d]
                 /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
                 /\ pc' = [pc EXCEPT ![t] = "rollback_tenant"]
                 /\ reqDelta' = [reqDelta EXCEPT ![t] = 0]
          /\ UNCHANGED <<central, shard, held, inFlightDeposit, inFlightDrain,
                         inFlightSubCentral, inFlightRelease>>

\* Rollback Tenant debit via `sub_requests`: deposit into shard if <= MaxCredit, else central.
RollbackTenantStart(t) ==
    /\ pc[t] = "rollback_tenant"
    /\ LET amt == inFlightRollback[t]["Tenant"]
       IN /\ inFlightRollback' = [inFlightRollback EXCEPT ![t]["Tenant"] = 0]
          /\ IF amt <= MaxCredit THEN
                 /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t]["Tenant"] = amt]
                 /\ pc' = [pc EXCEPT ![t] = "deposit_done"]
                 /\ UNCHANGED inFlightSubCentral
             ELSE
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Tenant"] = amt]
                 /\ pc' = [pc EXCEPT ![t] = "sub_central_done"]
                 /\ UNCHANGED inFlightDeposit
          /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, drainIdx, soloStart,
                         falseExhaustion, inFlightAdmission, inFlightDrain, inFlightRelease>>

\* ---------------------------------------------------------------------------
\* Cross-thread release: `refund_dim_all` (Tenant first, then Runtime)
\* ---------------------------------------------------------------------------

ReleaseStart(t, d) ==
    /\ pc[t] = "idle"
    /\ d \in 1..MaxDelta
    /\ held[d] > 0
    /\ held' = [held EXCEPT ![d] = @ - 1]
    /\ inFlightRelease' = [inFlightRelease EXCEPT ![t] = [l \in Levels |-> d]]
    /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
    /\ pc' = [pc EXCEPT ![t] = "rel_tenant"]
    /\ soloStart' = ClearSoloForOthers(t)
    /\ UNCHANGED <<central, shard, reqDelta, drainIdx, falseExhaustion,
                   inFlightDeposit, inFlightAdmission, inFlightDrain,
                   inFlightSubCentral, inFlightRollback>>

ReleaseTenant(t) ==
    /\ pc[t] = "rel_tenant"
    /\ LET amt == inFlightRelease[t]["Tenant"]
       IN /\ inFlightRelease' = [inFlightRelease EXCEPT ![t]["Tenant"] = 0]
          /\ IF amt <= MaxCredit THEN
                 /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t]["Tenant"] = amt]
                 /\ pc' = [pc EXCEPT ![t] = "rel_deposit_tenant"]
                 /\ UNCHANGED inFlightSubCentral
             ELSE
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Tenant"] = amt]
                 /\ pc' = [pc EXCEPT ![t] = "rel_sub_tenant"]
                 /\ UNCHANGED inFlightDeposit
          /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, drainIdx, soloStart,
                         falseExhaustion, inFlightAdmission, inFlightDrain, inFlightRollback>>

ReleaseDepositTenant(t) ==
    /\ pc[t] = "rel_deposit_tenant"
    /\ LET s == ThreadShard[t]
           amt == inFlightDeposit[t]["Tenant"]
           total == shard["Tenant"][s] + amt
           keep == RetainedCredit(total)
           overflow == total - keep
       IN /\ shard' = [shard EXCEPT !["Tenant"][s] = keep]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t]["Tenant"] = 0]
          /\ IF overflow > 0 THEN
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Tenant"] = overflow]
                 /\ pc' = [pc EXCEPT ![t] = "rel_sub_tenant"]
                 /\ UNCHANGED curLvl
             ELSE
                 /\ curLvl' = [curLvl EXCEPT ![t] = "Runtime"]
                 /\ pc' = [pc EXCEPT ![t] = "rel_runtime"]
                 /\ UNCHANGED inFlightSubCentral
          /\ UNCHANGED <<central, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightAdmission, inFlightDrain, inFlightRollback, inFlightRelease>>

ReleaseSubTenant(t) ==
    /\ pc[t] = "rel_sub_tenant"
    /\ central' = [central EXCEPT !["Tenant"] = @ - inFlightSubCentral[t]["Tenant"]]
    /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Tenant"] = 0]
    /\ curLvl' = [curLvl EXCEPT ![t] = "Runtime"]
    /\ pc' = [pc EXCEPT ![t] = "rel_runtime"]
    /\ UNCHANGED <<shard, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                   inFlightDeposit, inFlightAdmission, inFlightDrain,
                   inFlightRollback, inFlightRelease>>

ReleaseRuntime(t) ==
    /\ pc[t] = "rel_runtime"
    /\ LET amt == inFlightRelease[t]["Runtime"]
       IN /\ inFlightRelease' = [inFlightRelease EXCEPT ![t]["Runtime"] = 0]
          /\ IF amt <= MaxCredit THEN
                 /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t]["Runtime"] = amt]
                 /\ pc' = [pc EXCEPT ![t] = "deposit_done"]
                 /\ UNCHANGED inFlightSubCentral
             ELSE
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t]["Runtime"] = amt]
                 /\ pc' = [pc EXCEPT ![t] = "sub_central_done"]
                 /\ UNCHANGED inFlightDeposit
          /\ UNCHANGED <<central, shard, held, curLvl, reqDelta, drainIdx, soloStart,
                         falseExhaustion, inFlightAdmission, inFlightDrain, inFlightRollback>>

\* Shared terminal deposit / sub_central steps for rollback or Runtime release.
DepositDone(t) ==
    /\ pc[t] = "deposit_done"
    /\ LET l == curLvl[t]
           s == ThreadShard[t]
           amt == inFlightDeposit[t][l]
           total == shard[l][s] + amt
           keep == RetainedCredit(total)
           overflow == total - keep
       IN /\ shard' = [shard EXCEPT ![l][s] = keep]
          /\ inFlightDeposit' = [inFlightDeposit EXCEPT ![t][l] = 0]
          /\ IF overflow > 0 THEN
                 /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t][l] = overflow]
                 /\ pc' = [pc EXCEPT ![t] = "sub_central_done"]
                 /\ UNCHANGED curLvl
             ELSE
                 /\ pc' = [pc EXCEPT ![t] = "idle"]
                 /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
                 /\ UNCHANGED inFlightSubCentral
          /\ UNCHANGED <<central, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightAdmission, inFlightDrain, inFlightRollback, inFlightRelease>>

SubCentralDone(t) ==
    /\ pc[t] = "sub_central_done"
    /\ LET l == curLvl[t]
       IN /\ central' = [central EXCEPT ![l] = @ - inFlightSubCentral[t][l]]
          /\ inFlightSubCentral' = [inFlightSubCentral EXCEPT ![t][l] = 0]
          /\ pc' = [pc EXCEPT ![t] = "idle"]
          /\ curLvl' = [curLvl EXCEPT ![t] = "Tenant"]
          /\ UNCHANGED <<shard, held, reqDelta, drainIdx, soloStart, falseExhaustion,
                         inFlightDeposit, inFlightAdmission, inFlightDrain,
                         inFlightRollback, inFlightRelease>>

Next ==
    \E t \in Threads :
        \/ \E d \in 1..MaxDelta : StartAcquire(t, d)
        \/ AcqLocalSuccess(t)
        \/ AcqLocalMiss(t)
        \/ AcqBatchSuccess(t)
        \/ AcqBatchFail(t)
        \/ AcqDepositTenant(t)
        \/ AcqOverflowTenant(t)
        \/ AcqDepositRuntime(t)
        \/ AcqExactSuccess(t)
        \/ AcqExactFail(t)
        \/ DrainSwap(t)
        \/ DrainSubCentral(t)
        \/ RetryCentralSuccess(t)
        \/ RetryCentralExhausted(t)
        \/ RollbackTenantStart(t)
        \/ \E d \in 1..MaxDelta : ReleaseStart(t, d)
        \/ ReleaseTenant(t)
        \/ ReleaseDepositTenant(t)
        \/ ReleaseSubTenant(t)
        \/ ReleaseRuntime(t)
        \/ DepositDone(t)
        \/ SubCentralDone(t)

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* Invariants (First-round checks per level)
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ \A l \in Levels :
           /\ central[l] \in Nat
           /\ \A s \in Shards : shard[l][s] \in Nat
    /\ \A d \in 1..MaxDelta : held[d] \in Nat
    /\ \A t \in Threads, l \in Levels :
           /\ inFlightDeposit[t][l] \in Nat
           /\ inFlightAdmission[t][l] \in Nat
           /\ inFlightDrain[t][l] \in Nat
           /\ inFlightSubCentral[t][l] \in Nat
           /\ inFlightRollback[t][l] \in Nat
           /\ inFlightRelease[t][l] \in Nat

Conservation ==
    \A l \in Levels :
        central[l] = BaseOverhead[l] + TotalHeld + TotalShards(l) + TotalInFlight(l)

NoOversell ==
    \A l \in Levels :
        /\ central[l] <= Limit[l]
        /\ BaseOverhead[l] + TotalHeld <= Limit[l]

QuiescentReconciliation ==
    \A l \in Levels :
        (TotalHeld = 0 /\ AllIdle /\ TotalShards(l) = 0) =>
            (TotalInFlight(l) = 0 /\ central[l] = BaseOverhead[l])

QuiescentRecoverability == ~falseExhaustion

=============================================================================
