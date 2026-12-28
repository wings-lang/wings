---
order: 4
---

# Scheduling and preemption

`WorkerRunQueue` uses intrusive ready lists, a single-word `parked | summoned` wake state machine (avoiding redundant unparks), platform-native blocking short locks (`__ulock_wait(UL_UNFAIR_LOCK)` on macOS, `futex` on Linux), sticky affinity and batch stealing (up to half a congested queue, capped at 16). Same-worker wakeups use a LIFO slot. Requests waking an idle actor use a separate slot and fall back to FIFO if it is occupied. When FIFO work is waiting, a worker takes at most three consecutive priority items across both slots. Messages within a mailbox stay in order. External replies are published before cleanup; waiters recheck readiness on registration and wakeup.

## Worker selection

Ordinary sends prefer the previous worker, including after a steal. If it is backlogged or this is the first placement, the scheduler tries a slot-based home among the first four workers (or all workers if fewer) before looking for spare capacity elsewhere. The threshold for spill and ordinary stealing is 2 ready actors per queue with up to two workers, 20 with three or four, and 64 with more. It counts runnable actors, not messages in one mailbox. A fast batch with more work stays on the executing worker until stolen.

External requests without an origin worker prefer an awake idle worker. A busy peer can check a request hint between batches and take just the waiting actor, even below the ordinary stealing threshold. The hint does not transfer ownership: only one worker can take the slot. Compare [throughput and heartbeat latency](../benchmarks/profiling.md) when choosing a worker count.

With more than four workers, two consecutive execution samples of at least 4 µs on one worker allow it to transfer a batch to an idle parked peer if 4–63 ordinary actors are waiting. The scheduler reuses the one-in-64 slice sample. A single slow sample or a deep mailbox alone cannot trigger it.

## Batch size

With no sibling ready, a batch handles up to 64 messages. With siblings, ordinary fast batches normally handle up to five. After a one-way message, the batch can extend to eight if at least 64 messages remain, at least eight actors are ready locally and the local request slot is empty. Short claims still alternate 1-for-1 with suspended tasks. The scheduler reserves storage for 32 queue gauge shards, aligned to 128 B on Apple Silicon and 64 B elsewhere.

## Safepoints and timers

- Request maintenance appends expired requests after ready replies in one buffer. Under the shard lock only requests without an outcome can expire, so the two groups are disjoint. On the `ask` fast path, a zero timeout drains due requests immediately. A positive timeout below 50 ms wakes one parked worker only when it advances the global deadline.
- Compiled code tracks effective step budgets in registers and polls a single 32-bit atomic `ScalarContext::control` word (`CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`) at branches, loop backedges, and calls while a single shared scheduler timer thread (`SharedDeadlineTimer` with cache-line-isolated per-worker slots) atomically mirrors quantum-expiry yield requests into the active control word; `send_after` timers run through a sharded 64-slot Hashed Timing Wheel (`TimerHub`) with entries stored inline in a free-list arena that shrinks excess capacity when empty (avoiding per-timer heap boxing) and O(1) per-actor exit cancellation, monitors use an indexed `MonitorArena` for O(k) exit notification, and internal `ask` requests, cancellations, replies, and timeouts run through a sharded `RequestHub` + `FastSlot` fast path off the global scheduler lock — maintenance and expiry visit only the ready bitmap and a deadline-ordered per-shard index instead of scanning every active slot, so their cost tracks the work due rather than the number of in-flight requests.
- Compute-heavy or infinite-loop handlers suspend their live stack at the next safepoint and re-queue at the tail of the ready list so sibling actors on the same worker continue making progress.

Idle workers park on platform event primitives (`kqueue` on macOS, `epoll` + `eventfd` on Linux) until woken by new work or the earliest timer deadline (`.ask` timeouts and `send_after` timers), avoiding busy-spin CPU burn.

## Coroutine stack pool

- Each fiber slot provides a fixed usable native stack (256 KiB) guarded by hardware `PROT_NONE` guard pages, reserved under tenant quotas and net-transferred to the target process account while borrowed.
- Normal returns, managed faults, and cancellations recycle coroutine frames cleanly on the worker thread without per-message `mmap`/`mprotect` syscalls; excess idle stacks remap to `PROT_NONE`, and idle worker sleeps advise cached stack pages back to the OS (`MADV_FREE_REUSABLE` on macOS, `MADV_DONTNEED` on Linux).

Managed handler entries pass up to 3 leading arguments directly in CPU registers, inline small-frame leaf handlers without outer wrapper calls, and compile managed procedures with `CallConv::Tail` true tail-call optimization. Pure scalar DAG handlers export a zero-context `DirectScalarEntry` (single cancellation load and upfront worst-case step deduction), while short heap/effect handlers (`self_pid` and scalar `send`) run directly on the worker thread via a batch-reused `DirectBatchContext`; preemptible or effect-yielding handlers run on pooled fibers—sharing identical step budgets, stack-limit checks, and atomic state commit rules.
