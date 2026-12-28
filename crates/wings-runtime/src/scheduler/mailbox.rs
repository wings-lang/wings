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

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
const CACHE_LINE: usize = 128;
#[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
const CACHE_LINE: usize = 64;

#[cfg_attr(
    all(target_arch = "aarch64", target_vendor = "apple"),
    repr(align(128))
)]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_vendor = "apple")),
    repr(align(64))
)]
#[derive(Default)]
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
    pub(super) slot_pool: Arc<super::slot_pool::SlotPool>,
    pub(super) contention_observation: Option<Arc<locks::LockContentionObservation>>,
}

struct Prefetch {
    messages: VecDeque<Envelope>,
    _charge: Reservation,
}

impl Prefetch {
    fn try_new(account: &ResourceAccount, limit: usize) -> Option<Box<Self>> {
        let charge = account
            .reserve_status(Resources {
                bytes: (size_of::<Self>() + limit * size_of::<Envelope>()) as u64,
                ..Resources::default()
            })
            .ok()?;
        let mut messages = VecDeque::new();
        messages.try_reserve_exact(limit).ok()?;
        crate::heap::try_box(Self {
            messages,
            _charge: charge,
        })
        .ok()
    }
}

#[derive(Default)]
#[repr(C)]
pub(super) struct ActiveMailbox {
    /// Producer-hot cache line: tail reservation, active tail chunk, boundary
    /// recycle slot, and chunk accounting.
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
    /// Aligns the struct and places consumer-owned state on its own cache line
    /// (64 B on x86-64, 128 B on Apple AArch64) to eliminate producer/consumer
    /// false sharing on hot queues.
    _consumer_line: CachePadded<()>,
    first_chunk: AtomicPtr<Chunk>,
    head: UnsafeCell<usize>,
    popped: AtomicUsize,
    stash: UnsafeCell<Option<Box<Prefetch>>>,
    live_execution: UnsafeCell<Option<Box<ExecutionSnapshot>>>,
    execution: UnsafeCell<Option<Box<ExecutionSnapshot>>>,
    idle_since_us: AtomicU32,
}

pub(super) struct SharedMailboxInner {
    active: crate::compact_ptr::AtomicOnceBox<ActiveMailbox>,
    /// Actor-level byte charge refunded on `Actor::drop`.
    pub(super) actor_charge_bytes: u32,
    pub(super) slot: u32,
    pub(super) generation: u32,
    pub(super) account: ResourceAccount,
    pub(super) shared: Arc<MailboxShared>,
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
    pub(super) module: ScalarModule,
    pub(super) exec_locked: locks::WordLock,
    pub(super) live_execution_locked: locks::WordLock,
    /// Envelopes the owner may stage in its private stash per ring pop.
    pub(super) prefetch_limit: u8,
    pub(super) heap_records: Option<std::num::NonZeroU16>,
    pub(super) exec: UnsafeCell<ActorExecState>,
}

const _: () = assert!(std::mem::align_of::<SharedMailboxInner>() == 8);
const _: () = assert!(size_of::<SharedMailboxInner>() <= 96);
const _: () = assert!(std::mem::align_of::<ActiveMailbox>() == CACHE_LINE);
const _: () = assert!(std::mem::offset_of!(ActiveMailbox, first_chunk) == CACHE_LINE);
const _: () = assert!(std::mem::offset_of!(ActiveMailbox, head) >= CACHE_LINE);
const _: () = assert!(std::mem::offset_of!(ActiveMailbox, stash) >= CACHE_LINE);
const _: () = assert!(size_of::<ActiveMailbox>() == 2 * CACHE_LINE);

// SAFETY: All owned mailbox fields, chunk pointers, and execution states are `Send`.
unsafe impl Send for SharedMailboxInner {}
// SAFETY: MPSC chunk ops use atomics; `exec`/`execution` use `exec_locked`; `live_execution` uses `live_execution_locked`.
unsafe impl Sync for SharedMailboxInner {}

impl SharedMailboxInner {
    pub(super) const ACTIVE_BYTES: usize = size_of::<ActiveMailbox>();
    #[cfg(feature = "transfer-probe")]
    pub(super) const CHUNK_STRUCT_BYTES: usize = size_of::<Chunk>();
    #[cfg(feature = "transfer-probe")]
    pub(super) const PREFETCH_HEADER_BYTES: usize = size_of::<Prefetch>();
    #[cfg(feature = "transfer-probe")]
    pub(super) const ENVELOPE_BYTES: usize = size_of::<Envelope>();

    #[inline]
    pub(super) fn active_queue(&self) -> Option<&ActiveMailbox> {
        self.active.get()
    }

    fn activate(&self) -> Option<&ActiveMailbox> {
        let (active, installed) = self
            .active
            .get_or_try_init(|| crate::heap::try_box(ActiveMailbox::default()))
            .ok()?;
        if installed {
            self.shared.slot_pool.mark_activated(self.slot as usize);
        }
        Some(active)
    }

