mod claim;
mod forward;
mod handle;
mod trace;

use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering,
};
use std::thread::Thread;
use std::time::{Duration, Instant};

use wings_abi::ValueType;

use crate::lazy_table::RequestTable;
use crate::request_trace::RequestTrace;
use crate::{RequestOutcome, Reservation, ResourceAccount, Resources};

const MAX_BITMAP_SLOTS: usize = wings_abi::MAX_REQUEST_SLOTS as usize;

const PHASE_PENDING: u8 = 0;
const PHASE_SCALAR_WRITING: u8 = 1;
const PHASE_SCALAR_READY: u8 = 2;
const PHASE_SLOW_PENDING: u8 = 3;
const PHASE_SLOW_READY: u8 = 4;

#[inline]
fn pack_generation_phase(generation: u32, phase: u8) -> u64 {
    (u64::from(generation) << 32) | u64::from(phase)
}

#[inline]
fn unpack_generation_phase(packed: u64) -> (u32, u8) {
    ((packed >> 32) as u32, packed as u8)
}

pub struct IngressRequest {
    table: Arc<ReplyTable>,
    reply_type: ValueType,
    slot: usize,
    generation: u32,
    active: bool,
    deadline: Instant,
}

pub(crate) struct ReplyPublisher<'table> {
    table: &'table ReplyTable,
    generation: u32,
    slot: u16,
}

const _: () = assert!(std::mem::size_of::<ReplyPublisher>() == 16);

#[repr(align(64))]
struct AlignedWord(AtomicU64);

impl Deref for AlignedWord {
    type Target = AtomicU64;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub const MAX_REACTOR_SHARDS: usize = 16;
const REACTOR_WAITING: u8 = 0;
const REACTOR_ACTIVE: u8 = 1;
const REACTOR_NOTIFIED: u8 = 2;

#[cfg_attr(target_arch = "aarch64", repr(align(128)))]
#[cfg_attr(not(target_arch = "aarch64"), repr(align(64)))]
struct ReactorWake {
    fd: AtomicI32,
    state: AtomicU8,
    writes: AtomicU64,
    writers: AtomicUsize,
}

pub(crate) struct ReplyTable {
    slots: RequestTable<ReplySlot>,
    free: Box<[AlignedWord]>,
    #[cfg(unix)]
    reactor_wakes: [ReactorWake; MAX_REACTOR_SHARDS],
    account: ResourceAccount,
    epoch: Instant,
    request_trace: Option<Arc<RequestTrace>>,
    _charge: Reservation,
}

#[repr(align(64))]
struct ReplySlot {
    locked: AtomicBool,
    /// Packed `(generation << 32) | phase` word: publishers validate and
    /// transition both atomically, so a stale-generation completion can never
    /// pass a phase check against a reused slot. `phase` must never be written
    /// outside this word.
    gen_phase: AtomicU64,
    has_waiter: AtomicBool,
    #[cfg(unix)]
    reactor_shard: AtomicU8,
    scalar_value: AtomicI64,
    /// Request deadline as nanoseconds since `ReplyTable::epoch`; atomic so a
    /// reused slot's initialization can never race a lagging publisher's read
    /// (the previous `UnsafeCell<Instant>` was a cross-generation data race).
    deadline_ns: AtomicU64,
    state: UnsafeCell<SlotState>,
}

// Safety: `SlotState` is only accessed while `locked` is held with Acquire/Release ordering,
// and `SlotState` (`u64` + `Option<Pending>` + `Option<Thread>`) is `Send`.
unsafe impl Send for ReplySlot {}
unsafe impl Sync for ReplySlot {}

struct SlotState {
    generation: u32,
    pending: Option<Pending>,
    waiter: Option<Thread>,
}

struct SlotGuard<'slot> {
    slot: &'slot ReplySlot,
}

impl Deref for SlotGuard<'_> {
    type Target = SlotState;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.slot.state.get() }
    }
}

impl DerefMut for SlotGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.slot.state.get() }
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.slot.locked.store(false, Ordering::Release);
    }
}

impl ReplySlot {
    #[inline]
    fn is_ready(&self, ordering: Ordering) -> bool {
        let (_, phase) = unpack_generation_phase(self.gen_phase.load(ordering));
        phase == PHASE_SCALAR_READY || phase == PHASE_SLOW_READY
    }

    fn lock(&self) -> SlotGuard<'_> {
        if self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return SlotGuard { slot: self };
        }
        let mut backoff = crate::scheduler::locks::Backoff::new();
        loop {
            while self.locked.load(Ordering::Relaxed) {
                backoff.snooze();
            }
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return SlotGuard { slot: self };
            }
        }
    }
}

