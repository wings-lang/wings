---------------------------- MODULE WakeBitmap -----------------------------
(*
  TLA+ model of the scheduler worker park/unpark and ready-bitmap protocol in
  `crates/wings-runtime/src/scheduler/ready/mod.rs`, `wake.rs`, and `run/mod.rs`.

  Models the Dekker-style pairing between:
  - Worker sleep path:
      1. `mark_parked(w)` (sets bit in `parkedMask`)
      2. Recheck own queue + `readyMask` + stealable sibling queues
      3. If still empty -> `park()` (consumes unpark token if present, else sleeps)
      4. On wake -> `clear_parked(w)`
  - Producer enqueue path:
      1. Push work into target worker's queue
      2. Publish `readyMask` bit (if stealable / urgent)
      3. Read `parkedMask` and unpark target (or a parked peer)
  - Work-stealing path:
      A running worker checks `readyMask` and steals from a non-empty sibling,
      clearing `readyMask[victim]` via `clear_ready_if_empty` (Dekker recheck).

  Safety invariant (`NoLostWakeup`):
  Whenever no producer is mid-enqueue and every worker is parked with no
  pending unpark token, all worker queues must be empty.
*)

EXTENDS Integers, FiniteSets

CONSTANTS
    Workers,        \* Set of workers, e.g. {1, 2, 3}
    Producers,      \* Set of external producers, e.g. {1, 2}
    MaxQueue        \* Per-worker queue bound for finite state space

ASSUME
    /\ MaxQueue \in Nat \ {0}

VARIABLES
    queue,          \* [Workers -> 0..MaxQueue] queued ready mailboxes per worker
    readyMask,      \* [Workers -> BOOLEAN] published stealable/ready bit per worker
    parkedMask,     \* [Workers -> BOOLEAN] WorkerWakeHub::parked_mask
    unparkToken,    \* [Workers -> BOOLEAN] std::thread::Thread unpark permit (0 or 1)
    wpc,            \* [Workers -> WorkerState]
    ppc,            \* [Producers -> ProducerState]
    pTarget,        \* [Producers -> Workers] chosen target worker
    stealVictim     \* [Workers -> Workers] victim being cleared/stolen

vars == <<queue, readyMask, parkedMask, unparkToken, wpc, ppc, pTarget, stealVictim>>

AnyWorker == CHOOSE w \in Workers : TRUE

Init ==
    /\ queue = [w \in Workers |-> 0]
    /\ readyMask = [w \in Workers |-> FALSE]
    /\ parkedMask = [w \in Workers |-> FALSE]
    /\ unparkToken = [w \in Workers |-> FALSE]
    /\ wpc = [w \in Workers |-> "running"]
    /\ ppc = [p \in Producers |-> "idle"]
    /\ pTarget = [p \in Producers |-> AnyWorker]
    /\ stealVictim = [w \in Workers |-> AnyWorker]

\* ---------------------------------------------------------------------------
\* Producer path: push -> publish readyMask -> wake_bits(target)
\* ---------------------------------------------------------------------------

\* Step 1: Producer pushes an item into target worker's queue.
ProducerPush(p, target) ==
    /\ ppc[p] = "idle"
    /\ target \in Workers
    /\ queue[target] < MaxQueue
    /\ queue' = [queue EXCEPT ![target] = @ + 1]
    /\ pTarget' = [pTarget EXCEPT ![p] = target]
    /\ ppc' = [ppc EXCEPT ![p] = "publish"]
    /\ UNCHANGED <<readyMask, parkedMask, unparkToken, wpc, stealVictim>>

\* Step 2: Producer publishes `readyMask[target]` (Dekker paired with clear_ready_if_empty).
ProducerPublishReady(p) ==
    /\ ppc[p] = "publish"
    /\ LET t == pTarget[p]
       IN /\ readyMask' = [readyMask EXCEPT ![t] = TRUE]
          /\ ppc' = [ppc EXCEPT ![p] = "wake"]
          /\ UNCHANGED <<queue, parkedMask, unparkToken, wpc, pTarget, stealVictim>>

\* Step 3: Producer reads `parkedMask` and unparks target if parked (or a parked peer).
ProducerWake(p) ==
    /\ ppc[p] = "wake"
    /\ LET t == pTarget[p]
       IN /\ IF parkedMask[t] THEN
                 unparkToken' = [unparkToken EXCEPT ![t] = TRUE]
             ELSE IF \E u \in Workers : parkedMask[u] THEN
                 \E u \in Workers :
                     /\ parkedMask[u]
                     /\ unparkToken' = [unparkToken EXCEPT ![u] = TRUE]
             ELSE
                 UNCHANGED unparkToken
          /\ ppc' = [ppc EXCEPT ![p] = "idle"]
          /\ UNCHANGED <<queue, readyMask, parkedMask, wpc, pTarget, stealVictim>>

\* ---------------------------------------------------------------------------
\* Worker path: pop local / steal / Dekker mark_parked + recheck + park
\* ---------------------------------------------------------------------------

\* Pop from own queue.
WorkerPopLocal(w) ==
    /\ wpc[w] = "running"
    /\ queue[w] > 0
    /\ queue' = [queue EXCEPT ![w] = @ - 1]
    /\ UNCHANGED <<readyMask, parkedMask, unparkToken, wpc, ppc, pTarget, stealVictim>>

