use super::*;

pub(super) enum RootSlots {
    Inline([u64; 1]),
    Heap(Box<[u64]>),
}

impl RootSlots {
    fn new(capacity: usize) -> Result<Self, String> {
        if capacity == 1 {
            Ok(Self::Inline([0]))
        } else {
            allocate_array(capacity, 0u64).map(Self::Heap)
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

impl std::ops::Deref for RootSlots {
    type Target = [u64];

    fn deref(&self) -> &[u64] {
        match self {
            Self::Inline(slots) => slots,
            Self::Heap(slots) => slots,
        }
    }
}

impl std::ops::DerefMut for RootSlots {
    fn deref_mut(&mut self) -> &mut [u64] {
        match self {
            Self::Inline(slots) => slots,
            Self::Heap(slots) => slots,
        }
    }
}

impl ShadowRoots {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub(crate) fn is_expanded(&self) -> bool {
        self.slots.len() > usize::from(self.min_capacity)
    }

    pub(crate) fn shrink_to_min(&mut self) -> bool {
        if self.count != 0 || !self.is_expanded() {
            return false;
        }
        let capacity = usize::from(self.min_capacity);
        let Ok(slots) = RootSlots::new(capacity) else {
            return false;
        };
        self.slots = slots;
        let target = std::mem::size_of::<Self>() + RootSlots::external_bytes(capacity);
        self.charge.shrink_bytes(target as u64);
        true
    }

    fn grow_for_replacement(&mut self, len: usize) -> Result<(), String> {
        let capacity = len.next_power_of_two().min(usize::from(self.max_capacity));
        let delta =
            RootSlots::external_bytes(capacity) - RootSlots::external_bytes(self.slots.len());
        let extra = self.charge.account().reserve_bytes(delta as u64)?;
        self.slots = RootSlots::new(capacity)?;
        self.charge.merge(extra);
        Ok(())
    }

    pub(crate) fn replace(&mut self, values: &[Option<HeapRef>]) {
        self.try_replace(values).expect("shadow root growth");
    }

    pub(crate) fn try_replace(&mut self, values: &[Option<HeapRef>]) -> Result<(), String> {
        if values.is_empty() {
            if self.count != 0 {
                self.slots[..self.count].fill(0);
                self.count = 0;
            }
            return Ok(());
        }
        if values.len() > usize::from(self.max_capacity) {
            return Err("shadow roots exceed maximum capacity".into());
        }
        if values.len() > self.slots.len() {
            self.grow_for_replacement(values.len())?;
        }
        for (dst, src) in self.slots.iter_mut().zip(values.iter()) {
            *dst = src.map_or(0, HeapRef::encoded);
        }
        self.slots[values.len()..self.count.max(values.len())].fill(0);
        self.count = values.len();
        Ok(())
    }

    pub(crate) fn try_replace_encoded(&mut self, values: &[u64]) -> Result<(), RootReplaceError> {
        if values.len() > usize::from(self.max_capacity) {
            return Err(RootReplaceError::Capacity);
        }
        if values.len() > self.slots.len() {
            self.grow_for_replacement(values.len())
                .map_err(|_| RootReplaceError::Quota)?;
        }
        self.slots[..values.len()].copy_from_slice(values);
        self.slots[values.len()..self.count.max(values.len())].fill(0);
        self.count = values.len();
        Ok(())
    }

    pub fn new(heap: &RecordHeap, capacity: usize) -> Result<Self, String> {
        if !(1..=MAX_ROOTS).contains(&capacity) {
            return Err("shadow roots require 1..=64 slots".into());
        }
        Self::allocate(heap, capacity, capacity)
    }

    pub(crate) fn with_state_root(heap: &RecordHeap) -> Result<Self, String> {
        Self::allocate(heap, 1, MAX_ROOTS + 65)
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
        Ok(Self {
            heap: heap.identity,
            slots: RootSlots::new(initial_capacity)?,
            min_capacity: initial_capacity as u8,
            max_capacity: max_capacity as u8,
            count: 0,
            charge,
        })
    }

    pub fn frame(&mut self) -> RootFrame<'_> {
        let base = self.count;
        RootFrame { roots: self, base }
    }

    pub fn charged_bytes(&self) -> u64 {
        self.charge.amount().bytes
    }
}

impl RootFrame<'_> {
    pub fn push(&mut self, heap: &RecordHeap, reference: HeapRef) -> Result<usize, String> {
        self.check_reference(heap, reference)?;
        if self.roots.count == self.roots.slots.len() {
            return Err("shadow root capacity exhausted".into());
        }
        let index = self.roots.count;
        self.roots.slots[index] = reference.encoded();
        self.roots.count += 1;
        Ok(index - self.base)
    }

    pub fn set(
        &mut self,
        heap: &RecordHeap,
        index: usize,
        reference: HeapRef,
    ) -> Result<(), String> {
        if index >= self.roots.count - self.base {
            return Err("shadow root index out of bounds".into());
        }
        self.check_reference(heap, reference)?;
        self.roots.slots[self.base + index] = reference.encoded();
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
        self.roots.slots[self.base..self.roots.count].fill(0);
        self.roots.count = self.base;
    }
}