struct Pending {
    deadline: Instant,
    outcome: Option<RequestOutcome>,
    forward: Option<forward::Forward>,
    deferred: Option<crate::scheduler::DeferredCancel>,
    caller: bool,
    publisher: bool,
    charge: Reservation,
}

static NEXT_REPLY_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static REPLY_SHARD: Cell<usize> = Cell::new(NEXT_REPLY_SHARD.fetch_add(1, Ordering::Relaxed));
}

#[inline]
fn thread_reply_shard() -> usize {
    REPLY_SHARD.with(Cell::get)
}

impl ReplyTable {
    #[cfg(test)]
    pub(crate) fn new(account: &ResourceAccount, capacity: usize) -> Result<Arc<Self>, String> {
        Self::new_with_trace(account, capacity, None)
    }

    pub(crate) fn new_with_trace(
        account: &ResourceAccount,
        capacity: usize,
        trace_config: Option<crate::RequestTraceConfig>,
    ) -> Result<Arc<Self>, String> {
        if capacity > MAX_BITMAP_SLOTS {
            return Err(format!(
                "ingress result capacity exceeds {MAX_BITMAP_SLOTS} slots"
            ));
        }
        let words = capacity.div_ceil(64).max(1);
        let charge = account.reserve(Resources {
            bytes: (std::mem::size_of::<Self>()
                + RequestTable::<ReplySlot>::directory_bytes(capacity)
                + words * std::mem::size_of::<AlignedWord>()
                + 128usize.max(crate::native_sync::shared_bytes(1, 1))) as u64,
            ..Resources::default()
        })?;
        let slots = RequestTable::new(account, capacity, || ReplySlot {
            locked: AtomicBool::new(false),
            gen_phase: AtomicU64::new(pack_generation_phase(1, PHASE_PENDING)),
            has_waiter: AtomicBool::new(false),
            #[cfg(unix)]
            reactor_shard: AtomicU8::new(0),
            scalar_value: AtomicI64::new(0),
            deadline_ns: AtomicU64::new(0),
            state: UnsafeCell::new(SlotState {
                generation: 1,
                pending: None,
                waiter: None,
            }),
        })?;
        let mut free = Vec::new();
        free.try_reserve_exact(words)
            .map_err(|_| "ingress result free bitmap allocation failed")?;
        for word_index in 0..words {
            let start = word_index * 64;
            let count = capacity.saturating_sub(start).min(64);
            let bits = if count == 64 {
                u64::MAX
            } else if count == 0 {
                0
            } else {
                (1u64 << count) - 1
            };
            free.push(AlignedWord(AtomicU64::new(bits)));
        }
        let request_trace = trace_config
            .map(|config| RequestTrace::new(account, capacity, config))
            .transpose()?;
        Ok(Arc::new(Self {
            slots,
            free: free.into_boxed_slice(),
            #[cfg(unix)]
            reactor_wakes: std::array::from_fn(|_| ReactorWake {
                fd: AtomicI32::new(-1),
                state: AtomicU8::new(REACTOR_WAITING),
                writes: AtomicU64::new(0),
                writers: AtomicUsize::new(0),
            }),
            account: account.clone(),
            epoch: Instant::now(),
            request_trace,
            _charge: charge,
        }))
    }

    #[cold]
    fn wake_slot_waiter(&self, index: usize) {
        let slot_ref = &self.slots[index];
        let thread = {
            let mut slot = slot_ref.lock();
            slot_ref.has_waiter.store(false, Ordering::Release);
            slot.waiter.take()
        };
        if let Some(thread) = thread {
            thread.unpark();
        }
    }

