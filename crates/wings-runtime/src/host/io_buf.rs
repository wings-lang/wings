//! Owned, segmented read-only I/O buffers (`IoBuf`) for bounded, zero-copy
//! outbound network writes.
//!
//! An `IoBuf` composes up to [`MAX_IO_BUF_SEGMENTS`] read-only segments
//! (inline headers/trailers, shared immutable [`SharedBytes`] slices, or owned
//! chunks) that are strictly `Send + Sync + 'static` and never borrow actor
//! heap pointers. Plain TCP uses `write_vectored` via [`IoBufCursor`] tracking
//! `(segment_index, segment_offset)`; TLS and contiguous-write transports use
//! bounded stack-buffer chunked copying via [`write_iobuf_chunked`].

use std::io::{self, IoSlice};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::heap::SharedBytes;
use crate::{HostcallError, Reservation, ResourceAccount, Resources};

/// Hard ceiling on segments in a single `IoBuf` (matches OS `IOV_MAX` safely
/// and keeps stack `IoSlice` arrays compact).
pub(crate) const MAX_IO_BUF_SEGMENTS: usize = 16;
/// Inline segment storage threshold (avoids heap allocations for small frames,
/// headers, and trailers).
pub(crate) const MAX_IO_SEGMENT_INLINE: usize = 64;
/// Bounded stack scratch chunk size for TLS or contiguous-buffer transports.
pub(crate) const TLS_COPY_CHUNK_BYTES: usize = 4096;
/// Default ceiling on total inflight outbound write bytes across a driver.
pub(crate) const DEFAULT_MAX_INFLIGHT_WRITE_BYTES: usize = 16 << 20;
/// Minimum coverage ratio (`slice * 2 >= backing`) required to retain a
/// `SharedBytes` backing larger than 256 bytes without compacting it.
pub(crate) const MAX_RETAINED_BACKING_MULTIPLIER: usize = 2;

#[derive(Clone)]
pub(crate) enum IoSegment {
    Inline {
        buf: [u8; MAX_IO_SEGMENT_INLINE],
        len: u8,
    },
    Shared {
        data: SharedBytes,
        start: usize,
        len: usize,
    },
    Owned(Box<[u8]>),
}

