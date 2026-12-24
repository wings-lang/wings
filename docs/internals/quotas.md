---
order: 7
---

# Resource quotas

- **3-Level, 4-Dimension Ledger (`Resources`) & Zero-RMW Global Allocator (`WingsAllocator`)**: Tracks `bytes`, `processes`, `messages`, and `requests` across a `Runtime -> Tenant -> Process` hierarchy. Each `AccountNode` occupies 64 B (80 B including the `Arc` header) and embeds the actor cancellation word. Only runtime and tenant accounts allocate shared credit shards. Reservations charge atomically prior to allocation, roll back immediately if any ancestor exceeds quota, update only non-shared ancestors on transfer, and release automatically on `Drop`. `WingsAllocator` avoids hot-path global atomic RMWs while tracking global Rust heap requested/usable bytes, size-class fragmentation, peak usable bytes, and kernel process footprint (`ri_phys_footprint` on macOS, `/proc/self/smaps_rollup` `Pss` on Linux) via `native_memory_ledger`. Its global hard-limit admission hooks are test-only (`#[cfg(test)]`): regular builds expose statistics without a global heap ceiling, while runtime quotas are enforced by the three-level `Resources` ledger.

## Spawn policy

Language-level `spawn` derives the child's resources from an explicit `ActorSpawnPolicy` registered via `SchedulerHandle::set_actor_policy` when present, or otherwise from bounded child defaults instead of inheriting wide parent ceilings: actors whose module never touches the heap start without an `AotHeap` (the compiler emits a static `uses_heap` bit into the manifest), heap-using children default to a bounded record capacity, and process byte/message/request quotas are clamped to bounded defaults with `processes: 1` (the message quota is the child's mailbox bound and defaults to the parent's clamped to `16`, so a wide entry gateway does not replicate its fan-in sizing into every leaf actor). Spawn and teardown admit `{processes, bytes}` as two independent single-dimension atomic reservations, never touching the runtime-wide admission mutex.

An explicit `gc()` call sets `uses_heap` even if every value is scalar. A module with `uses_heap` set never executes without an admitted heap. Library instantiation (`instantiate_in_pool` / `instantiate_detached`) auto-provisions the bounded default `DEFAULT_HEAP_RECORDS` capacity (64 records) when the caller supplies none, and rejects heap-using modules on unaccounted pools. By default, `wings-runtime run` and `wings-runtime serve` allocate 256 record slots for these modules and no heap for other modules. Use `--heap-records` to adjust the capacity.

[CLI limits](../applications/limits.md)
