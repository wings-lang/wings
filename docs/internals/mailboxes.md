---
order: 5
---

# Mailboxes and messages

The mailbox has no capacity of its own. Every envelope reserves one unit of the owning process's `messages` quota (and bytes) when it is built, so a process at its quota rejects the next message immediately with `resource_exhausted at Process account` (a tenant or VM at its limit reports its own level) rather than silently dropping messages or growing memory without bound. The quota counts messages from enqueue until their handler finishes, so it bounds queued plus executing messages. `ask` completions and monitor notifications reserve their message at creation, so delivering them never waits for space.

## Chunk layout

`SharedMailboxInner` is 64 B aligned and at most 384 B. The MPSC queue uses chunks of eight 64 B envelopes, each with an 8 B `Reply` and Arc-free charges. Spawn prepays the first chunk. Burst chunks are charged on demand. One `spare_chunk` caches consumed storage; excess chunks are freed and refunded immediately. Producers back off on tail contention and can yield while another producer installs a chunk. The head and prefetch stash are consumer-private. Queue depth is `tail - popped`.

## Idle memory release

An idle mailbox releases its execution snapshot, prefetch storage and excess chunks. It releases the tail if it goes idle after the first message. A warm mailbox normally keeps one chunk, recycling it as the next spare at an exact chunk boundary. Hosts may call `SchedulerHandle::trim_idle(pid)` to try to release the retained chunk. The first chunk stays prepaid even when its storage is released. The next send reinstalls storage on demand.
