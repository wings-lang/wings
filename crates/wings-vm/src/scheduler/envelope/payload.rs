use crate::message_values::{BytePayload, ListPayload};

pub(crate) enum EnvelopePayload {
    /// Compact variant for byte/string/json payloads (avoids allocating
    /// `ListPayload`'s 96-byte inline `[i64; 8]` buffer on byte-only transfers).
    Bytes(BytePayload),
    /// Compact variant for list-only payloads.
    Lists(ListPayload),
    /// Combined variant when a message carries both list and byte payloads.
    Both {
        lists: ListPayload,
        bytes: BytePayload,
    },
}

impl EnvelopePayload {
    #[inline]
    pub(crate) fn lists(&self) -> &ListPayload {
        match self {
            Self::Lists(lists) | Self::Both { lists, .. } => lists,
            Self::Bytes(_) => ListPayload::empty_ref(),
        }
    }

    #[inline]
    pub(crate) fn bytes_ref(&self) -> Option<&BytePayload> {
        match self {
            Self::Bytes(bytes) | Self::Both { bytes, .. } => Some(bytes),
            Self::Lists(_) => None,
        }
    }

    #[inline]
    pub(crate) fn bytes_mut(&mut self) -> Option<&mut BytePayload> {
        match self {
            Self::Bytes(bytes) | Self::Both { bytes, .. } => Some(bytes),
            Self::Lists(_) => None,
        }
    }

    #[inline]
    pub(crate) fn parts_mut(&mut self) -> (&ListPayload, Option<&mut BytePayload>) {
        match self {
            Self::Bytes(bytes) => (ListPayload::empty_ref(), Some(bytes)),
            Self::Lists(lists) => (lists, None),
            Self::Both { lists, bytes } => (lists, Some(bytes)),
        }
    }
}

pub(in crate::scheduler) fn box_envelope_payload(
    lists: ListPayload,
    bytes: BytePayload,
) -> Option<Box<EnvelopePayload>> {
    let has_lists = lists.mask != 0 || !lists.is_empty();
    let has_bytes = !bytes.is_trivially_empty();
    match (has_lists, has_bytes) {
        (false, false) => None,
        (false, true) => Some(Box::new(EnvelopePayload::Bytes(bytes))),
        (true, false) => Some(Box::new(EnvelopePayload::Lists(lists))),
        (true, true) => Some(Box::new(EnvelopePayload::Both { lists, bytes })),
    }
}