impl IoSegment {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Shared { data, start, len } => &data.as_slice()[*start..*start + *len],
            Self::Owned(bytes) => bytes,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Shared { len, .. } => *len,
            Self::Owned(bytes) => bytes.len(),
        }
    }

    #[inline]
    fn shared_identity(&self) -> Option<usize> {
        match self {
            Self::Shared { data, .. } => Some(data.identity_ptr()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IoBufLimits {
    pub max_segments: usize,
    pub max_bytes: usize,
    pub max_retained_bytes: usize,
}

impl IoBufLimits {
    pub(crate) const fn for_hostcall() -> Self {
        Self {
            max_segments: MAX_IO_BUF_SEGMENTS,
            max_bytes: crate::MAX_HOSTCALL_PAYLOAD_BYTES,
            max_retained_bytes: crate::MAX_HOSTCALL_PAYLOAD_BYTES * 2,
        }
    }

    #[cfg(test)]
    pub(crate) const fn custom(
        max_segments: usize,
        max_bytes: usize,
        max_retained_bytes: usize,
    ) -> Self {
        Self {
            max_segments,
            max_bytes,
            max_retained_bytes,
        }
    }
}

pub(crate) struct IoBufBuilder {
    limits: IoBufLimits,
    segments: Vec<IoSegment>,
    total_bytes: usize,
    retained_backing_bytes: usize,
    owned_bytes: usize,
}

impl IoBufBuilder {
    pub(crate) fn new(limits: IoBufLimits) -> Self {
        Self {
            limits: IoBufLimits {
                max_segments: limits.max_segments.clamp(1, MAX_IO_BUF_SEGMENTS),
                ..limits
            },
            segments: Vec::new(),
            total_bytes: 0,
            retained_backing_bytes: 0,
            owned_bytes: 0,
        }
    }

    fn check_segment_and_bytes(&self, add_len: usize) -> Result<(), HostcallError> {
        if self.segments.len() >= self.limits.max_segments {
            return Err(HostcallError::PayloadTooLarge);
        }
        if self
            .total_bytes
            .checked_add(add_len)
            .is_none_or(|next| next > self.limits.max_bytes)
        {
            return Err(HostcallError::PayloadTooLarge);
        }
        Ok(())
    }

    /// Appends a copied slice (`Inline` for `<= 64 B`, `Owned` otherwise).
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), HostcallError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.check_segment_and_bytes(bytes.len())?;
        let next_retained = self
            .retained_backing_bytes
            .saturating_add(self.owned_bytes)
            .saturating_add(bytes.len());
        if next_retained > self.limits.max_retained_bytes {
            return Err(HostcallError::PayloadTooLarge);
        }
        if bytes.len() <= MAX_IO_SEGMENT_INLINE {
            let mut buf = [0u8; MAX_IO_SEGMENT_INLINE];
            buf[..bytes.len()].copy_from_slice(bytes);
            self.segments
                .try_reserve(1)
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            self.segments.push(IoSegment::Inline {
                buf,
                len: bytes.len() as u8,
            });
        } else {
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(bytes.len())
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            owned.extend_from_slice(bytes);
            #[cfg(feature = "transfer-probe")]
            crate::allocator::record_payload_copy(bytes.len());
            self.segments
                .try_reserve(1)
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            self.segments
                .push(IoSegment::Owned(owned.into_boxed_slice()));
        }
        self.total_bytes += bytes.len();
        self.owned_bytes += bytes.len();
        Ok(())
    }

    /// Appends a read-only slice of an immutable `SharedBytes` buffer without
    /// copying. Compacts tiny slices of oversized backings (`len * 2 < backing`
    /// when `backing > 256 B`) so a small slice never pins a large buffer.
    pub(crate) fn push_shared_slice(
        &mut self,
        data: SharedBytes,
        start: usize,
        len: usize,
    ) -> Result<(), HostcallError> {
        if len == 0 {
            return Ok(());
        }
        let end = start
            .checked_add(len)
            .ok_or_else(|| HostcallError::ExecutionFailed("IoBuf slice overflow".into()))?;
        if end > data.len() {
            return Err(HostcallError::ExecutionFailed(
                "IoBuf shared slice out of bounds".into(),
            ));
        }
        let already_retained = self
            .segments
            .iter()
            .any(|seg| seg.shared_identity() == Some(data.identity_ptr()));
        if !already_retained
            && data.len() > 256
            && len.saturating_mul(MAX_RETAINED_BACKING_MULTIPLIER) < data.len()
        {
            return self.push_bytes(&data.as_slice()[start..end]);
        }
        self.check_segment_and_bytes(len)?;
        let add_backing = if already_retained { 0 } else { data.len() };
        let next_retained = self
            .retained_backing_bytes
            .saturating_add(add_backing)
            .saturating_add(self.owned_bytes);
        if next_retained > self.limits.max_retained_bytes {
            return Err(HostcallError::PayloadTooLarge);
        }
        self.segments
            .try_reserve(1)
            .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
        self.segments.push(IoSegment::Shared { data, start, len });
        self.total_bytes += len;
        self.retained_backing_bytes += add_backing;
        Ok(())
    }

    pub(crate) fn build(self, account: &ResourceAccount) -> Result<IoBuf, HostcallError> {
        let meta_bytes = self
            .segments
            .capacity()
            .saturating_mul(std::mem::size_of::<IoSegment>());
        let charge_bytes = self
            .owned_bytes
            .saturating_add(self.retained_backing_bytes)
            .saturating_add(meta_bytes);
        let charge = account
            .reserve(Resources {
                bytes: charge_bytes as u64,
                ..Resources::default()
            })
            .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
        Ok(IoBuf {
            segments: self.segments,
            total_bytes: self.total_bytes,
            retained_backing_bytes: self.retained_backing_bytes,
            owned_bytes: self.owned_bytes,
            _charge: charge,
        })
    }
}

/// Owned, bounded, read-only segmented write buffer.
pub(crate) struct IoBuf {
    segments: Vec<IoSegment>,
    total_bytes: usize,
    retained_backing_bytes: usize,
    owned_bytes: usize,
    _charge: Reservation,
}

const fn _assert_send_sync_static<T: Send + Sync + 'static>() {}
const _: () = _assert_send_sync_static::<IoBuf>();

impl IoBuf {
    /// Builds a single-segment `IoBuf` for an outbound TCP body, reusing
    /// `shared` zero-copy when it matches `body` at `offset`.
    pub(crate) fn from_wire_body(
        account: &ResourceAccount,
        body: &[u8],
        shared: Option<SharedBytes>,
        offset: usize,
        limits: IoBufLimits,
    ) -> Result<Option<Self>, HostcallError> {
        if body.is_empty() {
            return Ok(None);
        }
        let mut builder = IoBufBuilder::new(limits);
        if let Some(shared) = shared
            && offset
                .checked_add(body.len())
                .is_some_and(|end| end <= shared.len() && &shared.as_slice()[offset..end] == body)
        {
            builder.push_shared_slice(shared, offset, body.len())?;
        } else {
            builder.push_bytes(body)?;
        }
        Ok(Some(builder.build(account)?))
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn segment_count(&self) -> usize {
        self.segments.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn retained_backing_bytes(&self) -> usize {
        self.retained_backing_bytes
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn owned_bytes(&self) -> usize {
        self.owned_bytes
    }

    /// Bytes counted against the driver's inflight outbound write ceiling.
    #[inline]
    pub(crate) fn inflight_bytes(&self) -> usize {
        self.retained_backing_bytes
            .saturating_add(self.owned_bytes)
            .max(self.total_bytes)
    }

    #[inline]
    pub(crate) fn cursor(&self) -> IoBufCursor<'_> {
        IoBufCursor {
            segments: &self.segments,
            seg_index: 0,
            seg_offset: 0,
            remaining: self.total_bytes,
        }
    }
}

/// Cursor tracking `(seg_index, seg_offset)` across short/partial writes.
pub(crate) struct IoBufCursor<'a> {
    segments: &'a [IoSegment],
    seg_index: usize,
    seg_offset: usize,
    remaining: usize,
}

impl<'a> IoBufCursor<'a> {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.remaining == 0
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn remaining(&self) -> usize {
        self.remaining
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn position(&self) -> (usize, usize) {
        (self.seg_index, self.seg_offset)
    }

    /// Populates `out` with the remaining unread `IoSlice`s starting at the
    /// current `(seg_index, seg_offset)` and returns the count written.
    pub(crate) fn fill_io_slices(&self, out: &mut [IoSlice<'a>; MAX_IO_BUF_SEGMENTS]) -> usize {
        let mut count = 0usize;
        for (i, seg) in self.segments.iter().enumerate().skip(self.seg_index) {
            let start = if i == self.seg_index {
                self.seg_offset
            } else {
                0
            };
            let slice = &seg.as_slice()[start..];
            if !slice.is_empty() {
                out[count] = IoSlice::new(slice);
                count += 1;
                if count == MAX_IO_BUF_SEGMENTS {
                    break;
                }
            }
        }
        count
    }

    /// Advances `(seg_index, seg_offset)` by `written` bytes across segment boundaries.
    pub(crate) fn advance(&mut self, mut written: usize) {
        debug_assert!(written <= self.remaining);
        written = written.min(self.remaining);
        self.remaining -= written;
        while written > 0 && self.seg_index < self.segments.len() {
            let seg_len = self.segments[self.seg_index].len();
            let avail = seg_len - self.seg_offset;
            if written < avail {
                self.seg_offset += written;
                return;
            }
            written -= avail;
            self.seg_index += 1;
            self.seg_offset = 0;
        }
    }

    /// Copies up to `dst.len()` bytes across segment boundaries into `dst` and
    /// advances the cursor.
    pub(crate) fn copy_chunk(&mut self, dst: &mut [u8]) -> usize {
        let mut copied = 0usize;
        while copied < dst.len() && self.remaining > 0 && self.seg_index < self.segments.len() {
            let seg = self.segments[self.seg_index].as_slice();
            let avail = &seg[self.seg_offset..];
            let take = avail.len().min(dst.len() - copied);
            dst[copied..copied + take].copy_from_slice(&avail[..take]);
            copied += take;
            self.advance(take);
        }
        copied
    }
}

/// Writes an `IoBuf` to a plain `AsyncWrite` stream using vectored I/O
/// (`write_vectored`), advancing `(seg_index, seg_offset)` on every partial write.
pub(crate) async fn write_iobuf_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    buf: &IoBuf,
) -> io::Result<()> {
    let mut cursor = buf.cursor();
    while !cursor.is_empty() {
        let mut slices = [IoSlice::new(&[]); MAX_IO_BUF_SEGMENTS];
        let count = cursor.fill_io_slices(&mut slices);
        if count == 0 {
            break;
        }
        let written = writer.write_vectored(&slices[..count]).await?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write segmented IoBuf to transport",
            ));
        }
        cursor.advance(written);
    }
    Ok(())
}

