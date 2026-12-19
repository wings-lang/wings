use super::*;
use std::sync::atomic::{AtomicPtr, AtomicU32};

mod chunk;
mod exec_state;
mod fast_slot;
mod ops;
use chunk::MAILBOX_CHUNK_MASK;
pub(in crate::scheduler) use chunk::{Chunk, MAILBOX_CHUNK_SIZE};
pub(in crate::scheduler) use exec_state::*;
pub(in crate::scheduler) use fast_slot::*;

/// High bit of `tail`, held briefly by the producer that wins a chunk-boundary
/// reservation while it reuses `spare_chunk` or allocates and links the next
/// `Chunk`.
const TAIL_LOCK_BIT: usize = 1usize << (usize::BITS - 1);
const TAIL_COLD_BIT: usize = TAIL_LOCK_BIT >> 1;
const TAIL_POSITION: usize = TAIL_COLD_BIT - 1;

#[derive(Clone)]
pub(crate) struct SharedMailbox {
    pub(super) inner: Arc<SharedMailboxInner>,
}

#[cfg_attr(
    all(target_arch = "aarch64", target_vendor = "apple"),
    repr(align(128))
)]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_vendor = "apple")),
    repr(align(64))
)]
pub(super) struct CachePadded<T>(pub(super) T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Scheduler-wide shared references held by every mailbox behind a single `Arc`
/// so spawning/dropping actors touches one refcount instead of three and saves
/// 24 bytes per `SharedMailboxInner` (including the scheduler identity).
pub(super) struct MailboxShared {
    pub(super) scheduler_id: u64,
    pub(super) replies: Arc<ReplyTable>,
    pub(super) gauge: Arc<super::queue_gauge::QueueGauge>,
    pub(super) contention_observation: Option<Arc<locks::LockContentionObservation>>,
}

/// Cache-line-partitioned actor mailbox + execution control block.
///
/// Keep `tail`, `active_or_queued`, and `head` 64 bytes apart without
/// forcing `Arc` to align the entire allocation to a cache line.
#[repr(C)]
pub(super) struct SharedMailboxInner {
    // --- Producer cache line (offsets 0..64) ---
    /// The two high bits distinguish an exclusive chunk change and a cold tail.
    pub(super) tail: AtomicUsize,
    /// Chunk covering the current `tail` position (null until the first push).
    pub(super) tail_chunk: AtomicPtr<Chunk>,
    /// Single recyclable chunk cached between consumer retirement and the next
    /// chunk-boundary push so steady-state streams allocate zero chunks.
    pub(super) spare_chunk: AtomicPtr<Chunk>,
    /// Number of currently allocated chunks (chain + spare). The first chunk is
    /// pre-paid by `reserve_actor` at spawn time; every chunk beyond the first
    /// (`chunk_tokens.saturating_sub(1)`) is dynamically charged to `account`
    /// and refunded when freed.
    pub(super) chunk_tokens: AtomicU32,
    /// Actor-level byte charge refunded on `Actor::drop`.
    pub(super) actor_charge_bytes: u32,
    pub(super) slot: u32,
    pub(super) generation: u32,
    pub(super) account: ResourceAccount,
    pub(super) shared: Arc<MailboxShared>,
    pub(super) _pad_producer: [u8; 8],

    // --- Scheduling flags, run-queue link & cold fields (offsets 64..128) ---
    pub(super) active_or_queued: AtomicBool,
    pub(super) stopping: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) has_scheduled_timer: AtomicBool,
    /// When a sampled idle-to-runnable transition happened, in microseconds
    /// on the wrapping 32-bit clock `latency::monotonic_us32` (`0` = none).
    /// A `u32` fills the space after the four flags above; only differences
    /// are ever used.
    pub(super) ready_at_us: AtomicU32,
    // Intrusive next pointer owned by the `WorkerRunQueue` overflow list while
    // this mailbox is queued; guarded by that queue's spin lock.
    pub(in crate::scheduler) next_ready: AtomicPtr<SharedMailboxInner>,
    pub(super) first_chunk: AtomicPtr<Chunk>,
    pub(super) module: ScalarModule,
    pub(super) live_execution: UnsafeCell<Option<Box<ExecutionSnapshot>>>,
    pub(super) execution: UnsafeCell<Option<Box<ExecutionSnapshot>>>,
    #[allow(clippy::box_collection)]
    pub(super) stash: UnsafeCell<Option<Box<VecDeque<Envelope>>>>,
    pub(super) exec_locked: AtomicBool,
    pub(super) live_execution_locked: AtomicBool,
    /// Envelopes the owner may stage in its private stash per ring pop.
    pub(super) prefetch_limit: u8,
    _pad_mid: u8,
    pub(super) heap_records: Option<std::num::NonZeroU16>,
    _pad_mid2: u16,

    // --- Consumer & execution state (offsets 128..176) ---
    pub(super) head: UnsafeCell<usize>,
    pub(super) head_chunk: UnsafeCell<*mut Chunk>,
    /// Messages the owner has handed out for execution, counted from the
    /// start of the mailbox. Only the owner writes it, with a single store, and
    /// it never exceeds `tail`. Every question observers ask ("is there work?",
    /// "how many are queued?") is `tail - popped`, one load of each counter, so
    /// no reader ever combines several variables that are updated separately.
    /// Admission is not decided here: it is the owner account's `messages`
    /// quota, charged when the envelope is created.
    pub(super) popped: AtomicUsize,
    pub(super) exec: UnsafeCell<ActorExecState>,
}

