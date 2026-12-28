use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

const TAG_MASK: usize = 1;

/// Compact single-word owning tagged union of `Option<Box<A>>` and `Box<B>`.
///
/// Uses the lowest alignment bit (bit 0) of the pointer address to distinguish
/// `A` (tag `0`) from `B` (tag `1`), while null represents the empty state.
/// Both `A` and `B` must be non-ZST types with alignment >= 2.
pub(crate) struct TaggedBox2<A, B> {
    raw: *mut (),
    _marker: PhantomData<(Box<A>, Box<B>)>,
}

// SAFETY: `TaggedBox2<A, B>` exclusively owns at most one `Box<A>` or `Box<B>`.
unsafe impl<A: Send, B: Send> Send for TaggedBox2<A, B> {}
// SAFETY: Shared references only expose `&A` or `&B`, which are `Sync` when `A: Sync, B: Sync`.
unsafe impl<A: Sync, B: Sync> Sync for TaggedBox2<A, B> {}

impl<A, B> TaggedBox2<A, B> {
    const ASSERT_LAYOUT: () = {
        assert!(std::mem::size_of::<A>() > 0);
        assert!(std::mem::size_of::<B>() > 0);
        assert!(std::mem::align_of::<A>() >= 2);
        assert!(std::mem::align_of::<B>() >= 2);
    };

