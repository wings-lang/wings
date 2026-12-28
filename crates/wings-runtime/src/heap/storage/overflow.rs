mod compact;
mod pool;
mod probe;

pub use probe::OverflowSnapshot;
#[cfg(feature = "transfer-probe")]
pub use probe::events::{OverflowProbeStats, overflow_probe_stats};

use super::{
    FULL_OVERFLOW_COUNT, LARGE_OVERFLOW_BYTES, LARGE_OVERFLOW_COUNT, OVERFLOW_FIELD_BYTES,
    OverflowSlabKind, SMALL_OVERFLOW_BYTES, SMALL_OVERFLOW_COUNT, allocate_array, try_box,
};
use crate::ResourceAccount;
use pool::OverflowPool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlabClass {
    Small,
    Full,
    Large,
}

pub(crate) struct OverflowStorage {
    /// Tagged pointer (8-byte aligned allocations give 3 tag bits):
    /// - `0`: `Empty`
    /// - `ptr | 0`: `OneFull(Box<[u64; FULL_OVERFLOW_COUNT]>)` (48 B, 5..=8 fields)
    /// - `ptr | 1`: `Pool(Box<OverflowPool<FULL_OVERFLOW_COUNT>>)`
    /// - `ptr | 2`: `OneSmall(Box<[u64; SMALL_OVERFLOW_COUNT]>)` (16 B, 3..=4 fields)
    /// - `ptr | 3`: `OneLarge(Box<[u64; LARGE_OVERFLOW_COUNT]>)` (112 B, 9..=16 fields)
    /// - `ptr | 4`: `PoolLarge(Box<OverflowPool<LARGE_OVERFLOW_COUNT>>)`
    /// - `ptr | 5`: `PoolSmall(Box<OverflowPool<SMALL_OVERFLOW_COUNT>>)`
    ///
    /// Keeping `OverflowStorage` at 8 bytes avoids expanding `RecordHeap` /
    /// `AotHeap` while saving 32 B/actor on common 3–4 field `$State` records
    /// and preserving the 48 B slab for 5–8 field records.
    raw: usize,
}

const OVERFLOW_TAG_MASK: usize = 7;
const OVERFLOW_TAG_FULL: usize = 0;
const OVERFLOW_TAG_POOL: usize = 1;
const OVERFLOW_TAG_SMALL: usize = 2;
const OVERFLOW_TAG_LARGE: usize = 3;
const OVERFLOW_TAG_POOL_LARGE: usize = 4;
const OVERFLOW_TAG_POOL_SMALL: usize = 5;

const _: () = {
    assert!(std::mem::align_of::<[u64; SMALL_OVERFLOW_COUNT]>() >= 8);
    assert!(std::mem::align_of::<[u64; FULL_OVERFLOW_COUNT]>() >= 8);
    assert!(std::mem::align_of::<[u64; LARGE_OVERFLOW_COUNT]>() >= 8);
    assert!(std::mem::align_of::<OverflowPool<SMALL_OVERFLOW_COUNT>>() >= 8);
    assert!(std::mem::align_of::<OverflowPool<FULL_OVERFLOW_COUNT>>() >= 8);
    assert!(std::mem::align_of::<OverflowPool<LARGE_OVERFLOW_COUNT>>() >= 8);
};

// SAFETY: `OverflowStorage` exclusively owns the boxed `[u64; N]` or `OverflowPool<N>` in `raw`.
unsafe impl Send for OverflowStorage {}
// SAFETY: `OverflowStorage` exposes no interior mutability on its owned allocation.
unsafe impl Sync for OverflowStorage {}

impl Drop for OverflowStorage {
    fn drop(&mut self) {
        self.clear_without_refund();
    }
}

impl OverflowStorage {
    pub(in crate::heap) const EMPTY: Self = Self { raw: 0 };

