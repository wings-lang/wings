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

/// Explicit `gc()` / `HEAP_COLLECT`: always runs a full Major collection.
pub(super) unsafe fn collect_managed(context: &mut ScalarContext) -> Result<(), u32> {
    let mut state = GcEscalation::MinorDone;
    unsafe { collect_for_retry_recycling(context, &mut state, 0) }.map(|_| ())
}

/// Runs the next available GC escalation stage for a failing allocation.
/// Returns `Ok(true)` if a collection ran and the caller should retry, or
/// `Ok(false)` if Major GC has already been performed.
pub(super) unsafe fn collect_for_retry(
    context: &mut ScalarContext,
    state: &mut GcEscalation,
) -> Result<bool, u32> {
    unsafe { collect_for_retry_recycling(context, state, 0) }.map(|res| res.is_some())
}

/// Runs the next available GC escalation stage while optionally recycling a
/// dead buffer of `recycle_len` bytes. Returns `Ok(None)` once Major GC has
/// already been exhausted.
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
    let result = unsafe { collect_escalated_inner(context, state, recycle_len, pointer) };
    crate::latency::GC_PAUSE.record(started.elapsed());
    // The imported root snapshot is only valid input for this one collection;
    // leaving it populated would permanently disqualify hibernation and
    // sole-leaf recycling (both guard on `roots.is_empty()`) after the first GC.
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
        let heap = unsafe { &mut *pointer };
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
    let active_roots =
        unsafe { std::slice::from_raw_parts(stack_roots.as_ptr().cast::<u64>(), root_count) };

    if try_minor {
        let mut collection = unsafe { &*pointer }
            .heap
            .begin_minor_collection_slice(active_roots)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let stats = loop {
            crate::execution::runtime_checkpoint(context, true)?;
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
            let heap = unsafe { &mut *pointer };
            heap.heap
                .collect_chunk_recycling(&heap.roots, &mut collection, recycle_len, &mut recycled)
                .is_some()
        };
        if finished {
            let heap = unsafe { &mut *pointer };
            heap.refresh_cached_handles();
            let _ = heap.heap.shrink_after_active_gc();
            *state = GcEscalation::MajorDone;
            return Ok(recycled);
        }
    }
}
