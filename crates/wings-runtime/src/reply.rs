pub(crate) mod record;

use std::fmt;
use std::sync::Arc;

#[cfg(test)]
use wings_abi::ScalarContext;
use wings_abi::{STATUS_HEAP_EXHAUSTED, STATUS_INVALID_STRING, ValueType};

#[cfg(test)]
use crate::message_values::MAX_MESSAGE_BYTES;
use crate::message_values::{BytePayload, MAX_LIST_ELEMENTS, TypedListReply};
use crate::{RecordReply, Reservation, ResourceAccount, ResourceLevel, Resources};

#[derive(Clone, Debug, PartialEq)]
pub enum ReplyValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Unit,
    Pid(i64),
    IntList(IntListReply),
    TypedList(TypedListReply),
    Bytes(BytesReply),
    String(StringReply),
    Record(RecordReply),
}

impl ReplyValue {
    pub fn from_scalar(reply_type: ValueType, raw: i64) -> Result<Self, &'static str> {
        match reply_type {
            ValueType::Int => Ok(Self::Int(raw)),
            ValueType::Float => Ok(Self::Float(f64::from_bits(raw as u64))),
            ValueType::Bool if matches!(raw, 0 | 1) => Ok(Self::Bool(raw != 0)),
            ValueType::Unit if raw == 0 => Ok(Self::Unit),
            ValueType::Pid if raw >= 0 => Ok(Self::Pid(raw)),
            _ => Err("invalid scalar reply value"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestOutcome {
    Reply(i64),
    ReplyList(IntListReply),
    ReplyTypedList(TypedListReply),
    ReplyBytes(BytesReply),
    ReplyString(StringReply),
    ReplyRecord(RecordReply),
    TimedOut,
    Cancelled,
    Failed,
    Dead,
}

impl RequestOutcome {
    pub fn into_reply_value(self, reply_type: Option<ValueType>) -> Result<ReplyValue, Self> {
        match (self, reply_type) {
            (Self::Reply(raw), Some(ty)) => {
                ReplyValue::from_scalar(ty, raw).map_err(|_| Self::Failed)
            }
            (Self::ReplyList(v), Some(ValueType::ListRef(_))) => Ok(ReplyValue::IntList(v)),
            (Self::ReplyTypedList(v), Some(ValueType::ListRef(_) | ValueType::MapRef(_))) => {
                Ok(ReplyValue::TypedList(v))
            }
            (Self::ReplyBytes(v), Some(ValueType::BytesRef)) => Ok(ReplyValue::Bytes(v)),
            (Self::ReplyString(v), Some(ValueType::StringRef | ValueType::JsonRef)) => {
                Ok(ReplyValue::String(v))
            }
            (Self::ReplyRecord(v), Some(ValueType::RecordRef(_))) => Ok(ReplyValue::Record(v)),
            (other, _) => Err(other),
        }
    }
}

#[derive(Clone)]
pub struct BytesReply {
    inner: Arc<ByteContents>,
}

struct ByteContents {
    bytes: crate::heap::ByteStorage,
    char_len: Option<u32>,
    _storage: Reservation,
    _control: Reservation,
}

impl BytesReply {
    #[cfg(test)]
    pub(crate) fn from_payload(
        account: &ResourceAccount,
        payload: BytePayload,
    ) -> Result<Self, String> {
        Self::from_payload_bounded(account, payload, MAX_MESSAGE_BYTES)
    }

    pub(crate) fn from_payload_bounded(
        account: &ResourceAccount,
        mut payload: BytePayload,
        max_bytes: usize,
    ) -> Result<Self, String> {
        let len = payload.as_slice().len();
        if account.level() != ResourceLevel::Process
            || payload.mask != 1
            || payload.string_mask != 0
            || !payload.valid_with_limit(
                &[crate::message_values::ListPayload::encode(0, len)],
                1,
                max_bytes,
            )
        {
            return Err("invalid byte reply payload".into());
        }
        let control = account.reserve(Resources {
            bytes: (std::mem::size_of::<ByteContents>() + 128) as u64,
            ..Resources::default()
        })?;
        let storage = payload.take_charge().ok_or("unaccounted byte reply")?;
        let char_len = payload.char_len;
        let bytes = match payload.shared {
            Some(shared) => crate::heap::ByteStorage::Shared(shared),
            None => crate::heap::ByteStorage::Owned(payload.data),
        };
        Ok(Self {
            inner: Arc::new(ByteContents {
                bytes,
                char_len,
                _storage: storage,
                _control: control,
            }),
        })
    }

    #[inline]
    pub(crate) fn shared_entry(&self) -> Option<(&crate::heap::SharedBytes, Option<usize>)> {
        match &self.inner.bytes {
            crate::heap::ByteStorage::Shared(shared) => {
                Some((shared, self.inner.char_len.map(|n| n as usize)))
            }
            _ => None,
        }
    }

    /// Adopts an already-charged byte vector as reply storage without copying
    /// or re-reserving its bytes. The control-block reservation is charged
    /// fresh, matching `from_payload`.
    pub(crate) fn from_owned(
        account: &ResourceAccount,
        data: Vec<u8>,
        storage: Reservation,
    ) -> Result<Self, String> {
        let control = account.reserve(Resources {
            bytes: (std::mem::size_of::<ByteContents>() + 128) as u64,
            ..Resources::default()
        })?;
        Ok(Self {
            inner: Arc::new(ByteContents {
                bytes: crate::heap::ByteStorage::Owned(data),
                char_len: None,
                _storage: storage,
                _control: control,
            }),
        })
    }

    /// Character count cached at export time. Populated for string replies
    /// over both `Shared` and `Owned` storage so receivers never rescan UTF-8;
    /// `None` for plain byte replies.
    #[inline]
    pub(crate) fn char_len(&self) -> Option<u32> {
        self.inner.char_len
    }

    pub fn as_slice(&self) -> &[u8] {
        self.inner.bytes.as_slice()
    }
}

impl PartialEq for BytesReply {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for BytesReply {}

impl fmt::Debug for BytesReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("BytesReply")
            .field(&self.as_slice())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct StringReply {
    bytes: BytesReply,
}

pub(crate) enum BufferReply {
    Bytes(BytesReply),
    String(StringReply),
}

impl StringReply {
    #[cfg(test)]
    pub(crate) fn from_payload(
        account: &ResourceAccount,
        mut payload: BytePayload,
        context: &mut ScalarContext,
    ) -> Result<Self, u32> {
        let total_len = payload.as_slice().len();
        if payload.string_mask != 1 || total_len > MAX_MESSAGE_BYTES {
            return Err(STATUS_INVALID_STRING);
        }
        let mut offset = 0;
        while offset < total_len {
            crate::execution::runtime_checkpoint(context, true)?;
            let end = (offset + 256).min(total_len);
            let chunk = &payload.as_slice()[offset..end];
            let length = match std::str::from_utf8(chunk) {
                Ok(text) => text.len(),
                Err(error) if error.error_len().is_none() && end < total_len => {
                    std::str::from_utf8(&chunk[..error.valid_up_to()])
                        .map_err(|_| STATUS_INVALID_STRING)?
                        .len()
                }
                Err(_) => return Err(STATUS_INVALID_STRING),
            };
            offset += length;
        }
        payload.string_mask = 0;
        payload.validated_utf8_mask = 0;
        Ok(Self {
            bytes: BytesReply::from_payload(account, payload).map_err(|_| STATUS_HEAP_EXHAUSTED)?,
        })
    }

    /// Fast path for payloads exported directly from a managed `STRING_LAYOUT`
    /// heap slot whose UTF-8 validity is enforced at allocation time.
    #[cfg(test)]
    pub(crate) fn from_validated_payload(
        account: &ResourceAccount,
        payload: BytePayload,
    ) -> Result<Self, u32> {
        Self::from_validated_payload_bounded(account, payload, MAX_MESSAGE_BYTES)
    }

    pub(crate) fn from_validated_payload_bounded(
        account: &ResourceAccount,
        mut payload: BytePayload,
        max_bytes: usize,
    ) -> Result<Self, u32> {
        let total_len = payload.as_slice().len();
        if payload.string_mask != 1 || total_len > max_bytes {
            return Err(STATUS_INVALID_STRING);
        }
        debug_assert!(
            std::str::from_utf8(payload.as_slice()).is_ok(),
            "validated string payload must contain valid UTF-8"
        );
        payload.string_mask = 0;
        payload.validated_utf8_mask = 0;
        Ok(Self {
            bytes: BytesReply::from_payload_bounded(account, payload, max_bytes)
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?,
        })
    }

    pub fn as_str(&self) -> &str {
        // SAFETY: Every `StringReply` constructor accepts only UTF-8-validated bytes (via
        // chunked validation or a managed `STRING_LAYOUT` slot validated at allocation).
        unsafe { std::str::from_utf8_unchecked(self.bytes.as_slice()) }
    }

    pub(crate) fn storage(&self) -> BytesReply {
        self.bytes.clone()
    }
}

impl fmt::Debug for StringReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("StringReply")
            .field(&self.as_str())
            .finish()
    }
}

#[derive(Clone)]
pub struct IntListReply {
    inner: Arc<ListContents>,
}

struct ListContents {
    values: ListStorage,
    _charge: Reservation,
}

const INLINE_REPLY_INTS: usize = 2;

enum ListStorage {
    Inline {
        len: u8,
        data: [i64; INLINE_REPLY_INTS],
    },
    Heap(Vec<i64>),
}

impl IntListReply {
    pub(crate) fn copy(account: &ResourceAccount, values: &[i64]) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process || values.len() > MAX_LIST_ELEMENTS {
            return Err("list reply requires a process account and at most 64 integers".into());
        }
        let inline = values.len() <= INLINE_REPLY_INTS;
        let extra = if inline {
            0
        } else {
            std::mem::size_of_val(values)
        };
        let charge = account.reserve(Resources {
            bytes: (std::mem::size_of::<ListContents>() + 128 + extra) as u64,
            ..Resources::default()
        })?;
        let values = if inline {
            let mut data = [0; INLINE_REPLY_INTS];
            data[..values.len()].copy_from_slice(values);
            ListStorage::Inline {
                len: values.len() as u8,
                data,
            }
        } else {
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(values.len())
                .map_err(|_| "list reply storage allocation failed")?;
            if owned.capacity() != values.len() {
                return Err("allocator changed list reply capacity".into());
            }
            owned.extend_from_slice(values);
            ListStorage::Heap(owned)
        };
        Ok(Self {
            inner: Arc::new(ListContents {
                values,
                _charge: charge,
            }),
        })
    }

    pub fn as_slice(&self) -> &[i64] {
        match &self.inner.values {
            ListStorage::Inline { len, data } => &data[..usize::from(*len)],
            ListStorage::Heap(values) => values,
        }
    }
}

impl PartialEq for IntListReply {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for IntListReply {}

impl fmt::Debug for IntListReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("IntListReply")
            .field(&self.as_slice())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn limits(bytes: u64) -> Resources {
        Resources {
            bytes,
            ..Resources::default()
        }
    }

