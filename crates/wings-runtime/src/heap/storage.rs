use std::alloc::{Layout, alloc};

use super::{INLINE_RECORD_FIELDS, MAX_FIELDS, Slot};

pub(super) fn allocate_array<Value: Copy>(
    length: usize,
    value: Value,
) -> Result<Box<[Value]>, String> {
    let layout = Layout::array::<Value>(length).map_err(|error| error.to_string())?;
    if layout.size() == 0 {
        return Err("record storage must have a nonzero allocation size".into());
    }
    let pointer = unsafe { alloc(layout) }.cast::<Value>();
    if pointer.is_null() {
        return Err("record storage allocation failed".into());
    }
    for index in 0..length {
        unsafe { pointer.add(index).write(value) };
    }
    Ok(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) })
}
use crate::ResourceAccount;

pub(super) const OVERFLOW_FIELD_COUNT: usize = MAX_FIELDS - INLINE_RECORD_FIELDS;
pub(super) const OVERFLOW_FIELD_BYTES: u64 =
    std::mem::size_of::<[u64; OVERFLOW_FIELD_COUNT]>() as u64;
const SMALL_OVERFLOW_COUNT: usize = 2;
pub(super) const SMALL_OVERFLOW_BYTES: u64 =
    std::mem::size_of::<[u64; SMALL_OVERFLOW_COUNT]>() as u64;

const EXTRA_KIND_NONE: u32 = 0;
const EXTRA_KIND_OVERFLOW: u32 = 1;
const EXTRA_KIND_BUFFER: u32 = 2;
const EXTRA_KIND_MAP: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotExtraHandle {
    kind: u32,
    index: u32,
}

impl SlotExtraHandle {
    pub(super) const NONE: Self = Self {
        kind: EXTRA_KIND_NONE,
        index: 0,
    };

    #[inline]
    pub(super) const fn overflow(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_OVERFLOW,
            index,
        }
    }

    #[inline]
    pub(super) const fn buffer(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_BUFFER,
            index,
        }
    }

    #[inline]
    pub(super) const fn map(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_MAP,
            index,
        }
    }

    #[inline]
    pub(super) const fn is_none(self) -> bool {
        self.kind == EXTRA_KIND_NONE
    }

    #[inline]
    pub(super) const fn overflow_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_OVERFLOW {
            Some(self.index)
        } else {
            None
        }
    }

    #[inline]
    pub(super) const fn buffer_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_BUFFER {
            Some(self.index)
        } else {
            None
        }
    }

    #[inline]
    pub(super) const fn map_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_MAP {
            Some(self.index)
        } else {
            None
        }
    }
}

pub(crate) fn try_box<T>(value: T) -> Result<Box<T>, &'static str> {
    const {
        assert!(std::mem::size_of::<T>() > 0);
    }
    let pointer = unsafe { alloc(Layout::new::<T>()) }.cast::<T>();
    if pointer.is_null() {
        return Err("heap side storage allocation failed");
    }
    unsafe {
        pointer.write(value);
        Ok(Box::from_raw(pointer))
    }
}

pub(super) struct OverflowStorage {
    /// Tagged pointer (8-byte aligned allocations give 3 tag bits):
    /// - `0`: `Empty`
    /// - `ptr | 0`: `OneFull(Box<[u64; OVERFLOW_FIELD_COUNT]>)` (48 B, 5..=8 fields)
    /// - `ptr | 1`: `Pool(Box<OverflowPool>)`
    /// - `ptr | 2`: `OneSmall(Box<[u64; SMALL_OVERFLOW_COUNT]>)` (16 B, 3..=4 fields)
    ///
    /// Keeping `OverflowStorage` at 8 bytes avoids expanding `RecordHeap` /
    /// `AotHeap` while saving 32 B/actor on common 3–4 field `$State` records.
    raw: usize,
}

