use super::*;
use crate::aot_heap::AotHeap;
use crate::compact_ptr::TaggedBox2;
use crate::heap::DormantHeap;

pub(in crate::scheduler) const NO_WORKER: u8 = u8::MAX;

const EXEC_FLAG_HAS_IMAGE: u8 = 1 << 0;
const EXEC_FLAG_IMAGE_FAILED: u8 = 1 << 1;
const EXEC_FLAG_HAS_COMMITTED_STATE: u8 = 1 << 2;
const EXEC_FLAG_QUEUED: u8 = 1 << 3;
const EXEC_FLAG_RETIRED: u8 = 1 << 4;
const EXEC_FLAG_TEMPLATE_HEAP: u8 = 1 << 5;

/// Compact per-actor execution state.
///
/// `module`, `account`, and the cold `execution` snapshot live on
/// `SharedMailboxInner`, so this struct only stores the per-actor dynamic state
/// (`state`, optional live or dormant heap) and rebuilds `DetachedProcess` on
/// claim without duplicating `Arc` clones while idle. Live `AotHeap` and
/// `DormantHeap` are mutually exclusive and share a single tagged pointer.
pub(in crate::scheduler) struct ActorExecState {
    heap: TaggedBox2<AotHeap, DormantHeap>,
    pub(in crate::scheduler) state: i64,
    pub(in crate::scheduler) migrations: u32,
    // `u8` with `NO_WORKER` for `None`: a scheduler runs at most 16 workers.
    pub(in crate::scheduler) owner: u8,
    pub(in crate::scheduler) last_worker: u8,
    flags: u8,
}

const _: () = assert!(std::mem::size_of::<ActorExecState>() == 24);

impl ActorExecState {
    #[inline]
    pub(in crate::scheduler) fn has_live_heap(&self) -> bool {
        self.heap.is_first()
    }

    #[inline]
    pub(in crate::scheduler) fn live_heap(&self) -> Option<&AotHeap> {
        self.heap.as_first()
    }

    #[inline]
    fn live_heap_mut(&mut self) -> Option<&mut AotHeap> {
        self.heap.as_first_mut()
    }

    #[inline]
    fn take_live_heap(&mut self) -> Option<Box<AotHeap>> {
        self.heap.take_first()
    }

    #[inline]
    fn take_dormant_heap(&mut self) -> Option<Box<DormantHeap>> {
        self.heap.take_second()
    }

    #[inline]
    fn set_live_heap(&mut self, heap: Option<Box<AotHeap>>) {
        self.heap.set_first(heap);
    }

    #[inline]
    fn set_dormant_heap(&mut self, dormant: Box<DormantHeap>) {
        self.heap.set_second(dormant);
    }

    pub(in crate::scheduler) fn new_with_template(
        state: i64,
        committed_state: Option<i64>,
    ) -> Self {
        let mut flags = EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_TEMPLATE_HEAP;
        let stored_state = if let Some(committed) = committed_state {
            flags |= EXEC_FLAG_HAS_COMMITTED_STATE;
            committed
        } else {
            state
        };
        Self {
            heap: TaggedBox2::empty(),
            state: stored_state,
            migrations: 0,
            owner: NO_WORKER,
            last_worker: NO_WORKER,
            flags,
        }
    }

    pub(in crate::scheduler) fn new(image: DetachedProcess, committed_state: Option<i64>) -> Self {
        let (state, failed, heap, has_image) = match image.into_parts() {
            Some((state, failed, heap)) => (state, failed, heap, true),
            None => (0, false, None, false),
        };
        let mut flags = 0u8;
        if has_image {
            flags |= EXEC_FLAG_HAS_IMAGE;
        }
        if failed {
            flags |= EXEC_FLAG_IMAGE_FAILED;
        }
        let stored_state = if let Some(committed) = committed_state {
            flags |= EXEC_FLAG_HAS_COMMITTED_STATE;
            committed
        } else {
            state
        };
        let mut result = Self {
            heap: heap.map_or_else(TaggedBox2::empty, TaggedBox2::from_first),
            state: stored_state,
            migrations: 0,
            owner: NO_WORKER,
            last_worker: NO_WORKER,
            flags,
        };
        result.park_heap();
        result
    }

    pub(in crate::scheduler) fn park_heap(&mut self) -> bool {
        if let Some(parked) = self.live_heap_mut().and_then(AotHeap::park) {
            self.set_dormant_heap(parked);
            true
        } else {
            false
        }
    }

