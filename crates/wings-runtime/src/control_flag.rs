use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use wings_abi::CONTROL_YIELD_REQUESTED;

use crate::{Reservation, ResourceAccount, Resources};

const MULTI_MIRROR_TAG: usize = 1;
const LOCK_BIT: usize = 1usize << (usize::BITS - 1);
const TAG_MASK: usize = 3;
const PTR_MASK: usize = !(TAG_MASK | LOCK_BIT);

#[derive(Default)]
pub(crate) struct FlagWord {
    /// Tagged pointer + MSB spin-lock bit:
    /// - MSB (`LOCK_BIT`): short spin-lock guarding mirror mutations/reads.
    /// - low bits `0`: no attached mirror (when `PTR_MASK == 0`).
    /// - `(addr | bit_tag)` with low bit `0`: single `&AtomicU32` mirror.
    /// - `(box_ptr | MULTI_MIRROR_TAG)`: owned `Box<Vec<(usize, u32)>>` of
    ///   attached mirrors for this `FlagWord`, avoiding any global mutex.
    mirror_ptr: AtomicUsize,
    value: AtomicU32,
    /// Immutable auxiliary 32-bit payload carried in the 4-byte tail padding of
    /// `FlagWord` (used by `AccountNode` for packed level/charge metadata).
    aux: u32,
}

