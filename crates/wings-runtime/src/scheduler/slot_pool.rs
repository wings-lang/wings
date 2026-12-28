use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use crate::ResourceAccount;

/// Lock-free bitmap allocator and live-slot tracker for scheduler actor slots.
///
/// Storage is allocated in `SEGMENT_LEN`-slot segments on first use so a
/// scheduler sized for millions of actors does not pay for unused slot
/// metadata up front. Each segment carries its own free/live bitmaps and
/// generation array; an upper-level summary bitmap marks segments that still
/// hold free slots (or are not allocated yet), keeping claims packed at low
/// indices and skipping exhausted segments in O(segments / 64) instead of
/// scanning every word.
pub(super) struct SlotPool {
    segments: Box<[AtomicPtr<Segment>]>,
    /// Bit `s` set: segment `s` has free slots or is not allocated yet.
    summary: Box<[AtomicU64]>,
    /// Bit `s` set: segment `s` has at least one live actor with an activated mailbox.
    activated_summary: Box<[AtomicU64]>,
    live_count: AtomicUsize,
    capacity: usize,
    account: ResourceAccount,
    charged: AtomicU64,
}

pub(super) const SEGMENT_SHIFT: usize = 10;
pub(super) const SEGMENT_LEN: usize = 1 << SEGMENT_SHIFT;
const SEGMENT_WORDS: usize = SEGMENT_LEN / 64;

struct Segment {
    free_bits: [AtomicU64; SEGMENT_WORDS],
    live_bits: [AtomicU64; SEGMENT_WORDS],
    activated_bits: [AtomicU64; SEGMENT_WORDS],
    generations: Box<[std::sync::atomic::AtomicU32]>,
}

// SAFETY: `SlotPool` exclusively owns its heap-allocated `Segment`s, which contain only atomics.
unsafe impl Send for SlotPool {}
// SAFETY: Segments are published atomically and never moved or freed until `&mut self` `Drop`.
unsafe impl Sync for SlotPool {}

impl Segment {
    fn new(slots: usize) -> Result<Box<Self>, String> {
        debug_assert!((1..=SEGMENT_LEN).contains(&slots));
        let mut free_bits: [AtomicU64; SEGMENT_WORDS] = std::array::from_fn(|_| AtomicU64::new(0));
        for (w, word) in free_bits.iter_mut().enumerate() {
            let start = w * 64;
            let count = slots.saturating_sub(start).min(64);
            *word = AtomicU64::new(if count == 64 {
                u64::MAX
            } else if count == 0 {
                0
            } else {
                (1u64 << count) - 1
            });
        }
        let mut generations = Vec::new();
        generations
            .try_reserve_exact(slots)
            .map_err(|_| "scheduler slot generation allocation failed")?;
        generations.resize_with(slots, || std::sync::atomic::AtomicU32::new(1));
        Ok(Box::new(Self {
            free_bits,
            live_bits: std::array::from_fn(|_| AtomicU64::new(0)),
            activated_bits: std::array::from_fn(|_| AtomicU64::new(0)),
            generations: generations.into_boxed_slice(),
        }))
    }
}

impl SlotPool {
    /// Bytes of one segment holding `slots` entries.
    pub(super) const fn segment_bytes(slots: usize) -> usize {
        std::mem::size_of::<Segment>() + slots * std::mem::size_of::<std::sync::atomic::AtomicU32>()
    }

    /// Bytes charged up front for a pool of `capacity` slots: the segment
    /// directory and the claim summary. Each segment pays on installation.
    pub(super) fn accounting_bytes(capacity: usize) -> usize {
        let segments = capacity.div_ceil(SEGMENT_LEN).max(1);
        let summary_words = segments.div_ceil(64);
        segments * std::mem::size_of::<AtomicPtr<Segment>>()
            + 2 * summary_words * std::mem::size_of::<AtomicU64>()
    }

