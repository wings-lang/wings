---------------------------- MODULE AskLifecycle ----------------------------
(*
 * TLA+ specification of the Wings Runtime `ask` ingress request lifecycle in
 * `crates/wings-runtime/src/ingress_requests/mod.rs` and `handle.rs`.
 *
 * Models:
 *   - Reusable `ReplySlot` with packed `(generation, phase)` state:
 *     `FREE`, `PENDING`, `SCALAR_WRITING`, `SCALAR_READY`, `SLOW_PENDING`,
 *     `SLOW_READY`.
 *   - Lock-free scalar fast path (`PENDING -> SCALAR_WRITING -> SCALAR_READY`)
 *     racing against caller wait/cancel/timeout (`PENDING -> SLOW_PENDING`)
 *     and slow-path mutex transitions (`SLOW_PENDING -> SLOW_READY` or retire).
 *   - Slot reuse across generations (`1..MaxGen`) with generation-bump on
 *     retire, plus stale-generation publisher attempts.
 *
 * Safety invariants verified by TLC:
 *   1. `NoStaleOverwrite`: no publisher ever writes into a slot whose
 *      generation does not match its token.
 *   2. `AtMostOnceCommit`: each request generation commits at most one
 *      outcome (`reply` or `cancelled`).
 *   3. `FreeSlotClean`: a `FREE` slot holds no caller, publisher, charge, or
 *      residual outcome.
 *   4. `ActiveSlotHasCharge`: every non-`FREE` slot accounts for its charge.
 *   5. `CompletedGenFullyRetired`: once both caller and publisher finish a
 *      generation, that generation has committed exactly once and `gen` has
 *      advanced past it.
 *   6. `QuiescentNoLeaks`: when no request is in flight, the slot is `FREE`
 *      and `chargeHeld` is `FALSE`.
 *)
EXTENDS Integers

CONSTANTS
    MaxGen

ASSUME
    /\ MaxGen \in Nat
    /\ MaxGen >= 2

Gens == 1..MaxGen
Phases == {"FREE", "PENDING", "SCALAR_WRITING", "SCALAR_READY",
           "SLOW_PENDING", "SLOW_READY"}

VARIABLES
    gen,               \* 1..(MaxGen + 1): current slot generation
    phase,             \* Phases
    callerOpen,        \* BOOLEAN: current generation caller still open
    pubOpen,           \* BOOLEAN: current generation publisher still open
    slotOutcome,       \* {"none", "reply", "cancelled"}
    chargeHeld,        \* BOOLEAN: admission charge held for active request
    callerState,       \* [Gens -> {"unused", "waiting", "slow_waiting", "done"}]
    pubState,          \* [Gens -> {"unused", "active", "writing_scalar", "done"}]
    committedCount,    \* [Gens -> 0..2]
    staleOverwrite     \* BOOLEAN: violation latch for stale-generation writes

vars == <<gen, phase, callerOpen, pubOpen, slotOutcome, chargeHeld,
          callerState, pubState, committedCount, staleOverwrite>>

Init ==
    /\ gen = 1
    /\ phase = "FREE"
    /\ callerOpen = FALSE
    /\ pubOpen = FALSE
    /\ slotOutcome = "none"
    /\ chargeHeld = FALSE
    /\ callerState = [g \in Gens |-> "unused"]
    /\ pubState = [g \in Gens |-> "unused"]
    /\ committedCount = [g \in Gens |-> 0]
    /\ staleOverwrite = FALSE

(*
 * Allocate the free slot for generation `g`.
 *)
Allocate(g) ==
    /\ phase = "FREE"
    /\ gen = g
    /\ callerState[g] = "unused"
    /\ pubState[g] = "unused"
    /\ phase' = "PENDING"
    /\ callerOpen' = TRUE
    /\ pubOpen' = TRUE
    /\ slotOutcome' = "none"
    /\ chargeHeld' = TRUE
    /\ callerState' = [callerState EXCEPT ![g] = "waiting"]
    /\ pubState' = [pubState EXCEPT ![g] = "active"]
    /\ UNCHANGED <<gen, committedCount, staleOverwrite>>

(*
 * Publisher fast path step 1 (`finish_scalar` CAS `PENDING -> SCALAR_WRITING`).
 *)