const OVERFLOW_TAG_MASK: usize = 3;
const OVERFLOW_TAG_FULL: usize = 0;
const OVERFLOW_TAG_POOL: usize = 1;
const OVERFLOW_TAG_SMALL: usize = 2;

unsafe impl Send for OverflowStorage {}
unsafe impl Sync for OverflowStorage {}

impl Drop for OverflowStorage {
    fn drop(&mut self) {
        self.clear_without_refund();
    }
}

impl OverflowStorage {
    pub(super) const EMPTY: Self = Self { raw: 0 };

    #[inline]
    fn clear_without_refund(&mut self) {
        let raw = std::mem::replace(&mut self.raw, 0);
        if raw == 0 {
            return;
        }
        let ptr = raw & !OVERFLOW_TAG_MASK;
        match raw & OVERFLOW_TAG_MASK {
            OVERFLOW_TAG_FULL => {
                unsafe { drop(Box::from_raw(ptr as *mut [u64; OVERFLOW_FIELD_COUNT])) };
            }
            OVERFLOW_TAG_SMALL => {
                unsafe { drop(Box::from_raw(ptr as *mut [u64; SMALL_OVERFLOW_COUNT])) };
            }
            OVERFLOW_TAG_POOL => {
                unsafe { drop(Box::from_raw(ptr as *mut OverflowPool)) };
            }
            _ => unreachable!(),
        }
    }