    pub(super) fn new(account: &ResourceAccount, capacity: usize) -> Result<Self, String> {
        let segments = capacity.div_ceil(SEGMENT_LEN).max(1);
        let mut directory = Vec::new();
        directory
            .try_reserve_exact(segments)
            .map_err(|_| "scheduler slot segment directory allocation failed")?;
        directory.resize_with(segments, || AtomicPtr::new(std::ptr::null_mut()));
        let summary_words = segments.div_ceil(64);
        let mut summary_vec = Vec::new();
        summary_vec
            .try_reserve_exact(summary_words)
            .map_err(|_| "scheduler slot summary allocation failed")?;
        for w in 0..summary_words {
            let start = w * 64;
            let count = segments.saturating_sub(start).min(64);
            summary_vec.push(AtomicU64::new(if count == 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            }));
        }
        let mut activated_summary_vec = Vec::new();
        activated_summary_vec
            .try_reserve_exact(summary_words)
            .map_err(|_| "scheduler slot activated summary allocation failed")?;
        activated_summary_vec.resize_with(summary_words, || AtomicU64::new(0));
        let pool = Self {
            segments: directory.into_boxed_slice(),
            summary: summary_vec.into_boxed_slice(),
            activated_summary: activated_summary_vec.into_boxed_slice(),
            live_count: AtomicUsize::new(0),
            capacity,
            account: account.clone(),
            charged: AtomicU64::new(0),
        };
        // The first segment is allocated eagerly: small pools then carry a
        // fixed startup charge and the first claims never allocate.
        pool.ensure_segment(0)?;
        Ok(pool)
    }

    #[inline]
    fn segment_count(&self) -> usize {
        self.segments.len()
    }

    #[inline]
    fn segment_slots(&self, segment: usize) -> usize {
        SEGMENT_LEN.min(self.capacity - (segment << SEGMENT_SHIFT))
    }

    fn ensure_segment(&self, segment: usize) -> Result<&Segment, String> {
        let slot = &self.segments[segment];
        let existing = slot.load(Ordering::Acquire);
        if !existing.is_null() {
            // Safety: a non-null segment lives until `Drop`.
            return Ok(unsafe { &*existing });
        }
        self.install_segment(segment, Segment::new)
    }

    fn install_segment(
        &self,
        segment: usize,
        build: impl FnOnce(usize) -> Result<Box<Segment>, String>,
    ) -> Result<&Segment, String> {
        let slot = &self.segments[segment];
        let slots = self.segment_slots(segment);
        let charge = match self
            .account
            .reserve_bytes(Self::segment_bytes(slots) as u64)
        {
            Ok(charge) => charge,
            Err(error) => {
                // SAFETY: Any non-null segment pointer installed in `slot` lives until `SlotPool::drop`.
                return unsafe { slot.load(Ordering::Acquire).as_ref() }
                    .ok_or_else(|| error.into());
            }
        };
        let pointer = Box::into_raw(build(slots)?);
        match slot.compare_exchange(
            std::ptr::null_mut(),
            pointer,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                self.charged
                    .fetch_add(charge.into_raw_bytes(), Ordering::AcqRel);
                // Safety: the segment was just installed and lives until `Drop`.
                Ok(unsafe { &*pointer })
            }
            Err(current) => {
                // Safety: `pointer` is still exclusively owned here because the
                // CAS lost, so reconstructing the box reclaims it exactly once.
                drop(unsafe { Box::from_raw(pointer) });
                debug_assert!(!current.is_null());
                // Safety: a non-null segment lives until `Drop`.
                Ok(unsafe { &*current })
            }
        }
    }

    #[inline]
    fn segment_ref(&self, index: usize) -> &Segment {
        let pointer = self.segments[index >> SEGMENT_SHIFT].load(Ordering::Acquire);
        debug_assert!(
            !pointer.is_null(),
            "slot operations only touch claimed slots in allocated segments"
        );
        // Safety: a non-null segment lives until `Drop`.
        unsafe { &*pointer }
    }

    #[inline]
    fn note_free(&self, segment: usize) {
        self.summary[segment >> 6].fetch_or(1u64 << (segment & 63), Ordering::AcqRel);
    }

    /// Atomically claims the lowest free `(slot_index, generation)`.
    pub(super) fn claim_slot(&self) -> Result<(usize, u32), String> {
        for (sw, summary_word) in self.summary.iter().enumerate() {
            loop {
                let bits = summary_word.load(Ordering::Acquire);
                if bits == 0 {
                    break;
                }
                let segment = sw * 64 + bits.trailing_zeros() as usize;
                if segment >= self.segment_count() {
                    break;
                }
                let base = segment << SEGMENT_SHIFT;
                let segment_ref = self.ensure_segment(segment)?;
                let mut claimed = None;
                for w in 0..SEGMENT_WORDS {
                    let start = w * 64;
                    if start >= segment_ref.generations.len() {
                        break;
                    }
                    let word = &segment_ref.free_bits[w];
                    let mut cur = word.load(Ordering::Acquire);
                    while cur != 0 {
                        let bit = cur.trailing_zeros() as usize;
                        let clear_mask = !(1u64 << bit);
                        match word.compare_exchange_weak(
                            cur,
                            cur & clear_mask,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        ) {
                            Ok(_) => {
                                claimed = Some(base + start + bit);
                                break;
                            }
                            Err(actual) => cur = actual,
                        }
                    }
                    if claimed.is_some() {
                        break;
                    }
                }
                if let Some(index) = claimed {
                    debug_assert!(index < self.capacity);
                    let generation = segment_ref.generations[index - base].load(Ordering::Acquire);
                    return Ok((index, generation));
                }
                // No free bit was observed: drop the segment's summary bit,
                // then recheck the free words themselves. A concurrent free
                // publishes its free bit before re-setting the summary, so if
                // that summary update was ordered before this clear, the free
                // bit is necessarily visible here and the summary is restored.
                summary_word.fetch_and(!(1u64 << (segment & 63)), Ordering::AcqRel);
                if segment_ref
                    .free_bits
                    .iter()
                    .any(|word| word.load(Ordering::Acquire) != 0)
                {
                    self.note_free(segment);
                }
            }
        }
        Err("scheduler process table full".into())
    }

    #[inline]
    pub(super) fn mark_installed(&self, index: usize) {
        let segment = self.segment_ref(index);
        let local = index & (SEGMENT_LEN - 1);
        let w = local >> 6;
        let mask = 1u64 << (local & 63);
        let prev = segment.live_bits[w].fetch_or(mask, Ordering::AcqRel);
        if (prev & mask) == 0 {
            self.live_count.fetch_add(1, Ordering::Release);
        }
    }

    #[inline]
    pub(super) fn release_uninstalled(&self, index: usize, generation: u32) {
        if generation != 0 {
            let segment = self.segment_ref(index);
            let local = index & (SEGMENT_LEN - 1);
            segment.free_bits[local >> 6].fetch_or(1u64 << (local & 63), Ordering::Release);
            self.note_free(index >> SEGMENT_SHIFT);
        }
    }

    #[inline]
    pub(super) fn mark_activated(&self, index: usize) {
        let seg_idx = index >> SEGMENT_SHIFT;
        let segment = self.segment_ref(index);
        let local = index & (SEGMENT_LEN - 1);
        let w = local >> 6;
        let mask = 1u64 << (local & 63);
        if (segment.activated_bits[w].fetch_or(mask, Ordering::AcqRel) & mask) == 0 {
            self.activated_summary[seg_idx >> 6]
                .fetch_or(1u64 << (seg_idx & 63), Ordering::Release);
        }
    }

    #[inline]
    pub(super) fn retire_slot(&self, index: usize, next_generation: u32) {
        let segment = self.segment_ref(index);
        let local = index & (SEGMENT_LEN - 1);
        let w = local >> 6;
        let mask = 1u64 << (local & 63);
        segment.activated_bits[w].fetch_and(!mask, Ordering::AcqRel);
        let prev_live = segment.live_bits[w].fetch_and(!mask, Ordering::AcqRel);
        if (prev_live & mask) != 0 {
            self.live_count.fetch_sub(1, Ordering::Release);
        }
        segment.generations[local].store(next_generation, Ordering::Release);
        if next_generation != 0 {
            segment.free_bits[w].fetch_or(mask, Ordering::Release);
            self.note_free(index >> SEGMENT_SHIFT);
        }
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        self.live_count.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn generation(&self, index: usize) -> u32 {
        self.segment_ref(index).generations[index & (SEGMENT_LEN - 1)].load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn for_each_activated_live_slot(&self, mut f: impl FnMut(usize)) {
        for (sw, summary_word) in self.activated_summary.iter().enumerate() {
            let mut seg_bits = summary_word.load(Ordering::Acquire);
            while seg_bits != 0 {
                let seg_off = seg_bits.trailing_zeros() as usize;
                seg_bits &= seg_bits - 1;
                let segment_index = sw * 64 + seg_off;
                let Some(slot) = self.segments.get(segment_index) else {
                    break;
                };
                let pointer = slot.load(Ordering::Acquire);
                if pointer.is_null() {
                    continue;
                }
                // Safety: a non-null segment lives until `Drop`.
                let segment = unsafe { &*pointer };
                let base = segment_index << SEGMENT_SHIFT;
                let mut any_activated = false;
                for w in 0..SEGMENT_WORDS {
                    let act = segment.activated_bits[w].load(Ordering::Acquire);
                    if act == 0 {
                        continue;
                    }
                    any_activated = true;
                    let mut bits = act & segment.live_bits[w].load(Ordering::Acquire);
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        f(base + w * 64 + bit);
                    }
                }
                if !any_activated {
                    summary_word.fetch_and(!(1u64 << seg_off), Ordering::AcqRel);
                    if segment
                        .activated_bits
                        .iter()
                        .any(|word| word.load(Ordering::Acquire) != 0)
                    {
                        summary_word.fetch_or(1u64 << seg_off, Ordering::Release);
                    }
                }
            }
        }
    }

    pub(super) fn clear_all_live(&self) {
        for slot in self.segments.iter() {
            let pointer = slot.load(Ordering::Acquire);
            if pointer.is_null() {
                continue;
            }
            // Safety: a non-null segment lives until `Drop`.
            let segment = unsafe { &*pointer };
            for word in &segment.live_bits {
                word.store(0, Ordering::Release);
            }
            for word in &segment.activated_bits {
                word.store(0, Ordering::Release);
            }
        }
        for word in self.activated_summary.iter() {
            word.store(0, Ordering::Release);
        }
        self.live_count.store(0, Ordering::Release);
    }
}

