use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// Maximum bytes copied or scanned per uninterrupted chunk across byte/string
/// transfer, promotion, fill, and slice operations (`32 * 256 B = 8 KiB`).
pub(crate) const BYTE_WORK_CHUNK_BYTES: usize = 8 * 1024;
/// Equivalent 256-byte step budget for a single `BYTE_WORK_CHUNK_BYTES` slice.
pub(crate) const BYTE_WORK_CHUNK_STEPS: usize = BYTE_WORK_CHUNK_BYTES / 256;

/// Compact (8-byte), immutable, reference-counted byte buffer that can adopt an
/// exact-capacity `Vec<u8>` in O(1) without copying its backing allocation.
///
/// Unlike `Arc<[u8]>` (which always allocates and copies when constructed from
/// a `Vec<u8>`), `Arc<Box<[u8]>>` reuses the `Vec`'s existing heap buffer when
/// `vec.capacity() == vec.len()`, while keeping handle size at 8 bytes.
#[derive(Clone)]
#[repr(transparent)]
pub(crate) struct SharedBytes(Arc<Box<[u8]>>);

const _: () = assert!(std::mem::size_of::<SharedBytes>() == std::mem::size_of::<usize>());

impl SharedBytes {
    /// Adopts an exact-capacity `Vec<u8>` with zero byte copy (falls back
    /// safely to shrinking if the system allocator over-allocated capacity).
    #[inline]
    pub(crate) fn from_exact_vec(vec: Vec<u8>) -> Self {
        Self(Arc::new(vec.into_boxed_slice()))
    }

    /// Copies a byte slice into a newly allocated compact `SharedBytes`.
    #[cfg(test)]
    pub(crate) fn try_from_slice(bytes: &[u8]) -> Result<Self, String> {
        let mut vec = Vec::new();
        vec.try_reserve_exact(bytes.len())
            .map_err(|error| error.to_string())?;
        vec.extend_from_slice(bytes);
        Ok(Self::from_exact_vec(vec))
    }

    /// Copies a byte slice into a compact `SharedBytes` (infallible convenience).
    #[cfg(test)]
    #[inline]
    pub(crate) fn from_slice(bytes: &[u8]) -> Self {
        let mut vec = Vec::with_capacity(bytes.len());
        vec.extend_from_slice(bytes);
        Self::from_exact_vec(vec)
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Stable allocation identity pointer used for deduplicating shared segments
    /// in message accounting and `IoBuf` backing retention checks.
    #[inline]
    pub(crate) fn identity_ptr(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    #[inline]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

impl Deref for SharedBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for SharedBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for SharedBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || self.as_slice() == other.as_slice()
    }
}

impl Eq for SharedBytes {}

impl fmt::Debug for SharedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_slice(), f)
    }
}
