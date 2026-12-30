use super::ListPayload;
#[cfg(test)]
use super::MAX_MESSAGE_BYTES;
use crate::heap::SharedBytes;
use crate::{Reservation, ResourceAccount, Resources};

#[derive(Clone)]
pub(crate) struct SharedSegment {
    pub(crate) data: SharedBytes,
    pub(crate) char_len: Option<u32>,
}

#[derive(Default)]
pub(crate) struct BytePayload {
    pub mask: u64,
    pub string_mask: u64,
    pub(crate) shared_mask: u64,
    pub(crate) validated_utf8_mask: u64,
    pub data: Vec<u8>,
    pub shared: Option<SharedBytes>,
    /// Cached UTF-8 character count for the payload's string bytes. For a
    /// single-shared layout this describes the shared segment itself and is
    /// valid regardless of how many fields the mask carries (the segment is
    /// per-field metadata). For inline storage it is only meaningful when the
    /// payload carries exactly one byte field — `inline_char_len` enforces
    /// that distinction so a multi-field payload can never confuse one
    /// field's count for another's.
    pub(crate) char_len: Option<u32>,
    pub(crate) shared_segments: Option<Box<[SharedSegment]>>,
    pub(super) charge: Option<Reservation>,
    pub(super) reply: Option<crate::BytesReply>,
    pub(super) record_reply: Option<crate::RecordReply>,
    pub(super) completion: bool,
    pub(super) envelope_charged: bool,
    pub(super) context_offset: u8,
    pub(super) context: Option<Box<BytePayload>>,
}

