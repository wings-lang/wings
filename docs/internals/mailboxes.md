---
order: 5
---

# Mailboxes and messages

The mailbox has no capacity of its own. Every envelope reserves one unit of the owning process's `messages` quota (and bytes) when it is built, so a process at its quota rejects the next message immediately with `resource_exhausted at Process account` (a tenant or runtime at its limit reports its own level) rather than silently dropping messages or growing memory without bound. The quota counts messages from enqueue until their handler finishes, so it bounds queued plus executing messages. `ask` completions and monitor notifications reserve their message at creation, so delivering them never waits for space.

## Chunk layout

`SharedMailboxInner` fits in 96 B including the 24 B `ActorExecState`. Spawn reserves quota for the queue controls and first chunk, but only the first producer initializes `ActiveMailbox`. Concurrent producers use the same queue. Its head and tail are at least 64 B apart. The controls stay allocated after the first delivery. See [heap use before and after activation](../benchmarks/memory.md).

Each 536 B MPSC chunk holds eight 64 B envelopes, eight adjacent publication flags and a 16 B header. Each envelope includes an 8 B `Reply` and Arc-free charges. Spawn prepays the first chunk. Burst chunks are charged on demand. One `spare_chunk` caches consumed storage; excess chunks are freed and refunded immediately. The head and prefetch stash are consumer-private. Queue depth is `tail - popped`.

Prefetch reserves storage only when there is a backlog. If any account rejects the reservation, the owner consumes one envelope at a time. Restoring a claim preserves FIFO order in both paths. Returning to idle releases the buffer and its charge.

Producers track tail retries separately from waits for chunk installation. Only the latter can yield the thread. On Apple Silicon, the spin count varies with the tail position and is capped at 2,048 hints. The producer reloads the tail after spinning before retrying.

For one-way `send` with up to four scalars, the fast path validates the arguments and reserves quota before claiming a slot. It writes the envelope inline. Larger argument lists allocate their storage before claiming a slot so allocation failure cannot leave a gap in the FIFO. A failed slot reservation refunds the charge at every level.

`send_batch` reserves a contiguous prefix in one chunk, refunds unused quota and publishes from last to first. The consumer cannot pass the first entry until the whole prefix is ready. One wake decision covers the prefix. See [Rust delivery semantics](../applications/rust.md).

## Payload recycling

Boxed envelope payloads (single-shared bytes, byte payloads, list payloads, combined payloads and shared int lists) allocate from bounded per-type recycling pools. Each thread keeps a 64-entry cache that overflows into a capped global pool: 1,024 entries for single-shared bytes and shared int lists, 512 for byte and list payloads, and 256 for combined payloads. Dropping a payload runs its destructor in place before caching, releasing `Arc` handles and quota reservations immediately; only the raw block is retained. When both caches are full the block returns to the allocator. Retained pool memory is process-global, not charged to actor quotas, and bounded by these capacities.

## Idle memory release

Eligible heaps with at most eight slots store one 64-bit header per slot and only the nonzero inline fields of occupied slots. Failure to reserve temporary storage leaves the active heap intact. Compression reduces allocated memory, not reserved quota.

Small managed heaps with no live shadow roots, nonempty buffers or populated maps can keep their slot table, generations and committed state in a compact representation. On wakeup, the runtime rebuilds metadata using prepaid quota without rerunning the initializer. On the hot path, small expanded heaps (`<= 16` slots with dense old-gen occupancy) defer shrinking while keeping hibernation armed; explicit `trim_idle` runs full `hibernate()` (GC, compaction, shrinking, and storage demotion) before parking immediately, background eviction runs full hibernation after 50 ms of inactivity while already-clean small heaps can park directly without GC, and idle worker sleeps drain the worker's warm set to finish reclamation.

Zero-argument reference-state actors share an initial heap template per module. The first spawn caches the compact dormant form and keeps its prepaid charge; later spawns reserve the same prepaid bytes without allocating heap storage until first activation, when the template materializes an independent heap with a fresh identity. If the initial heap cannot be parked, the module falls back to per-actor heaps.

When a successful handler leaves its actor idle, the scheduler skips storing an execution snapshot. The mailbox frees prefetch storage and excess chunks. After just one message a scalar actor also releases the tail, while later messages can keep one chunk for reuse; heap-bearing actors enter the warm tracking set starting from their first message.

Each worker remembers up to 1,024 recently idle mailbox IDs. Replacing an entry triggers a nonblocking attempt to release the previous mailbox's retained chunk. A stale generation, lock contention or new work skips reclamation, so 1,024 bounds the tracking table, not the number of retained chunks. Hosts may also call `SchedulerHandle::trim_idle(pid)`. The first chunk stays prepaid even when its storage is released. The next send reinstalls storage on demand.