    #[inline]
    fn clear_without_refund(&mut self) {
        let raw = std::mem::replace(&mut self.raw, 0);
        if raw == 0 {
            return;
        }
        let ptr = raw & !OVERFLOW_TAG_MASK;
        // SAFETY: `raw != 0` was stored via `Box::into_raw` with a tag matching its concrete type.
        unsafe {
            match raw & OVERFLOW_TAG_MASK {
                OVERFLOW_TAG_FULL => drop(Box::from_raw(ptr as *mut [u64; FULL_OVERFLOW_COUNT])),
                OVERFLOW_TAG_SMALL => drop(Box::from_raw(ptr as *mut [u64; SMALL_OVERFLOW_COUNT])),
                OVERFLOW_TAG_LARGE => drop(Box::from_raw(ptr as *mut [u64; LARGE_OVERFLOW_COUNT])),
                OVERFLOW_TAG_POOL => {
                    drop(Box::from_raw(ptr as *mut OverflowPool<FULL_OVERFLOW_COUNT>))
                }
                OVERFLOW_TAG_POOL_SMALL => drop(Box::from_raw(
                    ptr as *mut OverflowPool<SMALL_OVERFLOW_COUNT>,
                )),
                OVERFLOW_TAG_POOL_LARGE => drop(Box::from_raw(
                    ptr as *mut OverflowPool<LARGE_OVERFLOW_COUNT>,
                )),
                _ => unreachable!(),
            }
        }
    }

