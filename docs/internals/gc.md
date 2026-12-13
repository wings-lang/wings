---
order: 6
---

# Garbage collection

## Precise CFG Root Liveness & Chunked GC
- `wings-ir` constructs a control-flow graph (CFG) isomorphic to machine-code emission and runs backward liveness analysis to compute exact live reference slots at every safepoint and call site, publishing them into a shrink-wrapped `ShadowFrame` chain (linked lazily only when a path actually publishes live roots) without conservative stack/register scanning.
- `wings-vm` runs per-process non-moving mark-sweep GC starting from committed `state`, the `ShadowFrame` chain, entry arguments, and candidate reply roots, polling step budgets and yield flags every 16 visited nodes/roots while pooling backing byte buffers.

## RecordHeap

Non-moving precise bitmap mark-sweep GC (`FreeBits` inline `u64` fast path) polls step budgets and the unified safepoint control word every 16 roots or heap nodes. `RecordHeap` stores records, lists, persistent 16-way HAMT `map<K, V>` handles (`MapStorage`, bounded to 1,024 entries / 64 KiB with chunked GC tracing and `Arc` refcount-gated refunding), and byte metadata in flat 32-byte inline slots backed by flat `OverflowPool` and `BufferStorage` (with a `BufferStorage::One` inline fast path that eliminates `Box<BufferPool>` + `Vec` allocations for single-buffer actors), lazily allocates GC worklists, shrink-wrapped `ShadowFrame` links, and `ByteUndo` logs, pairs inline ABI allocation/read fast paths with FBIP linear-ownership in-place `Bytes` updates and Perceus unique-slot in-place `FormatString` appends, reuses spare byte buffers via a 4-slot inline pool, and shares multi-field `bytes`/`str` payloads (`>= 1 KiB`) zero-copy via `Arc<[u8]>` while preserving validated UTF-8 `char_len` metadata across messages and replies. Managed heaps start at `min(capacity, 2)` record slots, charge `ShadowRoots` slot growth and the incoming-parameter cache incrementally on demand, grow by doubling up to their declared ceiling under three-level admission, sweep dead leaf temporaries on idle detach, and automatically hibernate when an expanded actor's mailbox drains to idle (or on explicit `SchedulerHandle::hibernate(pid)`), shrinking back toward `min_capacity` and releasing idle caches to refund unused quota.

## Shared storage and reads

A single state root is inline; shrinking back to it on hibernation needs no allocation. Minor and full GC read only reference fields when tracing records. GC skips visited map prefixes by subtree size and traces at most 16 entries per batch. Scalar-key lookups borrow the map directly; string comparisons keep a snapshot across checkpoints.

A `bytes` slice or a concatenation with empty bytes can share storage if the result spans at least 256 B and at least half the backing, with no pending undo on the source. Each view is charged for the full backing length. Ineligible views and failed reservations use the copy path. AOT can reuse the length supplied to a fill or slice and the same-typed scalar just written under the same SSA key. Constructors still run validation and quota checks.