    #[inline]
    fn as_one_full(&self) -> Option<&[u64; OVERFLOW_FIELD_COUNT]> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == OVERFLOW_TAG_FULL)
            .then(|| unsafe { &*(self.raw as *const [u64; OVERFLOW_FIELD_COUNT]) })
    }

    #[inline]
    fn as_one_small(&self) -> Option<&[u64; SMALL_OVERFLOW_COUNT]> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == OVERFLOW_TAG_SMALL).then(|| unsafe {
            &*((self.raw & !OVERFLOW_TAG_MASK) as *const [u64; SMALL_OVERFLOW_COUNT])
        })
    }

    #[inline]
    fn as_one_full_mut(&mut self) -> Option<&mut [u64; OVERFLOW_FIELD_COUNT]> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == OVERFLOW_TAG_FULL)
            .then(|| unsafe { &mut *(self.raw as *mut [u64; OVERFLOW_FIELD_COUNT]) })
    }

    #[inline]
    fn as_one_small_mut(&mut self) -> Option<&mut [u64; SMALL_OVERFLOW_COUNT]> {
        (self.raw != 0 && (self.raw & OVERFLOW_TAG_MASK) == OVERFLOW_TAG_SMALL).then(|| unsafe {
            &mut *((self.raw & !OVERFLOW_TAG_MASK) as *mut [u64; SMALL_OVERFLOW_COUNT])
        })
    }

    #[inline]
    pub(super) fn as_pool(&self) -> Option<&OverflowPool> {
        ((self.raw & OVERFLOW_TAG_MASK) == OVERFLOW_TAG_POOL)
            .then(|| unsafe { &*((self.raw & !OVERFLOW_TAG_MASK) as *const OverflowPool) })
    }

    #[inline]
    fn as_pool_mut(&mut self) -> Option<&mut OverflowPool> {
        ((self.raw & OVERFLOW_TAG_MASK) == OVERFLOW_TAG_POOL)
            .then(|| unsafe { &mut *((self.raw & !OVERFLOW_TAG_MASK) as *mut OverflowPool) })
    }

    #[inline]
    fn set_one_full(&mut self, entry: Box<[u64; OVERFLOW_FIELD_COUNT]>) {
        self.clear_without_refund();
        let ptr = Box::into_raw(entry) as usize;
        debug_assert_eq!(ptr & OVERFLOW_TAG_MASK, 0);
        self.raw = ptr | OVERFLOW_TAG_FULL;
    }

    #[inline]
    fn set_one_small(&mut self, entry: Box<[u64; SMALL_OVERFLOW_COUNT]>) {
        self.clear_without_refund();
        let ptr = Box::into_raw(entry) as usize;
        debug_assert_eq!(ptr & OVERFLOW_TAG_MASK, 0);
        self.raw = ptr | OVERFLOW_TAG_SMALL;
    }

    #[inline]
    fn set_pool(&mut self, pool: Box<OverflowPool>) {
        self.clear_without_refund();
        let ptr = Box::into_raw(pool) as usize;
        debug_assert_eq!(ptr & OVERFLOW_TAG_MASK, 0);
        self.raw = ptr | OVERFLOW_TAG_POOL;
    }

    #[inline]
    pub(super) fn inline_single_slice(&self) -> Option<Option<(&[u64], bool)>> {
        if self.raw == 0 {
            return Some(None);
        }
        if let Some(small) = self.as_one_small() {
            Some(Some((small, true)))
        } else if let Some(full) = self.as_one_full() {
            Some(Some((full, false)))
        } else {
            None
        }
    }

    pub(super) fn from_small_slice(slice: &[u64]) -> Result<Self, &'static str> {
        if slice.len() != SMALL_OVERFLOW_COUNT {
            return Err("invalid dormant small overflow");
        }
        let mut data = [0u64; SMALL_OVERFLOW_COUNT];
        data.copy_from_slice(slice);
        let entry = try_box(data)?;
        let mut out = Self::EMPTY;
        out.set_one_small(entry);
        Ok(out)
    }

    pub(super) fn from_full_slice(slice: &[u64]) -> Result<Self, &'static str> {
        if slice.len() != OVERFLOW_FIELD_COUNT {
            return Err("invalid dormant full overflow");
        }
        let mut data = [0u64; OVERFLOW_FIELD_COUNT];
        data.copy_from_slice(slice);
        let entry = try_box(data)?;
        let mut out = Self::EMPTY;
        out.set_one_full(entry);
        Ok(out)
    }

    #[inline]
    pub(super) fn charged_bytes(&self) -> u64 {
        if self.raw == 0 {
            0
        } else {
            match self.raw & OVERFLOW_TAG_MASK {
                OVERFLOW_TAG_FULL => OVERFLOW_FIELD_BYTES,
                OVERFLOW_TAG_SMALL => SMALL_OVERFLOW_BYTES,
                OVERFLOW_TAG_POOL => self.as_pool().unwrap().charged_bytes(),
                _ => unreachable!(),
            }
        }
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        self.as_pool()
            .is_some_and(|pool| pool.live_count() <= 1 || pool.has_spare())
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> &[u64] {
        if let Some(entry) = self.as_one_small() {
            debug_assert_eq!(index, 0);
            entry
        } else if let Some(entry) = self.as_one_full() {
            debug_assert_eq!(index, 0);
            entry
        } else {
            self.as_pool()
                .expect("overflow pool initialized")
                .get(index)
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> &mut [u64] {
        if self.raw != 0 {
            match self.raw & OVERFLOW_TAG_MASK {
                OVERFLOW_TAG_SMALL => {
                    debug_assert_eq!(index, 0);
                    return self.as_one_small_mut().unwrap();
                }
                OVERFLOW_TAG_FULL => {
                    debug_assert_eq!(index, 0);
                    return self.as_one_full_mut().unwrap();
                }
                OVERFLOW_TAG_POOL => {
                    return self
                        .as_pool_mut()
                        .expect("overflow pool initialized")
                        .get_mut(index);
                }
                _ => unreachable!(),
            }
        }
        panic!("overflow storage empty");
    }

    #[inline]
    pub(super) fn free_entry(&mut self, account: &ResourceAccount, index: u32) {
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
            OVERFLOW_TAG_POOL => {
                if let Some(pool) = self.as_pool_mut() {
                    pool.free_entry(index);
                }
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn allocate(
        &mut self,
        account: &ResourceAccount,
        max_capacity: usize,
        overflow_fields: usize,
    ) -> Result<u32, String> {
        if self.raw == 0 {
            if overflow_fields <= SMALL_OVERFLOW_COUNT {
                let charge = account.reserve_bytes(SMALL_OVERFLOW_BYTES)?;
                let entry = try_box([0u64; SMALL_OVERFLOW_COUNT])?;
                let _ = charge.into_raw_bytes();
                self.set_one_small(entry);
            } else {
                let charge = account.reserve_bytes(OVERFLOW_FIELD_BYTES)?;
                let entry = try_box([0u64; OVERFLOW_FIELD_COUNT])?;
                let _ = charge.into_raw_bytes();
                self.set_one_full(entry);
            }
            Ok(0)
        } else if (self.raw & OVERFLOW_TAG_MASK) != OVERFLOW_TAG_POOL {
            if max_capacity < 2 {
                return Err(crate::RuntimeError::HeapCapacityExhausted.into());
            }
            let prev_charged = self.charged_bytes();
            let target_charged = 2 * OVERFLOW_FIELD_BYTES;
            let charge = account.reserve_bytes(target_charged - prev_charged)?;
            let mut entries = allocate_array(2, [0u64; OVERFLOW_FIELD_COUNT])?;
            if let Some(small) = self.as_one_small() {
                entries[0][..SMALL_OVERFLOW_COUNT].copy_from_slice(small);
            } else {
                entries[0] = *self.as_one_full().unwrap();
            }
            let pool = try_box(OverflowPool {
                entries,
                free: Vec::new(),
                used: 2,
                charged_bytes: target_charged as u32,
            })?;
            let _ = charge.into_raw_bytes();
            self.set_pool(pool);
            Ok(1)
        } else {
            self.as_pool_mut()
                .expect("overflow pool initialized")
                .allocate(account, max_capacity)
        }
    }

    pub(super) fn compact(
        &mut self,
        account: &ResourceAccount,
        slots: &mut [Slot],
        schemas: &[super::Schema],
        max_spare: usize,
    ) {
        let Some(pool) = self.as_pool_mut() else {
            return;
        };
        let live = pool.live_count();
        if live == 0 && max_spare == 0 {
            let charged = pool.charged_bytes();
            self.clear_without_refund();
            account.refund_bytes(charged);
            return;
        }
        if live == 1 && max_spare == 0 {
            for slot in slots.iter_mut() {
                if slot.occupied
                    && let Some(old_idx) = slot.extra.overflow_index()
                {
                    let overflow_fields = schemas[usize::from(slot.layout)]
                        .count
                        .saturating_sub(INLINE_RECORD_FIELDS);
                    let data = *pool.get(old_idx);
                    if overflow_fields <= SMALL_OVERFLOW_COUNT {
                        if let Ok(entry) = try_box([data[0], data[1]]) {
                            let refund = pool.charged_bytes().saturating_sub(SMALL_OVERFLOW_BYTES);
                            slot.extra = SlotExtraHandle::overflow(0);
                            self.set_one_small(entry);
                            if refund > 0 {
                                account.refund_bytes(refund);
                            }
                            return;
                        }
                    } else if let Ok(entry) = try_box(data) {
                        let refund = pool.charged_bytes().saturating_sub(OVERFLOW_FIELD_BYTES);
                        slot.extra = SlotExtraHandle::overflow(0);
                        self.set_one_full(entry);
                        if refund > 0 {
                            account.refund_bytes(refund);
                        }
                        return;
                    }
                    break;
                }
            }
        }
        if pool.compact(account, slots, max_spare) {
            let charged = pool.charged_bytes();
            self.clear_without_refund();
            account.refund_bytes(charged);
        }
    }
}

const _: () = assert!(std::mem::size_of::<OverflowStorage>() == 8);

pub(super) struct OverflowPool {
    entries: Box<[[u64; OVERFLOW_FIELD_COUNT]]>,
    free: Vec<u16>,
    used: u16,
    charged_bytes: u32,
}

impl OverflowPool {
    #[inline]
    pub(super) fn charged_bytes(&self) -> u64 {
        u64::from(self.charged_bytes)
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        usize::from(self.used) - self.free.len()
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        self.entries.len() > self.live_count() || self.free.capacity() > 0
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> &[u64; OVERFLOW_FIELD_COUNT] {
        &self.entries[index as usize]
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> &mut [u64; OVERFLOW_FIELD_COUNT] {
        &mut self.entries[index as usize]
    }

    #[inline]
    pub(super) fn free_entry(&mut self, index: u32) {
        self.free.push(index as u16);
    }

    pub(super) fn allocate(
        &mut self,
        account: &ResourceAccount,
        max_capacity: usize,
    ) -> Result<u32, String> {
        if let Some(index) = self.free.pop() {
            return Ok(u32::from(index));
        }
        if usize::from(self.used) < self.entries.len() {
            let index = u32::from(self.used);
            self.used += 1;
            return Ok(index);
        }
        let old_cap = self.entries.len();
        let desired_cap = if old_cap == 0 {
            1
        } else if old_cap == 1 {
            2.min(max_capacity)
        } else {
            old_cap.saturating_mul(2).min(max_capacity)
        };
        if desired_cap <= old_cap {
            return Err(crate::RuntimeError::HeapCapacityExhausted.into());
        }
        let desired_delta = (desired_cap - old_cap) as u64 * OVERFLOW_FIELD_BYTES;
        let (target_cap, delta_charge) = match account.reserve_bytes(desired_delta) {
            Ok(charge) => (desired_cap, charge),
            Err(_) if desired_cap > old_cap + 1 => {
                let charge = account.reserve_bytes(OVERFLOW_FIELD_BYTES)?;
                (old_cap + 1, charge)
            }
            Err(error) => return Err(error),
        };
        let mut new_entries = allocate_array(target_cap, [0u64; OVERFLOW_FIELD_COUNT])?;
        new_entries[..old_cap].copy_from_slice(&self.entries);
        self.entries = new_entries;
        self.charged_bytes +=
            u32::try_from(delta_charge.into_raw_bytes()).expect("overflow pool charge fits in u32");
        let index = u32::from(self.used);
        self.used += 1;
        Ok(index)
    }

    /// Compacts live overflow entries into at most `live + max_spare` slots.
    /// Returns `true` when `live == 0 && max_spare == 0` and the caller should drop the pool.
    pub(super) fn compact(
        &mut self,
        account: &ResourceAccount,
        slots: &mut [Slot],
        max_spare: usize,
    ) -> bool {
        let live = self.live_count();
        let target_cap = live.saturating_add(max_spare).min(self.entries.len());
        if target_cap == 0 {
            return true;
        }
        if target_cap >= self.entries.len() {
            if self.free.is_empty() && self.free.capacity() > 0 {
                self.free.shrink_to_fit();
            }
            return false;
        }
        let Ok(mut new_entries) = allocate_array(target_cap, [0u64; OVERFLOW_FIELD_COUNT]) else {
            return false;
        };
        let mut next_idx = 0u32;
        for slot in slots.iter_mut() {
            if slot.occupied
                && let Some(old_idx) = slot.extra.overflow_index()
            {
                new_entries[next_idx as usize] = self.entries[old_idx as usize];
                slot.extra = SlotExtraHandle::overflow(next_idx);
                next_idx += 1;
            }
        }
        debug_assert_eq!(next_idx as usize, live);
        self.entries = new_entries;
        self.used = live as u16;
        self.free.clear();
        self.free.shrink_to_fit();
        let target_bytes = (target_cap as u64 * OVERFLOW_FIELD_BYTES) as u32;
        if self.charged_bytes > target_bytes {
            let refund = self.charged_bytes - target_bytes;
            self.charged_bytes = target_bytes;
            account.refund_bytes(u64::from(refund));
        }
        false
    }
}