    fn context(flag: &AtomicU32) -> ScalarContext {
        ScalarContext {
            control: flag,
            remaining_steps: 4096,
            slice_remaining: 4096,
            slow_path: None,
            data: std::ptr::null_mut(),
            stack_limit: 0,
            roots: std::ptr::null(),
            heap_call: None,
            heap_data: std::ptr::null_mut(),
            heap_slots: std::ptr::null_mut(),
            heap_free_bits: std::ptr::null_mut(),
            heap_capacity: 0,
            heap_free_hint: 0,
            heap_inline_allocs: 0,
            heap_inline_reuses: 0,
            heap_empty_list: 0,
            self_pid: 0,
            effect_call: None,
            output: wings_abi::ScalarOutput::default(),
            fault_stack: wings_abi::FaultStack::default(),
        }
    }

    fn payload(account: &ResourceAccount, text: &[u8]) -> BytePayload {
        let mut payload = BytePayload::new(account, 1, text.len()).unwrap();
        payload.string_mask = 1;
        payload.data.extend_from_slice(text);
        payload
    }

    #[test]
    fn byte_reply_storage_and_control_are_admitted_at_all_three_levels() {
        fn assert_send_sync<Value: Send + Sync>() {}
        assert_send_sync::<BytesReply>();
        for length in [0, 1, 65536] {
            let required = (length + std::mem::size_of::<ByteContents>() + 128) as u64;
            for restricted in 0..3 {
                let level_limits = |level| Resources {
                    bytes: required - u64::from(level == restricted),
                    ..Resources::default()
                };
                let runtime = ResourceAccount::runtime(level_limits(0));
                let tenant = runtime.tenant(level_limits(1)).unwrap();
                let process = tenant.process(level_limits(2)).unwrap();
                let mut payload = BytePayload::new(&process, 1, length).unwrap();
                payload.data.resize(length, 255);
                assert!(BytesReply::from_payload(&process, payload).is_err());
                assert_eq!(runtime.used(), Resources::default());
            }
            let runtime = ResourceAccount::runtime(limits(required));
            let tenant = runtime.tenant(runtime.limit()).unwrap();
            let process = tenant.process(runtime.limit()).unwrap();
            let mut payload = BytePayload::new(&process, 1, length).unwrap();
            payload.data.resize(length, 17);
            let reply = BytesReply::from_payload(&process, payload).unwrap();
            let cloned = reply.clone();
            assert_eq!(runtime.used().bytes, required);
            assert_eq!(reply.as_slice().as_ptr(), cloned.as_slice().as_ptr());
            drop((reply, process, tenant));
            assert_eq!(cloned.as_slice(), vec![17; length]);
            assert_eq!(runtime.used().bytes, required);
            drop(cloned);
            assert_eq!(runtime.used(), Resources::default());
        }
    }