    #[inline]
    fn as_one<const N: usize>(&self, tag: usize) -> Option<&[u64; N]> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == tag).then(|| {
            // SAFETY: Non-zero `raw` with matching `tag` points to a live boxed `[u64; N]`.
            unsafe { &*((self.raw & !OVERFLOW_TAG_MASK) as *const [u64; N]) }
        })
    }

    #[inline]
    fn as_one_mut<const N: usize>(&mut self, tag: usize) -> Option<&mut [u64; N]> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == tag).then(|| {
            // SAFETY: `&mut self` grants exclusive access to the live boxed `[u64; N]`.
            unsafe { &mut *((self.raw & !OVERFLOW_TAG_MASK) as *mut [u64; N]) }
        })
    }

    #[inline]
    fn as_one_small(&self) -> Option<&[u64; SMALL_OVERFLOW_COUNT]> {
        self.as_one(OVERFLOW_TAG_SMALL)
    }

    #[inline]
    fn as_one_full(&self) -> Option<&[u64; FULL_OVERFLOW_COUNT]> {
        self.as_one(OVERFLOW_TAG_FULL)
    }

    #[inline]
    fn as_one_large(&self) -> Option<&[u64; LARGE_OVERFLOW_COUNT]> {
        self.as_one(OVERFLOW_TAG_LARGE)
    }

    #[inline]
    fn as_pool_ref<const N: usize>(&self, tag: usize) -> Option<&OverflowPool<N>> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == tag).then(|| {
            // SAFETY: Non-zero `raw` with matching `tag` points to a live boxed `OverflowPool<N>`.
            unsafe { &*((self.raw & !OVERFLOW_TAG_MASK) as *const OverflowPool<N>) }
        })
    }

    #[inline]
    fn as_pool_mut_ref<const N: usize>(&mut self, tag: usize) -> Option<&mut OverflowPool<N>> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == tag).then(|| {
            // SAFETY: `&mut self` grants exclusive access to the live boxed `OverflowPool<N>`.
            unsafe { &mut *((self.raw & !OVERFLOW_TAG_MASK) as *mut OverflowPool<N>) }
        })
    }

    #[inline]
    fn set_one<const N: usize>(&mut self, entry: Box<[u64; N]>, tag: usize) {
        self.clear_without_refund();
        let ptr = Box::into_raw(entry) as usize;
        debug_assert_eq!(ptr & OVERFLOW_TAG_MASK, 0);
        self.raw = ptr | tag;
    }

    #[inline]
    fn set_one_full(&mut self, entry: Box<[u64; FULL_OVERFLOW_COUNT]>) {
        self.set_one(entry, OVERFLOW_TAG_FULL);
    }

    #[inline]
    fn set_one_small(&mut self, entry: Box<[u64; SMALL_OVERFLOW_COUNT]>) {
        self.set_one(entry, OVERFLOW_TAG_SMALL);
    }

    #[inline]
    fn set_one_large(&mut self, entry: Box<[u64; LARGE_OVERFLOW_COUNT]>) {
        self.set_one(entry, OVERFLOW_TAG_LARGE);
    }

    #[inline]
    fn set_pool<const N: usize>(&mut self, pool: Box<OverflowPool<N>>, tag: usize) {
        self.clear_without_refund();
        let ptr = Box::into_raw(pool) as usize;
        debug_assert_eq!(ptr & OVERFLOW_TAG_MASK, 0);
        self.raw = ptr | tag;
    }

    #[inline]
    pub(in crate::heap) fn inline_single_slice(
        &self,
    ) -> Option<Option<(&[u64], OverflowSlabKind)>> {
        if self.raw == 0 {
            return Some(None);
        }
        if let Some(small) = self.as_one_small() {
            Some(Some((small, OverflowSlabKind::Small)))
        } else if let Some(full) = self.as_one_full() {
            Some(Some((full, OverflowSlabKind::Full)))
        } else if let Some(large) = self.as_one_large() {
            Some(Some((large, OverflowSlabKind::Large)))
        } else {
            None
        }
    }

    fn from_slice<const N: usize>(
        slice: &[u64],
        tag: usize,
        err: &'static str,
    ) -> Result<Self, &'static str> {
        if slice.len() != N {
            return Err(err);
        }
        let mut data = [0u64; N];
        data.copy_from_slice(slice);
        let ptr = Box::into_raw(try_box(data)?) as usize;
        debug_assert_eq!(ptr & OVERFLOW_TAG_MASK, 0);
        Ok(Self { raw: ptr | tag })
    }

    pub(in crate::heap) fn from_small_slice(slice: &[u64]) -> Result<Self, &'static str> {
        Self::from_slice::<SMALL_OVERFLOW_COUNT>(
            slice,
            OVERFLOW_TAG_SMALL,
            "invalid dormant small overflow",
        )
    }

    pub(in crate::heap) fn from_full_slice(slice: &[u64]) -> Result<Self, &'static str> {
        Self::from_slice::<FULL_OVERFLOW_COUNT>(
            slice,
            OVERFLOW_TAG_FULL,
            "invalid dormant full overflow",
        )
    }

    pub(in crate::heap) fn from_large_slice(slice: &[u64]) -> Result<Self, &'static str> {
        Self::from_slice::<LARGE_OVERFLOW_COUNT>(
            slice,
            OVERFLOW_TAG_LARGE,
            "invalid dormant large overflow",
        )
    }

    #[inline]
    pub(in crate::heap) fn charged_bytes(&self) -> u64 {
        if self.raw == 0 {
            0
        } else {
            match self.raw & OVERFLOW_TAG_MASK {
                OVERFLOW_TAG_FULL => OVERFLOW_FIELD_BYTES,
                OVERFLOW_TAG_SMALL => SMALL_OVERFLOW_BYTES,
                OVERFLOW_TAG_LARGE => LARGE_OVERFLOW_BYTES,
                OVERFLOW_TAG_POOL_SMALL => self
                    .as_pool_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
                    .unwrap()
                    .charged_bytes(),
                OVERFLOW_TAG_POOL => self
                    .as_pool_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                    .unwrap()
                    .charged_bytes(),
                OVERFLOW_TAG_POOL_LARGE => self
                    .as_pool_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                    .unwrap()
                    .charged_bytes(),
                _ => unreachable!(),
            }
        }
    }

    #[inline]
    pub(in crate::heap) fn has_spare(&self) -> bool {
        self.as_pool_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
            .is_some_and(|pool| pool.live_count() <= 1 || pool.has_spare())
            || self
                .as_pool_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                .is_some_and(|pool| pool.live_count() <= 1 || pool.has_spare())
            || self
                .as_pool_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                .is_some_and(|pool| pool.live_count() <= 1 || pool.has_spare())
    }

    #[inline]
    pub(in crate::heap) fn pool_live_count(&self) -> usize {
        self.as_pool_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
            .map_or(0, |pool| pool.live_count())
            + self
                .as_pool_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                .map_or(0, |pool| pool.live_count())
            + self
                .as_pool_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                .map_or(0, |pool| pool.live_count())
    }

    #[inline]
    pub(in crate::heap) fn get(&self, index: u32) -> &[u64] {
        if let Some(entry) = self.as_one_small() {
            debug_assert_eq!(index, 0);
            entry
        } else if let Some(entry) = self.as_one_full() {
            debug_assert_eq!(index, 0);
            entry
        } else if let Some(entry) = self.as_one_large() {
            debug_assert_eq!(index, 0);
            entry
        } else if let Some(pool) = self.as_pool_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
        {
            pool.get(index)
        } else if let Some(pool) = self.as_pool_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL) {
            pool.get(index)
        } else {
            self.as_pool_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                .expect("overflow pool initialized")
                .get(index)
        }
    }

    #[inline]
    pub(in crate::heap) fn get_mut(&mut self, index: u32) -> &mut [u64] {
        if self.raw != 0 {
            match self.raw & OVERFLOW_TAG_MASK {
                OVERFLOW_TAG_SMALL => {
                    debug_assert_eq!(index, 0);
                    return self
                        .as_one_mut::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_SMALL)
                        .unwrap();
                }
                OVERFLOW_TAG_FULL => {
                    debug_assert_eq!(index, 0);
                    return self
                        .as_one_mut::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_FULL)
                        .unwrap();
                }
                OVERFLOW_TAG_LARGE => {
                    debug_assert_eq!(index, 0);
                    return self
                        .as_one_mut::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_LARGE)
                        .unwrap();
                }
                OVERFLOW_TAG_POOL_SMALL => {
                    return self
                        .as_pool_mut_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
                        .expect("overflow pool initialized")
                        .get_mut(index);
                }
                OVERFLOW_TAG_POOL => {
                    return self
                        .as_pool_mut_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                        .expect("overflow pool initialized")
                        .get_mut(index);
                }
                OVERFLOW_TAG_POOL_LARGE => {
                    return self
                        .as_pool_mut_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                        .expect("overflow pool initialized")
                        .get_mut(index);
                }
                _ => unreachable!(),
            }
        }
        panic!("overflow storage empty");
    }

    #[inline]
    pub(in crate::heap) fn free_entry(&mut self, account: &ResourceAccount, index: u32) {
        if self.raw == 0 {
            return;
        }
        match self.raw & OVERFLOW_TAG_MASK {
            OVERFLOW_TAG_SMALL => {
                debug_assert_eq!(index, 0);
                self.clear_without_refund();
                account.refund_bytes(SMALL_OVERFLOW_BYTES);
            }
            OVERFLOW_TAG_FULL => {
                debug_assert_eq!(index, 0);
                self.clear_without_refund();
                account.refund_bytes(OVERFLOW_FIELD_BYTES);
            }
            OVERFLOW_TAG_LARGE => {
                debug_assert_eq!(index, 0);
                self.clear_without_refund();
                account.refund_bytes(LARGE_OVERFLOW_BYTES);
            }
            OVERFLOW_TAG_POOL_SMALL => {
                if let Some(pool) =
                    self.as_pool_mut_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
                {
                    pool.free_entry(index);
                }
            }
            OVERFLOW_TAG_POOL => {
                if let Some(pool) = self.as_pool_mut_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL) {
                    pool.free_entry(index);
                }
            }
            OVERFLOW_TAG_POOL_LARGE => {
                if let Some(pool) =
                    self.as_pool_mut_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                {
                    pool.free_entry(index);
                }
            }
            _ => unreachable!(),
        }
    }

    fn allocate_single(
        &mut self,
        account: &ResourceAccount,
        class: SlabClass,
    ) -> Result<u32, String> {
        match class {
            SlabClass::Small => {
                let charge = account.reserve_bytes(SMALL_OVERFLOW_BYTES)?;
                let entry = try_box([0u64; SMALL_OVERFLOW_COUNT])?;
                let _ = charge.into_raw_bytes();
                self.set_one_small(entry);
            }
            SlabClass::Full => {
                let charge = account.reserve_bytes(OVERFLOW_FIELD_BYTES)?;
                let entry = try_box([0u64; FULL_OVERFLOW_COUNT])?;
                let _ = charge.into_raw_bytes();
                self.set_one_full(entry);
            }
            SlabClass::Large => {
                let charge = account.reserve_bytes(LARGE_OVERFLOW_BYTES)?;
                let entry = try_box([0u64; LARGE_OVERFLOW_COUNT])?;
                let _ = charge.into_raw_bytes();
                self.set_one_large(entry);
            }
        }
        Ok(0)
    }

    fn promote_to_pool<const N: usize>(
        &mut self,
        account: &ResourceAccount,
        tag: usize,
        entry_bytes: u64,
    ) -> Result<u32, String> {
        let prev_charged = self.charged_bytes();
        let target_charged = 2 * entry_bytes;
        let charge = account.reserve_bytes(target_charged - prev_charged)?;
        let mut entries = allocate_array(2, [0u64; N])?;
        if let Some(small) = self.as_one_small() {
            entries[0][..SMALL_OVERFLOW_COUNT].copy_from_slice(small);
        } else if let Some(full) = self.as_one_full() {
            let len = FULL_OVERFLOW_COUNT.min(N);
            entries[0][..len].copy_from_slice(&full[..len]);
        } else if let Some(large) = self.as_one_large() {
            let len = LARGE_OVERFLOW_COUNT.min(N);
            entries[0][..len].copy_from_slice(&large[..len]);
        }
        let pool = try_box(OverflowPool {
            entries,
            free: Vec::new(),
            used: 2,
            charged_bytes: target_charged as u32,
        })?;
        let _ = charge.into_raw_bytes();
        #[cfg(feature = "transfer-probe")]
        probe::events::record_upgrade(prev_charged);
        self.set_pool(pool, tag);
        Ok(1)
    }

    fn upgrade_pool<const FROM: usize, const TO: usize>(
        &mut self,
        account: &ResourceAccount,
        max_capacity: usize,
        from_tag: usize,
        to_tag: usize,
        to_entry_bytes: u64,
    ) -> Result<(), String> {
        let Some(pool) = self.as_pool_ref::<FROM>(from_tag) else {
            return Ok(());
        };
        if pool.free.is_empty()
            && usize::from(pool.used) >= pool.entries.len()
            && pool.entries.len() >= max_capacity
        {
            return Err(crate::RuntimeError::HeapCapacityExhausted.into());
        }
        let old_len = pool.entries.len();
        let old_used = pool.used;
        let old_free = pool.free.clone();
        let old_charged = pool.charged_bytes();
        let target_charged = old_len as u64 * to_entry_bytes;
        let charge = account.reserve_bytes(target_charged - old_charged)?;
        let mut entries = allocate_array(old_len, [0u64; TO])?;
        for (dst, src) in entries.iter_mut().zip(pool.entries.iter()) {
            dst[..FROM].copy_from_slice(&src[..FROM]);
        }
        let upgraded = try_box(OverflowPool::<TO> {
            entries,
            free: old_free,
            used: old_used,
            charged_bytes: target_charged as u32,
        })?;
        let _ = charge.into_raw_bytes();
        #[cfg(feature = "transfer-probe")]
        probe::events::record_upgrade(old_charged);
        self.set_pool(upgraded, to_tag);
        Ok(())
    }

    pub(in crate::heap) fn allocate(
        &mut self,
        account: &ResourceAccount,
        max_capacity: usize,
        overflow_fields: usize,
    ) -> Result<u32, String> {
        if overflow_fields > LARGE_OVERFLOW_COUNT {
            return Err("record overflow exceeds field limit".into());
        }
        let needed = if overflow_fields <= SMALL_OVERFLOW_COUNT {
            SlabClass::Small
        } else if overflow_fields <= FULL_OVERFLOW_COUNT {
            SlabClass::Full
        } else {
            SlabClass::Large
        };
        if self.raw == 0 {
            return self.allocate_single(account, needed);
        }
        match self.raw & OVERFLOW_TAG_MASK {
            tag @ (OVERFLOW_TAG_SMALL | OVERFLOW_TAG_FULL | OVERFLOW_TAG_LARGE) => {
                if max_capacity < 2 {
                    return Err(crate::RuntimeError::HeapCapacityExhausted.into());
                }
                if needed == SlabClass::Large || tag == OVERFLOW_TAG_LARGE {
                    self.promote_to_pool::<LARGE_OVERFLOW_COUNT>(
                        account,
                        OVERFLOW_TAG_POOL_LARGE,
                        LARGE_OVERFLOW_BYTES,
                    )
                } else if needed == SlabClass::Full || tag == OVERFLOW_TAG_FULL {
                    self.promote_to_pool::<FULL_OVERFLOW_COUNT>(
                        account,
                        OVERFLOW_TAG_POOL,
                        OVERFLOW_FIELD_BYTES,
                    )
                } else {
                    self.promote_to_pool::<SMALL_OVERFLOW_COUNT>(
                        account,
                        OVERFLOW_TAG_POOL_SMALL,
                        SMALL_OVERFLOW_BYTES,
                    )
                }
            }
            OVERFLOW_TAG_POOL_SMALL => match needed {
                SlabClass::Small => self
                    .as_pool_mut_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
                    .expect("overflow pool initialized")
                    .allocate(account, max_capacity),
                SlabClass::Full => {
                    self.upgrade_pool::<SMALL_OVERFLOW_COUNT, FULL_OVERFLOW_COUNT>(
                        account,
                        max_capacity,
                        OVERFLOW_TAG_POOL_SMALL,
                        OVERFLOW_TAG_POOL,
                        OVERFLOW_FIELD_BYTES,
                    )?;
                    self.as_pool_mut_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                        .expect("overflow pool initialized")
                        .allocate(account, max_capacity)
                }
                SlabClass::Large => {
                    self.upgrade_pool::<SMALL_OVERFLOW_COUNT, LARGE_OVERFLOW_COUNT>(
                        account,
                        max_capacity,
                        OVERFLOW_TAG_POOL_SMALL,
                        OVERFLOW_TAG_POOL_LARGE,
                        LARGE_OVERFLOW_BYTES,
                    )?;
                    self.as_pool_mut_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                        .expect("overflow pool initialized")
                        .allocate(account, max_capacity)
                }
            },
            OVERFLOW_TAG_POOL => {
                if needed == SlabClass::Large {
                    self.upgrade_pool::<FULL_OVERFLOW_COUNT, LARGE_OVERFLOW_COUNT>(
                        account,
                        max_capacity,
                        OVERFLOW_TAG_POOL,
                        OVERFLOW_TAG_POOL_LARGE,
                        LARGE_OVERFLOW_BYTES,
                    )?;
                    self.as_pool_mut_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                        .expect("overflow pool initialized")
                        .allocate(account, max_capacity)
                } else {
                    self.as_pool_mut_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                        .expect("overflow pool initialized")
                        .allocate(account, max_capacity)
                }
            }
            OVERFLOW_TAG_POOL_LARGE => self
                .as_pool_mut_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                .expect("overflow pool initialized")
                .allocate(account, max_capacity),
            _ => unreachable!(),
        }
    }
}

const _: () = assert!(std::mem::size_of::<OverflowStorage>() == 8);
