//! Chunked Minor/Major GC escalation driver for `AotHeap`.
//!
//! Failing managed allocations attempt a chunked Minor GC first (when young
//! slots exist) and escalate to Major GC only if Minor GC reclaimed nothing or
//! still left insufficient slots/bytes. Every collection clears the transient
//! `AotHeap::roots` buffer on exit so idle hibernation and sole-leaf recycling
//! remain eligible.

use super::*;

/// Tracks which GC escalation stages have already run for a single failing
/// allocation so retries attempt chunked Minor GC first (when young slots
/// exist) and still escalate to Major GC if Minor reclaimed insufficient
/// slots, bytes, or buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GcEscalation {
    None,
    MinorDone,
    MajorDone,
}

/// Runs the next available GC escalation stage for a failing allocation.
/// Returns `Ok(true)` if a collection ran and the caller should retry, or
/// `Ok(false)` if Major GC has already been performed.
///
/// # Safety
/// `context.heap_data` must point to a valid, exclusively owned `AotHeap` and
/// `context.roots` must be null or a valid `ShadowFrame` chain.
pub(super) unsafe fn collect_for_retry(
    context: &mut ScalarContext,
    state: &mut GcEscalation,
) -> Result<bool, u32> {
    // SAFETY: Preconditions are forwarded directly from the caller.
    unsafe { collect_for_retry_recycling(context, state, 0) }.map(|res| res.is_some())
}

/// Runs the next available GC escalation stage while optionally recycling a
/// dead buffer of `recycle_len` bytes. Returns `Ok(None)` once Major GC has
/// already been exhausted.
///
/// # Safety
/// `context.heap_data` must point to a valid, exclusively owned `AotHeap` and
/// `context.roots` must be null or a valid `ShadowFrame` chain.
pub(super) unsafe fn collect_for_retry_recycling(
    context: &mut ScalarContext,
    state: &mut GcEscalation,
    recycle_len: usize,
) -> Result<Option<Option<crate::heap::ByteBuffer>>, u32> {
    if *state == GcEscalation::MajorDone {
        return Ok(None);
    }
    let _span = crate::profiler::SpanGuard::enter(crate::profiler::SpanKind::ActorGc);
    let pointer = context.heap_data.cast::<AotHeap>();
    let started = std::time::Instant::now();
    // SAFETY: `pointer` is valid and exclusively owned across this callback.
    let result = unsafe { collect_escalated_inner(context, state, recycle_len, pointer) };
    crate::latency::GC_PAUSE.record(started.elapsed());
    // The imported root snapshot is only valid input for this one collection;
    // leaving it populated would permanently disqualify hibernation and
    // sole-leaf recycling (both guard on `roots.is_empty()`) after the first GC.
    // SAFETY: `collect_escalated_inner` has released all references to `pointer`.
    unsafe { &mut *pointer }.roots.replace(&[]);
    result.map(Some)
}

unsafe fn collect_escalated_inner(
    context: &mut ScalarContext,
    state: &mut GcEscalation,
    recycle_len: usize,
    pointer: *mut AotHeap,
) -> Result<Option<crate::heap::ByteBuffer>, u32> {
    let mut recycled = None;
    let mut stack_roots = [std::mem::MaybeUninit::<u64>::uninit(); MAX_SHADOW_ROOTS + 65];
    let (root_count, try_minor, had_old) = {
        // SAFETY: `pointer` is exclusively owned; no checkpoint runs inside this block.
        let heap = unsafe { &mut *pointer };
        // SAFETY: `context.roots` is null or a valid compiled `ShadowFrame` chain.
        let root_count = unsafe { heap.gather_roots_into(context.roots, &mut stack_roots) }
            .map_err(|err| match err {
                ShadowRootError::Exhausted => wings_abi::STATUS_STACK_EXHAUSTED,
                #[cfg(test)]
                ShadowRootError::Quota => STATUS_HEAP_EXHAUSTED,
                ShadowRootError::Invalid => STATUS_INVALID_ROOT,
            })?;
        let try_minor = *state == GcEscalation::None && heap.heap.has_young();
        let had_old = heap.heap.has_old();
        (root_count, try_minor, had_old)
    };
    // SAFETY: `gather_roots_into` initialized `stack_roots[..root_count]`.
    let active_roots =
        unsafe { std::slice::from_raw_parts(stack_roots.as_ptr().cast::<u64>(), root_count) };

    if try_minor {
        // SAFETY: `pointer` is valid and exclusively accessible on this thread.
        let mut collection = unsafe { &*pointer }
            .heap
            .begin_minor_collection_slice(active_roots)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let stats = loop {
            crate::execution::runtime_checkpoint(context, true)?;
            // SAFETY: Borrow is re-established after `runtime_checkpoint` returns.
            let heap = unsafe { &mut *pointer };
            if let Some(stats) = heap.heap.collect_chunk_recycling_slice(
                active_roots,
                &mut collection,
                recycle_len,
                &mut recycled,
            ) {
                break stats;
            }
        };
        if !had_old {
            // Every slot in the heap was young, so Minor GC already swept the
            // entire heap; running a Major GC immediately after cannot reclaim
            // any additional slots or buffers.
            // SAFETY: No other borrow of `pointer` is live.
            let heap = unsafe { &mut *pointer };
            if stats.reclaimed == 0 {
                heap.heap.record_collection();
            }
            heap.refresh_cached_handles();
            let _ = heap.heap.shrink_after_active_gc();
            *state = GcEscalation::MajorDone;
            return Ok(recycled);
        }
        if stats.reclaimed > 0 || recycled.is_some() {
            // SAFETY: No other borrow of `pointer` is live.
            let heap = unsafe { &mut *pointer };
            heap.refresh_cached_handles();
            // Do NOT call `try_shrink()` right after a minor GC triggered
            // during an allocation loop: shrinking the freshly freed slots
            // immediately forces the very next allocation to `grow()` back.
            *state = GcEscalation::MinorDone;
            return Ok(recycled);
        }
    }

    let mut collection = {
        // SAFETY: No other borrow of `pointer` is live.
        let heap = unsafe { &mut *pointer };
        heap.roots
            .try_replace_encoded(active_roots)
            .map_err(|err| match err {
                crate::heap::RootReplaceError::Capacity => wings_abi::STATUS_STACK_EXHAUSTED,
                crate::heap::RootReplaceError::Quota => STATUS_HEAP_EXHAUSTED,
            })?;
        heap.heap
            .begin_collection(&heap.roots)
            .map_err(|_| STATUS_INVALID_ROOT)?
    };
    loop {
        crate::execution::runtime_checkpoint(context, true)?;
        let finished = {
            // SAFETY: Borrow is re-established after `runtime_checkpoint` returns.
            let heap = unsafe { &mut *pointer };
            heap.heap
                .collect_chunk_recycling(&heap.roots, &mut collection, recycle_len, &mut recycled)
                .is_some()
        };
        if finished {
            // SAFETY: No other borrow of `pointer` is live.
            let heap = unsafe { &mut *pointer };
            heap.refresh_cached_handles();
            let _ = heap.heap.shrink_after_active_gc();
            *state = GcEscalation::MajorDone;
            return Ok(recycled);
        }
    }
}
