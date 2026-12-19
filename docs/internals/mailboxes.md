---
order: 5
---

# Mailboxes and messages

The mailbox has no capacity of its own. Every envelope reserves one unit of the owning process's `messages` quota (and bytes) when it is built, so a process at its quota rejects the next message immediately with `resource_exhausted at Process account` (a tenant or VM at its limit reports its own level) rather than silently dropping messages or growing memory without bound. The quota counts messages from enqueue until their handler finishes, so it bounds queued plus executing messages. `ask` completions and monitor notifications reserve their message at creation, so delivering them never waits for space.

## Chunk layout

`SharedMailboxInner` occupies 176 B with 8 B alignment, including the 24 B `ActorExecState`. The producer tail, scheduling flag and consumer head start at offsets 0, 64 and 128 B. The mailbox holds one reference to scheduler-wide `MailboxShared` data. This layout size excludes the `Arc` header, queue chunks and other allocations; see [measured heap per actor](../benchmarks/memory.md).

Each 536 B MPSC chunk holds eight 64 B envelopes, eight adjacent publication flags and a 16 B header. Each envelope includes an 8 B `Reply` and Arc-free charges. Spawn prepays the first chunk. Burst chunks are charged on demand. One `spare_chunk` caches consumed storage; excess chunks are freed and refunded immediately. The head and prefetch stash are consumer-private. Queue depth is `tail - popped`.

Producers track tail retries separately from waits for chunk installation. Only the latter can yield the thread. On Apple Silicon, the spin count varies with the tail position and is capped at 2,048 hints. The producer reloads the tail after spinning before retrying.

## Idle memory release

When a successful handler leaves its actor idle, the scheduler skips storing an execution snapshot. The mailbox frees prefetch storage and excess chunks. After just one message it also releases the tail. Later it can keep one chunk for reuse.

Each worker remembers up to 128 recently idle mailbox IDs. Replacing an entry triggers a nonblocking attempt to release the previous mailbox's retained chunk. A stale generation, lock contention or new work skips reclamation, so 128 bounds the tracking table, not the number of retained chunks. Hosts may also call `SchedulerHandle::trim_idle(pid)`. The first chunk stays prepaid even when its storage is released. The next send reinstalls storage on demand.
