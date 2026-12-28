use super::*;

pub(super) struct FreeBits {
    /// When `slots.len() <= 64`, stores the inline 64-bit bitmap directly.
    /// When `slots.len() > 64`, stores a heap pointer `*mut u64` allocated via
    /// `allocate_array(words, ...)` with length `slots.len().div_ceil(64)`.
    /// Keeping `FreeBits` at 8 bytes (instead of a 24-byte `enum`) saves 32 B
    /// across `RecordHeap.free_bits` and `Nursery.old_bits`.
    word_or_ptr: u64,
}

impl FreeBits {
    pub(super) fn new_all_free(capacity: usize) -> Result<Self, String> {
        if capacity <= 64 {
            let word = if capacity == 64 {
                u64::MAX
            } else {
                (1u64 << capacity) - 1
            };
            Ok(Self { word_or_ptr: word })
        } else {
            let bitmap_words = capacity.div_ceil(64);
            let layout = std::alloc::Layout::array::<u64>(bitmap_words)
                .map_err(|error| error.to_string())?;
            // SAFETY: `capacity > 64` implies `bitmap_words >= 2`, so `layout` has non-zero size.
            let ptr = unsafe { std::alloc::alloc(layout) }.cast::<u64>();
            if ptr.is_null() {
                return Err("record bitmap allocation failed".into());
            }
            for i in 0..bitmap_words {
                // SAFETY: `ptr` is freshly allocated for `bitmap_words` `u64`s and `i < bitmap_words`.
                unsafe { ptr.add(i).write(u64::MAX) };
            }
            let tail_bits = capacity & 63;
            if tail_bits != 0 {
                // SAFETY: `bitmap_words >= 2`, so `bitmap_words - 1` is in bounds of `ptr`.
                unsafe { ptr.add(bitmap_words - 1).write((1u64 << tail_bits) - 1) };
            }
            Ok(Self {
                word_or_ptr: ptr as usize as u64,
            })
        }
    }

    pub(super) fn new_zeroed(capacity: usize) -> Result<Self, String> {
        if capacity <= 64 {
            Ok(Self { word_or_ptr: 0 })
        } else {
            let bitmap_words = capacity.div_ceil(64);
            let layout = std::alloc::Layout::array::<u64>(bitmap_words)
                .map_err(|error| error.to_string())?;
            // SAFETY: `capacity > 64` implies `bitmap_words >= 2`, so `layout` has non-zero size.
            let ptr = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<u64>();
            if ptr.is_null() {
                return Err("record bitmap allocation failed".into());
            }
            Ok(Self {
                word_or_ptr: ptr as usize as u64,
            })
        }
    }

    /// Releases heap-allocated words if `capacity > 64` and resets to 0.
    #[inline]
    pub(super) fn release(&mut self, capacity: usize) {
        if capacity > 64 && self.word_or_ptr != 0 {
            let words = capacity.div_ceil(64);
            let ptr = self.word_or_ptr as usize as *mut u64;
            self.word_or_ptr = 0;
            let layout = std::alloc::Layout::array::<u64>(words).expect("valid bitmap layout");
            // SAFETY: `ptr` was allocated with `Layout::array::<u64>(words)` and zeroed above.
            unsafe { std::alloc::dealloc(ptr.cast::<u8>(), layout) };
        } else {
            self.word_or_ptr = 0;
        }
    }

    #[inline]
    pub(super) fn as_slice(&self, capacity: usize) -> &[u64] {
        if capacity <= 64 {
            std::slice::from_ref(&self.word_or_ptr)
        } else {
            let words = capacity.div_ceil(64);
            debug_assert!(self.word_or_ptr != 0);
            // SAFETY: `capacity > 64` stores a live `u64`-aligned allocation of `words` initialized words.
            unsafe { std::slice::from_raw_parts(self.word_or_ptr as usize as *const u64, words) }
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self, capacity: usize) -> &mut [u64] {
        if capacity <= 64 {
            std::slice::from_mut(&mut self.word_or_ptr)
        } else {
            let words = capacity.div_ceil(64);
            debug_assert!(self.word_or_ptr != 0);
            // SAFETY: `&mut self` grants exclusive access to the `words`-word allocation.
            unsafe { std::slice::from_raw_parts_mut(self.word_or_ptr as usize as *mut u64, words) }
        }
    }

    #[inline]
    pub(super) fn as_mut_ptr(&mut self, capacity: usize) -> *mut u64 {
        if capacity <= 64 {
            std::ptr::from_mut(&mut self.word_or_ptr)
        } else {
            self.word_or_ptr as usize as *mut u64
        }
    }

    #[inline]
    pub(super) fn len(capacity: usize) -> usize {
        capacity.div_ceil(64)
    }
}

/// Compact heap-resident byte buffer stored inside `BufferPool` and
/// `spare_buffers`. Drops the 40-byte `Reservation` and 8-byte `heap` ID
/// because ownership and accounting belong to `RecordHeap`.
pub(super) struct StoredBuffer {
    pub(super) storage: ByteStorage,
    pub(super) charged_bytes: u32,
}

impl StoredBuffer {
    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        self.storage.as_slice()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub(super) fn is_owned_with_capacity(&self, capacity: usize) -> bool {
        matches!(&self.storage, ByteStorage::Owned(vec) if vec.capacity() == capacity)
    }

    #[inline]
    pub(super) fn clear_if_owned(&mut self) -> bool {
        match &mut self.storage {
            ByteStorage::Owned(vec) => {
                vec.clear();
                true
            }
            _ => false,
        }
    }

    pub(super) fn promote_shared(&mut self) -> Option<Arc<[u8]>> {
        match &mut self.storage {
            ByteStorage::Shared(arc) => Some(Arc::clone(arc)),
            ByteStorage::View(..) => None,
            ByteStorage::Owned(vec) => {
                let owned = std::mem::take(vec);
                #[cfg(feature = "transfer-probe")]
                crate::allocator::record_payload_copy(owned.len());
                let shared: Arc<[u8]> = Arc::from(owned);
                self.storage = ByteStorage::Shared(Arc::clone(&shared));
                Some(shared)
            }
        }
    }

    pub(super) fn into_byte_buffer(self, heap: u64, account: &ResourceAccount) -> ByteBuffer {
        ByteBuffer {
            storage: self.storage,
            heap,
            _charge: Reservation::from_raw_bytes(account, u64::from(self.charged_bytes)),
        }
    }
}