    #[test]
    fn string_results_validate_utf8_preserve_types_and_outlive_source_accounts() {
        fn assert_send_sync<Value: Send + Sync>() {}
        assert_send_sync::<StringReply>();
        for text in [
            String::new(),
            "中😀\0".into(),
            "a".repeat(255) + "中😀",
            "😀".repeat(16384),
        ] {
            let runtime = ResourceAccount::runtime(limits(1 << 20));
            let tenant = runtime.tenant(limits(1 << 20)).unwrap();
            let process = tenant.process(limits(1 << 20)).unwrap();
            let flag = AtomicU32::new(0);
            let mut context = context(&flag);
            assert!(
                BytesReply::from_payload(&process, payload(&process, text.as_bytes())).is_err()
            );
            assert_eq!(runtime.used(), Resources::default());
            let result = StringReply::from_payload(
                &process,
                payload(&process, text.as_bytes()),
                &mut context,
            )
            .unwrap();
            let cloned = result.clone();
            let charged = runtime.used();
            assert!(charged.bytes >= text.len() as u64);
            assert_eq!(result.as_str().as_ptr(), cloned.as_str().as_ptr());
            drop((result, process, tenant));
            assert_eq!(cloned.as_str(), text);
            assert_eq!(runtime.used(), charged);
            drop(cloned);
            assert_eq!(runtime.used(), Resources::default());
        }
    }