    #[inline]
    pub(crate) const fn empty() -> Self {
        let () = Self::ASSERT_LAYOUT;
        Self {
            raw: ptr::null_mut(),
            _marker: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn from_first(value: Box<A>) -> Self {
        let () = Self::ASSERT_LAYOUT;
        let raw = Box::into_raw(value).cast::<()>();
        debug_assert_eq!(raw.addr() & TAG_MASK, 0);
        Self {
            raw,
            _marker: PhantomData,
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn from_second(value: Box<B>) -> Self {
        let () = Self::ASSERT_LAYOUT;
        let raw = Box::into_raw(value).cast::<()>();
        debug_assert_eq!(raw.addr() & TAG_MASK, 0);
        Self {
            raw: raw.map_addr(|addr| addr | TAG_MASK),
            _marker: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.raw.is_null()
    }

    #[inline]
    pub(crate) fn is_first(&self) -> bool {
        !self.raw.is_null() && (self.raw.addr() & TAG_MASK) == 0
    }

    #[inline]
    pub(crate) fn is_second(&self) -> bool {
        !self.raw.is_null() && (self.raw.addr() & TAG_MASK) != 0
    }

    #[inline]
    pub(crate) fn as_first(&self) -> Option<&A> {
        self.is_first().then(|| {
            // SAFETY: `is_first()` ensures `self.raw` is a non-null untagged `Box<A>` owned by `self`.
            unsafe { &*self.raw.cast::<A>() }
        })
    }

    #[inline]
    pub(crate) fn as_first_mut(&mut self) -> Option<&mut A> {
        self.is_first().then(|| {
            // SAFETY: `is_first()` ensures `self.raw` is a valid `Box<A>`, and `&mut self` guarantees exclusivity.
            unsafe { &mut *self.raw.cast::<A>() }
        })
    }

    #[cfg(any(test, feature = "transfer-probe"))]
    #[inline]
    pub(crate) fn as_second(&self) -> Option<&B> {
        self.is_second().then(|| {
            let untagged = self.raw.map_addr(|addr| addr & !TAG_MASK);
            // SAFETY: `is_second()` ensures `untagged` is a non-null `Box<B>` with original provenance.
            unsafe { &*untagged.cast::<B>() }
        })
    }

    #[inline]
    pub(crate) fn take_first(&mut self) -> Option<Box<A>> {
        if !self.is_first() {
            return None;
        }
        let raw = std::mem::replace(&mut self.raw, ptr::null_mut());
        // SAFETY: `raw` was a valid `Box::into_raw` for `A` and `self.raw` is now null.
        Some(unsafe { Box::from_raw(raw.cast::<A>()) })
    }

    #[inline]
    pub(crate) fn take_second(&mut self) -> Option<Box<B>> {
        if !self.is_second() {
            return None;
        }
        let raw = std::mem::replace(&mut self.raw, ptr::null_mut());
        let untagged = raw.map_addr(|addr| addr & !TAG_MASK);
        // SAFETY: `untagged` restores the `Box::into_raw` pointer for `B` and `self.raw` is now null.
        Some(unsafe { Box::from_raw(untagged.cast::<B>()) })
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        if self.raw.is_null() {
            return;
        }
        let raw = std::mem::replace(&mut self.raw, ptr::null_mut());
        if (raw.addr() & TAG_MASK) != 0 {
            let untagged = raw.map_addr(|addr| addr & !TAG_MASK);
            // SAFETY: Tag bit 1 identifies an owned `Box<B>` and `self.raw` is already nulled.
            unsafe { drop(Box::from_raw(untagged.cast::<B>())) };
        } else {
            // SAFETY: Tag bit 0 on non-null `raw` identifies an owned `Box<A>` and `self.raw` is already nulled.
            unsafe { drop(Box::from_raw(raw.cast::<A>())) };
        }
    }

    #[inline]
    pub(crate) fn set_first(&mut self, value: Option<Box<A>>) {
        self.clear();
        if let Some(value) = value {
            let raw = Box::into_raw(value).cast::<()>();
            debug_assert_eq!(raw.addr() & TAG_MASK, 0);
            self.raw = raw;
        }
    }

    #[inline]
    pub(crate) fn set_second(&mut self, value: Box<B>) {
        self.clear();
        let raw = Box::into_raw(value).cast::<()>();
        debug_assert_eq!(raw.addr() & TAG_MASK, 0);
        self.raw = raw.map_addr(|addr| addr | TAG_MASK);
    }
}

impl<A, B> Drop for TaggedBox2<A, B> {
    #[inline]
    fn drop(&mut self) {
        self.clear();
    }
}

/// Single-word lazily initialized owning `Box<T>` backed by an `AtomicPtr<T>`.
///
/// Unlike `std::sync::OnceLock<Box<T>>`, this has zero state-word overhead
/// (exact size of one pointer) and uses a single CAS on first initialization,
/// dropping any losing allocation immediately.
pub(crate) struct AtomicOnceBox<T> {
    ptr: AtomicPtr<T>,
}

// SAFETY: `AtomicOnceBox<T>` owns at most one `Box<T>` published via atomic CAS.
unsafe impl<T: Send> Send for AtomicOnceBox<T> {}
// SAFETY: Any thread may publish a `Box<T>` (dropped by the owner) and share `&T`, requiring `T: Send + Sync`.
unsafe impl<T: Send + Sync> Sync for AtomicOnceBox<T> {}

impl<T> AtomicOnceBox<T> {
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self {
            ptr: AtomicPtr::new(ptr::null_mut()),
        }
    }

    #[inline]
    pub(crate) fn get(&self) -> Option<&T> {
        let ptr = self.ptr.load(Ordering::Acquire);
        (!ptr.is_null()).then(|| {
            // SAFETY: Non-null `ptr` was published with `AcqRel` and stays immutable until `Drop`.
            unsafe { &*ptr }
        })
    }

    #[inline]
    pub(crate) fn get_mut(&mut self) -> Option<&mut T> {
        let ptr = *self.ptr.get_mut();
        (!ptr.is_null()).then(|| {
            // SAFETY: Non-null `ptr` owns a `Box<T>` and `&mut self` guarantees exclusive access.
            unsafe { &mut *ptr }
        })
    }

    /// Returns the initialized value, calling `init` if empty.
    ///
    /// Returns `Ok((&T, true))` if this call won the CAS and installed the new
    /// box, or `Ok((&T, false))` if a value was already present.
    #[inline]
    pub(crate) fn get_or_try_init<E>(
        &self,
        init: impl FnOnce() -> Result<Box<T>, E>,
    ) -> Result<(&T, bool), E> {
        if let Some(existing) = self.get() {
            return Ok((existing, false));
        }
        let boxed = init()?;
        let raw = Box::into_raw(boxed);
        match self
            .ptr
            .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                // SAFETY: This call just installed `raw`, which remains valid until `Drop`.
                Ok((unsafe { &*raw }, true))
            }
            Err(existing) => {
                // SAFETY: `raw` lost the CAS and is unshared; `existing` is a published non-null `Box<T>`.
                unsafe {
                    drop(Box::from_raw(raw));
                    Ok((&*existing, false))
                }
            }
        }
    }
}

impl<T> Drop for AtomicOnceBox<T> {
    fn drop(&mut self) {
        let raw = *self.ptr.get_mut();
        if !raw.is_null() {
            *self.ptr.get_mut() = ptr::null_mut();
            // SAFETY: `raw` was created via `Box::into_raw` and is uniquely owned in `Drop`.
            unsafe { drop(Box::from_raw(raw)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    struct DropCounter {
        id: u64,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct OtherCounter {
        tag: u32,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for OtherCounter {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn tagged_box2_has_pointer_size() {
        assert_eq!(
            std::mem::size_of::<TaggedBox2<DropCounter, OtherCounter>>(),
            std::mem::size_of::<*mut ()>()
        );
        assert_eq!(
            std::mem::size_of::<AtomicOnceBox<DropCounter>>(),
            std::mem::size_of::<*mut ()>()
        );
    }

    #[test]
    fn tagged_box2_transitions_and_drops_cleanly() {
        let drops_a = Arc::new(AtomicUsize::new(0));
        let drops_b = Arc::new(AtomicUsize::new(0));

        let mut slot: TaggedBox2<DropCounter, OtherCounter> = TaggedBox2::empty();
        assert!(slot.is_empty());
        assert!(!slot.is_first());
        assert!(!slot.is_second());
        assert!(slot.as_first().is_none());
        assert!(slot.as_second().is_none());
        assert!(slot.take_first().is_none());
        assert!(slot.take_second().is_none());

        slot.set_first(Some(Box::new(DropCounter {
            id: 7,
            drops: drops_a.clone(),
        })));
        assert!(slot.is_first());
        assert!(!slot.is_second());
        assert_eq!(slot.as_first().unwrap().id, 7);
        slot.as_first_mut().unwrap().id = 9;
        assert_eq!(slot.as_first().unwrap().id, 9);
        assert!(slot.take_second().is_none());

        // Replacing first with second drops first immediately.
        slot.set_second(Box::new(OtherCounter {
            tag: 42,
            drops: drops_b.clone(),
        }));
        assert_eq!(drops_a.load(Ordering::Relaxed), 1);
        assert!(slot.is_second());
        assert!(!slot.is_first());
        assert_eq!(slot.as_second().unwrap().tag, 42);
        assert!(slot.take_first().is_none());

        // Taking second transfers ownership without dropping yet.
        let taken = slot.take_second().unwrap();
        assert!(slot.is_empty());
        assert_eq!(drops_b.load(Ordering::Relaxed), 0);
        drop(taken);
        assert_eq!(drops_b.load(Ordering::Relaxed), 1);

        // Dropping populated slot drops the inner box.
        let slot_a: TaggedBox2<DropCounter, OtherCounter> =
            TaggedBox2::from_first(Box::new(DropCounter {
                id: 1,
                drops: drops_a.clone(),
            }));
        drop(slot_a);
        assert_eq!(drops_a.load(Ordering::Relaxed), 2);

        let slot_b: TaggedBox2<DropCounter, OtherCounter> =
            TaggedBox2::from_second(Box::new(OtherCounter {
                tag: 2,
                drops: drops_b.clone(),
            }));
        drop(slot_b);
        assert_eq!(drops_b.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn atomic_once_box_initializes_once_under_contention() {
        let drops = Arc::new(AtomicUsize::new(0));
        let cell = Arc::new(AtomicOnceBox::<DropCounter>::empty());
        let winners = Arc::new(AtomicUsize::new(0));
        let threads = if cfg!(miri) { 2 } else { 8 };
        let barrier = Arc::new(std::sync::Barrier::new(threads));

        std::thread::scope(|scope| {
            for idx in 0..threads {
                let cell = cell.clone();
                let drops = drops.clone();
                let winners = winners.clone();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    barrier.wait();
                    let (value, installed) = cell
                        .get_or_try_init::<()>(|| {
                            Ok(Box::new(DropCounter {
                                id: idx as u64,
                                drops: drops.clone(),
                            }))
                        })
                        .unwrap();
                    if installed {
                        winners.fetch_add(1, Ordering::Relaxed);
                    }
                    assert!(value.id < threads as u64);
                });
            }
        });

        assert_eq!(winners.load(Ordering::Relaxed), 1);
        assert!(cell.get().is_some());
        let dropped_losers = drops.load(Ordering::Relaxed);
        drop(cell);
        assert_eq!(drops.load(Ordering::Relaxed), dropped_losers + 1);
    }

    #[test]
    fn atomic_once_box_propagates_init_error_and_stays_empty() {
        let cell = AtomicOnceBox::<u64>::empty();
        assert!(cell.get_or_try_init(|| Err("boom")).is_err());
        assert!(cell.get().is_none());
        let (val, installed) = cell.get_or_try_init::<()>(|| Ok(Box::new(99))).unwrap();
        assert!(installed);
        assert_eq!(*val, 99);
    }
}