const _: () = assert!(std::mem::align_of::<SharedMailboxInner>() == 8);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, tail) == 0);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, active_or_queued) == 64);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, first_chunk) == 80);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, head) == 128);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, exec) == 152);
const _: () = assert!(std::mem::size_of::<SharedMailboxInner>() == 176);

unsafe impl Send for SharedMailboxInner {}
unsafe impl Sync for SharedMailboxInner {}

impl SharedMailboxInner {
    #[inline]
    pub(super) fn pid(&self) -> SchedulerPid {
        SchedulerPid {
            scheduler: self.shared.scheduler_id,
            slot: self.slot,
            generation: self.generation,
        }
    }

    /// The actor capability, derived from `pid` instead of being stored.
    #[inline]
    pub(super) fn capability(&self) -> i64 {
        wings_abi::encode_capability(self.shared.scheduler_id, self.slot, self.generation)
            .expect("installed actor pid encodes a valid capability")
    }

    #[inline]
    pub(super) fn cancellation_word(&self) -> &crate::control_flag::FlagWord {
        self.account.cancellation_word()
    }

    #[inline]
    pub(super) fn cancellation_token(&self) -> CancellationToken {
        CancellationToken::actor_cancellation(&self.account)
    }

    #[inline]
    pub(super) fn cancel(&self) {
        self.account
            .cancellation_word()
            .signal(wings_abi::CONTROL_CANCELLED);
    }

    #[inline(always)]
    pub(super) fn tail_pos(&self) -> usize {
        self.tail.load(Ordering::Acquire) & TAIL_POSITION
    }

    #[inline(always)]
    pub(super) fn tail_pos_seqcst(&self) -> usize {
        self.tail.load(Ordering::SeqCst) & TAIL_POSITION
    }
}

impl Drop for SharedMailboxInner {
    /// `MaybeUninit` slots never run destructors, so any envelope left
    /// published-but-unpopped (retired mailbox dropped without a prior
    /// `retire_clear`, or a late producer racing `retire_clear`) would leak its
    /// reservation. Dropping the inner value means no concurrent access
    /// remains, so drain remaining envelopes and reclaim every chunk here.
    fn drop(&mut self) {
        if let Some(mut stash) = self.stash.get_mut().take() {
            while let Some(message) = stash.pop_front() {
                message.discard(&self.account, &self.shared.replies);
            }
        }
        let head = *self.head.get_mut();
        let tail = *self.tail.get_mut() & TAIL_POSITION;
        // Whatever was still queued leaves the scheduler-wide gauge with us.
        let still_queued = tail.saturating_sub(*self.popped.get_mut());
        self.shared.gauge.add(-(still_queued as i64));
        let mut cur = *self.head_chunk.get_mut();
        if cur.is_null() {
            cur = *self.first_chunk.get_mut();
        }
        for pos in head..tail {
            while !cur.is_null() && pos >= unsafe { (*cur).base } + MAILBOX_CHUNK_SIZE {
                let next = unsafe { *(*cur).next.get_mut() };
                self.free_chunk(cur);
                cur = next;
            }
            if cur.is_null() {
                break;
            }
            let off = pos & MAILBOX_CHUNK_MASK;
            if unsafe { *(*cur).slots[off].ready.get_mut() } != 0 {
                let message = unsafe { (*(*cur).slots[off].data.get()).assume_init_read() };
                message.discard(&self.account, &self.shared.replies);
            }
        }
        while !cur.is_null() {
            let next = unsafe { *(*cur).next.get_mut() };
            self.free_chunk(cur);
            cur = next;
        }
        let spare = *self.spare_chunk.get_mut();
        if !spare.is_null() {
            self.free_chunk(spare);
        }
        debug_assert_eq!(*self.chunk_tokens.get_mut(), 0);
    }
}