impl BytePayload {
    #[cfg(test)]
    pub(crate) fn empty_ref() -> &'static Self {
        static EMPTY: BytePayload = BytePayload {
            mask: 0,
            string_mask: 0,
            shared_mask: 0,
            validated_utf8_mask: 0,
            data: Vec::new(),
            shared: None,
            char_len: None,
            shared_segments: None,
            charge: None,
            reply: None,
            record_reply: None,
            completion: false,
            envelope_charged: false,
            context_offset: 0,
            context: None,
        };
        &EMPTY
    }

    #[cfg(test)]
    pub(crate) fn new(
        account: &ResourceAccount,
        mask: u64,
        length: usize,
    ) -> Result<Self, crate::RuntimeError> {
        Self::new_bounded(account, mask, length, MAX_MESSAGE_BYTES)
    }

    pub(crate) fn new_bounded(
        account: &ResourceAccount,
        mask: u64,
        length: usize,
        max_bytes: usize,
    ) -> Result<Self, crate::RuntimeError> {
        if mask == 0 || length > max_bytes {
            return Err(crate::RuntimeError::InvalidArguments(
                "invalid byte message capacity or mask",
            ));
        }
        let charge = account.reserve(Resources {
            bytes: length as u64,
            ..Resources::default()
        })?;
        let mut data = Vec::new();
        data.try_reserve_exact(length)
            .map_err(|_| crate::RuntimeError::Other("byte message allocation failed"))?;
        if data.capacity() != length {
            return Err(crate::RuntimeError::Other(
                "allocator changed byte message capacity",
            ));
        }
        Ok(Self {
            mask,
            string_mask: 0,
            shared_mask: 0,
            validated_utf8_mask: 0,
            data,
            shared: None,
            char_len: None,
            shared_segments: None,
            charge: Some(charge),
            reply: None,
            record_reply: None,
            completion: false,
            envelope_charged: false,
            context_offset: 0,
            context: None,
        })
    }

    pub(crate) fn from_shared_with_meta_bounded(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        shared: SharedBytes,
        char_len: Option<u32>,
        max_bytes: usize,
    ) -> Result<Self, String> {
        if mask == 0
            || shared_mask.count_ones() != 1
            || (shared_mask & !mask) != 0
            || shared.len() > max_bytes
        {
            return Err("invalid shared byte message capacity or mask".into());
        }
        let charge = account.reserve(Resources {
            bytes: shared.len() as u64,
            ..Resources::default()
        })?;
        Ok(Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask: string_mask,
            data: Vec::new(),
            shared: Some(shared),
            char_len,
            shared_segments: None,
            charge: Some(charge),
            reply: None,
            record_reply: None,
            completion: false,
            envelope_charged: false,
            context_offset: 0,
            context: None,
        })
    }

    pub(crate) fn from_mixed_segments_bounded(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        inline_length: usize,
        segments: Box<[SharedSegment]>,
        max_bytes: usize,
    ) -> Result<Self, String> {
        Self::try_from_mixed_segments_bounded(
            account,
            mask,
            string_mask,
            shared_mask,
            inline_length,
            segments,
            max_bytes,
        )
        .map_err(|(error, _)| error)
    }

    /// Like `from_mixed_segments_bounded`, but hands `segments` back on failure
    /// so a caller can retry (e.g. after releasing spare buffers) without cloning
    /// the segment list up front.
    pub(crate) fn try_from_mixed_segments_bounded(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        inline_length: usize,
        segments: Box<[SharedSegment]>,
        max_bytes: usize,
    ) -> Result<Self, (String, Box<[SharedSegment]>)> {
        let shared_bytes = Self::unique_shared_bytes(&segments);
        let total = inline_length
            .checked_add(shared_bytes)
            .filter(|&n| n <= max_bytes)
            .ok_or_else(|| "invalid mixed byte message capacity".to_string());
        let total = match total {
            Ok(total) => total,
            Err(error) => return Err((error, segments)),
        };
        if mask == 0
            || (shared_mask & !mask) != 0
            || segments.len() != shared_mask.count_ones() as usize
        {
            return Err(("invalid mixed byte message mask".into(), segments));
        }
        let charge = match account.reserve(Resources {
            bytes: total as u64,
            ..Resources::default()
        }) {
            Ok(charge) => charge,
            Err(error) => return Err((error.into(), segments)),
        };
        let mut data = Vec::new();
        if inline_length > 0 {
            if let Err(error) = data.try_reserve_exact(inline_length) {
                return Err((error.to_string(), segments));
            }
            if data.capacity() != inline_length {
                return Err(("allocator changed byte message capacity".into(), segments));
            }
        }
        Ok(Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask: string_mask,
            data,
            shared: None,
            char_len: None,
            shared_segments: Some(segments),
            charge: Some(charge),
            reply: None,
            record_reply: None,
            completion: false,
            envelope_charged: false,
            context_offset: 0,
            context: None,
        })
    }

    pub(crate) fn completion(reply: Option<crate::BytesReply>) -> Self {
        Self {
            mask: 4,
            reply,
            completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn empty_completion(mask: u64, string_mask: u64) -> Self {
        Self {
            mask,
            string_mask,
            validated_utf8_mask: string_mask,
            completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn record_completion(
        reply: crate::RecordReply,
        mask: u64,
        string_mask: u64,
    ) -> Self {
        let shared_mask = reply.shared_mask() << 2;
        let validated_utf8_mask = reply.validated_utf8_mask() << 2;
        Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask,
            record_reply: Some(reply),
            completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn string_completion(reply: Option<crate::StringReply>) -> Self {
        let mut payload = Self::completion(reply.map(|reply| reply.storage()));
        payload.string_mask = 4;
        payload.validated_utf8_mask = 4;
        payload
    }

    pub(crate) fn attach_context(&mut self, offset: usize, context: Box<BytePayload>) {
        if context.mask == 0 {
            return;
        }
        debug_assert!(offset < 64);
        self.completion = true;
        self.mask |= context.mask << offset;
        self.string_mask |= context.string_mask << offset;
        self.shared_mask |= context.shared_mask << offset;
        self.validated_utf8_mask |= context.validated_utf8_mask << offset;
        self.context_offset = offset as u8;
        self.context = Some(context);
    }

    pub(crate) fn take_context(&mut self) -> Option<Box<BytePayload>> {
        self.context.take()
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        self.shared
            .as_deref()
            .or_else(|| self.reply.as_ref().map(crate::BytesReply::as_slice))
            .or_else(|| self.record_reply.as_ref().map(crate::RecordReply::bytes))
            .unwrap_or(&self.data)
    }

    #[inline]
    pub(crate) fn shared_entry_at(&self, index: usize) -> Option<(&SharedBytes, Option<usize>)> {
        if let Some(ctx) = &self.context {
            let offset = usize::from(self.context_offset);
            if index >= offset {
                return ctx.shared_entry_at(index - offset);
            }
        }
        if let Some(reply) = &self.reply {
            return (index == 2).then(|| reply.shared_entry()).flatten();
        }
        if let Some(rec) = &self.record_reply {
            return index
                .checked_sub(2)
                .and_then(|inner| rec.payload_bytes().shared_entry_at(inner));
        }
        let bit = 1u64 << index;
        if (self.shared_mask & bit) == 0 {
            return None;
        }
        if let Some(single) = &self.shared {
            return Some((single, self.char_len.map(|n| n as usize)));
        }
        let seg_idx = (self.shared_mask & (bit - 1)).count_ones() as usize;
        let seg = self.shared_segments.as_deref()?.get(seg_idx)?;
        Some((&seg.data, seg.char_len.map(|n| n as usize)))
    }

    /// Cached character count for an *inline* string field, covering both
    /// direct messages and reply completions. Unlike shared segments — whose
    /// counts are per-segment metadata — one payload-level count can only
    /// describe a payload carrying exactly one byte field, so single-shared
    /// layouts with extra zero-length fields deliberately report `None` here
    /// even though `shared_entry_at` still serves the segment's own count.
    #[inline]
    pub(crate) fn inline_char_len(&self, index: usize) -> Option<usize> {
        if let Some(ctx) = &self.context {
            let offset = usize::from(self.context_offset);
            if index >= offset {
                return ctx.inline_char_len(index - offset);
            }
        }
        if let Some(reply) = &self.reply {
            return (index == 2)
                .then(|| reply.char_len())
                .flatten()
                .map(|n| n as usize);
        }
        if let Some(rec) = &self.record_reply {
            return index
                .checked_sub(2)
                .and_then(|inner| rec.payload_bytes().inline_char_len(inner));
        }
        if self.mask.count_ones() != 1 || (self.shared_mask & (1u64 << index)) != 0 {
            return None;
        }
        self.char_len.map(|n| n as usize)
    }

    #[inline]
    pub(crate) fn segment_slice(&self, index: usize, encoded_arg: i64) -> &[u8] {
        if let Some(ctx) = &self.context {
            let offset = usize::from(self.context_offset);
            if index >= offset {
                return ctx.segment_slice(index - offset, encoded_arg);
            }
        }
        if let Some((shared, _)) = self.shared_entry_at(index) {
            return shared.as_ref();
        }
        let (start, length) = ListPayload::segment(encoded_arg);
        &self.as_slice()[start..start + length]
    }

    pub(crate) fn take_charge(&mut self) -> Option<Reservation> {
        self.charge.take()
    }

    pub(crate) fn from_single_shared_raw(
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        shared: SharedBytes,
        char_len: Option<u32>,
        charge: Option<Reservation>,
    ) -> Self {
        let envelope_charged = charge.is_none();
        Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask: string_mask,
            data: Vec::new(),
            shared: Some(shared),
            char_len,
            shared_segments: None,
            charge,
            reply: None,
            record_reply: None,
            completion: false,
            envelope_charged,
            context_offset: 0,
            context: None,
        }
    }

    pub(crate) fn is_single_shared_only(&self) -> bool {
        !self.completion
            && self.data.is_empty()
            && self.shared.is_some()
            && self.shared_segments.is_none()
            && self.reply.is_none()
            && self.record_reply.is_none()
            && self.context.is_none()
    }

    #[allow(clippy::result_large_err, clippy::type_complexity)]
    pub(crate) fn into_single_shared(
        mut self,
    ) -> Result<(u64, u64, u64, SharedBytes, Option<u32>, Option<Reservation>), Self> {
        if !self.is_single_shared_only() {
            return Err(self);
        }
        let shared = self.shared.take().expect("single shared checked");
        let charge = self.charge.take();
        Ok((
            self.mask,
            self.string_mask,
            self.shared_mask,
            shared,
            self.char_len,
            charge,
        ))
    }

    pub(crate) fn is_trivially_empty(&self) -> bool {
        self.mask == 0
            && self.string_mask == 0
            && self.shared_mask == 0
            && self.data.is_empty()
            && self.data.capacity() == 0
            && self.shared.is_none()
            && self.shared_segments.is_none()
            && self.charge.is_none()
            && self.reply.is_none()
            && self.record_reply.is_none()
            && !self.completion
            && self.context.is_none()
    }

    #[cfg(test)]
    pub(crate) fn from_shared_with_meta(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        shared: SharedBytes,
        char_len: Option<u32>,
    ) -> Result<Self, String> {
        Self::from_shared_with_meta_bounded(
            account,
            mask,
            string_mask,
            shared_mask,
            shared,
            char_len,
            MAX_MESSAGE_BYTES,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_mixed_segments(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        inline_length: usize,
        segments: Box<[SharedSegment]>,
    ) -> Result<Self, String> {
        Self::from_mixed_segments_bounded(
            account,
            mask,
            string_mask,
            shared_mask,
            inline_length,
            segments,
            MAX_MESSAGE_BYTES,
        )
    }

    #[cfg(test)]
    pub(crate) fn transfer(&mut self, target: &ResourceAccount) -> Result<(), crate::RuntimeError> {
        if self.completion {
            return Err(crate::RuntimeError::Other(
                "shared byte completion cannot be transferred as a message",
            ));
        }
        if let Some(charge) = &mut self.charge {
            charge.transfer(target)?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn admit_into_envelope(
        &mut self,
        target: &ResourceAccount,
        envelope_bytes: u64,
    ) -> Result<u32, crate::RuntimeError> {
        if self.completion {
            return Err(crate::RuntimeError::Other(
                "shared byte completion cannot be transferred as a message",
            ));
        }
        let had_charge = self.charge.is_some();
        let res = target.admit_envelope_with_bytes(envelope_bytes, &mut self.charge)?;
        self.envelope_charged |= had_charge && self.charge.is_none();
        Ok(res)
    }
}