    #[test]
    fn validated_string_reply_skips_rescan_and_enforces_mask_and_quota() {
        let cap = limits(1 << 20);
        let runtime = ResourceAccount::runtime(cap);
        let tenant = runtime.tenant(cap).unwrap();
        let process = tenant.process(cap).unwrap();
        for text in ["", "hello", "中😀\0", &"😀".repeat(16384)] {
            let reply =
                StringReply::from_validated_payload(&process, payload(&process, text.as_bytes()))
                    .unwrap();
            assert_eq!(reply.as_str(), text);
            drop(reply);
            assert_eq!(runtime.used(), Resources::default());
        }
        let mut wrong_mask = payload(&process, b"hello");
        wrong_mask.string_mask = 0;
        assert_eq!(
            StringReply::from_validated_payload(&process, wrong_mask).err(),
            Some(STATUS_INVALID_STRING)
        );
        assert_eq!(runtime.used(), Resources::default());
        let data = payload(&process, b"hello");
        let guard = process
            .reserve(Resources {
                bytes: cap.bytes - 5,
                ..Resources::default()
            })
            .unwrap();
        assert_eq!(
            StringReply::from_validated_payload(&process, data).err(),
            Some(STATUS_HEAP_EXHAUSTED)
        );
        drop(guard);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn string_result_invalid_encoding_budget_cancel_and_control_rejection_release_storage() {
        let cap = limits(1 << 20);
        let runtime = ResourceAccount::runtime(cap);
        let tenant = runtime.tenant(cap).unwrap();
        let process = tenant.process(cap).unwrap();
        let flag = AtomicU32::new(0);
        let mut context = context(&flag);
        for invalid in [
            vec![255],
            vec![0xf0, 0x9f],
            vec![b'a'; 255].into_iter().chain([0xe4, b'a']).collect(),
        ] {
            assert_eq!(
                StringReply::from_payload(&process, payload(&process, &invalid), &mut context)
                    .err(),
                Some(STATUS_INVALID_STRING)
            );
            assert_eq!(runtime.used(), Resources::default());
        }
        let text = vec![97; 65536];
        for budget in [0, 1, 64, 128, 255] {
            context.remaining_steps = budget;
            assert_eq!(
                StringReply::from_payload(&process, payload(&process, &text), &mut context).err(),
                Some(wings_abi::STATUS_BUDGET_EXHAUSTED)
            );
            assert_eq!(runtime.used(), Resources::default());
        }
        context.remaining_steps = 4096;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            StringReply::from_payload(&process, payload(&process, &text), &mut context).err(),
            Some(wings_abi::STATUS_CANCELLED)
        );
        assert_eq!(runtime.used(), Resources::default());
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        for account in [&runtime, &tenant] {
            assert_ne!(account.level(), ResourceLevel::Process);
            assert!(
                StringReply::from_payload(account, payload(account, b"hello"), &mut context)
                    .is_err()
            );
            assert_eq!(runtime.used(), Resources::default());
        }
        for account in [&runtime, &tenant, &process] {
            let data = payload(&process, b"hello");
            let guard = account
                .reserve(Resources {
                    bytes: cap.bytes - 5,
                    ..Resources::default()
                })
                .unwrap();
            assert_eq!(
                StringReply::from_payload(&process, data, &mut context).err(),
                Some(STATUS_HEAP_EXHAUSTED)
            );
            drop(guard);
            assert_eq!(runtime.used(), Resources::default());
        }
    }