\* Steal one item from a sibling whose `readyMask` is set and queue is non-empty.
WorkerSteal(w, v) ==
    /\ wpc[w] = "running"
    /\ queue[w] = 0
    /\ v \in Workers \ {w}
    /\ readyMask[v]
    /\ queue[v] > 0
    /\ queue' = [queue EXCEPT ![v] = @ - 1]
    /\ UNCHANGED <<readyMask, parkedMask, unparkToken, wpc, ppc, pTarget, stealVictim>>

\* `clear_ready_if_empty` step 1: clear `readyMask[v]` speculatively when `queue[v] = 0`.
WorkerClearReadyStart(w, v) ==
    /\ wpc[w] = "running"
    /\ v \in Workers
    /\ readyMask[v]
    /\ queue[v] = 0
    /\ readyMask' = [readyMask EXCEPT ![v] = FALSE]
    /\ stealVictim' = [stealVictim EXCEPT ![w] = v]
    /\ wpc' = [wpc EXCEPT ![w] = "recheck_clear"]
    /\ UNCHANGED <<queue, parkedMask, unparkToken, ppc, pTarget>>

\* `clear_ready_if_empty` step 2: Dekker recheck `is_empty_seqcst()`; restore bit if non-empty.
WorkerClearReadyFinish(w) ==
    /\ wpc[w] = "recheck_clear"
    /\ LET v == stealVictim[w]
       IN /\ IF queue[v] > 0 THEN
                 readyMask' = [readyMask EXCEPT ![v] = TRUE]
             ELSE
                 UNCHANGED readyMask
          /\ wpc' = [wpc EXCEPT ![w] = "running"]
          /\ UNCHANGED <<queue, parkedMask, unparkToken, ppc, pTarget, stealVictim>>

\* Park step 1: `mark_parked(bit)` when local queue appears empty.
WorkerMarkParked(w) ==
    /\ wpc[w] = "running"
    /\ queue[w] = 0
    /\ parkedMask' = [parkedMask EXCEPT ![w] = TRUE]
    /\ wpc' = [wpc EXCEPT ![w] = "recheck_park"]
    /\ UNCHANGED <<queue, readyMask, unparkToken, ppc, pTarget, stealVictim>>

\* Park step 2: unconditional Dekker recheck of own queue, `readyMask`, and sibling queues.
WorkerRecheckPark(w) ==
    /\ wpc[w] = "recheck_park"
    /\ IF queue[w] > 0 \/ (\E u \in Workers : readyMask[u] \/ queue[u] > 0) THEN
           wpc' = [wpc EXCEPT ![w] = "clear_parked"]
       ELSE
           wpc' = [wpc EXCEPT ![w] = "parked"]
    /\ UNCHANGED <<queue, readyMask, parkedMask, unparkToken, ppc, pTarget, stealVictim>>

\* Park step 3: parked worker wakes up by consuming its `unparkToken`.
WorkerUnpark(w) ==
    /\ wpc[w] = "parked"
    /\ unparkToken[w]
    /\ unparkToken' = [unparkToken EXCEPT ![w] = FALSE]
    /\ wpc' = [wpc EXCEPT ![w] = "clear_parked"]
    /\ UNCHANGED <<queue, readyMask, parkedMask, ppc, pTarget, stealVictim>>

\* Park step 4: `clear_parked(bit)` before resuming normal running loop.
WorkerClearParked(w) ==
    /\ wpc[w] = "clear_parked"
    /\ parkedMask' = [parkedMask EXCEPT ![w] = FALSE]
    /\ wpc' = [wpc EXCEPT ![w] = "running"]
    /\ UNCHANGED <<queue, readyMask, unparkToken, ppc, pTarget, stealVictim>>

Next ==
    \/ \E p \in Producers :
           \/ \E target \in Workers : ProducerPush(p, target)
           \/ ProducerPublishReady(p)
           \/ ProducerWake(p)
    \/ \E w \in Workers :
           \/ WorkerPopLocal(w)
           \/ \E v \in Workers \ {w} : WorkerSteal(w, v)
           \/ \E v \in Workers : WorkerClearReadyStart(w, v)
           \/ WorkerClearReadyFinish(w)
           \/ WorkerMarkParked(w)
           \/ WorkerRecheckPark(w)
           \/ WorkerUnpark(w)
           \/ WorkerClearParked(w)

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* Invariants
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ \A w \in Workers : queue[w] \in 0..MaxQueue
    /\ \A w \in Workers : readyMask[w] \in BOOLEAN
    /\ \A w \in Workers : parkedMask[w] \in BOOLEAN
    /\ \A w \in Workers : unparkToken[w] \in BOOLEAN

\* No lost wakeup: if all producers are idle and every worker is asleep with no
\* pending unpark permit, no worker queue may still hold unconsumed work.
NoLostWakeup ==
    LET allProducersIdle == \A p \in Producers : ppc[p] = "idle"
        allWorkersAsleep == \A w \in Workers : wpc[w] = "parked" /\ ~unparkToken[w]
        anyWorkRemaining == \E w \in Workers : queue[w] > 0
    IN (allProducersIdle /\ allWorkersAsleep) => ~anyWorkRemaining

=============================================================================