/// Writes an `IoBuf` to a TLS or contiguous-buffer transport using a bounded
/// stack scratch buffer (`TLS_COPY_CHUNK_BYTES`) and final flush.
pub(crate) async fn write_iobuf_chunked<W: AsyncWrite + Unpin>(
    writer: &mut W,
    buf: &IoBuf,
) -> io::Result<()> {
    let mut cursor = buf.cursor();
    let mut scratch = [0u8; TLS_COPY_CHUNK_BYTES];
    while !cursor.is_empty() {
        let n = cursor.copy_chunk(&mut scratch);
        if n == 0 {
            break;
        }
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(n);
        writer.write_all(&scratch[..n]).await?;
    }
    writer.flush().await
}

/// Driver-wide atomic ceiling on inflight outbound write bytes so slow peers
/// cannot queue unbounded write buffers.
pub(crate) struct InflightWriteLimiter {
    current: AtomicUsize,
    limit: usize,
}

impl InflightWriteLimiter {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            current: AtomicUsize::new(0),
            limit,
        })
    }

    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        bytes: usize,
    ) -> Result<InflightWriteGuard, HostcallError> {
        if bytes == 0 {
            return Ok(InflightWriteGuard {
                limiter: self.clone(),
                bytes: 0,
            });
        }
        let mut cur = self.current.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(bytes) else {
                return Err(HostcallError::ResourceExhausted(
                    "outbound TCP inflight write bytes limit reached".into(),
                ));
            };
            if next > self.limit {
                return Err(HostcallError::ResourceExhausted(
                    "outbound TCP inflight write bytes limit reached".into(),
                ));
            }
            match self
                .current
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    return Ok(InflightWriteGuard {
                        limiter: self.clone(),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn current_bytes(&self) -> usize {
        self.current.load(Ordering::Acquire)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }
}

pub(crate) struct InflightWriteGuard {
    limiter: Arc<InflightWriteLimiter>,
    bytes: usize,
}

impl Drop for InflightWriteGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.limiter.current.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}
