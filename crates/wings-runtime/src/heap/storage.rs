use std::alloc::{Layout, alloc};

use super::{INLINE_RECORD_FIELDS, MAX_FIELDS};

pub(super) fn allocate_array<Value: Copy>(
    length: usize,
    value: Value,
) -> Result<Box<[Value]>, String> {
    let layout = Layout::array::<Value>(length).map_err(|error| error.to_string())?;
    if layout.size() == 0 {
        return Err("record storage must have a nonzero allocation size".into());
    }
    // SAFETY: `layout.size() > 0` was verified above.
    let pointer = unsafe { alloc(layout) }.cast::<Value>();
    if pointer.is_null() {
        return Err("record storage allocation failed".into());
    }
    for index in 0..length {
        // SAFETY: `pointer` is freshly allocated for `length` `Value`s and `index < length`.
        unsafe { pointer.add(index).write(value) };
    }
    // SAFETY: All `length` elements were initialized with `Layout::array::<Value>(length)`.
    Ok(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) })
}

const SMALL_OVERFLOW_COUNT: usize = 2;
const FULL_OVERFLOW_COUNT: usize = 6;
pub(super) const LARGE_OVERFLOW_COUNT: usize = MAX_FIELDS - INLINE_RECORD_FIELDS;
pub(super) const SMALL_OVERFLOW_BYTES: u64 =
    std::mem::size_of::<[u64; SMALL_OVERFLOW_COUNT]>() as u64;
pub(super) const OVERFLOW_FIELD_BYTES: u64 =
    std::mem::size_of::<[u64; FULL_OVERFLOW_COUNT]>() as u64;
pub(super) const LARGE_OVERFLOW_BYTES: u64 =
    std::mem::size_of::<[u64; LARGE_OVERFLOW_COUNT]>() as u64;

const EXTRA_KIND_NONE: u32 = wings_abi::HEAP_SLOT_EXTRA_NONE;
const EXTRA_KIND_OVERFLOW: u32 = 1;
const EXTRA_KIND_BUFFER: u32 = wings_abi::HEAP_SLOT_EXTRA_BUFFER;
const EXTRA_KIND_MAP: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotExtraHandle {
    kind: u32,
    index: u32,
}

impl SlotExtraHandle {
    pub(super) const NONE: Self = Self {
        kind: EXTRA_KIND_NONE,
        index: 0,
    };

    #[inline]
    pub(super) const fn overflow(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_OVERFLOW,
            index,
        }
    }

    #[inline]
    pub(super) const fn buffer(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_BUFFER,
            index,
        }
    }

    #[inline]
    pub(super) const fn map(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_MAP,
            index,
        }
    }

    #[inline]
    pub(super) const fn is_none(self) -> bool {
        self.kind == EXTRA_KIND_NONE
    }

    #[inline]
    pub(super) const fn overflow_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_OVERFLOW {
            Some(self.index)
        } else {
            None
        }
    }

    #[inline]
    pub(super) const fn buffer_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_BUFFER {
            Some(self.index)
        } else {
            None
        }
    }

    #[inline]
    pub(super) const fn map_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_MAP {
            Some(self.index)
        } else {
            None
        }
    }
}

pub(crate) fn try_box<T>(value: T) -> Result<Box<T>, &'static str> {
    const {
        assert!(std::mem::size_of::<T>() > 0);
    }
    // SAFETY: Compile-time assert guarantees `size_of::<T>() > 0`.
    let pointer = unsafe { alloc(Layout::new::<T>()) }.cast::<T>();
    if pointer.is_null() {
        return Err("heap side storage allocation failed");
    }
    // SAFETY: `pointer` is non-null, aligned, and uniquely owned for `Layout::new::<T>()`.
    unsafe {
        pointer.write(value);
        Ok(Box::from_raw(pointer))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverflowSlabKind {
    Small,
    Full,
    Large,
}

mod overflow;
pub use overflow::OverflowSnapshot;
pub(super) use overflow::OverflowStorage;
#[cfg(feature = "transfer-probe")]
pub use overflow::{OverflowProbeStats, overflow_probe_stats};
