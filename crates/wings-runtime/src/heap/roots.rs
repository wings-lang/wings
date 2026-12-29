use super::*;

// ShadowRoots owns the discriminant: capacity 1 is inline, larger tables
// own exactly `capacity` words. Replacement always swaps the whole table.
pub(super) union RootSlots {
    inline: u64,
    heap: std::ptr::NonNull<u64>,
}

const _: () = assert!(std::mem::size_of::<RootSlots>() == 8);

// SAFETY: `RootSlots` is exclusively owned by `ShadowRoots` and only holds plain `u64` words.
unsafe impl Send for RootSlots {}
// SAFETY: `ShadowRoots` exposes no interior mutability on `RootSlots`.
unsafe impl Sync for RootSlots {}

impl RootSlots {
    fn new(capacity: usize) -> Result<Self, String> {
        if capacity == 1 {
            Ok(Self { inline: 0 })
        } else {
            let boxed = allocate_array(capacity, 0u64)?;
            Ok(Self {
                heap: std::ptr::NonNull::from(Box::leak(boxed)).cast(),
            })
        }
    }

    fn external_bytes(capacity: usize) -> usize {
        if capacity == 1 {
            0
        } else {
            capacity * std::mem::size_of::<u64>()
        }
    }
}

impl Drop for ShadowRoots {
    fn drop(&mut self) {
        self.release_slots();
        if self.charged_bytes != 0 {
            self.account.refund_bytes(u64::from(self.charged_bytes));
        }
    }
}

impl ShadowRoots {
    pub(super) fn prepaid_state_root(heap: &RecordHeap) -> Self {
        Self {
            heap: heap.identity,
            slots: RootSlots { inline: 0 },
            account: heap.account.clone(),
            charged_bytes: size_of::<Self>() as u32,
            count: 0,
            capacity: 1,
            min_capacity: 1,
            max_capacity: (MAX_ROOTS + 65) as u8,
        }
    }

    fn release_slots(&mut self) {
        if self.capacity > 1 {
            let capacity = usize::from(self.capacity);
            self.capacity = 1;
            // SAFETY: `capacity > 1` selects the `heap` variant leaked from `Box<[u64]>` of length `capacity`.
            let raw =
                unsafe { std::ptr::slice_from_raw_parts_mut(self.slots.heap.as_ptr(), capacity) };
            // SAFETY: `raw` is uniquely owned and `self.capacity` is reset above to prevent double-free.
            unsafe { drop(Box::from_raw(raw)) };
        }
    }

    fn replace_slots(&mut self, capacity: u8) -> Result<(), String> {
        let slots = RootSlots::new(usize::from(capacity))?;
        self.release_slots();
        self.slots = slots;
        self.capacity = capacity;
        Ok(())
    }

