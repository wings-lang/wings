-------------------------- MODULE MonitorLifecycle --------------------------
(*
 * TLA+ specification of the Wings Runtime monitor / on-down lifecycle in
 * `crates/wings-runtime/src/scheduler/monitors.rs`.
 *
 * Models:
 *   - Actor lifecycle (`live` -> `retired`).
 *   - Monitor registration against a live target (`InsertLive`) or an
 *     already-retired target (`InsertRetiredTarget`), including self-monitors.
 *   - Target/owner retirement (`ActorRetire`): detaches active monitors
 *     watching the retiring actor into the pending delivery queue (unless
 *     owned by the retiring actor itself) and cancels active monitors owned
 *     by the retiring actor.
 *   - Pending monitor delivery (`DeliverPending`) with mailbox backpressure
 *     (re-enqueue when the owner mailbox is full) and drop-on-retired-owner.
 *
 * Safety invariants verified by TLC:
 *   1. `AtMostOnceDelivery`: every monitor produces at most one down event.
 *   2. `NoSelfNotification`: a self-monitor never delivers a down event.
 *   3. `NoDeliveryToRetiredOwner`: a retired owner never receives a delivery.
 *   4. `NoActiveMonitorForRetiredActor`: no `active` monitor references a
 *      retired owner or retired target.
 *   5. `QuiescentExactlyOnceAndNoLeaks`: once pending deliveries drain, every
 *      monitor with a retired target and live distinct owner has delivered
 *      exactly once, and once all actors retire no active/pending monitors
 *      remain.
 *)
EXTENDS Integers, FiniteSets

CONSTANTS
    Actors,
    Monitors,
    MaxMailbox

ASSUME
    /\ IsFiniteSet(Actors)
    /\ Actors # {}
    /\ IsFiniteSet(Monitors)
    /\ Monitors # {}
    /\ MaxMailbox \in Nat
    /\ MaxMailbox >= 1

None == 0

VARIABLES
    actorState,            \* [Actors -> {"live", "retired"}]
    mailboxLen,            \* [Actors -> 0..MaxMailbox]
    monState,              \* [Monitors -> {"free", "active", "pending", "delivered", "cancelled"}]
    monOwner,              \* [Monitors -> Actors \cup {None}]
    monTarget,             \* [Monitors -> Actors \cup {None}]
    deliveredCount,        \* [Monitors -> 0..2]
    deliveredToRetired     \* BOOLEAN: violation latch if a retired owner ever receives delivery

vars == <<actorState, mailboxLen, monState, monOwner, monTarget,
          deliveredCount, deliveredToRetired>>

Init ==
    /\ actorState = [a \in Actors |-> "live"]
    /\ mailboxLen = [a \in Actors |-> 0]
    /\ monState = [m \in Monitors |-> "free"]
    /\ monOwner = [m \in Monitors |-> None]
    /\ monTarget = [m \in Monitors |-> None]
    /\ deliveredCount = [m \in Monitors |-> 0]
    /\ deliveredToRetired = FALSE

(*
 * Register a monitor `m` from a live `owner` onto a live `target`.
 * Covers both distinct actors and self-monitors (`owner = target`).
 *)
InsertLive(m, owner, target) ==
    /\ monState[m] = "free"
    /\ actorState[owner] = "live"
    /\ actorState[target] = "live"
    /\ monState' = [monState EXCEPT ![m] = "active"]
    /\ monOwner' = [monOwner EXCEPT ![m] = owner]
    /\ monTarget' = [monTarget EXCEPT ![m] = target]
    /\ UNCHANGED <<actorState, mailboxLen, deliveredCount, deliveredToRetired>>

(*
 * Register a monitor `m` from a live `owner` onto an already-retired `target`.
 * The runtime does not retain an active arena link; it enqueues a pending
 * down notification immediately.
 *)
InsertRetiredTarget(m, owner, target) ==
    /\ monState[m] = "free"
    /\ actorState[owner] = "live"
    /\ actorState[target] = "retired"
    /\ monState' = [monState EXCEPT ![m] = "pending"]
    /\ monOwner' = [monOwner EXCEPT ![m] = owner]
    /\ monTarget' = [monTarget EXCEPT ![m] = target]
    /\ UNCHANGED <<actorState, mailboxLen, deliveredCount, deliveredToRetired>>

(*
 * Retire actor `a` (`MonitorArena::on_actor_retire`).
 * - Active monitors owned by `a` (including self-monitors) are cancelled.
 * - Active monitors watching `a` with a live owner move to `pending`.
 * - Pending monitors owned by `a` remain in `pending` until drained by
 *   `DeliverPending`, matching `MonitorArena::deliver_pending_monitors`.
 *)
