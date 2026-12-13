---
order: 6
---

# Garbage collection

## Precise CFG Root Liveness & Chunked GC
- `wings-ir` skips the liveness graph for functions without reference registers. Otherwise it numbers only references in its bitmaps, solves backward liveness over the control-flow graph, then restores original register IDs at each checkpoint. Phi inputs belong to incoming edges. The backend links a `ShadowFrame` only on paths that publish live roots, without conservative stack or register scanning.
- `wings-vm` runs per-process non-moving mark-sweep GC starting from committed `state`, the `ShadowFrame` chain, entry arguments, and candidate reply roots, polling step budgets and yield flags every 16 visited nodes/roots while pooling backing byte buffers.

## RecordHeap

`RecordHeap` uses 32-byte slots for records, lists, byte metadata and persistent 16-way HAMT `map<K, V>` handles. Maps are bounded to 1,024 entries / 64 KiB, with chunked tracing and refunds on the last `Arc` drop. `FreeBits` can fit in one `u64`. `OverflowPool` and `BufferStorage` hold extra fields and buffers. `BufferStorage::One` stores one buffer inline, and a four-slot pool reuses spare buffers. GC worklists and `ByteUndo` logs are lazy. Unique ownership permits in-place `Bytes` updates and `FormatString` appends.

Managed heaps start at `min(capacity, 2)` slots and double up to their ceiling under three-level admission. The first incoming reference fits inline at any argument position. A second distinct position triggers a charged 64-slot table allocation. Idle detach releases unused caches and sweeps dead leaf temporaries. During hibernation, the heap checks successive halves of the unused tail before rebuilding the slot table at most once. Live and retired slots prevent further shrinking. Active GC still shrinks one step at a time.

## Shared storage and reads

Messages and replies can share immutable `bytes` and `str` buffers of at least 256 B via `Arc<[u8]>`, including those nested in typed lists and records. Initial promotion can copy the buffer. Subsequent transfers reuse the backing and preserve validated UTF-8 `char_len`. Views and buffers with pending undo entries use the copy path. Sharing does not discount logical payload bytes.

A single state root is inline; shrinking back to it on hibernation needs no allocation. Minor and full GC read only reference fields when tracing records. GC skips visited map prefixes by subtree size and traces at most 16 entries per batch. Scalar-key lookups borrow the map directly; string comparisons keep a snapshot across checkpoints.

A `bytes` slice or a concatenation with empty bytes can share storage if the result spans at least 256 B and at least half the backing, with no pending undo on the source. Each view is charged for the full backing length. Ineligible views and failed reservations use the copy path. AOT can reuse the length supplied to a fill or slice and the same-typed scalar just written under the same SSA key. Constructors still run validation and quota checks.