    #[test]
    fn validated_string_replies_keep_exported_char_len_through_owned_completion() {
        let cap = limits(1 << 20);
        let runtime = ResourceAccount::runtime(cap);
        let tenant = runtime.tenant(cap).unwrap();
        let process = tenant.process(cap).unwrap();
        // 42 bytes / 14 scalar values: small enough to stay inline in the
        // payload, so the reply stores `Owned` bytes rather than a shared Arc.
        let text = "中😀".repeat(7);
        let mut exported = payload(&process, text.as_bytes());
        exported.validated_utf8_mask = 1;
        exported.char_len = Some(14);
        let reply = StringReply::from_validated_payload(&process, exported).unwrap();
        assert!(matches!(
            reply.storage().inner.bytes,
            crate::heap::ByteStorage::Owned(_)
        ));
        assert_eq!(reply.storage().char_len(), Some(14));
        let completion = BytePayload::string_completion(Some(reply));
        assert_eq!(completion.inline_char_len(2), Some(14));
        // Plain byte replies never carry a character count.
        let mut bytes_only = payload(&process, b"raw");
        bytes_only.string_mask = 0;
        let byte_reply = BytesReply::from_payload(&process, bytes_only).unwrap();
        assert_eq!(byte_reply.char_len(), None);
        drop((completion, byte_reply, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn list_reply_reserves_exact_bounded_storage_and_keeps_charge_through_clones() {
        fn assert_send_sync<Value: Send + Sync>() {}
        assert_send_sync::<IntListReply>();
        let runtime = ResourceAccount::runtime(limits(1 << 20));
        let tenant = runtime.tenant(limits(1 << 20)).unwrap();
        let process = tenant.process(limits(1 << 20)).unwrap();
        for count in [0, 1, 2, 3, 64] {
            let mut source = [i64::MIN; 64];
            source[1] = i64::MAX;
            let reply = IntListReply::copy(&process, &source[..count]).unwrap();
            assert_eq!(reply.as_slice(), &source[..count]);
            assert_eq!(
                matches!(reply.inner.values, ListStorage::Inline { .. }),
                count <= 2
            );
            let extra = if count <= 2 { 0 } else { count * 8 };
            let expected = (std::mem::size_of::<ListContents>() + 128 + extra) as u64;
            assert_eq!(process.used(), limits(expected));
            assert_eq!(tenant.used(), limits(expected));
            assert_eq!(runtime.used(), limits(expected));
            let cloned = reply.clone();
            assert_eq!(reply, cloned);
            assert_eq!(reply.as_slice().as_ptr(), cloned.as_slice().as_ptr());
            drop(reply);
            assert_eq!(process.used(), limits(expected));
            drop(cloned);
            assert_eq!(runtime.used(), Resources::default());
        }
        assert!(IntListReply::copy(&process, &[0; 65]).is_err());
        assert!(IntListReply::copy(&tenant, &[]).is_err());
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn list_reply_checks_each_account_level_before_copy_and_does_not_retain_owners() {
        let required = (std::mem::size_of::<ListContents>() + 128 + 64 * 8) as u64;
        for denied in 0..3 {
            let runtime =
                ResourceAccount::runtime(limits(if denied == 0 { required - 1 } else { required }));
            let tenant = runtime
                .tenant(limits(if denied == 1 { required - 1 } else { required }))
                .unwrap();
            let process = tenant
                .process(limits(if denied == 2 { required - 1 } else { required }))
                .unwrap();
            assert!(IntListReply::copy(&process, &[7; 64]).is_err());
            assert_eq!(runtime.used(), Resources::default());
        }
        let runtime = ResourceAccount::runtime(limits(required));
        let tenant = runtime.tenant(limits(required)).unwrap();
        let process = tenant.process(limits(required)).unwrap();
        let mut source = [7; 64];
        let reply = IntListReply::copy(&process, &source).unwrap();
        source.fill(0);
        drop((process, tenant));
        assert_eq!(reply.as_slice(), &[7; 64]);
        assert_eq!(runtime.used(), limits(required));
        drop(reply);
        assert_eq!(runtime.used(), Resources::default());
    }
}
