use super::*;

pub const MAX_REACTOR_SHARDS: usize = 16;
pub const REACTOR_READY_QUEUE_CAP: usize = 64;
const REACTOR_WAITING: u8 = 0;
const REACTOR_ACTIVE: u8 = 1;
const REACTOR_NOTIFIED: u8 = 2;

#[cfg_attr(target_arch = "aarch64", repr(align(128)))]
#[cfg_attr(not(target_arch = "aarch64"), repr(align(64)))]
pub(super) struct ReactorWake {
    pub(super) fd: AtomicI32,
    pub(super) state: AtomicU8,
    pub(super) ready_lock: AtomicBool,
    pub(super) writes: AtomicU64,
    pub(super) writers: AtomicUsize,
    pub(super) ready_overflow: UnsafeCell<bool>,
    pub(super) ready_len: UnsafeCell<u8>,
    pub(super) ready_slots: UnsafeCell<[u16; REACTOR_READY_QUEUE_CAP]>,
}

// Safety: `ready_overflow`, `ready_len`, and `ready_slots` are only accessed
// while `ready_lock` is held with Acquire/Release ordering.
unsafe impl Send for ReactorWake {}
unsafe impl Sync for ReactorWake {}

impl ReactorWake {
    pub(super) fn new() -> Self {
        Self {
            fd: AtomicI32::new(-1),
            state: AtomicU8::new(REACTOR_WAITING),
            ready_lock: AtomicBool::new(false),
            writes: AtomicU64::new(0),
            writers: AtomicUsize::new(0),
            ready_overflow: UnsafeCell::new(false),
            ready_len: UnsafeCell::new(0),
            ready_slots: UnsafeCell::new([0; REACTOR_READY_QUEUE_CAP]),
        }
    }

    #[inline]
    fn lock_ready(&self) {
        if self
            .ready_lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        let mut backoff = crate::scheduler::locks::Backoff::new();
        loop {
            while self.ready_lock.load(Ordering::Relaxed) {
                backoff.snooze();
            }
            if self
                .ready_lock
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    #[inline]
    fn push_ready(&self, slot: u16) {
        self.lock_ready();
        unsafe {
            let len = *self.ready_len.get() as usize;
            if len < REACTOR_READY_QUEUE_CAP {
                (*self.ready_slots.get())[len] = slot;
                *self.ready_len.get() = (len + 1) as u8;
            } else {
                *self.ready_overflow.get() = true;
            }
        }
        self.ready_lock.store(false, Ordering::Release);
    }

    #[inline]
    fn drain_ready(&self, out: &mut [u16]) -> (usize, bool) {
        self.lock_ready();
        let (count, overflow) = unsafe {
            let len = *self.ready_len.get() as usize;
            let mut overflow = *self.ready_overflow.get();
            let take = len.min(out.len());
            if take < len {
                overflow = true;
            }
            if take > 0 {
                let src = (*self.ready_slots.get()).as_ptr();
                std::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), take);
            }
            *self.ready_len.get() = 0;
            *self.ready_overflow.get() = false;
            (take, overflow)
        };
        self.ready_lock.store(false, Ordering::Release);
        (count, overflow)
    }

    fn reset_ready(&self) {
        self.lock_ready();
        unsafe {
            *self.ready_len.get() = 0;
            *self.ready_overflow.get() = false;
        }
        self.ready_lock.store(false, Ordering::Release);
    }
}

impl ReplyTable {
    pub(crate) fn set_reactor_wake_fd_shard(&self, shard: usize, fd: i32) {
        if let Some(wake) = self.reactor_wakes.get(shard) {
            wake.reset_ready();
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

    #[cfg(unix)]
    #[inline]
    pub(crate) fn drain_ready_slots(&self, shard: usize, out: &mut [u16]) -> (usize, bool) {
        self.reactor_wakes
            .get(shard)
            .map_or((0, true), |wake| wake.drain_ready(out))
    }

    #[cfg(unix)]
    #[inline]
    pub(super) fn push_ready_and_notify(&self, shard: usize, index: usize) {
        if let Some(wake) = self.reactor_wakes.get(shard)
            && wake.fd.load(Ordering::Acquire) >= 0
        {
            wake.push_ready(index as u16);
        }
        self.notify_reactor_shard(shard);
    }

    #[inline]
    pub(super) fn notify_reactor_wake(&self, index: usize) {
        let shard = self.slots[index].reactor_shard.load(Ordering::Relaxed) as usize;
        #[cfg(unix)]
        self.push_ready_and_notify(shard, index);
        #[cfg(not(unix))]
        let _ = shard;
    }
}
