---
order: 7
---

# Resource quotas

- **3-Level, 4-Dimension Ledger (`Resources`) & Zero-RMW Global Allocator (`WingsAllocator`)**: Tracks `bytes`, `processes`, `messages`, and `requests` across a `VM -> Tenant -> Process` hierarchy backed by compact 128-byte `AccountNode`s. Reservations charge atomically prior to allocation, roll back immediately if any ancestor exceeds quota, update only non-shared ancestors on transfer, and release automatically on `Drop`. `WingsAllocator` avoids hot-path global atomic RMWs while tracking global Rust heap requested/usable bytes, size-class fragmentation, peak usable bytes, optional hard global heap limits, and kernel process footprint (`ri_phys_footprint` on macOS, `/proc/self/smaps_rollup` `Pss` on Linux) via `native_memory_ledger`.

## Spawn policy

Language-level `spawn` derives the child's resources from an explicit `ActorSpawnPolicy` registered via `SchedulerHandle::set_actor_policy` when present, or otherwise from bounded child defaults instead of inheriting wide parent ceilings: actors whose module never touches the heap start without an `AotHeap` (the compiler emits a static `uses_heap` bit into the manifest), heap-using children default to a bounded record capacity, and process byte/message/request quotas are clamped to bounded defaults with `processes: 1` (the message quota is the child's mailbox bound and defaults to the parent's clamped to `16`, so a wide entry gateway does not replicate its fan-in sizing into every leaf actor). Spawn and teardown admit `{processes, bytes}` as two independent single-dimension atomic reservations, never touching the VM-wide admission mutex. The `uses_heap` bit is an invariant everywhere, not just in `spawn`: a heap-using module never executes without an admitted heap. Library instantiation (`instantiate_in_pool` / `instantiate_detached`) auto-provisions the bounded default `DEFAULT_HEAP_RECORDS` capacity (64 records) when the caller supplies none, and rejects heap-using modules on unaccounted pools instead of crashing mid-execution with a null heap callback. The CLI follows the same rule: `wings-vm run` and `wings-vm serve` entries start heapless for pure-scalar modules and receive a 256-record heap otherwise, tunable with `--heap-records`.

[CLI limits](../applications/limits.md)
