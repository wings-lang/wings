---
order: 6
---

# Garbage collection

## Precise CFG Root Liveness & Chunked GC
- `wings-ir` skips the liveness graph for functions without reference registers. Otherwise it numbers only references in its bitmaps, solves backward liveness over the control-flow graph, then restores original register IDs at each checkpoint. Phi inputs belong to incoming edges. The backend links a `ShadowFrame` only on paths that publish live roots, without conservative stack or register scanning.
- `wings-runtime` runs per-process non-moving mark-sweep GC starting from committed `state`, the `ShadowFrame` chain, entry arguments, and candidate reply roots, polling step budgets and yield flags every 16 visited nodes/roots while pooling backing byte buffers.

## RecordHeap

`RecordHeap` uses 32-byte slots (up to `65,536` slots per actor) for records, lists, byte metadata and persistent `map<K, V>` handles. A flat map holds up to eight entries. Larger maps use a HAMT with a 16-way root and 32-way branches below it. Updates copy the affected path, with one allocation per node for its reference count, owning account, header and entries or children; under unique ownership and the young-generation guard (`!nursery.is_old`), scalar, string-key, and reference-value maps can reuse their private root in place while preserving write-barrier-free minor GC invariants. Local maps are bounded to `65,536` entries / `8 MiB`. Reclaiming dead HAMT nodes runs in 32-node chunks during suspendable heap/GC operations; non-suspendable actor teardown releases at most one chunk inline and offloads remaining frontier nodes to the scheduler's bounded background cleanup queue (`HamtReaper`), refunding each physical node's charge to its owning account only after the node is actually deallocated.

`FreeBits` stores up to 64 bits inline. Records with 3–4, 5–8 or 9–32 fields use 16 B, 48 B or 240 B overflow slabs; `OverflowPool` (growing on demand and upgrading width when needed) and `BufferStorage` hold extra fields and buffers. `BufferStorage::One` stores one buffer inline, and a four-slot pool reuses spare buffers. GC worklists and `ByteUndo` logs are lazy; if native allocation fails during GC on an expanded heap, collection falls back to a small pre-committed BSS emergency worklist reserve so memory reclamation and quota refunds can still complete. Unique ownership permits in-place `Bytes` updates and `FormatString` appends.

Managed heaps start at `min(capacity, 2)` slots and double up to their ceiling under three-level admission. The first incoming reference fits inline at any argument position. A second distinct position triggers a charged 64-slot table allocation. Idle detach releases unused caches and sweeps dead leaf temporaries. During hibernation, the heap checks successive halves of the unused tail before rebuilding the slot table at most once. Live and retired slots prevent further shrinking. Active GC still shrinks one step at a time.

## Shared storage and reads

Each actor can reuse one successful Map lookup for the same map and key. HAMT iteration reads up to 16 pairs per window. JSON arrays keep a forward cursor. A repeated lookup on a JSON object of at least 256 bytes and 8 fields can build a field-offset index. Windows and indexes reserve quota first; if denied, reads use individual lookups or a linear scan. GC and idle cleanup discard these caches. They are not GC roots.

Messages and replies can share immutable `bytes` and `str` buffers of at least 256 B via compact shared buffers (`SharedBytes`), including those nested in typed lists and records. Initial promotion adopts exact-capacity owned storage in O(1) without copying; when the backing vector has slack capacity and must be copied into a compact buffer, the runtime reserves peak memory upfront and copies in bounded 8 KiB chunks checking step budget and cancellation before every chunk. Subsequent transfers reuse the backing and preserve validated UTF-8 `char_len`. Views and buffers with pending undo entries use the copy path. Sharing does not discount logical payload bytes.

Exporting a linked `[int]` with at least four elements—whether as a top-level argument, inside a record field, or nested inside `[[int]]`—can promote it to a shared immutable slice (`SharedIntList`); short lists (`< 4`) and small slices spanning less than half of a large backing still copy to avoid pinning oversized buffers. Repeated sends reuse the backing bytes. A `for` loop keeps the slice rooted and advances an integer index without allocating a tail per item. Explicitly taking a nonempty tail still allocates a managed slot referencing the owner. See [transfer benchmarks](../benchmarks/memory.md).

Verified pure-scalar `map<int, int>` and `map<int, bool>` values (containing no actor-local references and, for `bool` values, proven boolean-only at construction and update) share their immutable HAMT root across `tell`, `ask`, replies, `spawn`, and fanout in O(1) using `HamtNodeRef`'s atomic reference count instead of flattening and rebuilding entries. Logical message node budgets (`1 + 2 * entries`) and receiver process byte admission still apply. Either side's first update copies only the affected HAMT path under its own account; each physical HAMT node remains charged to its allocating account and refunds once only when the last live holder releases it, even if the sender exits first.

A single state root is inline; shrinking back to it on hibernation needs no allocation. Minor and full GC read only reference fields when tracing records. GC skips visited map prefixes by subtree size and traces at most 16 entries per batch. Scalar-key lookups borrow the map directly; string comparisons keep a snapshot across checkpoints.

A `bytes` slice or a concatenation with empty bytes can share storage if the result spans at least 256 B and at least half the backing, with no pending undo on the source. Each view is charged for the full backing length. Ineligible views and failed reservations use the copy path. The compiler can reuse the length supplied to a fill or slice and the same-typed scalar just written under the same SSA key. Constructors still run validation and quota checks.
