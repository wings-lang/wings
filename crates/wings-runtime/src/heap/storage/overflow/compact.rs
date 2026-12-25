use super::super::{
    FULL_OVERFLOW_COUNT, INLINE_RECORD_FIELDS, LARGE_OVERFLOW_BYTES, LARGE_OVERFLOW_COUNT,
    OVERFLOW_FIELD_BYTES, SMALL_OVERFLOW_BYTES, SMALL_OVERFLOW_COUNT, SlotExtraHandle, try_box,
};
use super::{
    OVERFLOW_TAG_MASK, OVERFLOW_TAG_POOL, OVERFLOW_TAG_POOL_LARGE, OVERFLOW_TAG_POOL_SMALL,
    OverflowStorage,
};
use crate::ResourceAccount;
use crate::heap::{Schema, Slot};

impl OverflowStorage {
    fn compact_pool<const N: usize>(
        &mut self,
        tag: usize,
        account: &ResourceAccount,
        slots: &mut [Slot],
        schemas: &[Schema],
        max_spare: usize,
    ) {
        let Some(pool) = self.as_pool_ref::<N>(tag) else {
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
                    let data = *self.as_pool_ref::<N>(tag).unwrap().get(old_idx);
                    let old_charged = self.as_pool_ref::<N>(tag).unwrap().charged_bytes();
                    if overflow_fields <= SMALL_OVERFLOW_COUNT {
                        if let Ok(entry) = try_box([data[0], data[1]]) {
                            slot.extra = SlotExtraHandle::overflow(0);
                            self.set_one_small(entry);
                            #[cfg(feature = "transfer-probe")]
                            super::probe::events::record_compact(SMALL_OVERFLOW_BYTES);
                            let refund = old_charged.saturating_sub(SMALL_OVERFLOW_BYTES);
                            if refund > 0 {
                                account.refund_bytes(refund);
                            }
                            return;
                        }
                    } else if overflow_fields <= FULL_OVERFLOW_COUNT && N >= FULL_OVERFLOW_COUNT {
                        let mut entry = [0u64; FULL_OVERFLOW_COUNT];
                        entry.copy_from_slice(&data[..FULL_OVERFLOW_COUNT]);
                        if let Ok(entry) = try_box(entry) {
                            slot.extra = SlotExtraHandle::overflow(0);
                            self.set_one_full(entry);
                            #[cfg(feature = "transfer-probe")]
                            super::probe::events::record_compact(OVERFLOW_FIELD_BYTES);
                            let refund = old_charged.saturating_sub(OVERFLOW_FIELD_BYTES);
                            if refund > 0 {
                                account.refund_bytes(refund);
                            }
                            return;
                        }
                    } else if overflow_fields <= LARGE_OVERFLOW_COUNT && N >= LARGE_OVERFLOW_COUNT {
                        let mut entry = [0u64; LARGE_OVERFLOW_COUNT];
                        entry.copy_from_slice(&data[..LARGE_OVERFLOW_COUNT]);
                        if let Ok(entry) = try_box(entry) {
                            slot.extra = SlotExtraHandle::overflow(0);
                            self.set_one_large(entry);
                            #[cfg(feature = "transfer-probe")]
                            super::probe::events::record_compact(LARGE_OVERFLOW_BYTES);
                            let refund = old_charged.saturating_sub(LARGE_OVERFLOW_BYTES);
                            if refund > 0 {
                                account.refund_bytes(refund);
                            }
                            return;
                        }
                    }
                    break;
                }
            }
        }
        let compacted = self
            .as_pool_mut_ref::<N>(tag)
            .is_some_and(|pool| pool.compact(account, slots, max_spare));
        if compacted {
            let charged = self
                .as_pool_ref::<N>(tag)
                .map_or(0, |pool| pool.charged_bytes());
            self.clear_without_refund();
            account.refund_bytes(charged);
        }
    }

    pub(in crate::heap) fn compact(
        &mut self,
        account: &ResourceAccount,
        slots: &mut [Slot],
        schemas: &[Schema],
        max_spare: usize,
    ) {
        match self.raw & OVERFLOW_TAG_MASK {
            OVERFLOW_TAG_POOL_SMALL => self.compact_pool::<SMALL_OVERFLOW_COUNT>(
                OVERFLOW_TAG_POOL_SMALL,
                account,
                slots,
                schemas,
                max_spare,
            ),
            OVERFLOW_TAG_POOL => self.compact_pool::<FULL_OVERFLOW_COUNT>(
                OVERFLOW_TAG_POOL,
                account,
                slots,
                schemas,
                max_spare,
            ),
            OVERFLOW_TAG_POOL_LARGE => self.compact_pool::<LARGE_OVERFLOW_COUNT>(
                OVERFLOW_TAG_POOL_LARGE,
                account,
                slots,
                schemas,
                max_spare,
            ),
            _ => {}
        }
    }
}
