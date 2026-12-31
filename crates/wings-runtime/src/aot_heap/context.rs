//! Proven-valid exclusive handle over `ScalarContext` and its owned `AotHeap`.
//!
//! Managed heap callbacks enter from compiled code with a raw `*mut ScalarContext`
//! whose `heap_data` points to the active actor's `AotHeap`. Validating that
//! pointer once in `HeapContext::new` keeps downstream heap operations safe:
//! Rust's borrow checker enforces that `&AotHeap` / `&mut AotHeap` borrows never
//! alias across checkpoints, GC retries, or shadow-root frame links.

use wings_abi::{STATUS_HEAP_EXHAUSTED, STATUS_INVALID_CONTROL, ScalarContext, ShadowFrame};

use super::collect::{GcEscalation, collect_for_retry_recycling};
use super::{AotHeap, RecordLayout, RecordValue};
use crate::heap::ByteBuffer;
use crate::{LimitDiagnostic, LimitKind, LimitStage, RuntimeError};

pub(super) struct HeapContext<'a> {
    context: &'a mut ScalarContext,
    stage: LimitStage,
}

impl<'a> HeapContext<'a> {
    /// Wraps `context` after verifying `context.heap_data` is non-null.
    ///
    /// # Safety
    /// When non-null, `context.heap_data` must point to an aligned, initialized
    /// `AotHeap` exclusively accessible on this thread for `'a`, and
    /// `context.roots` must be null or point to a valid `ShadowFrame` chain.
    #[inline]
    pub(super) unsafe fn new(context: &'a mut ScalarContext) -> Result<Self, u32> {
        if context.heap_data.is_null() {
            return Err(STATUS_INVALID_CONTROL);
        }
        Ok(Self {
            context,
            stage: LimitStage::LocalConstruct,
        })
    }

    #[inline]
    pub(super) fn with_stage(mut self, stage: LimitStage) -> Self {
        self.stage = stage;
        self
    }

    #[inline]
    pub(super) fn stage(&self) -> LimitStage {
        self.stage
    }

    #[inline]
    pub(super) fn record_limit(
        &mut self,
        operation: &'static str,
        kind: LimitKind,
        requested: u64,
        limit: u64,
        used: Option<u64>,
    ) {
        let diag = LimitDiagnostic::new(operation, self.stage, kind, requested, limit, used);
        self.heap_mut().set_limit_diagnostic(diag);
    }

    #[inline]
    pub(super) fn record_runtime_error(&mut self, operation: &'static str, err: RuntimeError) {
        if let RuntimeError::ResourceExhausted(detail) = err {
            let diag = LimitDiagnostic::from_exhaustion(operation, self.stage, detail);
            self.heap_mut().set_limit_diagnostic(diag);
        }
    }

    /// Classifies a `STATUS_HEAP_EXHAUSTED` failure into either `HeapSlots`
    /// exhaustion or the exact `Process -> Tenant -> Runtime` byte admission
    /// level that rejected the allocation.
    pub(super) fn record_slot_or_byte_exhausted(
        &mut self,
        operation: &'static str,
        requested_bytes: u64,
    ) {
        let (has_slot_cap, allocated, max_cap, grow_bytes, account) = {
            let heap = self.heap();
            let stats = heap.heap.stats();
            (
                heap.heap.has_slot_capacity(),
                stats.allocated as u64,
                heap.heap.max_capacity() as u64,
                heap.heap.next_grow_bytes(),
                heap.account().clone(),
            )
        };
        if !has_slot_cap {
            self.record_limit(operation, LimitKind::HeapSlots, 1, max_cap, Some(allocated));
            return;
        }
        let probe_bytes = requested_bytes.max(grow_bytes).max(1);
        let stage = self.stage;
        if let Some(detail) = account.diagnose_bytes_exhaustion(probe_bytes) {
            self.heap_mut()
                .set_limit_diagnostic(LimitDiagnostic::from_exhaustion(operation, stage, detail));
            return;
        }
        if allocated >= max_cap {
            self.record_limit(operation, LimitKind::HeapSlots, 1, max_cap, Some(allocated));
        }
    }