    #[inline]
    fn queue(&self) -> &ActiveMailbox {
        self.active_queue().expect("published mailbox")
    }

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
        self.active_queue().map_or(0, |queue| {
            queue.tail.load(Ordering::Acquire) & TAIL_POSITION
        })
    }

    #[inline(always)]
    pub(super) fn tail_pos_seqcst(&self) -> usize {
        self.queue().tail.load(Ordering::SeqCst) & TAIL_POSITION
    }
}

impl Drop for SharedMailboxInner {
    /// `MaybeUninit` slots never run destructors, so any envelope left
    /// published-but-unpopped (retired mailbox dropped without a prior
    /// `retire_clear`, or a late producer racing `retire_clear`) would leak its
    /// reservation. Dropping the inner value means no concurrent access
    /// remains, so drain remaining envelopes and reclaim every chunk here.
    fn drop(&mut self) {
        let dropped_heap = self
            .exec
            .get_mut()
            .drop_image_heap(&self.account, &self.module);
        drop(dropped_heap);
        let (head, tail, mut cur, spare) = {
            let Some(queue) = self.active.get_mut() else {
                return;
            };
            if let Some(mut stash) = queue.stash.get_mut().take() {
                while let Some(message) = stash.messages.pop_front() {
                    message.discard(&self.account, &self.shared.replies);
                }
            }
            let head = *queue.head.get_mut();
            let tail = *queue.tail.get_mut() & TAIL_POSITION;
            // Whatever was still queued leaves the scheduler-wide gauge with us.
            let still_queued = tail.saturating_sub(*queue.popped.get_mut());
            self.shared.gauge.add(-(still_queued as i64));
            let cur = *queue.first_chunk.get_mut();
            let spare = *queue.spare_chunk.get_mut();
            (head, tail, cur, spare)
        };
        for pos in head..tail {
            // SAFETY: `&mut self` grants exclusive access during `Drop`; every chunk
            // reachable from `first_chunk` is owned by this mailbox and valid until freed.
            unsafe {
                while !cur.is_null() && pos >= (*cur).base + MAILBOX_CHUNK_SIZE {
                    let next = *(*cur).next.get_mut();
                    self.free_chunk(cur);
                    cur = next;
                }
                if cur.is_null() {
                    break;
                }
                let off = pos & MAILBOX_CHUNK_MASK;
                if *(*cur).ready[off].get_mut() != 0 {
                    let message = (*(*cur).slots[off].get()).assume_init_read();
                    message.discard(&self.account, &self.shared.replies);
                }
            }
        }
        while !cur.is_null() {
            // SAFETY: Exclusive drop walks and frees each remaining chunk once.
            let next = unsafe { *(*cur).next.get_mut() };
            self.free_chunk(cur);
            cur = next;
        }
        if !spare.is_null() {
            #[cfg(feature = "transfer-probe")]
            crate::scheduler::pool_probe::record_chunk_release_spare();
            self.free_chunk(spare);
        }
        debug_assert_eq!(self.queue().chunk_tokens.load(Ordering::Relaxed), 0);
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
        image: Option<DetachedProcess>,
        template_state: Option<i64>,
        committed_state: Option<i64>,
        prefetch_limit: usize,
        heap_records: Option<std::num::NonZeroU16>,
        actor_charge_bytes: u32,
    ) -> Self {
        debug_assert_eq!(pid.scheduler, shared.scheduler_id);
        let mut exec = match image {
            Some(image) => ActorExecState::new(image, committed_state),
            None => ActorExecState::new_with_template(
                template_state.expect("template heap requires initial state"),
                committed_state,
            ),
        };
        let manifest = module.manifest();
        if template_state.is_none()
            && manifest.init_parameters.is_empty()
            && manifest.supervisor.is_none()
            && let Ok(layouts) = module.shared_aot_layouts()
        {
            exec.try_cache_init_template(&layouts);
        }
        Self {
            inner: Arc::new(SharedMailboxInner {
                active: crate::compact_ptr::AtomicOnceBox::empty(),
                actor_charge_bytes,
                slot: pid.slot,
                generation: pid.generation,
                account,
                shared,
                active_or_queued: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                has_scheduled_timer: AtomicBool::new(false),
                ready_at_us: AtomicU32::new(0),
                next_ready: AtomicPtr::new(std::ptr::null_mut()),
                module,
                exec_locked: locks::WordLock::new(),
                live_execution_locked: locks::WordLock::new(),
                prefetch_limit: u8::try_from(prefetch_limit).expect("prefetch limit fits in u8"),
                heap_records,
                exec: UnsafeCell::new(exec),
            }),
        }
    }