impl Drop for SlotPool {
    fn drop(&mut self) {
        for slot in self.segments.iter() {
            let pointer = slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !pointer.is_null() {
                // Safety: each non-null segment was installed exactly once and
                // is only reclaimed here.
                drop(unsafe { Box::from_raw(pointer) });
            }
        }
        let charged = self.charged.load(Ordering::Acquire);
        if charged != 0 {
            self.account.refund_bytes(charged);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Resources;

    fn account() -> ResourceAccount {
        account_with_bytes(1 << 24)
    }

    fn account_with_bytes(bytes: u64) -> ResourceAccount {
        let limits = Resources {
            bytes,
            processes: 4,
            messages: 4,
            requests: 4,
        };
        ResourceAccount::runtime(limits).tenant(limits).unwrap()
    }

    #[test]
    fn exact_slot_budget_covers_only_installed_segments() {
        for capacity in [1usize, 1023, 1024, 1025, 2048, 2057] {
            let segments = capacity.div_ceil(SEGMENT_LEN);
            let directory =
                (segments * size_of::<AtomicPtr<Segment>>() + 2 * size_of::<AtomicU64>()) as u64;
            assert_eq!(SlotPool::accounting_bytes(capacity) as u64, directory);
            let bytes = (segments * size_of::<Segment>() + capacity * size_of::<u32>()) as u64;
            for shortage in [0, 1] {
                let tenant = account_with_bytes(directory + bytes - shortage);
                let upfront = tenant.reserve_bytes(directory).unwrap();
                let result = SlotPool::new(&tenant, capacity).and_then(|pool| {
                    pool.ensure_segment(segments - 1)?;
                    for index in 0..segments {
                        pool.ensure_segment(index)?;
                    }
                    assert_eq!(tenant.used().bytes, directory + bytes);
                    Ok(())
                });
                assert_eq!(result.is_ok(), shortage == 0);
                drop(upfront);
                assert_eq!(tenant.used().bytes, 0);
            }
        }
    }

    #[test]
    fn failed_and_racing_segment_builders_refund_before_pool_drop() {
        let tenant = account();
        let pool = SlotPool::new(&tenant, SEGMENT_LEN + 3).unwrap();
        let initial = tenant.used().bytes;
        assert!(
            pool.install_segment(1, |_| Err("construction failed".into()))
                .is_err()
        );
        assert_eq!(tenant.used().bytes, initial);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let install = || {
                pool.install_segment(1, |slots| {
                    let built = Segment::new(slots)?;
                    barrier.wait();
                    Ok(built)
                })
                .unwrap()
            };
            let other = scope.spawn(install);
            assert!(std::ptr::eq(install(), other.join().unwrap()));
        });
        assert_eq!(
            tenant.used().bytes,
            initial + SlotPool::segment_bytes(3) as u64
        );
        drop(pool);
        assert_eq!(tenant.used().bytes, 0);
    }

