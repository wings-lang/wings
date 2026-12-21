use super::*;

pub(crate) enum ByteStorage {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
    View(Arc<ByteBacking>, u32, u32),
}

pub(crate) struct ByteBacking {
    storage: ByteStorage,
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
        let buffer = self.buffers.get_mut(slot.extra.buffer_index()?)?;
        let backing_len = buffer.storage.backing_len();
        if start.checked_add(len)? > buffer.len() || len < backing_len.div_ceil(2) {
            return None;
        }
        // Charge each view for the entire backing it can keep alive after GC.
        let charge = self.account.reserve_bytes(backing_len as u64).ok()?;
        let (owner, offset) = match &buffer.storage {
            ByteStorage::View(owner, offset, _) => (owner.clone(), *offset),
            _ => {
                let control = std::mem::size_of::<ByteBacking>() + 2 * std::mem::size_of::<usize>();
                let control = self.account.reserve_bytes(control as u64).ok()?;
                let storage =
                    std::mem::replace(&mut buffer.storage, ByteStorage::Owned(Vec::new()));
                let owner = Arc::new(ByteBacking {
                    storage,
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
            _charge: charge,
        })
    }
}