pub(super) enum FastPushError {
    /// The mailbox could not take another ring chunk within its byte quota.
    ResourceExhausted,
    ClosedOrStopped,
}

impl SharedMailbox {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        pid: SchedulerPid,
        module: ScalarModule,
        account: ResourceAccount,
        shared: Arc<MailboxShared>,
        image: DetachedProcess,
        committed_state: Option<i64>,
        prefetch_limit: usize,
        heap_records: Option<std::num::NonZeroU16>,
        actor_charge_bytes: u32,
    ) -> Self {
        debug_assert_eq!(pid.scheduler, shared.scheduler_id);
        Self {
            inner: Arc::new(SharedMailboxInner {
                tail: AtomicUsize::new(0),
                tail_chunk: AtomicPtr::new(std::ptr::null_mut()),
                spare_chunk: AtomicPtr::new(std::ptr::null_mut()),
                chunk_tokens: AtomicU32::new(0),
                actor_charge_bytes,
                slot: pid.slot,
                generation: pid.generation,
                account,
                shared,
                _pad_producer: [0; 8],
                active_or_queued: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                has_scheduled_timer: AtomicBool::new(false),
                ready_at_us: AtomicU32::new(0),
                next_ready: AtomicPtr::new(std::ptr::null_mut()),
                first_chunk: AtomicPtr::new(std::ptr::null_mut()),
                module,
                live_execution: UnsafeCell::new(None),
                execution: UnsafeCell::new(None),
                stash: UnsafeCell::new(None),
                exec_locked: AtomicBool::new(false),
                live_execution_locked: AtomicBool::new(false),
                prefetch_limit: u8::try_from(prefetch_limit).expect("prefetch limit fits in u8"),
                _pad_mid: 0,
                heap_records,
                _pad_mid2: 0,
                head: UnsafeCell::new(0),
                head_chunk: UnsafeCell::new(std::ptr::null_mut()),
                popped: AtomicUsize::new(0),
                exec: UnsafeCell::new(ActorExecState::new(image, committed_state)),
            }),
        }
    }

    #[inline]
    pub(super) fn exec_lock(&self) -> ActorExecGuard<'_> {
        locks::spin_lock(&self.inner.exec_locked, None);
        ActorExecGuard { inner: &self.inner }
    }

    pub(super) fn set_live_execution(&self, snapshot: Option<ExecutionSnapshot>) {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        unsafe {
            let slot = &mut *self.inner.live_execution.get();
            match (slot, snapshot) {
                (Some(boxed), Some(snap)) => **boxed = snap,
                (slot, Some(snap)) => *slot = Some(Box::new(snap)),
                (slot, None) => *slot = None,
            }
        }
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
    }

    pub(super) fn live_execution(&self) -> Option<ExecutionSnapshot> {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        let snapshot = unsafe { (*self.inner.live_execution.get()).as_deref().copied() };
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
        snapshot
    }

    /// Messages enqueued and not yet handed out for execution: published
    /// entries, entries the owner moved into its private stash, and slots a
    /// producer has reserved but not yet published (a conservative count while
    /// a producer sits between its CAS and slot publish). Two monotonic
    /// counters, one load each; `popped` never exceeds `tail`.
    #[inline]
    pub(super) fn queued(&self) -> usize {
        let popped = self.inner.popped.load(Ordering::Acquire);
        self.inner.tail_pos().saturating_sub(popped)
    }

    pub(super) fn is_retired(&self) -> bool {
        self.inner.retired.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn is_active_or_queued(&self) -> bool {
        self.inner.active_or_queued.load(Ordering::Acquire)
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::Acquire)
    }

    pub(super) fn mark_stopping(&self) {
        self.inner.stopping.store(true, Ordering::Release);
    }

    /// Drains every published envelope plus the owner stash. Callers
    /// (`finish_process` on the owner, `Scheduler::drop` after join, the
    /// `stop`/`retire` path with no owner) guarantee no consumer is active;
    /// producers may still be finishing a CAS or boundary chunk install, so
    /// the drain waits for any reserved-but-unpublished slot instead of losing
    /// it.
    pub(super) fn retire_clear(&self) {
        self.inner.retired.store(true, Ordering::Release);
        self.inner.stopping.store(true, Ordering::Relaxed);
        self.inner.active_or_queued.store(false, Ordering::Relaxed);
        let dropped_heap = {
            let mut exec = self.exec_lock();
            exec.set_retired(true);
            exec.set_queued(false);
            exec.drop_image_heap()
        };
        drop(dropped_heap);
        unsafe {
            if let Some(mut stash) = (*self.inner.stash.get()).take() {
                while let Some(message) = stash.pop_front() {
                    message.discard(&self.inner.account, &self.inner.shared.replies);
                }
            }
        }
        // Wait out any in-flight boundary chunk installation so `tail` reflects
        // linked chunks.
        let mut backoff = locks::Backoff::new();
        let tail = loop {
            let raw = self.inner.tail.load(Ordering::Acquire);
            if (raw & TAIL_LOCK_BIT) == 0 {
                break raw & TAIL_POSITION;
            }
            backoff.snooze();
        };
        let head = unsafe { *self.inner.head.get() };
        let mut drained = Vec::new();
        let _ = drained.try_reserve_exact(tail.saturating_sub(head));
        for pos in head..tail {
            let chunk = unsafe { self.ensure_head_chunk(pos) };
            let off = pos & MAILBOX_CHUNK_MASK;
            let mut slot_backoff = locks::Backoff::new();
            while unsafe { (*chunk).slots[off].ready.load(Ordering::Acquire) } == 0 {
                slot_backoff.snooze();
            }
            let message = unsafe { (*(*chunk).slots[off].data.get()).assume_init_read() };
            drained.push(message);
        }
        unsafe {
            *self.inner.head.get() = tail;
        }
        // Every enqueued message was either discarded above or is being
        // discarded below, so nothing remains queued.
        let still_queued = tail.saturating_sub(self.inner.popped.load(Ordering::Relaxed));
        self.inner.popped.store(tail, Ordering::Release);
        self.inner.shared.gauge.add(-(still_queued as i64));
        // Reclaim any cached spare chunk immediately; the single remaining tail
        // chunk (if any) is freed when `SharedMailboxInner` drops.
        self.inner.release_spare_chunk();
        for message in drained {
            message.discard(&self.inner.account, &self.inner.shared.replies);
        }
    }

    pub(super) fn set_active_or_queued(&self, active: bool) {
        self.inner.active_or_queued.store(active, Ordering::Release);
    }

    /// Control-plane enqueue admission, called under `exec_lock`: atomically
    /// claims the `active_or_queued` transition so a racing fast-path producer
    /// that already won the same transition (and is about to validate-push
    /// under this lock) cannot double-link the mailbox into a run queue.
    pub(super) fn mark_enqueued_if_nonempty(&self) -> bool {
        if !self.inner.stopping.load(Ordering::Acquire) && self.queued() > 0 {
            self.inner
                .active_or_queued
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        } else {
            false
        }
    }

    /// Owner-only emptiness check: nothing is queued when every enqueued
    /// message has been handed out (`popped == tail`).
    #[inline]
    pub(super) fn owner_is_empty(&self) -> bool {
        self.inner.tail_pos() == self.inner.popped.load(Ordering::Relaxed)
    }

    /// Owner-only Dekker handoff when releasing actor ownership: clears
    /// `active_or_queued` before re-checking `tail` with `SeqCst` so a racing
    /// `try_push_fast` cannot observe `active_or_queued == true` while this
    /// worker observes an empty mailbox and strands the new message.
    #[inline]
    pub(super) fn release_active_if_empty_owner(&self, hibernated: bool) -> bool {
        if self.inner.stopping.load(Ordering::Acquire) {
            self.inner.active_or_queued.store(false, Ordering::Release);
            return false;
        }
        if !self.owner_is_empty() {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        // Reclaim any burst-grown stash backing and cached spare chunk while we
        // still hold exclusive consumer ownership before publishing
        // `active_or_queued = false`.
        unsafe {
            let stash = &mut *self.inner.stash.get();
            if stash.as_deref().is_some_and(VecDeque::is_empty) {
                *stash = None;
            }
        }
        if hibernated {
            self.inner.release_spare_chunk();
            self.trim_empty_tail();
        } else {
            self.release_idle_chunks();
        }
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        if self.inner.tail_pos_seqcst() != self.inner.popped.load(Ordering::Relaxed) {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        false
    }

    pub(super) fn keep_active_if_nonempty(&self) -> bool {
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
        let keep = tail != self.inner.popped.load(Ordering::Relaxed)
            && !self.inner.stopping.load(Ordering::Acquire);
        if keep {
            self.inner.active_or_queued.store(true, Ordering::Release);
        }
        keep
    }
}

#[cfg(test)]
mod tests;