    #[test]
    fn segments_allocate_on_first_use_and_refund_on_drop() {
        let tenant = account();
        let runtime_bytes = tenant.used().bytes;
        let capacity = 3 * SEGMENT_LEN;
        let first_segment_bytes = SlotPool::segment_bytes(SEGMENT_LEN) as u64;
        // The directory and summary are uncharged Rust heap covered by the
        // scheduler-level reservation (`accounting_bytes`); the pool itself
        // only charges segments to the tenant as they are allocated.
        {
            let pool = SlotPool::new(&tenant, capacity).unwrap();
            assert_eq!(tenant.used().bytes, runtime_bytes + first_segment_bytes);
            // Claims inside the first eagerly allocated segment add no charge.
            let mut first_segment = Vec::new();
            for _ in 0..SEGMENT_LEN {
                first_segment.push(pool.claim_slot().unwrap());
            }
            assert_eq!(tenant.used().bytes, runtime_bytes + first_segment_bytes);
            // The first claim in the next segment allocates and charges it.
            let (index, _) = pool.claim_slot().unwrap();
            assert_eq!(index, SEGMENT_LEN);
            assert_eq!(tenant.used().bytes, runtime_bytes + 2 * first_segment_bytes);
            for (index, generation) in first_segment {
                pool.mark_installed(index);
                pool.retire_slot(index, generation + 1);
            }
            assert_eq!(pool.live_count(), 0);
        }
        assert_eq!(tenant.used().bytes, runtime_bytes);
    }