PubFinishScalarStart(g) ==
    /\ pubState[g] = "active"
    /\ gen = g
    /\ phase = "PENDING"
    /\ phase' = "SCALAR_WRITING"
    /\ pubState' = [pubState EXCEPT ![g] = "writing_scalar"]
    /\ UNCHANGED <<gen, callerOpen, pubOpen, slotOutcome, chargeHeld,
                   callerState, committedCount, staleOverwrite>>

(*
 * Publisher fast path step 2 (write scalar value, store `SCALAR_READY`).
 *)
PubFinishScalarComplete(g) ==
    /\ pubState[g] = "writing_scalar"
    /\ staleOverwrite' = (staleOverwrite \/ (gen # g))
    /\ phase' = "SCALAR_READY"
    /\ slotOutcome' = "reply"
    /\ pubOpen' = FALSE
    /\ pubState' = [pubState EXCEPT ![g] = "done"]
    /\ committedCount' = [committedCount EXCEPT ![g] = @ + 1]
    /\ UNCHANGED <<gen, callerOpen, chargeHeld, callerState>>

(*
 * Publisher slow path (`finish` under slot mutex).
 * - If generation does not match, reject without touching slot.
 * - If caller is still open, commit reply (if not already committed) and
 *   publish `SLOW_READY`.
 * - If caller already closed (`~callerOpen`), retire the slot and refund charge.
 *)
PubFinishSlow(g) ==
    /\ pubState[g] = "active"
    /\ IF gen # g THEN
           /\ pubState' = [pubState EXCEPT ![g] = "done"]
           /\ UNCHANGED <<gen, phase, callerOpen, pubOpen, slotOutcome,
                          chargeHeld, callerState, committedCount, staleOverwrite>>
       ELSE
           /\ phase \in {"PENDING", "SLOW_PENDING"}
           /\ IF callerOpen THEN
                  /\ phase' = "SLOW_READY"
                  /\ pubOpen' = FALSE
                  /\ pubState' = [pubState EXCEPT ![g] = "done"]
                  /\ slotOutcome' = IF slotOutcome = "none" THEN "reply" ELSE slotOutcome
                  /\ committedCount' =
                         IF slotOutcome = "none"
                         THEN [committedCount EXCEPT ![g] = @ + 1]
                         ELSE committedCount
                  /\ UNCHANGED <<gen, callerOpen, chargeHeld, callerState, staleOverwrite>>
              ELSE
                  /\ gen' = gen + 1
                  /\ phase' = "FREE"
                  /\ pubOpen' = FALSE
                  /\ slotOutcome' = "none"
                  /\ chargeHeld' = FALSE
                  /\ pubState' = [pubState EXCEPT ![g] = "done"]
                  /\ UNCHANGED <<callerOpen, callerState, committedCount, staleOverwrite>>

(*
 * Caller observes `SCALAR_READY` and takes or drops the scalar reply,
 * retiring the slot immediately (`retire_scalar_ready`).
 *)
CallerRetireScalarReady(g) ==
    /\ callerState[g] = "waiting"
    /\ gen = g
    /\ phase = "SCALAR_READY"
    /\ gen' = gen + 1
    /\ phase' = "FREE"
    /\ callerOpen' = FALSE
    /\ slotOutcome' = "none"
    /\ chargeHeld' = FALSE
    /\ callerState' = [callerState EXCEPT ![g] = "done"]
    /\ UNCHANGED <<pubOpen, pubState, committedCount, staleOverwrite>>

(*
 * Caller enters slow path (CAS `PENDING -> SLOW_PENDING`) to wait, time out,
 * or cancel. Blocked while `phase = "SCALAR_WRITING"`.
 *)
CallerEnterSlow(g) ==
    /\ callerState[g] = "waiting"
    /\ gen = g
    /\ phase = "PENDING"
    /\ phase' = "SLOW_PENDING"
    /\ callerState' = [callerState EXCEPT ![g] = "slow_waiting"]
    /\ UNCHANGED <<gen, callerOpen, pubOpen, slotOutcome, chargeHeld,
                   pubState, committedCount, staleOverwrite>>