impl Drop for FlagWord {
    fn drop(&mut self) {
        let packed = *self.mirror_ptr.get_mut() & !LOCK_BIT;
        if (packed & MULTI_MIRROR_TAG) != 0 {
            let ptr = (packed & PTR_MASK) as *mut Vec<(usize, u32)>;
            // Safety: `ptr` was created via `Box::into_raw` when transitioning
            // this `FlagWord` into multi-mirror mode.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}

impl FlagWord {
    #[inline]
    pub(crate) fn with_aux(aux: u32) -> Self {
        Self {
            mirror_ptr: AtomicUsize::new(0),
            value: AtomicU32::new(0),
            aux,
        }
    }

    #[inline]
    pub(crate) fn aux(&self) -> u32 {
        self.aux
    }

    #[inline]
    pub(crate) fn as_atomic(&self) -> &AtomicU32 {
        &self.value
    }

    #[inline]
    fn lock_guard(&self) -> FlagLockGuard<'_> {
        let mut spins = 0u32;
        let mut cur = self.mirror_ptr.load(Ordering::Relaxed);
        loop {
            if (cur & LOCK_BIT) == 0 {
                match self.mirror_ptr.compare_exchange_weak(
                    cur,
                    cur | LOCK_BIT,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return FlagLockGuard(&self.mirror_ptr),
                    Err(actual) => cur = actual,
                }
            } else {
                if spins < 32 {
                    spins += 1;
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
                cur = self.mirror_ptr.load(Ordering::Relaxed);
            }
        }
    }

    #[inline]
    fn load_locked(&self) -> usize {
        self.mirror_ptr.load(Ordering::Relaxed) & !LOCK_BIT
    }

    #[inline]
    fn store_locked(&self, packed: usize) {
        debug_assert_eq!(packed & LOCK_BIT, 0);
        self.mirror_ptr.store(packed | LOCK_BIT, Ordering::Relaxed);
    }

    pub(crate) fn signal(&self, bit: u32) {
        let _guard = self.lock_guard();
        self.value.store(1, Ordering::SeqCst);
        let packed = self.load_locked();
        if packed == 0 {
            return;
        }
        if (packed & MULTI_MIRROR_TAG) != 0 {
            // SAFETY: `_guard` holds `LOCK_BIT`; `MULTI_MIRROR_TAG` identifies a live boxed `Vec`
            // whose entries are valid `&AtomicU32` targets that cannot detach while `LOCK_BIT` is held.
            unsafe {
                let list = &*((packed & PTR_MASK) as *const Vec<(usize, u32)>);
                for &(target, mask) in list.iter() {
                    (&*(target as *const AtomicU32)).fetch_or(mask, Ordering::Release);
                }
            }
        } else {
            let ptr = (packed & PTR_MASK) as *const AtomicU32;
            // SAFETY: `_guard` holds `LOCK_BIT`, preventing the attached `AtomicU32` from detaching.
            unsafe { &*ptr }.fetch_or(bit, Ordering::Release);
        }
    }

    pub(crate) fn swap_clear(&self, bit: u32) -> u32 {
        let _guard = self.lock_guard();
        let prev = self.value.swap(0, Ordering::AcqRel);
        let packed = self.load_locked();
        if (packed & MULTI_MIRROR_TAG) != 0 {
            // SAFETY: `_guard` holds `LOCK_BIT`, guaranteeing the boxed mirror `Vec` and its targets are live.
            unsafe {
                let list = &*((packed & PTR_MASK) as *const Vec<(usize, u32)>);
                for &(target, mask) in list.iter() {
                    (&*(target as *const AtomicU32)).fetch_and(!mask, Ordering::Release);
                }
            }
        } else if packed != 0 {
            let ptr = (packed & PTR_MASK) as *const AtomicU32;
            // SAFETY: `_guard` holds `LOCK_BIT`, preventing the attached `AtomicU32` from detaching.
            unsafe { &*ptr }.fetch_and(!bit, Ordering::Release);
        }
        prev
    }

    fn attach(&self, target: &AtomicU32, bit: u32) {
        let target_addr = std::ptr::from_ref(target) as usize;
        debug_assert_eq!(target_addr & (TAG_MASK | LOCK_BIT), 0);
        let tag = if bit == CONTROL_YIELD_REQUESTED { 2 } else { 0 };
        // Uncontended single-mirror fast path: CAS `0 -> (target_addr | tag)`
        // with `SeqCst` so `signal()`'s `SeqCst` store/load cannot miss this
        // mirror (Dekker ordering), avoiding lock acquire + unlock (2 RMWs -> 1).
        if self
            .mirror_ptr
            .compare_exchange(0, target_addr | tag, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            if self.value.load(Ordering::SeqCst) != 0 {
                target.fetch_or(bit, Ordering::Release);
            }
            return;
        }
        let _guard = self.lock_guard();
        let cur = self.load_locked();
        if cur == 0 {
            self.store_locked(target_addr | tag);
        } else if (cur & MULTI_MIRROR_TAG) != 0 {
            // SAFETY: `_guard` holds `LOCK_BIT` exclusively; `cur & PTR_MASK` is the owned boxed `Vec`.
            let list = unsafe { &mut *((cur & PTR_MASK) as *mut Vec<(usize, u32)>) };
            list.push((target_addr, bit));
        } else {
            let prev_addr = cur & PTR_MASK;
            let prev_bit = if (cur & 2) != 0 {
                CONTROL_YIELD_REQUESTED
            } else {
                wings_abi::CONTROL_CANCELLED
            };
            let boxed = Box::new(vec![(prev_addr, prev_bit), (target_addr, bit)]);
            let raw = Box::into_raw(boxed) as usize;
            debug_assert_eq!(raw & (TAG_MASK | LOCK_BIT), 0);
            self.store_locked(raw | MULTI_MIRROR_TAG);
        }
        if self.value.load(Ordering::SeqCst) != 0 {
            target.fetch_or(bit, Ordering::Release);
        }
    }

    fn detach(&self, target: *const AtomicU32) {
        let target_addr = target as usize;
        // Uncontended single-mirror fast path: CAS `(target_addr | tag) -> 0`
        // in one atomic RMW. Because `LOCK_BIT == 0` in the expected value,
        // this CAS fails whenever `signal()`/`swap_clear()` holds `LOCK_BIT`,
        // ensuring `target` cannot be freed while `signal()` dereferences it.
        let cur = self.mirror_ptr.load(Ordering::Relaxed);
        if (cur & (LOCK_BIT | MULTI_MIRROR_TAG)) == 0
            && (cur & PTR_MASK) == target_addr
            && self
                .mirror_ptr
                .compare_exchange(cur, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return;
        }
        let _guard = self.lock_guard();
        let cur = self.load_locked();
        if cur == 0 {
            return;
        }
        if (cur & MULTI_MIRROR_TAG) == 0 {
            if (cur & PTR_MASK) == target_addr {
                self.store_locked(0);
            }
        } else {
            let list_ptr = (cur & PTR_MASK) as *mut Vec<(usize, u32)>;
            // SAFETY: `_guard` holds `LOCK_BIT` exclusively; `list_ptr` is the owned boxed `Vec`.
            let list = unsafe { &mut *list_ptr };
            if let Some(pos) = list.iter().position(|&(t, _)| t == target_addr) {
                list.swap_remove(pos);
            }
            if list.is_empty() {
                self.store_locked(0);
                // SAFETY: `mirror_ptr` was cleared to 0 under `LOCK_BIT`; reclaim the boxed `Vec`.
                unsafe {
                    drop(Box::from_raw(list_ptr));
                }
            } else if list.len() == 1 {
                let (only_addr, only_bit) = list[0];
                let tag = if only_bit == CONTROL_YIELD_REQUESTED {
                    2
                } else {
                    0
                };
                self.store_locked(only_addr | tag);
                // SAFETY: `mirror_ptr` was replaced with the single mirror under `LOCK_BIT`; reclaim `list_ptr`.
                unsafe {
                    drop(Box::from_raw(list_ptr));
                }
            }
        }
    }
}

struct FlagLockGuard<'a>(&'a AtomicUsize);

impl Drop for FlagLockGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.fetch_and(!LOCK_BIT, Ordering::Release);
    }
}

