use super::super::{SlotExtraHandle, allocate_array};
use crate::ResourceAccount;
use crate::heap::Slot;

pub(super) struct OverflowPool<const N: usize> {
    pub(super) entries: Box<[[u64; N]]>,
    pub(super) free: Vec<u16>,
    pub(super) used: u16,
    pub(super) charged_bytes: u32,
}

impl<const N: usize> OverflowPool<N> {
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
    pub(super) fn get(&self, index: u32) -> &[u64; N] {
        &self.entries[index as usize]
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> &mut [u64; N] {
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
        let entry_bytes = std::mem::size_of::<[u64; N]>() as u64;
        let desired_delta = (desired_cap - old_cap) as u64 * entry_bytes;
        let (target_cap, delta_charge) = match account.reserve_bytes(desired_delta) {
            Ok(charge) => (desired_cap, charge),
            Err(_) if desired_cap > old_cap + 1 => {
                let charge = account.reserve_bytes(entry_bytes)?;
                (old_cap + 1, charge)
            }
            Err(error) => return Err(error.into()),
        };
        let mut new_entries = allocate_array(target_cap, [0u64; N])?;
        new_entries[..old_cap].copy_from_slice(&self.entries);
        #[cfg(feature = "transfer-probe")]
        super::probe::events::record_grow(old_cap as u64 * entry_bytes);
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
        let Ok(mut new_entries) = allocate_array(target_cap, [0u64; N]) else {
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
        #[cfg(feature = "transfer-probe")]
        super::probe::events::record_compact(live as u64 * std::mem::size_of::<[u64; N]>() as u64);
        self.entries = new_entries;
        self.used = live as u16;
        self.free.clear();
        self.free.shrink_to_fit();
        let target_bytes = (target_cap as u64 * std::mem::size_of::<[u64; N]>() as u64) as u32;
        if self.charged_bytes > target_bytes {
            let refund = self.charged_bytes - target_bytes;
            self.charged_bytes = target_bytes;
            account.refund_bytes(u64::from(refund));
        }
        false
    }
}