    #[inline(always)]
    pub(super) fn heap(&self) -> &AotHeap {
        // SAFETY: `Self::new` verified `heap_data` is non-null and valid for
        // exclusive access tied to `&self`.
        unsafe { &*self.context.heap_data.cast::<AotHeap>() }
    }

    #[inline(always)]
    pub(super) fn heap_mut(&mut self) -> &mut AotHeap {
        // SAFETY: `Self::new` verified `heap_data` is non-null and `&mut self`
        // prevents any aliased reference to the `AotHeap`.
        unsafe { &mut *self.context.heap_data.cast::<AotHeap>() }
    }

    #[inline]
    pub(super) fn checkpoint(&mut self, charge_step: bool) -> Result<(), u32> {
        crate::execution::runtime_checkpoint(self.context, charge_step)
    }

    #[inline]
    pub(super) fn checkpoint_batch(&mut self, max_steps: usize) -> Result<usize, u32> {
        crate::execution::runtime_checkpoint_batch(self.context, max_steps)
    }

    /// Grants at most `BYTE_WORK_CHUNK_STEPS` (8 KiB) worth of 256-byte byte
    /// work steps before re-checking preemption and cancellation.
    #[inline]
    pub(super) fn checkpoint_byte_batch(&mut self, remaining_bytes: usize) -> Result<usize, u32> {
        let steps = remaining_bytes
            .div_ceil(256)
            .min(crate::heap::BYTE_WORK_CHUNK_STEPS);
        self.checkpoint_batch(steps)
    }

    /// Drains any deferred HAMT nodes queued on this actor's heap in bounded
    /// chunks so freeing old map versions yields and respects cancellation.
    pub(super) fn drain_deferred_maps(&mut self) -> Result<(), u32> {
        while self.heap().heap.has_deferred_maps() {
            self.checkpoint(true)?;
            self.heap_mut()
                .heap
                .drain_deferred_maps_chunk(crate::heap::map::MAP_RELEASE_CHUNK);
        }
        Ok(())
    }

    #[inline]
    pub(super) fn collect_managed(&mut self) -> Result<(), u32> {
        let mut state = GcEscalation::MinorDone;
        self.collect_for_retry_recycling(&mut state, 0).map(|_| ())
    }

    #[inline]
    pub(super) fn collect_for_retry(&mut self, state: &mut GcEscalation) -> Result<bool, u32> {
        self.collect_for_retry_recycling(state, 0)
            .map(|res| res.is_some())
    }

    #[inline]
    pub(super) fn collect_for_retry_recycling(
        &mut self,
        state: &mut GcEscalation,
        recycle_len: usize,
    ) -> Result<Option<Option<ByteBuffer>>, u32> {
        // SAFETY: `Self::new` guarantees valid `heap_data` and `roots` chain.
        unsafe { collect_for_retry_recycling(self.context, state, recycle_len) }
    }

    #[inline]
    pub(super) fn maybe_torture_gc(&mut self) -> Result<(), u32> {
        if crate::heap::torture_should_collect() {
            // SAFETY: `Self::new` guarantees valid `heap_data` and `roots` chain.
            unsafe { super::collect::collect_major_torture(self.context)? };
        }
        Ok(())
    }

