use std::sync::Arc;

use crate::Reservation;
use crate::message_values::{BytePayload, ListPayload, SharedIntList};

/// Compact heap payload for single shared `bytes`/`str` transfers (the common
/// zero-copy broadcast/forward path), avoiding the ~264 B `Both` allocation.
pub(crate) struct SingleSharedBytes {
    pub(crate) mask: u64,
    pub(crate) string_mask: u64,
    pub(crate) shared_mask: u64,
    pub(crate) shared: Arc<[u8]>,
    pub(crate) char_len: Option<u32>,
    pub(crate) _charge: Option<Reservation>,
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

unsafe impl Send for BoxedEnvelopePayload {}
unsafe impl Sync for BoxedEnvelopePayload {}

const _: () = assert!(std::mem::size_of::<Option<BoxedEnvelopePayload>>() == 8);

impl Drop for BoxedEnvelopePayload {
    fn drop(&mut self) {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            TAG_SINGLE_SHARED => unsafe { drop(Box::from_raw(ptr as *mut SingleSharedBytes)) },
            TAG_BYTES => unsafe { drop(Box::from_raw(ptr as *mut BytePayload)) },
            TAG_LISTS => unsafe { drop(Box::from_raw(ptr as *mut ListPayload)) },
            TAG_BOTH => unsafe { drop(Box::from_raw(ptr as *mut (ListPayload, BytePayload))) },
            TAG_SHARED_INTS => unsafe { drop(Box::from_raw(ptr as *mut SharedIntList)) },
            _ => unreachable!(),
        }
    }
}

impl BoxedEnvelopePayload {
    fn from_ptr<T>(boxed: Box<T>, tag: usize) -> Self {
        let ptr = Box::into_raw(boxed) as usize;
        debug_assert_eq!(ptr & TAG_MASK, 0);
        Self {
            raw: std::num::NonZeroUsize::new(ptr | tag).expect("non-null box"),
        }
    }

    #[inline]
    pub(crate) fn lists(&self) -> &ListPayload {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            TAG_LISTS => unsafe { &*(ptr as *const ListPayload) },
            TAG_BOTH => unsafe { &(*(ptr as *const (ListPayload, BytePayload))).0 },
            TAG_SINGLE_SHARED | TAG_BYTES | TAG_SHARED_INTS => ListPayload::empty_ref(),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub(crate) fn single_shared(&self) -> Option<&SingleSharedBytes> {
        let raw = self.raw.get();
        ((raw & TAG_MASK) == TAG_SINGLE_SHARED)
            .then(|| unsafe { &*((raw & !TAG_MASK) as *const SingleSharedBytes) })
    }

    #[inline]
    pub(crate) fn single_shared_ints(&self) -> Option<&SharedIntList> {
        let raw = self.raw.get();
        ((raw & TAG_MASK) == TAG_SHARED_INTS)
            .then(|| unsafe { &*((raw & !TAG_MASK) as *const SharedIntList) })
    }

    #[inline]
    pub(crate) fn bytes_ref(&self) -> Option<&BytePayload> {
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            TAG_BYTES => Some(unsafe { &*(ptr as *const BytePayload) }),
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
            TAG_BYTES => Some(unsafe { &mut *(ptr as *mut BytePayload) }),
            TAG_BOTH => Some(unsafe { &mut (*(ptr as *mut (ListPayload, BytePayload))).1 }),
            TAG_SINGLE_SHARED | TAG_LISTS | TAG_SHARED_INTS => None,
            _ => unreachable!(),
        }
    }

    pub(crate) fn parts_mut(&mut self) -> (&ListPayload, Option<&mut BytePayload>) {
        match self.raw.get() & TAG_MASK {
            TAG_SINGLE_SHARED => {
                // Upgrade on demand for the cold non-fast path (`ScalarTask::start_scheduled`).
                let ptr = (self.raw.get() & !TAG_MASK) as *mut SingleSharedBytes;
                let SingleSharedBytes {
                    mask,
                    string_mask,
                    shared_mask,
                    shared,
                    char_len,
                    _charge,
                } = *unsafe { Box::from_raw(ptr) };
                let bytes = BytePayload::from_single_shared_raw(
                    mask,
                    string_mask,
                    shared_mask,
                    shared,
                    char_len,
                    _charge,
                );
                let new_ptr = Box::into_raw(Box::new(bytes)) as usize;
                debug_assert_eq!(new_ptr & TAG_MASK, 0);
                self.raw = std::num::NonZeroUsize::new(new_ptr | TAG_BYTES).expect("non-null box");
            }
            TAG_SHARED_INTS => {
                let ptr = (self.raw.get() & !TAG_MASK) as *mut SharedIntList;
                let shared = *unsafe { Box::from_raw(ptr) };
                let lists = ListPayload {
                    mask: shared.bit(),
                    values: Default::default(),
                    shared_ints: Some(shared),
                    typed: None,
                };
                let new_ptr = Box::into_raw(Box::new(lists)) as usize;
                debug_assert_eq!(new_ptr & TAG_MASK, 0);
                self.raw = std::num::NonZeroUsize::new(new_ptr | TAG_LISTS).expect("non-null box");
            }
            _ => {}
        }
        let raw = self.raw.get();
        let ptr = raw & !TAG_MASK;
        match raw & TAG_MASK {
            TAG_BYTES => (
                ListPayload::empty_ref(),
                Some(unsafe { &mut *(ptr as *mut BytePayload) }),
            ),
            TAG_LISTS => (unsafe { &*(ptr as *const ListPayload) }, None),
            TAG_BOTH => {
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
                Some(BoxedEnvelopePayload::from_ptr(
                    Box::new(SingleSharedBytes {
                        mask,
                        string_mask,
                        shared_mask,
                        shared,
                        char_len,
                        _charge: charge,
                    }),
                    TAG_SINGLE_SHARED,
                ))
            }
            Err(bytes) => Some(BoxedEnvelopePayload::from_ptr(Box::new(bytes), TAG_BYTES)),
        },
        (true, false) => {
            if lists.is_single_shared_int_only() {
                let shared = lists.shared_ints.take().expect("shared ints checked");
                Some(BoxedEnvelopePayload::from_ptr(
                    Box::new(shared),
                    TAG_SHARED_INTS,
                ))
            } else {
                Some(BoxedEnvelopePayload::from_ptr(Box::new(lists), TAG_LISTS))
            }
        }
        (true, true) => Some(BoxedEnvelopePayload::from_ptr(
            Box::new((lists, bytes)),
            TAG_BOTH,
        )),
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
        BytePayload::from_shared_with_meta(account, 1, 0, 1, Arc::from(&b"abc"[..]), None).unwrap()
    }

    fn shared_ints() -> ListPayload {
        let data: Arc<[u8]> = Arc::from(&7i64.to_ne_bytes()[..]);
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
}
