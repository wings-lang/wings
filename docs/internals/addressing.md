---
order: 3
---

# Actor addressing

`wings-runtime` manages native artifact loading, coroutine stack pooling, per-process precise GC, capability addressing, multi-worker M:N scheduling, timers, monitors, three-level resource admission, and network serving.

## Idle actors

An actor borrows a native coroutine stack only while actively executing a handler or suspended across a managed checkpoint; once a handler returns, its stack returns to the worker pool immediately so idle sessions hold zero native stack memory. Actor spawn claims slots through a sharded lock-free `SlotPool` and initializes state directly without temporary `StackPool` `mmap` or coroutine setup. `FastSlot` segment allocation also runs outside the global scheduler lock. The close check, actor installation and generation publication remain under that lock.

Each scheduler table `Slot` occupies at most 24 B. The [mailbox](mailboxes.md) holds the module, account and byte charge and derives the capability from the PID. Only actors with a capability grant or supervision exit publisher need a separate `ActorMeta` entry.

## Slots and generations

Both `WorkerPid` and `SchedulerPid` encode a table slot index plus a monotonically increasing `generation`. Retiring an actor increments its slot generation so stale `pid` sends, requests, or monitors fail immediately in O(1) without ABA misdelivery or linear scans. Actor capabilities carry a 21-bit slot and a 29-bit generation; request capabilities carry a 14-bit slot and a 36-bit generation. A slot whose generation would overflow its field is retired permanently instead of wrapping.

[Segmented table limits](../applications/limits.md)
