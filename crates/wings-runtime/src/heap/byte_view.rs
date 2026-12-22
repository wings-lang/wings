use super::*;

pub(crate) enum ByteStorage {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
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