pub(crate) struct ControlMirrorGuard<'a> {
    cancel: *const FlagWord,
    yield_req: *const FlagWord,
    target: &'a AtomicU32,
}

impl<'a> ControlMirrorGuard<'a> {
    #[inline]
    pub(crate) fn bind(
        cancel: &'a ControlFlag,
        yield_req: &'a ControlFlag,
        target: &'a AtomicU32,
    ) -> Self {
        // SAFETY: `cancel` and `yield_req` outlive `'a` and therefore outlive the returned guard.
        unsafe { Self::bind_raw(cancel.word_ptr(), yield_req.word_ptr(), target) }
    }

    #[inline]
    pub(crate) unsafe fn bind_raw(
        cancel: *const FlagWord,
        yield_req: *const FlagWord,
        target: &'a AtomicU32,
    ) -> Self {
        // SAFETY: Caller guarantees `cancel` and `yield_req` remain valid until this guard drops.
        unsafe {
            (*cancel).attach(target, wings_abi::CONTROL_CANCELLED);
            (*yield_req).attach(target, CONTROL_YIELD_REQUESTED);
        }
        Self {
            cancel,
            yield_req,
            target,
        }
    }
}

impl Drop for ControlMirrorGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        let target_ptr = std::ptr::from_ref(self.target);
        // SAFETY: `bind_raw`'s caller guarantees `cancel` and `yield_req` stay live through `Drop`.
        unsafe {
            (*self.yield_req).detach(target_ptr);
            (*self.cancel).detach(target_ptr);
        }
    }
}

#[derive(Default)]
pub(crate) struct UnaccountedFlag(FlagWord);

#[derive(Clone)]
pub(crate) enum ControlFlag {
    Unaccounted(Arc<UnaccountedFlag>),
    Accounted(Arc<AccountedFlag>),
    /// Scheduler-owned cancellation sharing the actor account's allocation.
    Actor(ResourceAccount),
}

pub(crate) struct AccountedFlag {
    word: FlagWord,
    _charge: Reservation,
}

impl Default for ControlFlag {
    fn default() -> Self {
        Self::Unaccounted(Arc::default())
    }
}

impl ControlFlag {
    pub(crate) const BYTES: u64 =
        (std::mem::size_of::<AccountedFlag>() + 2 * std::mem::size_of::<usize>()) as u64;
    #[cfg(test)]
    pub(crate) const UNACCOUNTED_BYTES: usize =
        std::mem::size_of::<UnaccountedFlag>() + 2 * std::mem::size_of::<usize>();

    pub(crate) fn new_accounted(account: &ResourceAccount) -> Result<Self, String> {
        let charge = account.reserve(Resources {
            bytes: Self::BYTES,
            ..Resources::default()
        })?;
        Ok(Self::Accounted(Arc::new(AccountedFlag {
            word: FlagWord::default(),
            _charge: charge,
        })))
    }

    #[inline]
    pub(crate) fn actor_cancellation(account: &ResourceAccount) -> Self {
        Self::Actor(account.clone())
    }

    #[inline]
    pub(crate) fn word(&self) -> &FlagWord {
        match self {
            Self::Unaccounted(flag) => &flag.0,
            Self::Accounted(flag) => &flag.word,
            Self::Actor(account) => account.cancellation_word(),
        }
    }

    #[inline]
    pub(crate) fn word_ptr(&self) -> *const FlagWord {
        std::ptr::from_ref(self.word())
    }

    #[inline]
    pub(crate) fn signal(&self, bit: u32) {
        self.word().signal(bit);
    }

    #[inline]
    pub(crate) fn swap_clear(&self, bit: u32) -> u32 {
        self.word().swap_clear(bit)
    }
}

impl Deref for ControlFlag {
    type Target = AtomicU32;

    fn deref(&self) -> &Self::Target {
        &self.word().value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancellationToken, PreemptionToken};

    fn bytes(amount: u64) -> Resources {
        Resources {
            bytes: amount,
            ..Resources::default()
        }
    }

    #[test]
    fn shared_flag_cost_includes_storage_and_arc_headers() {
        assert_eq!(
            ControlFlag::BYTES as usize,
            std::mem::size_of::<AccountedFlag>() + 2 * std::mem::size_of::<usize>()
        );
        assert!(ControlFlag::BYTES as usize >= ControlFlag::UNACCOUNTED_BYTES);
        assert_eq!(
            std::mem::align_of::<AccountedFlag>(),
            std::mem::align_of::<usize>()
        );
    }