    pub(crate) fn set_reactor_wake_fd_shard(&self, shard: usize, fd: i32) {
        if let Some(wake) = self.reactor_wakes.get(shard) {
            wake.state.store(REACTOR_WAITING, Ordering::Release);
            wake.fd.store(fd, Ordering::SeqCst);
            if fd < 0 {
                // A notifier that registered as a writer before this store
                // may still be writing to the descriptor the owner is about
                // to close. Wait for every in-flight writer to finish so the
                // close cannot race a write into a since-reused descriptor.
                while wake.writers.load(Ordering::SeqCst) != 0 {
                    std::hint::spin_loop();
                }
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn ack_reactor_wake_shard(&self, shard: usize) {
        if let Some(wake) = self.reactor_wakes.get(shard) {
            wake.state.swap(REACTOR_ACTIVE, Ordering::AcqRel);
        }
    }

    pub(crate) fn arm_reactor_wait(&self, shard: usize) -> bool {
        self.reactor_wakes.get(shard).is_some_and(|wake| {
            wake.state
                .compare_exchange(
                    REACTOR_ACTIVE,
                    REACTOR_WAITING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        })
    }

    pub(crate) fn wake_writes(&self) -> u64 {
        self.reactor_wakes
            .iter()
            .map(|wake| wake.writes.load(Ordering::Relaxed))
            .sum()
    }

    #[cfg(unix)]
    #[inline]
    pub(crate) fn notify_reactor_shard(&self, shard: usize) {
        if let Some(wake) = self.reactor_wakes.get(shard)
            && wake.fd.load(Ordering::Acquire) >= 0
            && wake.state.swap(REACTOR_NOTIFIED, Ordering::AcqRel) == REACTOR_WAITING
        {
            // Register as a writer and revalidate: teardown stores -1
            // before waiting for this counter to drain, so a writer that
            // still observes a live descriptor after the revalidation
            // provably finishes its write before the owner may close it.
            wake.writers.fetch_add(1, Ordering::SeqCst);
            let fd = wake.fd.load(Ordering::SeqCst);
            if fd >= 0 {
                let byte: u8 = 1;
                // SAFETY: the write end stays open until this counter drains; EAGAIN is ignored.
                loop {
                    if unsafe { libc::write(fd, std::ptr::from_ref(&byte).cast(), 1) } == 1 {
                        wake.writes.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                        break;
                    }
                }
            }
            wake.writers.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[inline]
    fn notify_reactor_wake(&self, index: usize) {
        self.notify_reactor_shard(self.slots[index].reactor_shard.load(Ordering::Relaxed) as usize);
    }

    #[inline]
    fn notify_slot_after_seqcst(&self, index: usize, shard: u8) {
        // Paired with the waiter's `has_waiter.store(true, SeqCst)` followed by
        // `phase.load(SeqCst)`: after a `SeqCst` phase store/CAS, a `SeqCst`
        // load of `has_waiter` completes the Dekker pair without an extra fence.
        if self.slots[index].has_waiter.load(Ordering::SeqCst) {
            self.wake_slot_waiter(index);
        }
        self.notify_reactor_shard(usize::from(shard));
    }

    #[inline]
    fn notify_slot(&self, index: usize) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.slots[index].has_waiter.load(Ordering::Relaxed) {
            self.wake_slot_waiter(index);
        }
        self.notify_reactor_wake(index);
    }

    #[cfg(test)]
    pub(crate) fn start(
        self: &Arc<Self>,
        deadline: Instant,
        account: &ResourceAccount,
        reply_type: ValueType,
    ) -> Result<(IngressRequest, ReplyPublisher<'_>), String> {
        self.start_on(deadline, account, reply_type, 0, None, None)
    }

    pub(crate) fn start_on(
        self: &Arc<Self>,
        deadline: Instant,
        account: &ResourceAccount,
        reply_type: ValueType,
        shard: u8,
        charge: Option<Reservation>,
        target: Option<(&crate::HandlerId, u64)>,
    ) -> Result<(IngressRequest, ReplyPublisher<'_>), String> {
        if !(self.account.same(account) || account.is_child_of(&self.account))
            || !reply_type.is_supported_reply()
        {
            return Err(
                "result table requires its owner or direct child and a supported reply".into(),
            );
        }
        debug_assert!(usize::from(shard) < MAX_REACTOR_SHARDS);
        let charge = match charge {
            Some(charge) => charge,
            None => account.reserve(Resources {
                requests: 1,
                ..Resources::default()
            })?,
        };
        debug_assert!(charge.account().same(account) && charge.amount().requests == 1);
        let mut charge = Some(charge);
        while let Some(index) = self.claim_free_slot()? {
            let slot_ref = &self.slots[index];
            // Exclusive ownership via the free bitmap: no caller or publisher
            // of this generation exists yet, but a lagging notifier of the
            // retired generation may still lock this slot — so the state write
            // is lock-guarded like every other access.
            let generation = {
                let mut slot = slot_ref.lock();
                if slot.generation == 0 {
                    // Generation 0 marks a slot retired permanently after u32
                    // wrap; it stays claimed and is never reused.
                    continue;
                }
                let generation = slot.generation;
                let Some(charge) = charge.take() else {
                    return Err("missing request admission charge".into());
                };
                slot.pending = Some(Pending {
                    deadline,
                    outcome: None,
                    forward: target.map(|(handler, max_steps)| forward::Forward::Lookup {
                        target: handler.clone(),
                        max_steps,
                    }),
                    deferred: None,
                    caller: true,
                    publisher: true,
                    charge,
                });
                generation
            };
            slot_ref
                .deadline_ns
                .store(self.encode_deadline(deadline), Ordering::Relaxed);
            #[cfg(unix)]
            slot_ref.reactor_shard.store(shard, Ordering::Relaxed);
            slot_ref.gen_phase.store(
                pack_generation_phase(generation, PHASE_PENDING),
                Ordering::Release,
            );
            return Ok((
                IngressRequest {
                    table: self.clone(),
                    reply_type,
                    slot: index,
                    generation,
                    active: true,
                    deadline,
                },
                ReplyPublisher {
                    table: self,
                    generation,
                    slot: index as u16,
                },
            ));
        }
        Err(crate::RuntimeError::RequestTableFull.into())
    }

    #[inline]
    pub(crate) fn complete(&self, slot: u16, generation: u32, outcome: RequestOutcome) {
        match outcome {
            RequestOutcome::Reply(value) => self.finish_scalar(slot as usize, generation, value),
            other => self.finish(slot as usize, generation, other),
        }
    }

    #[inline]
    pub(crate) fn abandon(&self, slot: u16, generation: u32) {
        self.finish(slot as usize, generation, RequestOutcome::Failed);
    }

    fn finish_scalar(&self, index: usize, generation: u32, value: i64) {
        let slot_ref = &self.slots[index];
        // The deadline gate is a pure fast-path hint. Claiming
        // `(generation, PHASE_PENDING) -> (generation, PHASE_SCALAR_WRITING)`
        // *before* touching `scalar_value` ensures a lagging publisher from a
        // retired generation can never overwrite a reused slot's reply value.
        if Instant::now() < self.decode_deadline(slot_ref.deadline_ns.load(Ordering::Relaxed)) {
            let expected = pack_generation_phase(generation, PHASE_PENDING);
            if slot_ref
                .gen_phase
                .compare_exchange(
                    expected,
                    pack_generation_phase(generation, PHASE_SCALAR_WRITING),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                let shard = slot_ref.reactor_shard.load(Ordering::Relaxed);
                slot_ref.scalar_value.store(value, Ordering::Relaxed);
                slot_ref.gen_phase.store(
                    pack_generation_phase(generation, PHASE_SCALAR_READY),
                    Ordering::SeqCst,
                );
                self.notify_slot_after_seqcst(index, shard);
                return;
            }
        }
        self.finish(index, generation, RequestOutcome::Reply(value));
    }

    #[inline]
    fn encode_deadline(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }

    #[inline]
    fn decode_deadline(&self, nanos: u64) -> Instant {
        self.epoch
            .checked_add(Duration::from_nanos(nanos))
            .unwrap_or(self.epoch)
    }

    fn finish(&self, index: usize, generation: u32, outcome: RequestOutcome) {
        let mut slot = self.slots[index].lock();
        if slot.generation != generation {
            return;
        }
        let Some(pending) = &mut slot.pending else {
            return;
        };
        if !pending.publisher {
            return;
        }
        if pending.outcome.is_none() {
            pending.outcome = Some(if Instant::now() >= pending.deadline {
                RequestOutcome::TimedOut
            } else {
                outcome
            });
        }
        pending.deferred = None;
        pending.publisher = false;
        let shard = self.slots[index].reactor_shard.load(Ordering::Relaxed);
        self.slots[index].gen_phase.store(
            pack_generation_phase(generation, PHASE_SLOW_READY),
            Ordering::Release,
        );
        let thread = slot.waiter.take();
        self.slots[index].has_waiter.store(false, Ordering::Release);
        let (retired, reusable) = retire(&self.slots[index], &mut slot);
        drop(slot);
        if reusable {
            self.release_free_slot(index);
        }
        drop(retired);
        if let Some(thread) = thread {
            thread.unpark();
        }
        self.notify_reactor_shard(usize::from(shard));
    }
}

fn retire(slot_ref: &ReplySlot, slot: &mut SlotState) -> (Option<Reservation>, bool) {
    if slot
        .pending
        .as_ref()
        .is_some_and(|pending| !pending.caller && !pending.publisher)
    {
        let pending = slot.pending.take().expect("checked pending");
        debug_assert!(
            pending.deferred.is_none(),
            "ingress_requests::retire: retired request slot must not retain an active deferred cancel token"
        );
        debug_assert!(
            slot.waiter.is_none(),
            "ingress_requests::retire: retired request slot must not retain a parked waiter"
        );
        debug_assert!(
            !pending.caller && !pending.publisher,
            "ingress_requests::retire: both caller and publisher must be closed before retirement"
        );
        let charge = Some(pending.charge);
        slot.generation = slot.generation.checked_add(1).unwrap_or(0);
        // Publish the generation bump atomically in the packed word so
        // publisher-side compare-exchanges stop matching this generation at
        // the same instant the caller becomes able to reuse the slot.
        slot_ref.gen_phase.store(
            pack_generation_phase(slot.generation, PHASE_SLOW_READY),
            Ordering::Release,
        );
        (charge, slot.generation != 0)
    } else {
        (None, false)
    }
}

#[cfg(test)]
mod tests;