    pub(in crate::scheduler) fn hibernate_and_park_heap(
        &mut self,
        is_reference_state: bool,
        explicit: bool,
    ) -> bool {
        let mut reclaimed = false;
        if let Some(heap) = self.live_heap_mut()
            && (explicit || heap.needs_idle_hibernate())
        {
            if heap.hibernate().unwrap_or(false) {
                reclaimed = true;
            }
            if is_reference_state && let Some(encoded) = heap.committed_encoded() {
                self.state = encoded;
            }
        }
        if self.park_heap() {
            reclaimed = true;
        }
        reclaimed
    }

    pub(super) fn try_cache_init_template(&mut self, layouts: &crate::aot_heap::SharedAotLayouts) {
        if layouts.has_init_template_decision() {
            return;
        }
        if let Some(mut parked) = self.take_dormant_heap() {
            let template = crate::heap::InitHeapTemplate::from_dormant(&parked);
            if layouts.set_init_template(Some(template)) {
                parked.disarm_refund();
                self.flags |= EXEC_FLAG_TEMPLATE_HEAP;
            } else {
                // Another spawn installed a template first; keep this actor's
                // own dormant heap (and its charge) instead of adopting it.
                self.set_dormant_heap(parked);
            }
        } else {
            layouts.set_init_template(None);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn owner(&self) -> Option<usize> {
        (self.owner != NO_WORKER).then(|| usize::from(self.owner))
    }

    #[inline]
    pub(in crate::scheduler) fn set_owner(&mut self, worker: Option<usize>) {
        debug_assert!(worker.is_none_or(|w| w < usize::from(NO_WORKER)));
        self.owner = worker.map_or(NO_WORKER, |w| w as u8);
    }

    #[inline]
    pub(in crate::scheduler) fn last_worker(&self) -> Option<usize> {
        (self.last_worker != NO_WORKER).then(|| usize::from(self.last_worker))
    }

    #[inline]
    pub(in crate::scheduler) fn set_last_worker(&mut self, worker: Option<usize>) {
        debug_assert!(worker.is_none_or(|w| w < usize::from(NO_WORKER)));
        self.last_worker = worker.map_or(NO_WORKER, |w| w as u8);
    }

    #[inline]
    pub(in crate::scheduler) fn queued(&self) -> bool {
        (self.flags & EXEC_FLAG_QUEUED) != 0
    }

    #[inline]
    pub(in crate::scheduler) fn set_queued(&mut self, queued: bool) {
        if queued {
            self.flags |= EXEC_FLAG_QUEUED;
        } else {
            self.flags &= !EXEC_FLAG_QUEUED;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn retired(&self) -> bool {
        (self.flags & EXEC_FLAG_RETIRED) != 0
    }

    #[inline]
    pub(in crate::scheduler) fn set_retired(&mut self, retired: bool) {
        if retired {
            self.flags |= EXEC_FLAG_RETIRED;
        } else {
            self.flags &= !EXEC_FLAG_RETIRED;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn committed_state(&self) -> Option<i64> {
        ((self.flags & EXEC_FLAG_HAS_COMMITTED_STATE) != 0).then_some(self.state)
    }

    #[inline]
    pub(in crate::scheduler) fn set_committed_state(&mut self, committed: Option<i64>) {
        if let Some(value) = committed {
            self.state = value;
            self.flags |= EXEC_FLAG_HAS_COMMITTED_STATE;
        } else {
            self.flags &= !EXEC_FLAG_HAS_COMMITTED_STATE;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn has_clean_scalar_image(&self) -> bool {
        (self.flags & (EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_IMAGE_FAILED | EXEC_FLAG_TEMPLATE_HEAP))
            == EXEC_FLAG_HAS_IMAGE
            && self.heap.is_empty()
    }

    #[inline]
    pub(in crate::scheduler) fn record_migration(&mut self) {
        self.migrations = self.migrations.saturating_add(1);
    }

    #[cfg(feature = "transfer-probe")]
    #[inline]
    pub(in crate::scheduler) fn is_template_heap(&self) -> bool {
        (self.flags & EXEC_FLAG_TEMPLATE_HEAP) != 0
    }

    #[cfg(feature = "transfer-probe")]
    #[inline]
    pub(in crate::scheduler) fn dormant_heap(&self) -> Option<&DormantHeap> {
        self.heap.as_second()
    }
}

/// Owned per-actor dynamic state moved out of `ActorExecState` on claim
/// without cloning `ScalarModule` or `ResourceAccount` `Arc`s (which remain
/// pinned on `SharedMailboxInner` for the entire lifetime of the claim).
pub(in crate::scheduler) struct ClaimedImage {
    pub(in crate::scheduler) state: i64,
    pub(in crate::scheduler) failed: bool,
    pub(in crate::scheduler) heap: Option<Box<AotHeap>>,
}

impl ClaimedImage {
    #[inline]
    pub(in crate::scheduler) fn is_failed(&self) -> bool {
        self.failed
    }

    #[inline]
    pub(in crate::scheduler) fn into_detached(
        self,
        module: &ScalarModule,
        account: &ResourceAccount,
    ) -> DetachedProcess {
        DetachedProcess::from_parts(
            module.clone(),
            account.clone(),
            self.state,
            self.failed,
            self.heap,
        )
    }

    #[inline]
    pub(in crate::scheduler) fn from_detached(detached: DetachedProcess) -> Self {
        let (state, failed, heap) = detached.into_parts().expect("detached process parts");
        Self {
            state,
            failed,
            heap,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn attach_trusted_scheduled(
        self,
        module: &ScalarModule,
        account: &ResourceAccount,
    ) -> Result<crate::ScalarProcess, String> {
        self.into_detached(module, account)
            .attach_trusted_scheduled()
    }

    #[inline]
    pub(in crate::scheduler) fn hibernate_if_expanded(&mut self, is_reference_state: bool) -> bool {
        if let Some(heap) = self.heap.as_deref_mut() {
            let reclaimed = heap.hibernate_if_expanded();
            if is_reference_state && let Some(encoded) = heap.committed_encoded() {
                self.state = encoded;
            }
            return reclaimed;
        }
        false
    }

    #[inline]
    pub(in crate::scheduler) fn heap_stats(&self) -> Option<crate::HeapStats> {
        self.heap.as_deref().map(AotHeap::stats)
    }

    pub(in crate::scheduler) fn byte_state_snapshot(&self) -> Option<crate::ByteStateSnapshot> {
        self.heap.as_deref().and_then(AotHeap::byte_state_snapshot)
    }
}

impl ActorExecState {
    #[inline]
    pub(in crate::scheduler) fn take_claimed_image_for(
        &mut self,
        inner: &SharedMailboxInner,
    ) -> Option<ClaimedImage> {
        self.take_claimed_image(
            &inner.account,
            &inner.module,
            inner.heap_records(),
            inner.shared.transfer_budget,
            inner.shared.map_hash_seed,
        )
    }

    #[inline]
    pub(in crate::scheduler) fn take_claimed_image(
        &mut self,
        account: &ResourceAccount,
        module: &ScalarModule,
        heap_records: Option<std::num::NonZeroU32>,
        transfer_budget: crate::MessageTransferBudget,
        map_hash_seed: Option<crate::heap::map::MapHashSeed>,
    ) -> Option<ClaimedImage> {
        if (self.flags & EXEC_FLAG_HAS_IMAGE) == 0 {
            return None;
        }
        self.flags &= !EXEC_FLAG_HAS_IMAGE;
        let mut failed = (self.flags & EXEC_FLAG_IMAGE_FAILED) != 0;
        let heap = if (self.flags & EXEC_FLAG_TEMPLATE_HEAP) != 0 {
            self.flags &= !EXEC_FLAG_TEMPLATE_HEAP;
            let restored = module
                .shared_aot_layouts()
                .map_err(|_| "missing layouts")
                .and_then(|layouts| {
                    let template = layouts.init_template().ok_or("missing init template")?;
                    let max_cap =
                        heap_records.map_or(crate::DEFAULT_HEAP_RECORDS, |n| n.get() as usize);
                    let mut h =
                        AotHeap::materialize_template(template, account, &layouts, max_cap)?;
                    h.set_transfer_budget(transfer_budget)?;
                    h.set_map_hash_seed(map_hash_seed)?;
                    Ok(h)
                });
            failed |= restored.is_err();
            restored.ok()
        } else if let Some(mut parked) = self.take_dormant_heap() {
            let restored = module
                .shared_aot_layouts()
                .map_err(|_| "missing layouts")
                .and_then(|layouts| {
                    let mut h = AotHeap::resume(&mut parked, account, &layouts)?;
                    h.set_transfer_budget(transfer_budget)?;
                    h.set_map_hash_seed(map_hash_seed)?;
                    Ok(h)
                });
            if restored.is_err() {
                parked.release(account);
                failed = true;
            }
            restored.ok()
        } else {
            self.take_live_heap()
        };
        Some(ClaimedImage {
            state: self.state,
            failed,
            heap,
        })
    }

    #[inline]
    pub(in crate::scheduler) fn put_claimed_image(&mut self, image: ClaimedImage) {
        self.state = image.state;
        self.set_live_heap(image.heap);
        self.flags |= EXEC_FLAG_HAS_IMAGE;
        if image.failed {
            self.flags |= EXEC_FLAG_IMAGE_FAILED;
        } else {
            self.flags &= !EXEC_FLAG_IMAGE_FAILED;
        }
    }

    #[inline]
    pub(in crate::scheduler) fn set_claimed_image(&mut self, image: Option<ClaimedImage>) {
        match image {
            Some(image) => self.put_claimed_image(image),
            None => {
                self.set_live_heap(None);
                self.flags &= !(EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_IMAGE_FAILED);
            }
        }
    }

    #[inline]
    pub(in crate::scheduler) fn drop_image_heap(
        &mut self,
        account: &ResourceAccount,
        module: &ScalarModule,
    ) -> Option<Box<AotHeap>> {
        self.flags &= !(EXEC_FLAG_HAS_IMAGE | EXEC_FLAG_IMAGE_FAILED);
        if (self.flags & EXEC_FLAG_TEMPLATE_HEAP) != 0 {
            self.flags &= !EXEC_FLAG_TEMPLATE_HEAP;
            if let Ok(layouts) = module.shared_aot_layouts()
                && let Some(template) = layouts.init_template()
            {
                account.refund_bytes(template.prepaid_bytes());
            }
        }
        if let Some(mut parked) = self.take_dormant_heap() {
            parked.release(account);
        }
        self.take_live_heap()
    }
}

pub(in crate::scheduler) struct ActorExecGuard<'mailbox> {
    pub(in crate::scheduler) inner: &'mailbox SharedMailboxInner,
}

impl ActorExecGuard<'_> {
    pub(in crate::scheduler) fn record_heap_idle(&self) {
        if self.has_live_heap() {
            self.inner
                .queue()
                .idle_since_us
                .store(crate::latency::monotonic_us32(), Ordering::Relaxed);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn set_execution(&mut self, snapshot: Option<ExecutionSnapshot>) {
        // Safety: guarded by `exec_locked`.
        let slot = unsafe { &mut *self.inner.queue().execution.get() };
        match (slot, snapshot) {
            (Some(boxed), Some(snap)) => **boxed = snap,
            (slot, Some(snap)) => *slot = Some(Box::new(snap)),
            (slot, None) => *slot = None,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn execution_snapshot(&self) -> Option<ExecutionSnapshot> {
        // Safety: guarded by `exec_locked`.
        unsafe {
            (*self.inner.active_queue()?.execution.get())
                .as_deref()
                .copied()
        }
    }
}

impl std::ops::Deref for ActorExecGuard<'_> {
    type Target = ActorExecState;
    fn deref(&self) -> &Self::Target {
        // SAFETY: Holding `ActorExecGuard` guarantees `exec_locked` is held exclusively.
        unsafe { &*self.inner.exec.get() }
    }
}

impl std::ops::DerefMut for ActorExecGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: Holding `ActorExecGuard` guarantees `exec_locked` is held exclusively.
        unsafe { &mut *self.inner.exec.get() }
    }
}

impl Drop for ActorExecGuard<'_> {
    fn drop(&mut self) {
        self.inner.exec_locked.unlock();
    }
}

impl SharedMailboxInner {
    #[inline]
    pub(in crate::scheduler) fn heap_records(&self) -> Option<std::num::NonZeroU32> {
        self.has_heap_records.then(|| {
            std::num::NonZeroU32::new(u32::from(self.heap_records_m1) + 1)
                .expect("heap_records_m1 + 1 is non-zero")
        })
    }
}

impl SharedMailbox {
    pub(in crate::scheduler) fn keep_active_if_nonempty(&self) -> bool {
        if self.inner.stopping.load(Ordering::Acquire) {
            self.inner.active_or_queued.store(false, Ordering::Release);
            return false;
        }
        // Dekker pair with `try_push_fast` (which publishes `tail` then
        // `fence(SeqCst)` then loads `active_or_queued`): clear
        // `active_or_queued` with `SeqCst` before reading `tail` with `SeqCst`
        // so a concurrent producer cannot miss both the active flag and our
        // emptiness check.
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        let tail = self.inner.tail_pos_seqcst();
        let keep = tail != self.inner.queue().popped.load(Ordering::Relaxed)
            && !self.inner.stopping.load(Ordering::Acquire);
        if keep {
            self.inner.active_or_queued.store(true, Ordering::Release);
        }
        keep
    }
}