(*
 * Caller takes a slow-path reply (`SLOW_READY`) and retires the slot.
 *)
CallerTakeSlowReady(g) ==
    /\ callerState[g] \in {"waiting", "slow_waiting"}
    /\ gen = g
    /\ phase = "SLOW_READY"
    /\ gen' = gen + 1
    /\ phase' = "FREE"
    /\ callerOpen' = FALSE
    /\ slotOutcome' = "none"
    /\ chargeHeld' = FALSE
    /\ callerState' = [callerState EXCEPT ![g] = "done"]
    /\ UNCHANGED <<pubOpen, pubState, committedCount, staleOverwrite>>

(*
 * Caller cancels, times out, or drops in `SLOW_PENDING` under slot mutex.
 * - Commits `cancelled` if no outcome exists yet.
 * - Retires immediately if publisher is already done; otherwise leaves the
 *   slot in `SLOW_PENDING` for the publisher to retire on completion.
 *)
CallerCancelOrTimeout(g) ==
    /\ callerState[g] = "slow_waiting"
    /\ gen = g
    /\ phase = "SLOW_PENDING"
    /\ callerOpen' = FALSE
    /\ callerState' = [callerState EXCEPT ![g] = "done"]
    /\ committedCount' =
           IF slotOutcome = "none"
           THEN [committedCount EXCEPT ![g] = @ + 1]
           ELSE committedCount
    /\ IF ~pubOpen THEN
           /\ gen' = gen + 1
           /\ phase' = "FREE"
           /\ slotOutcome' = "none"
           /\ chargeHeld' = FALSE
       ELSE
           /\ slotOutcome' = IF slotOutcome = "none" THEN "cancelled" ELSE slotOutcome
           /\ UNCHANGED <<gen, phase, chargeHeld>>
    /\ UNCHANGED <<pubOpen, pubState, staleOverwrite>>

(*
 * Stale publisher token from an older generation `g < gen` attempts to finish;
 * generation comparison rejects it cleanly.
 *)
StalePubRejected(g) ==
    /\ g < gen
    /\ UNCHANGED vars

Next ==
    \/ \E g \in Gens : Allocate(g)
    \/ \E g \in Gens : PubFinishScalarStart(g)
    \/ \E g \in Gens : PubFinishScalarComplete(g)
    \/ \E g \in Gens : PubFinishSlow(g)
    \/ \E g \in Gens : CallerRetireScalarReady(g)
    \/ \E g \in Gens : CallerEnterSlow(g)
    \/ \E g \in Gens : CallerTakeSlowReady(g)
    \/ \E g \in Gens : CallerCancelOrTimeout(g)
    \/ \E g \in Gens : StalePubRejected(g)

Spec == Init /\ [][Next]_vars

(* ----------------------------- Invariants ----------------------------- *)

TypeOK ==
    /\ gen \in 1..(MaxGen + 1)
    /\ phase \in Phases
    /\ callerOpen \in BOOLEAN
    /\ pubOpen \in BOOLEAN
    /\ slotOutcome \in {"none", "reply", "cancelled"}
    /\ chargeHeld \in BOOLEAN
    /\ callerState \in [Gens -> {"unused", "waiting", "slow_waiting", "done"}]
    /\ pubState \in [Gens -> {"unused", "active", "writing_scalar", "done"}]
    /\ committedCount \in [Gens -> 0..2]
    /\ staleOverwrite \in BOOLEAN

NoStaleOverwrite ==
    ~staleOverwrite

AtMostOnceCommit ==
    \A g \in Gens : committedCount[g] <= 1

FreeSlotClean ==
    (phase = "FREE") =>
        (~callerOpen /\ ~pubOpen /\ ~chargeHeld /\ slotOutcome = "none")

ActiveSlotHasCharge ==
    (phase # "FREE") => chargeHeld

CompletedGenFullyRetired ==
    \A g \in Gens :
        (callerState[g] = "done" /\ pubState[g] = "done") =>
            (gen > g /\ committedCount[g] = 1)

QuiescentNoLeaks ==
    (\A g \in Gens :
        callerState[g] \in {"unused", "done"} /\ pubState[g] \in {"unused", "done"})
    => (phase = "FREE" /\ ~chargeHeld)

=============================================================================