    #[test]
    fn admission_at_each_level_checks_exact_cost_and_rolls_back() {
        for cancelled in [false, true] {
            for restricted in 0..3 {
                for remaining in [0, ControlFlag::BYTES - 1, ControlFlag::BYTES] {
                    let limits = bytes(1 << 20);
                    let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
                    let baseline = runtime.used();
                    let tenant = runtime.tenant_accounted(bytes(1 << 19)).unwrap();
                    let account = tenant.process_accounted(bytes(1 << 18)).unwrap();
                    let accounts = [&account, &tenant, &runtime];
                    let owner = accounts[restricted];
                    let fill = owner
                        .reserve(bytes(owner.limit().bytes - owner.used().bytes - remaining))
                        .unwrap();
                    let before = accounts.map(ResourceAccount::used);
                    if cancelled {
                        let result = CancellationToken::new_accounted(&account);
                        assert_eq!(result.is_ok(), remaining == ControlFlag::BYTES);
                        if let Ok(token) = result {
                            let cloned = token.clone();
                            cloned.cancel();
                            assert_eq!(token.flag.load(Ordering::SeqCst), 1);
                            assert_eq!(owner.used().bytes, owner.limit().bytes);
                        }
                    } else {
                        let result = PreemptionToken::new_accounted(&account);
                        assert_eq!(result.is_ok(), remaining == ControlFlag::BYTES);
                        if let Ok(token) = result {
                            let cloned = token.clone();
                            cloned.request();
                            assert_eq!(token.flag.load(Ordering::SeqCst), 1);
                            assert_eq!(token.observation(), None);
                            assert_eq!(owner.used().bytes, owner.limit().bytes);
                        }
                    }
                    assert_eq!(accounts.map(ResourceAccount::used), before);
                    drop(fill);
                    drop((account, tenant));
                    assert_eq!(runtime.used(), baseline);
                }
            }
        }
    }

    #[test]
    fn clones_retain_accounted_flags_until_cross_thread_final_release() {
        let limits = bytes(1 << 20);
        let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
        let baseline = runtime.used();
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let cancellation = CancellationToken::new_accounted(&account).unwrap();
        let preemption = PreemptionToken::new_accounted(&account).unwrap();
        let cancelled = cancellation.clone();
        let yielded = preemption.clone();
        let charged = runtime.used();
        assert_eq!(account.used(), bytes(2 * ControlFlag::BYTES));
        drop((cancellation, preemption, account, tenant));
        assert_eq!(runtime.used(), charged);
        std::thread::spawn(move || {
            cancelled.cancel();
            yielded.request();
            assert_eq!(cancelled.flag.load(Ordering::SeqCst), 1);
            assert_eq!(yielded.flag.load(Ordering::SeqCst), 1);
        })
        .join()
        .unwrap();
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn actor_cancellation_shares_the_account_node_allocation() {
        let limits = bytes(1 << 20);
        let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let baseline = runtime.used();
        let account = tenant.process_accounted(limits).unwrap();
        let charged = runtime.used();
        assert!(charged.bytes > baseline.bytes);

        let token = CancellationToken::actor_cancellation(&account);
        assert_eq!(account.used(), Resources::default());
        token.cancel();
        assert_eq!(token.flag.load(Ordering::SeqCst), 1);
        drop(account);
        assert_eq!(runtime.used(), charged);
        drop(token);
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn mirror_guard_combines_cancel_and_yield_bits_and_supports_multi_bind() {
        let cancel = CancellationToken::default();
        let preempt = PreemptionToken::default();
        let word_a = AtomicU32::new(0);
        let word_b = AtomicU32::new(0);
        let g_a = ControlMirrorGuard::bind(&cancel.flag, &preempt.flag, &word_a);
        let g_b = ControlMirrorGuard::bind(&cancel.flag, &preempt.flag, &word_b);

        preempt.request();
        assert_eq!(word_a.load(Ordering::Acquire), CONTROL_YIELD_REQUESTED);
        assert_eq!(word_b.load(Ordering::Acquire), CONTROL_YIELD_REQUESTED);

        cancel.cancel();
        let both = wings_abi::CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED;
        assert_eq!(word_a.load(Ordering::Acquire), both);
        assert_eq!(word_b.load(Ordering::Acquire), both);

        // Clearing preemption leaves cancellation bit intact!
        preempt.clear();
        assert_eq!(word_a.load(Ordering::Acquire), wings_abi::CONTROL_CANCELLED);
        assert_eq!(word_b.load(Ordering::Acquire), wings_abi::CONTROL_CANCELLED);

        drop((g_a, g_b));
    }
}