    #[inline]
    pub(super) fn exec_lock(&self) -> ActorExecGuard<'_> {
        self.inner.exec_locked.lock();
        ActorExecGuard { inner: &self.inner }
    }

    pub(super) fn set_live_execution(&self, snapshot: Option<ExecutionSnapshot>) {
        let queue = self.inner.queue();
        self.inner.live_execution_locked.lock();
        // SAFETY: `live_execution_locked` grants exclusive access to `queue.live_execution`.
        unsafe {
            let slot = &mut *queue.live_execution.get();
            match (slot, snapshot) {
                (Some(boxed), Some(snap)) => **boxed = snap,
                (slot, Some(snap)) => *slot = Some(Box::new(snap)),
                (slot, None) => *slot = None,
            }
        }
        self.inner.live_execution_locked.unlock();
    }

    pub(super) fn live_execution(&self) -> Option<ExecutionSnapshot> {
        let queue = self.inner.active_queue()?;
        self.inner.live_execution_locked.lock();
        // SAFETY: `live_execution_locked` grants exclusive access to `queue.live_execution`.
        let snapshot = unsafe { (*queue.live_execution.get()).as_deref().copied() };
        self.inner.live_execution_locked.unlock();
        snapshot
    }

    /// Messages enqueued and not yet handed out for execution: published
    /// entries, entries the owner moved into its private stash, and slots a
    /// producer has reserved but not yet published (a conservative count while
    /// a producer sits between its CAS and slot publish). Two monotonic
    /// counters, one load each; `popped` never exceeds `tail`.
    #[inline]
    pub(super) fn queued(&self) -> usize {
        let Some(queue) = self.inner.active_queue() else {
            return 0;
        };
        let popped = queue.popped.load(Ordering::Acquire);
        (queue.tail.load(Ordering::Acquire) & TAIL_POSITION).saturating_sub(popped)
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
            exec.drop_image_heap(&self.inner.account, &self.inner.module)
        };
        drop(dropped_heap);
        if self.inner.active_queue().is_none() {
            return;
        }
        let queue = self.inner.queue();
        // SAFETY: `retire_clear` runs with exclusive consumer ownership (no active worker).
        unsafe {
            if let Some(mut stash) = (*queue.stash.get()).take() {
                while let Some(message) = stash.messages.pop_front() {
                    message.discard(&self.inner.account, &self.inner.shared.replies);
                }
            }
        }
        // Wait out any in-flight boundary chunk installation so `tail` reflects linked chunks.
        let mut backoff = locks::Backoff::new();
        let tail = loop {
            let raw = queue.tail.load(Ordering::Acquire);
            if (raw & TAIL_LOCK_BIT) == 0 {
                break raw & TAIL_POSITION;
            }
            backoff.snooze();
        };
        let mut drained = Vec::new();
        // SAFETY: Exclusive consumer owns `head` and `ensure_head_chunk`; each `pos < tail`
        // is read once after `ready[off]` publishes with `Acquire`.
        unsafe {
            let head = *queue.head.get();
            let _ = drained.try_reserve_exact(tail.saturating_sub(head));
            for pos in head..tail {
                let chunk = self.ensure_head_chunk(pos);
                let off = pos & MAILBOX_CHUNK_MASK;
                let mut slot_backoff = locks::Backoff::new();
                while (*chunk).ready[off].load(Ordering::Acquire) == 0 {
                    slot_backoff.snooze();
                }
                drained.push((*(*chunk).slots[off].get()).assume_init_read());
            }
            *queue.head.get() = tail;
        }
        let still_queued = tail.saturating_sub(queue.popped.load(Ordering::Relaxed));
        queue.popped.store(tail, Ordering::Release);
        self.inner.shared.gauge.add(-(still_queued as i64));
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
        self.inner.active_queue().is_none_or(|queue| {
            (queue.tail.load(Ordering::Acquire) & TAIL_POSITION)
                == queue.popped.load(Ordering::Relaxed)
        })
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
        // Reclaim burst-grown stash backing and cached spare chunk while holding
        // exclusive consumer ownership before publishing `active_or_queued = false`.
        // SAFETY: Caller holds exclusive consumer ownership of `stash`.
        unsafe {
            let stash = &mut *self.inner.queue().stash.get();
            if stash.as_deref().is_some_and(|buf| buf.messages.is_empty()) {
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
        if self.inner.tail_pos_seqcst() != self.inner.queue().popped.load(Ordering::Relaxed) {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        false
    }

    /// Releases `active_or_queued` when the mailbox was claimed while idle
    /// without ever activating its queue, or falls back to the standard Dekker
    /// handoff if a concurrent producer activated the queue while we held it.
    #[inline]
    pub(super) fn release_active_direct_owner(&self) -> bool {
        if self.inner.active_queue().is_some() {
            return self.release_active_if_empty_owner(false);
        }
        if self.inner.stopping.load(Ordering::Acquire) {
            self.inner.active_or_queued.store(false, Ordering::Release);
            return false;
        }
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        if let Some(queue) = self.inner.active_queue()
            && (queue.tail.load(Ordering::SeqCst) & TAIL_POSITION)
                != queue.popped.load(Ordering::Relaxed)
        {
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
        let keep = tail != self.inner.queue().popped.load(Ordering::Relaxed)
            && !self.inner.stopping.load(Ordering::Acquire);
        if keep {
            self.inner.active_or_queued.store(true, Ordering::Release);
        }
        keep
    }
}

#[cfg(test)]
mod tests;