ActorRetire(a) ==
    /\ actorState[a] = "live"
    /\ actorState' = [actorState EXCEPT ![a] = "retired"]
    /\ mailboxLen' = [mailboxLen EXCEPT ![a] = 0]
    /\ monState' = [m \in Monitors |->
           IF monState[m] = "active" THEN
               IF monOwner[m] = a THEN "cancelled"
               ELSE IF monTarget[m] = a THEN
                   IF actorState[monOwner[m]] = "live" THEN "pending" ELSE "cancelled"
               ELSE "active"
           ELSE monState[m]
       ]
    /\ UNCHANGED <<monOwner, monTarget, deliveredCount, deliveredToRetired>>

(*
 * Drain one pending monitor notification (`deliver_pending_monitors`).
 * - If the owner has retired, drop it (`cancelled`).
 * - If the owner's mailbox has capacity, deliver the down event (`delivered`).
 * - If the owner's mailbox is full, re-enqueue under backpressure (`pending`).
 *)
DeliverPending(m) ==
    /\ monState[m] = "pending"
    /\ LET owner == monOwner[m] IN
       IF actorState[owner] = "retired" THEN
           /\ monState' = [monState EXCEPT ![m] = "cancelled"]
           /\ UNCHANGED <<actorState, mailboxLen, monOwner, monTarget,
                          deliveredCount, deliveredToRetired>>
       ELSE IF mailboxLen[owner] < MaxMailbox THEN
           /\ monState' = [monState EXCEPT ![m] = "delivered"]
           /\ mailboxLen' = [mailboxLen EXCEPT ![owner] = @ + 1]
           /\ deliveredCount' = [deliveredCount EXCEPT ![m] = @ + 1]
           /\ deliveredToRetired' =
                  (deliveredToRetired \/ (actorState[owner] = "retired"))
           /\ UNCHANGED <<actorState, monOwner, monTarget>>
       ELSE
           \* Backpressure: re-insert into pending queue.
           UNCHANGED vars

(*
 * A live actor consumes one message from its mailbox, freeing space for
 * backpressured pending down notifications.
 *)
ConsumeMailbox(a) ==
    /\ actorState[a] = "live"
    /\ mailboxLen[a] > 0
    /\ mailboxLen' = [mailboxLen EXCEPT ![a] = @ - 1]
    /\ UNCHANGED <<actorState, monState, monOwner, monTarget,
                   deliveredCount, deliveredToRetired>>

(*
 * External traffic may fill a live actor's mailbox, exercising backpressure.
 *)
FillMailbox(a) ==
    /\ actorState[a] = "live"
    /\ mailboxLen[a] < MaxMailbox
    /\ mailboxLen' = [mailboxLen EXCEPT ![a] = @ + 1]
    /\ UNCHANGED <<actorState, monState, monOwner, monTarget,
                   deliveredCount, deliveredToRetired>>

Next ==
    \/ \E m \in Monitors, o \in Actors, t \in Actors : InsertLive(m, o, t)
    \/ \E m \in Monitors, o \in Actors, t \in Actors : InsertRetiredTarget(m, o, t)
    \/ \E a \in Actors : ActorRetire(a)
    \/ \E m \in Monitors : DeliverPending(m)
    \/ \E a \in Actors : ConsumeMailbox(a)
    \/ \E a \in Actors : FillMailbox(a)

Spec == Init /\ [][Next]_vars

(* ----------------------------- Invariants ----------------------------- *)

TypeOK ==
    /\ actorState \in [Actors -> {"live", "retired"}]
    /\ mailboxLen \in [Actors -> 0..MaxMailbox]
    /\ monState \in [Monitors -> {"free", "active", "pending", "delivered", "cancelled"}]
    /\ monOwner \in [Monitors -> Actors \cup {None}]
    /\ monTarget \in [Monitors -> Actors \cup {None}]
    /\ deliveredCount \in [Monitors -> 0..2]
    /\ deliveredToRetired \in BOOLEAN

AtMostOnceDelivery ==
    \A m \in Monitors : deliveredCount[m] <= 1

NoSelfNotification ==
    \A m \in Monitors :
        (monOwner[m] # None /\ monOwner[m] = monTarget[m]) => deliveredCount[m] = 0

NoDeliveryToRetiredOwner ==
    ~deliveredToRetired

NoActiveMonitorForRetiredActor ==
    \A m \in Monitors :
        (monState[m] = "active") =>
            (actorState[monOwner[m]] = "live" /\ actorState[monTarget[m]] = "live")

QuiescentExactlyOnceAndNoLeaks ==
    (\A m \in Monitors : monState[m] # "pending") =>
        /\ \A m \in Monitors :
               (monState[m] # "free"
                /\ monOwner[m] # monTarget[m]
                /\ actorState[monTarget[m]] = "retired"
                /\ actorState[monOwner[m]] = "live")
               => deliveredCount[m] = 1
        /\ (\A a \in Actors : actorState[a] = "retired") =>
               \A m \in Monitors : monState[m] \notin {"active", "pending"}

=============================================================================
