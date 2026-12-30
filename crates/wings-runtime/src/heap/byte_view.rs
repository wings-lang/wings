use super::*;

pub(crate) fn decode_int_slice_at(bytes: &[u8], index: usize) -> i64 {
    let off = index * 8;
    let raw: [u8; 8] = bytes[off..off + 8].try_into().expect("8-byte int slice");
    i64::from_ne_bytes(raw)
}

pub(crate) fn encode_int_slice(values: &[i64]) -> SharedBytes {
    let mut raw = Vec::with_capacity(values.len() * 8);
    for &v in values {
        raw.extend_from_slice(&v.to_ne_bytes());
    }
    SharedBytes::from_exact_vec(raw)
}

pub(crate) fn decode_int_slice_all(bytes: &[u8], start: usize, len: usize, out: &mut [i64]) {
    for (i, slot) in out.iter_mut().enumerate().take(len) {
        *slot = decode_int_slice_at(bytes, start + i);
    }
}

impl ByteBuffer {
    pub(crate) fn from_exact_owned(heap: u64, data: Vec<u8>, charge: Reservation) -> Self {
        debug_assert_eq!(data.len(), data.capacity());
        debug_assert_eq!(data.len() as u64, charge.amount().bytes);
        Self {
            storage: ByteStorage::Owned(data),
            heap,
            _charge: charge,
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        self.storage.as_slice()
    }

    pub(crate) fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        match &mut self.storage {
            ByteStorage::Owned(vec) => vec,
            _ => unreachable!("shared byte buffer is read-only"),
        }
    }

    #[inline]
    pub(crate) fn charged_bytes(&self) -> u64 {
        self._charge.amount().bytes
    }

    pub(in crate::heap) fn into_stored(self) -> StoredBuffer {
        let charged = self._charge.into_raw_bytes();
        StoredBuffer {
            storage: self.storage,
            charged_bytes: u32::try_from(charged).expect("byte buffer charge fits in u32"),
        }
    }
}

pub(crate) enum ByteStorage {
    Owned(Vec<u8>),
    Shared(SharedBytes),
    View(Arc<ByteBacking>, u32, u32),
}

pub(crate) struct ByteBacking {
    storage: ByteStorage,
    _backing: Reservation,
    _control: Reservation,
}

impl ByteStorage {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Shared(bytes) => bytes,
            Self::View(owner, start, len) => {
                &owner.storage.as_slice()[*start as usize..][..*len as usize]
            }
        }
    }

    pub(super) fn backing_len(&self) -> usize {
        match self {
            Self::View(owner, ..) => owner.storage.as_slice().len(),
            _ => self.as_slice().len(),
        }
    }
}

impl RecordHeap {
    pub(crate) fn try_byte_view(
        &mut self,
        source: HeapRef,
        start: usize,
        len: usize,
    ) -> Option<ByteBuffer> {
        if len < SHARED_BYTES_THRESHOLD {
            return None;
        }
        let slot = self.validate(source).ok()?;
        if slot.layout != BYTES_LAYOUT {
            return None;
        }
        let buf_idx = slot.extra.buffer_index()?;
        let buffer = self.buffers.get_mut(buf_idx)?;
        let backing_len = buffer.storage.backing_len();
        if start.checked_add(len)? > buffer.len() || len < backing_len.div_ceil(2) {
            return None;
        }
        let (owner, offset) = match &buffer.storage {
            ByteStorage::View(owner, offset, _) => (owner.clone(), *offset),
            _ => {
                let control = std::mem::size_of::<ByteBacking>() + 2 * std::mem::size_of::<usize>();
                let control = self.account.reserve_bytes(control as u64).ok()?;
                let charged = std::mem::take(&mut buffer.charged_bytes);
                self.buffer_bytes -= charged;
                let backing = Reservation::from_raw_bytes(&self.account, u64::from(charged));
                let storage =
                    std::mem::replace(&mut buffer.storage, ByteStorage::Owned(Vec::new()));
                let owner = Arc::new(ByteBacking {
                    storage,
                    _backing: backing,
                    _control: control,
                });
                buffer.storage = ByteStorage::View(owner.clone(), 0, backing_len as u32);
                self.slots[source.slot as usize].unique = 0;
                (owner, 0)
            }
        };
        Some(ByteBuffer {
            storage: ByteStorage::View(owner, offset + start as u32, len as u32),
            heap: self.identity,
            _charge: Reservation::from_raw_bytes(&self.account, 0),
        })
    }
}
