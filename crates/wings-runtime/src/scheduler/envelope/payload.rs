mod pool;

use crate::Reservation;
use crate::heap::SharedBytes;
use crate::message_values::{BytePayload, ListPayload, SharedIntList};
use pool::payload_pool;

/// Compact heap payload for single shared `bytes`/`str` transfers (the common
/// zero-copy broadcast/forward path), avoiding the ~264 B `Both` allocation.
pub(crate) struct SingleSharedBytes {
    pub(crate) mask: u64,
    pub(crate) string_mask: u64,
    pub(crate) shared_mask: u64,
    pub(crate) shared: SharedBytes,
    pub(crate) char_len: Option<u32>,
    pub(crate) _charge: Option<Reservation>,
}

payload_pool!(single_shared_pool, SingleSharedBytes, 1024);
payload_pool!(bytes_pool, BytePayload, 512);
payload_pool!(lists_pool, ListPayload, 512);
payload_pool!(both_pool, (ListPayload, BytePayload), 256);
payload_pool!(shared_ints_pool, SharedIntList, 1024);

#[cfg(feature = "transfer-probe")]
pub(in crate::scheduler) fn payload_pool_probe_stats()
-> [crate::scheduler::pool_probe::PayloadPoolProbeStats; 5] {
    [
        single_shared_pool::probe_stats(),
        bytes_pool::probe_stats(),
        lists_pool::probe_stats(),
        both_pool::probe_stats(),
        shared_ints_pool::probe_stats(),
    ]
}

const TAG_MASK: usize = 7;
const TAG_SINGLE_SHARED: usize = 0;
const TAG_BYTES: usize = 1;
const TAG_LISTS: usize = 2;
const TAG_BOTH: usize = 3;
const TAG_SHARED_INTS: usize = 4;

/// Single 8-byte tagged pointer owning a heap-allocated message payload.
///
/// Compared to `Option<Box<EnvelopePayload>>`, this avoids double-boxing while
/// letting single-shared-bytes (~80 B) and single-shared-int-list (~32 B)
/// transfers avoid allocating the full `ListPayload`/`BytePayload` structs.
#[repr(transparent)]
pub(crate) struct BoxedEnvelopePayload {
    raw: std::num::NonZeroUsize,
}

// SAFETY: `BoxedEnvelopePayload` uniquely owns one of the five `Send` payload variants.
unsafe impl Send for BoxedEnvelopePayload {}
// SAFETY: All five owned payload variants are `Sync` and immutable through `&self`.
unsafe impl Sync for BoxedEnvelopePayload {}

const _: () = assert!(std::mem::size_of::<Option<BoxedEnvelopePayload>>() == 8);
const _: () = assert!(std::mem::align_of::<SingleSharedBytes>() > TAG_MASK);
const _: () = assert!(std::mem::align_of::<BytePayload>() > TAG_MASK);
const _: () = assert!(std::mem::align_of::<ListPayload>() > TAG_MASK);
const _: () = assert!(std::mem::align_of::<(ListPayload, BytePayload)>() > TAG_MASK);
const _: () = assert!(std::mem::align_of::<SharedIntList>() > TAG_MASK);

impl Drop for BoxedEnvelopePayload {
    fn drop(&mut self) {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        // SAFETY: The tag identifies the exact pool that allocated `ptr`, and `Drop` runs once.
        unsafe {
            match raw & TAG_MASK {
                TAG_SINGLE_SHARED => {
                    single_shared_pool::recycle_drop(ptr as *mut SingleSharedBytes)
                }
                TAG_BYTES => bytes_pool::recycle_drop(ptr as *mut BytePayload),
                TAG_LISTS => lists_pool::recycle_drop(ptr as *mut ListPayload),
                TAG_BOTH => both_pool::recycle_drop(ptr as *mut (ListPayload, BytePayload)),
                TAG_SHARED_INTS => shared_ints_pool::recycle_drop(ptr as *mut SharedIntList),
                _ => unreachable!(),
            }
        }
    }
}

impl BoxedEnvelopePayload {
    fn encode_raw<T>(ptr: *mut T, tag: usize) -> std::num::NonZeroUsize {
        let ptr = ptr as usize;
        debug_assert_eq!(ptr & TAG_MASK, 0);
        std::num::NonZeroUsize::new(ptr | tag).expect("non-null payload")
    }

    fn from_raw<T>(ptr: *mut T, tag: usize) -> Self {
        Self {
            raw: Self::encode_raw(ptr, tag),
        }
    }