    #[test]
    fn claims_stay_packed_and_recycled_slots_are_reused() {
        let tenant = account();
        let pool = SlotPool::new(&tenant, 2 * SEGMENT_LEN).unwrap();
        let (a, gen_a) = pool.claim_slot().unwrap();
        let (b, _) = pool.claim_slot().unwrap();
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        pool.mark_installed(a);
        pool.mark_installed(b);
        pool.retire_slot(a, gen_a + 1);
        let (reused, gen_reused) = pool.claim_slot().unwrap();
        assert_eq!(reused, 0);
        assert_eq!(gen_reused, gen_a + 1);
        let (c, _) = pool.claim_slot().unwrap();
        assert_eq!(c, 2);
        pool.clear_all_live();
        assert_eq!(pool.live_count(), 0);
    }

    #[test]
    fn claim_full_pool_reports_table_full() {
        let tenant = account();
        let pool = SlotPool::new(&tenant, 70).unwrap();
        let mut claimed = Vec::new();
        while let Ok(pair) = pool.claim_slot() {
            claimed.push(pair);
        }
        assert_eq!(claimed.len(), 70);
        assert!(pool.claim_slot().is_err());
        // Tail slots beyond capacity never become claimable.
        let indices: Vec<usize> = claimed.iter().map(|(index, _)| *index).collect();
        assert!(indices.iter().all(|index| *index < 70));
    }
}