    /// Allocates a managed record, escalating through Minor/Major GC on quota
    /// or slot exhaustion.
    pub(super) fn allocate_managed(
        &mut self,
        layout: RecordLayout,
        values: &[RecordValue],
    ) -> Result<u64, u32> {
        self.maybe_torture_gc()?;
        let mut gc = GcEscalation::None;
        loop {
            let mut cursor = 0;
            loop {
                if cursor != 0 {
                    self.checkpoint(false)?;
                }
                match self
                    .heap_mut()
                    .heap
                    .allocate_chunk(layout, values, &mut cursor)
                {
                    Ok(Some(reference)) => return Ok(reference.encoded()),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            if !self.collect_for_retry(&mut gc)? {
                self.record_slot_or_byte_exhausted("allocate_record", 0);
                return Err(STATUS_HEAP_EXHAUSTED);
            }
        }
    }

    /// Acquires a managed byte buffer, reusing spares or recycling a dead
    /// buffer via GC before failing with `STATUS_HEAP_EXHAUSTED`.
    pub(super) fn acquire_buffer(&mut self, length: usize) -> Result<ByteBuffer, u32> {
        self.maybe_torture_gc()?;
        if self.heap().heap.has_slot_capacity() {
            if let Some(reused) = self.heap_mut().heap.take_spare_bytes(length) {
                return Ok(reused);
            }
            if let Ok(buffer) = self.heap().heap.prepare_bytes(length) {
                return Ok(buffer);
            }
            if self.heap().heap.has_deferred_maps() {
                self.drain_deferred_maps()?;
                if let Ok(buffer) = self.heap().heap.prepare_bytes(length) {
                    return Ok(buffer);
                }
            }
            let heap = self.heap_mut();
            if heap.heap.has_spare_buffers() {
                heap.heap.drop_spare_buffer();
                if let Ok(buffer) = heap.heap.prepare_bytes(length) {
                    return Ok(buffer);
                }
            }
        }
        let mut gc = GcEscalation::None;
        while let Some(recycled) = self.collect_for_retry_recycling(&mut gc, length)? {
            if let Some(buffer) = recycled {
                return Ok(buffer);
            }
            if let Ok(buffer) = self.heap().heap.prepare_bytes(length) {
                return Ok(buffer);
            }
        }
        self.record_slot_or_byte_exhausted("allocate_buffer", length as u64);
        Err(STATUS_HEAP_EXHAUSTED)
    }

    /// Commits a prepared `ByteBuffer` into a managed `bytes` slot, running GC
    /// retries on slot exhaustion.
    pub(super) fn commit_buffer(&mut self, buffer: ByteBuffer) -> Result<u64, u32> {
        self.maybe_torture_gc()?;
        let mut buffer = Some(buffer);
        let mut gc = GcEscalation::None;
        loop {
            let mut cursor = 0;
            loop {
                self.checkpoint(true)?;
                match self
                    .heap_mut()
                    .heap
                    .allocate_bytes_chunk(&mut buffer, &mut cursor)
                {
                    Ok(Some(reference)) => return Ok(reference.encoded()),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            if !self.collect_for_retry(&mut gc)? {
                self.record_slot_or_byte_exhausted("commit_bytes", 0);
                return Err(STATUS_HEAP_EXHAUSTED);
            }
        }
    }

    /// Commits a prepared `ByteBuffer` into a managed `str` slot with `char_len`
    /// Unicode scalar values, running GC retries on slot exhaustion.
    pub(super) fn commit_string(
        &mut self,
        buffer: ByteBuffer,
        char_len: usize,
    ) -> Result<u64, u32> {
        self.maybe_torture_gc()?;
        let mut buffer = Some(buffer);
        let mut gc = GcEscalation::None;
        loop {
            let mut cursor = 0;
            loop {
                self.checkpoint(true)?;
                match self
                    .heap_mut()
                    .heap
                    .allocate_string_chunk(&mut buffer, char_len, &mut cursor)
                {
                    Ok(Some(reference)) => return Ok(reference.encoded()),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            if !self.collect_for_retry(&mut gc)? {
                self.record_slot_or_byte_exhausted("commit_string", 0);
                return Err(STATUS_HEAP_EXHAUSTED);
            }
        }
    }

    /// Allocates a managed `str` from a Rust byte slice, validating UTF-8 in
    /// budgeted chunks.
    pub(super) fn allocate_string_slice(&mut self, data: &[u8]) -> Result<u64, u32> {
        let length = data.len();
        if length > crate::heap::MAX_BYTES {
            self.record_limit(
                "allocate_string",
                LimitKind::ValueBytes,
                length as u64,
                crate::heap::MAX_BYTES as u64,
                None,
            );
            return Err(wings_abi::STATUS_INVALID_STRING);
        }
        let mut buffer = self.acquire_buffer(length)?;
        let mut offset = 0;
        let mut char_len = 0usize;
        while offset < length {
            let batch_chunks = self.checkpoint_byte_batch(length - offset)?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(length);
            let (valid, chars) =
                super::strings::utf8_chunk_chars(&data[offset..end], end < length)?;
            buffer.as_mut_vec().extend_from_slice(valid.as_bytes());
            char_len += chars;
            offset += valid.len();
        }
        self.commit_string(buffer, char_len)
    }

    /// Runs a budgeted JSON scan/write closure using a `JsonWork` bound to this
    /// context and heap account.
    pub(super) fn with_json_work<T>(
        &mut self,
        execute: impl FnOnce(&mut super::json_index::JsonWork<'_>) -> T,
    ) -> Result<T, u32> {
        let account = self.heap().account().clone();
        let mut work = super::json_index::JsonWork::new(self.context, account);
        let result = execute(&mut work);
        work.finish(result)
    }

    /// Links a single temporary GC root onto `context.roots` for the duration
    /// of `f`, unlinking it unconditionally before returning.
    pub(super) fn with_root<R>(
        &mut self,
        root: u64,
        f: impl FnOnce(&mut HeapContext<'_>) -> R,
    ) -> R {
        let frame = ShadowFrame {
            previous: self.context.roots,
            slots: &root,
            count: 1,
        };
        let previous = self.context.roots;
        self.context.roots = &frame;
        let result = f(self);
        self.context.roots = previous;
        result
    }

    /// Links a fixed-size mutable root slot array onto `context.roots` for the
    /// duration of `f`. `f` receives a raw pointer to the pinned slot array so
    /// it can update rooted handles across allocations without moving `slots`.
    pub(super) fn with_root_pair<R>(
        &mut self,
        initial: [u64; 2],
        f: impl FnOnce(&mut HeapContext<'_>, &std::cell::Cell<u64>) -> R,
    ) -> R {
        let slots = [
            std::cell::Cell::new(initial[0]),
            std::cell::Cell::new(initial[1]),
        ];
        // `Cell<u64>` is `#[repr(transparent)]` over `u64`, so `slots.as_ptr().cast::<u64>()`
        // points to two contiguous `u64` words read only during GC pauses inside `f`.
        let frame = ShadowFrame {
            previous: self.context.roots,
            slots: slots.as_ptr().cast::<u64>(),
            count: 2,
        };
        let previous = self.context.roots;
        self.context.roots = &frame;
        let result = f(self, &slots[1]);
        self.context.roots = previous;
        result
    }

    /// Links a fixed-capacity dynamic root frame onto `context.roots` for the
    /// duration of `f`, unlinking it before returning.
    pub(super) fn with_dynamic_roots<const N: usize, R>(
        &mut self,
        initial: [u64; N],
        initial_count: usize,
        f: impl FnOnce(&mut HeapContext<'_>, &DynamicRoots<N>) -> R,
    ) -> R {
        assert!(initial_count <= N);
        let roots = DynamicRoots {
            slots: initial.map(std::cell::Cell::new),
            frame: std::cell::UnsafeCell::new(ShadowFrame {
                previous: self.context.roots,
                slots: std::ptr::null(),
                count: initial_count,
            }),
        };
        // `Cell<u64>` is `#[repr(transparent)]` over `u64`, so `slots.as_ptr().cast::<u64>()`
        // keeps interior-mutable provenance across `Cell::set` mutations inside `f`.
        // SAFETY: `roots` stays stationary on this stack frame and is not yet linked.
        unsafe {
            (*roots.frame.get()).slots = roots.slots.as_ptr().cast::<u64>();
        }
        let previous = self.context.roots;
        self.context.roots = roots.frame.get();
        let result = f(self, &roots);
        self.context.roots = previous;
        result
    }
}

pub(super) struct DynamicRoots<const N: usize> {
    slots: [std::cell::Cell<u64>; N],
    frame: std::cell::UnsafeCell<ShadowFrame>,
}

impl<const N: usize> DynamicRoots<N> {
    #[inline]
    pub(super) fn set(&self, index: usize, value: u64) {
        self.slots[index].set(value);
    }

    #[inline]
    pub(super) fn set_count(&self, count: usize) {
        assert!(count <= N);
        // SAFETY: `frame` lives inside `UnsafeCell`; GC only reads it during
        // allocations/collections, never concurrently with `set_count`.
        unsafe { (*self.frame.get()).count = count };
    }
}
