---
order: 5
---

# Mailboxes and messages

The mailbox has no capacity of its own. Every envelope reserves one unit of the owning process's `messages` quota (and bytes) when it is built, so a process at its quota rejects the next message immediately with `resource_exhausted at Process account` (a tenant or VM at its limit reports its own level) rather than silently dropping messages or growing memory without bound. The quota counts messages from enqueue until their handler finishes, so it bounds queued plus executing messages. `ask` completions and monitor notifications reserve their message at creation, so delivering them never waits for space.

## Chunk layout

`SharedMailboxInner` occupies 304 B with 8 B alignment. The producer tail, scheduling flag and consumer head start at offsets 32, 96 and 160 B, keeping the two cursors 128 B apart without over-aligning the allocation. The MPSC queue uses chunks of eight 64 B envelopes, each with an 8 B `Reply` and Arc-free charges. Spawn prepays the first chunk. Burst chunks are charged on demand. One `spare_chunk` caches consumed storage; excess chunks are freed and refunded immediately. Producers back off on tail contention and can yield while another producer installs a chunk. The head and prefetch stash are consumer-private. Queue depth is `tail - popped`.

## Idle memory release

When a successful handler leaves its actor idle, the scheduler skips storing an execution snapshot. The mailbox frees prefetch storage and excess chunks. After just one message it also releases the tail. Later it can keep one chunk for reuse.

Each worker remembers up to 128 recently idle mailbox IDs. Replacing an entry triggers a nonblocking attempt to release the previous mailbox's retained chunk. A stale generation, lock contention or new work skips reclamation, so 128 bounds the tracking table, not the number of retained chunks. Hosts may also call `SchedulerHandle::trim_idle(pid)`. The first chunk stays prepaid even when its storage is released. The next send reinstalls storage on demand.