    #[inline]
    fn slots_mut(&mut self) -> &mut [u64] {
        if self.capacity == 1 {
            // SAFETY: `capacity == 1` selects the `inline` union variant.
            unsafe { std::slice::from_mut(&mut self.slots.inline) }
        } else {
            // SAFETY: `capacity > 1` selects the `heap` allocation of `capacity` initialized `u64`s.
            unsafe {
                std::slice::from_raw_parts_mut(self.slots.heap.as_ptr(), usize::from(self.capacity))
            }
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub(crate) fn is_expanded(&self) -> bool {
        self.capacity > self.min_capacity
    }

    #[inline]
    pub(super) fn active_slice(&self) -> &[u64] {
        let slots = if self.capacity == 1 {
            // SAFETY: `capacity == 1` selects the `inline` union variant.
            unsafe { std::slice::from_ref(&self.slots.inline) }
        } else {
            // SAFETY: `capacity > 1` selects the `heap` allocation of `capacity` initialized `u64`s.
            unsafe {
                std::slice::from_raw_parts(self.slots.heap.as_ptr(), usize::from(self.capacity))
            }
        };
        &slots[..usize::from(self.count)]
    }

    pub(crate) fn shrink_to_min(&mut self) -> bool {
        if self.count != 0 || !self.is_expanded() {
            return false;
        }
        let capacity = usize::from(self.min_capacity);
        if self.replace_slots(self.min_capacity).is_err() {
            return false;
        }
        let target = (std::mem::size_of::<Self>() + RootSlots::external_bytes(capacity)) as u32;
        if self.charged_bytes > target {
            let refund = self.charged_bytes - target;
            self.charged_bytes = target;
            self.account.refund_bytes(u64::from(refund));
        }
        true
    }

    fn grow_for_replacement(&mut self, len: usize) -> Result<(), String> {
        let capacity = len.next_power_of_two().min(usize::from(self.max_capacity));
        let old_cap = usize::from(self.capacity);
        let delta = RootSlots::external_bytes(capacity) - RootSlots::external_bytes(old_cap);
        let extra = self.account.reserve_bytes(delta as u64)?;
        self.replace_slots(capacity as u8)?;
        let extra_bytes = u32::try_from(extra.into_raw_bytes()).expect("root charge fits in u32");
        self.charged_bytes += extra_bytes;
        Ok(())
    }

    pub(crate) fn replace(&mut self, values: &[Option<HeapRef>]) {
        self.try_replace(values).expect("shadow root growth");
    }

    pub(crate) fn try_replace(&mut self, values: &[Option<HeapRef>]) -> Result<(), String> {
        let cap = usize::from(self.capacity);
        if values.is_empty() {
            if self.count != 0 {
                let count = usize::from(self.count);
                self.slots_mut()[..count].fill(0);
                self.count = 0;
            }
            return Ok(());
        }
        if values.len() > usize::from(self.max_capacity) {
            return Err("shadow roots exceed maximum capacity".into());
        }
        if values.len() > cap {
            self.grow_for_replacement(values.len())?;
        }
        let prev = usize::from(self.count);
        let slice = self.slots_mut();
        for (dst, src) in slice.iter_mut().zip(values.iter()) {
            *dst = src.map_or(0, HeapRef::encoded);
        }
        slice[values.len()..prev.max(values.len())].fill(0);
        self.count = values.len() as u8;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn try_replace_encoded(&mut self, values: &[u64]) -> Result<(), RootReplaceError> {
        if values.len() > usize::from(self.max_capacity) {
            return Err(RootReplaceError::Capacity);
        }
        if values.len() > usize::from(self.capacity) {
            self.grow_for_replacement(values.len())
                .map_err(|_| RootReplaceError::Quota)?;
        }
        let prev = usize::from(self.count);
        let slice = self.slots_mut();
        slice[..values.len()].copy_from_slice(values);
        slice[values.len()..prev.max(values.len())].fill(0);
        self.count = values.len() as u8;
        Ok(())
    }

    pub fn new(heap: &RecordHeap, capacity: usize) -> Result<Self, String> {
        if !(1..=MAX_ROOTS).contains(&capacity) {
            return Err("shadow roots require 1..=64 slots".into());
        }
        Self::allocate(heap, capacity, capacity)
    }

    pub(crate) fn with_state_root(heap: &RecordHeap) -> Result<Self, String> {
        heap.account
            .reserve_bytes(size_of::<Self>() as u64)?
            .into_raw_bytes();
        Ok(Self::prepaid_state_root(heap))
    }

    fn allocate(
        heap: &RecordHeap,
        initial_capacity: usize,
        max_capacity: usize,
    ) -> Result<Self, String> {
        const { assert!(MAX_ROOTS + 65 <= u8::MAX as usize) };
        let bytes = std::mem::size_of::<Self>() + RootSlots::external_bytes(initial_capacity);
        let charge = heap.account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let slots = RootSlots::new(initial_capacity)?;
        let charged_bytes = u32::try_from(charge.into_raw_bytes()).expect("root charge fits");
        Ok(Self {
            heap: heap.identity,
            slots,
            account: heap.account.clone(),
            charged_bytes,
            count: 0,
            capacity: initial_capacity as u8,
            min_capacity: initial_capacity as u8,
            max_capacity: max_capacity as u8,
        })
    }

    pub fn frame(&mut self) -> RootFrame<'_> {
        let base = usize::from(self.count);
        RootFrame { roots: self, base }
    }

    pub fn charged_bytes(&self) -> u64 {
        u64::from(self.charged_bytes)
    }
}

impl RootFrame<'_> {
    pub fn push(&mut self, heap: &RecordHeap, reference: HeapRef) -> Result<usize, String> {
        self.check_reference(heap, reference)?;
        let count = usize::from(self.roots.count);
        let cap = usize::from(self.roots.capacity);
        if count == cap {
            return Err("shadow root capacity exhausted".into());
        }
        let index = count;
        self.roots.slots_mut()[index] = reference.encoded();
        self.roots.count = (count + 1) as u8;
        Ok(index - self.base)
    }

    pub fn set(
        &mut self,
        heap: &RecordHeap,
        index: usize,
        reference: HeapRef,
    ) -> Result<(), String> {
        if index >= usize::from(self.roots.count) - self.base {
            return Err("shadow root index out of bounds".into());
        }
        self.check_reference(heap, reference)?;
        self.roots.slots_mut()[self.base + index] = reference.encoded();
        Ok(())
    }

    pub fn frame(&mut self) -> RootFrame<'_> {
        self.roots.frame()
    }

    pub fn collect(&self, heap: &mut RecordHeap) -> Result<CollectionStats, String> {
        heap.collect(self.roots)
    }

    fn check_reference(&self, heap: &RecordHeap, reference: HeapRef) -> Result<(), String> {
        if heap.identity != self.roots.heap {
            return Err("shadow roots belong to a different heap".into());
        }
        heap.validate(reference).map(|_| ())
    }
}

impl Drop for RootFrame<'_> {
    fn drop(&mut self) {
        let count = usize::from(self.roots.count);
        self.roots.slots_mut()[self.base..count].fill(0);
        self.roots.count = self.base as u8;
    }
}