    #[inline]
    pub(crate) fn lists(&self) -> &ListPayload {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            // SAFETY: Tag guarantees `ptr` is a live `ListPayload` owned by `self`.
            TAG_LISTS => unsafe { &*(ptr as *const ListPayload) },
            // SAFETY: Tag guarantees `ptr` is a live `(ListPayload, BytePayload)` owned by `self`.
            TAG_BOTH => unsafe { &(*(ptr as *const (ListPayload, BytePayload))).0 },
            TAG_SINGLE_SHARED | TAG_BYTES | TAG_SHARED_INTS => ListPayload::empty_ref(),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub(crate) fn single_shared(&self) -> Option<&SingleSharedBytes> {
        let raw = self.raw.get();
        if (raw & TAG_MASK) == TAG_SINGLE_SHARED {
            // SAFETY: Tag guarantees `raw & !TAG_MASK` points to a live `SingleSharedBytes` owned by `self`.
            Some(unsafe { &*((raw & !TAG_MASK) as *const SingleSharedBytes) })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn single_shared_ints(&self) -> Option<&SharedIntList> {
        let raw = self.raw.get();
        if (raw & TAG_MASK) == TAG_SHARED_INTS {
            // SAFETY: Tag guarantees `raw & !TAG_MASK` points to a live `SharedIntList` owned by `self`.
            Some(unsafe { &*((raw & !TAG_MASK) as *const SharedIntList) })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn bytes_ref(&self) -> Option<&BytePayload> {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            // SAFETY: Tag guarantees `ptr` is a live `BytePayload` owned by `self`.
            TAG_BYTES => Some(unsafe { &*(ptr as *const BytePayload) }),
            // SAFETY: Tag guarantees `ptr` is a live `(ListPayload, BytePayload)` owned by `self`.
            TAG_BOTH => Some(unsafe { &(*(ptr as *const (ListPayload, BytePayload))).1 }),
            TAG_SINGLE_SHARED | TAG_LISTS | TAG_SHARED_INTS => None,
            _ => unreachable!(),
        }
    }

    #[inline]
    pub(crate) fn bytes_mut(&mut self) -> Option<&mut BytePayload> {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            // SAFETY: `&mut self` grants exclusive access and tag guarantees `ptr` is a live `BytePayload`.
            TAG_BYTES => Some(unsafe { &mut *(ptr as *mut BytePayload) }),
            // SAFETY: `&mut self` grants exclusive access and tag guarantees `ptr` is a live `(ListPayload, BytePayload)`.
            TAG_BOTH => Some(unsafe { &mut (*(ptr as *mut (ListPayload, BytePayload))).1 }),
            TAG_SINGLE_SHARED | TAG_LISTS | TAG_SHARED_INTS => None,
            _ => unreachable!(),
        }
    }

    pub(crate) fn parts_mut(&mut self) -> (&ListPayload, Option<&mut BytePayload>) {
        match self.raw.get() & TAG_MASK {
            TAG_SINGLE_SHARED => {
                // Upgrade on demand for the cold non-fast path (`ScalarTask::start_scheduled`).
                // Allocate the target slot before moving out of `ptr` so an unwind cannot double-drop.
                let new_ptr = bytes_pool::alloc_uninit();
                let ptr = (self.raw.get() & !TAG_MASK) as *mut SingleSharedBytes;
                // SAFETY: `ptr` is uniquely owned and matches `TAG_SINGLE_SHARED`; `new_ptr` is an
                // uninitialized `BytePayload` slot; `self.raw` is updated before recycling `ptr`.
                unsafe {
                    let SingleSharedBytes {
                        mask,
                        string_mask,
                        shared_mask,
                        shared,
                        char_len,
                        _charge,
                    } = ptr.read();
                    new_ptr.write(BytePayload::from_single_shared_raw(
                        mask,
                        string_mask,
                        shared_mask,
                        shared,
                        char_len,
                        _charge,
                    ));
                    self.raw = Self::encode_raw(new_ptr, TAG_BYTES);
                    single_shared_pool::recycle_raw(ptr);
                }
            }
            TAG_SHARED_INTS => {
                let new_ptr = lists_pool::alloc_uninit();
                let ptr = (self.raw.get() & !TAG_MASK) as *mut SharedIntList;
                // SAFETY: `ptr` is uniquely owned and matches `TAG_SHARED_INTS`; `new_ptr` is an
                // uninitialized `ListPayload` slot; `self.raw` is updated before recycling `ptr`.
                unsafe {
                    let shared = ptr.read();
                    new_ptr.write(ListPayload {
                        mask: shared.bit(),
                        values: Default::default(),
                        shared_ints: Some(shared),
                        typed: None,
                    });
                    self.raw = Self::encode_raw(new_ptr, TAG_LISTS);
                    shared_ints_pool::recycle_raw(ptr);
                }
            }
            _ => {}
        }
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            TAG_BYTES => (
                ListPayload::empty_ref(),
                // SAFETY: `&mut self` grants exclusive access and tag guarantees `ptr` is a live `BytePayload`.
                Some(unsafe { &mut *(ptr as *mut BytePayload) }),
            ),
            // SAFETY: Tag guarantees `ptr` is a live `ListPayload` owned by `self`.
            TAG_LISTS => (unsafe { &*(ptr as *const ListPayload) }, None),
            TAG_BOTH => {
                // SAFETY: `&mut self` grants exclusive access and tag guarantees `ptr` is a live `(ListPayload, BytePayload)`.
                let both = unsafe { &mut *(ptr as *mut (ListPayload, BytePayload)) };
                (&both.0, Some(&mut both.1))
            }
            _ => unreachable!(),
        }
    }
}

pub(in crate::scheduler) fn box_envelope_payload(
    mut lists: ListPayload,
    bytes: BytePayload,
) -> Option<BoxedEnvelopePayload> {
    let has_lists = lists.mask != 0 || !lists.is_empty();
    let has_bytes = !bytes.is_trivially_empty();
    match (has_lists, has_bytes) {
        (false, false) => None,
        (false, true) => match bytes.into_single_shared() {
            Ok((mask, string_mask, shared_mask, shared, char_len, charge)) => {
                let ptr = single_shared_pool::alloc(SingleSharedBytes {
                    mask,
                    string_mask,
                    shared_mask,
                    shared,
                    char_len,
                    _charge: charge,
                });
                Some(BoxedEnvelopePayload::from_raw(ptr, TAG_SINGLE_SHARED))
            }
            Err(bytes) => {
                let ptr = bytes_pool::alloc(bytes);
                Some(BoxedEnvelopePayload::from_raw(ptr, TAG_BYTES))
            }
        },
        (true, false) => {
            if lists.is_single_shared_int_only() {
                let shared = lists.shared_ints.take().expect("shared ints checked");
                let ptr = shared_ints_pool::alloc(shared);
                Some(BoxedEnvelopePayload::from_raw(ptr, TAG_SHARED_INTS))
            } else {
                let ptr = lists_pool::alloc(lists);
                Some(BoxedEnvelopePayload::from_raw(ptr, TAG_LISTS))
            }
        }
        (true, true) => {
            let ptr = both_pool::alloc((lists, bytes));
            Some(BoxedEnvelopePayload::from_raw(ptr, TAG_BOTH))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_values::ListValues;
    use crate::{ResourceAccount, Resources};

    fn account() -> ResourceAccount {
        ResourceAccount::runtime(Resources {
            bytes: 8 << 20,
            processes: 1,
            messages: 0,
            requests: 0,
        })
    }

    fn shared_bytes(account: &ResourceAccount) -> BytePayload {
        BytePayload::from_shared_with_meta(account, 1, 0, 1, SharedBytes::from_slice(b"abc"), None)
            .unwrap()
    }

    fn shared_ints() -> ListPayload {
        let data = SharedBytes::from_slice(&7i64.to_ne_bytes());
        ListPayload {
            mask: 1,
            values: ListValues::default(),
            shared_ints: Some(SharedIntList {
                data,
                start: 0,
                len: 1,
                arg_index: 0,
            }),
            typed: None,
        }
    }

    fn inline_lists() -> ListPayload {
        let mut lists = ListPayload {
            mask: 1,
            ..ListPayload::default()
        };
        lists.values.try_extend(&[4, 5]).unwrap();
        lists
    }

    #[test]
    fn box_envelope_payload_round_trips_every_tag_variant() {
        let account = account();

        let payload = box_envelope_payload(ListPayload::default(), shared_bytes(&account)).unwrap();
        assert!(payload.single_shared().is_some());
        assert!(payload.single_shared_ints().is_none());
        assert!(payload.bytes_ref().is_none());
        assert_eq!(payload.lists().mask, 0);
        drop(payload);

        let payload = box_envelope_payload(
            ListPayload::default(),
            BytePayload::new(&account, 1, 4).unwrap(),
        )
        .unwrap();
        assert!(payload.bytes_ref().is_some());
        assert!(payload.single_shared().is_none());
        assert!(payload.single_shared_ints().is_none());
        assert_eq!(payload.lists().mask, 0);
        drop(payload);

        let payload = box_envelope_payload(shared_ints(), BytePayload::default()).unwrap();
        assert!(payload.single_shared_ints().is_some());
        assert!(payload.single_shared().is_none());
        assert!(payload.bytes_ref().is_none());
        assert_eq!(payload.lists().mask, 0);
        drop(payload);

        let payload = box_envelope_payload(inline_lists(), BytePayload::default()).unwrap();
        assert_eq!(payload.lists().mask, 1);
        assert_eq!(payload.lists().to_vec(), vec![4, 5]);
        assert!(payload.bytes_ref().is_none());
        drop(payload);

        let payload =
            box_envelope_payload(inline_lists(), BytePayload::new(&account, 1, 4).unwrap())
                .unwrap();
        assert_eq!(payload.lists().mask, 1);
        assert!(payload.bytes_ref().is_some());
        drop(payload);
    }

    #[test]
    fn parts_mut_upgrades_single_shared_tags_to_full_payloads() {
        let account = account();
        let mut payload =
            box_envelope_payload(ListPayload::default(), shared_bytes(&account)).unwrap();
        assert!(payload.single_shared().is_some());
        {
            let (lists, bytes) = payload.parts_mut();
            assert_eq!(lists.mask, 0);
            assert_eq!(bytes.unwrap().mask, 1);
        }
        assert!(payload.single_shared().is_none());
        assert_eq!(payload.bytes_ref().unwrap().mask, 1);
        drop(payload);

        let mut payload = box_envelope_payload(shared_ints(), BytePayload::default()).unwrap();
        assert!(payload.single_shared_ints().is_some());
        {
            let (lists, bytes) = payload.parts_mut();
            assert_eq!(lists.mask, 1);
            assert_eq!(lists.shared_ints.as_ref().unwrap().len, 1);
            assert!(bytes.is_none());
        }
        assert!(payload.single_shared_ints().is_none());
        assert_eq!(payload.lists().to_vec(), vec![7]);
        drop(payload);

        let mut payload =
            box_envelope_payload(inline_lists(), BytePayload::new(&account, 1, 4).unwrap())
                .unwrap();
        {
            let (lists, bytes) = payload.parts_mut();
            assert_eq!(lists.to_vec(), vec![4, 5]);
            assert_eq!(bytes.unwrap().mask, 1);
        }
        assert!(payload.bytes_mut().is_some());
        drop(payload);
    }

    #[test]
    fn byte_and_list_accessors_cover_absent_tags() {
        let account = account();
        let mut payload = box_envelope_payload(shared_ints(), BytePayload::default()).unwrap();
        assert!(payload.bytes_mut().is_none());
        assert!(payload.bytes_ref().is_none());
        drop(payload);

        let mut payload = box_envelope_payload(
            ListPayload::default(),
            BytePayload::new(&account, 1, 4).unwrap(),
        )
        .unwrap();
        assert!(payload.bytes_mut().is_some());
        assert!(payload.lists().is_empty());
        drop(payload);
    }

    #[test]
    fn pooled_payloads_release_contents_and_reuse_storage() {
        let account = account();
        let shared = SharedBytes::from_slice(b"pooled");
        let make = || {
            let bytes = BytePayload::from_shared_with_meta(&account, 1, 0, 1, shared.clone(), None)
                .unwrap();
            box_envelope_payload(ListPayload::default(), bytes).unwrap()
        };
        let first = make();
        let first_ptr = first.raw.get() & !TAG_MASK;
        assert_eq!(shared.strong_count(), 2);
        drop(first);
        assert_eq!(shared.strong_count(), 1);
        let second = make();
        assert_eq!(second.raw.get() & !TAG_MASK, first_ptr);
        assert_eq!(shared.strong_count(), 2);
        drop(second);
        assert_eq!(shared.strong_count(), 1);
    }

    #[test]
    fn pooled_shared_int_payloads_reuse_storage() {
        let first = box_envelope_payload(shared_ints(), BytePayload::default()).unwrap();
        let first_ptr = first.raw.get() & !TAG_MASK;
        drop(first);
        let second = box_envelope_payload(shared_ints(), BytePayload::default()).unwrap();
        assert_eq!(second.raw.get() & !TAG_MASK, first_ptr);
    }
}
