//! GC torture mode, dead-slot poisoning, and full-heap consistency auditing.
//!
//! Activated in two ways:
//! - Process-wide via `WINGS_GC_TORTURE=1` (every allocation / safepoint) or
//!   `WINGS_GC_TORTURE=<N>` (every N-th allocation / safepoint).
//! - Scoped per thread in unit tests via [`GcTortureGuard`].
//!
//! Dead-slot poisoning is always enabled in debug/test builds and whenever
//! torture mode is active, overwriting reclaimed slots' inline fields and
//! layout tags with unmistakable sentinel patterns so dangling reads or missed
//! shadow-stack roots fail loudly instead of silently reading stale memory.

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::OnceLock;

use super::*;

pub(super) const POISON_FIELD: u64 = 0xDEAD_BEEF_DEAD_BEEF;
pub(super) const POISON_LAYOUT: u16 = 0xDEAD;

const _: () = {
    assert!(POISON_LAYOUT >= MAX_LAYOUTS as u16);
    assert!(POISON_LAYOUT < INT_SLICE_LAYOUT);
};

static ENV_TORTURE_EVERY: OnceLock<u32> = OnceLock::new();

thread_local! {
    static TORTURE_COUNTER: Cell<u64> = const { Cell::new(0) };
    static GC_IN_PROGRESS: Cell<u32> = const { Cell::new(0) };
    #[cfg(test)]
    static TEST_TORTURE_EVERY: Cell<Option<u32>> = const { Cell::new(None) };
}

fn parse_env_interval(raw: &str) -> u32 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "off" | "no" => 0,
        "true" | "on" | "yes" => 1,
        other => other.parse::<u32>().unwrap_or(0),
    }
}

#[inline]
fn env_torture_interval() -> u32 {
    *ENV_TORTURE_EVERY.get_or_init(|| {
        std::env::var("WINGS_GC_TORTURE")
            .ok()
            .map_or(0, |raw| parse_env_interval(&raw))
    })
}

/// Returns the active GC torture stride (`0` = disabled, `1` = every point,
/// `N` = every N-th allocation or safepoint).
#[inline]
pub(crate) fn torture_interval() -> u32 {
    #[cfg(test)]
    if let Some(override_every) = TEST_TORTURE_EVERY.with(Cell::get) {
        return override_every;
    }
    env_torture_interval()
}

#[inline]
pub(crate) fn torture_enabled() -> bool {
    torture_interval() > 0
}

#[inline]
pub(crate) fn poisoning_enabled() -> bool {
    cfg!(any(test, debug_assertions)) || torture_enabled()
}

/// Advances the thread-local torture counter and returns `true` when a forced
/// full GC + heap audit should run at the current allocation or safepoint.
#[inline]
pub(crate) fn torture_should_collect() -> bool {
    let every = torture_interval();
    if every == 0 || GC_IN_PROGRESS.with(Cell::get) != 0 {
        return false;
    }
    TORTURE_COUNTER.with(|counter| {
        let next = counter.get().wrapping_add(1);
        counter.set(next);
        next.is_multiple_of(u64::from(every))
    })
}

/// Marks the current thread as actively running a GC cycle so nested
/// checkpoints never re-enter torture collection.
pub(crate) struct GcActiveGuard;

impl GcActiveGuard {
    #[inline]
    pub(crate) fn enter() -> Self {
        GC_IN_PROGRESS.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for GcActiveGuard {
    #[inline]
    fn drop(&mut self) {
        GC_IN_PROGRESS.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

#[cfg(test)]
pub(crate) struct GcTortureGuard {
    previous: Option<u32>,
}

#[cfg(test)]
impl GcTortureGuard {
    pub(crate) fn new(every: u32) -> Self {
        let previous = TEST_TORTURE_EVERY.with(|cell| cell.replace(Some(every)));
        TORTURE_COUNTER.with(|counter| counter.set(0));
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for GcTortureGuard {
    fn drop(&mut self) {
        TEST_TORTURE_EVERY.with(|cell| cell.set(self.previous));
    }
}

impl Slot {
    #[inline]
    pub(super) fn poison_reclaimed(&mut self) {
        self.inline_fields = [POISON_FIELD; INLINE_RECORD_FIELDS];
        self.layout = POISON_LAYOUT;
    }

    #[inline]
    pub(super) fn poison_if_checked(&mut self) {
        if poisoning_enabled() {
            self.poison_reclaimed();
        }
    }
}

impl RecordHeap {
    /// Verifies every structural, side-table, shadow-root, and generational
    /// invariant of this heap.
    pub fn audit_consistency(&self, roots: &ShadowRoots) -> Result<(), String> {
        if roots.heap != self.identity {
            return Err("shadow roots belong to a different heap".into());
        }
        self.audit_consistency_slice(roots.active_slice())
    }

    pub(crate) fn audit_consistency_slice(&self, active_roots: &[u64]) -> Result<(), String> {
        let cap = self.slots.len();
        if cap == 0 || cap > MAX_RECORDS {
            return Err(format!("invalid slot capacity {cap}"));
        }
        for (idx, &encoded) in active_roots.iter().enumerate() {
            if encoded != 0 {
                self.import_reference(encoded).map_err(|err| {
                    format!("active shadow root #{idx} ({encoded:#x}) invalid: {err}")
                })?;
            }
        }

        self.audit_bitmap_tails(cap)?;

        let mut actual_allocated = 0usize;
        let mut actual_retired = 0usize;
        let mut seen_buffers = HashSet::new();
        let mut seen_maps = HashSet::new();
        let mut seen_overflow = HashSet::new();
        let mut total_buffer_bytes = 0u64;

        let free_words = self.free_bits.as_slice(cap);
        for (idx, slot) in self.slots.iter().enumerate() {
            let free_bit = ((free_words[idx >> 6] >> (idx & 63)) & 1) != 0;
            let is_old = self.nursery.is_old(cap, idx);
            if !slot.occupied {
                if is_old {
                    return Err(format!("unoccupied slot {idx} still marked old in nursery"));
                }
                if !slot.extra.is_none() {
                    return Err(format!("unoccupied slot {idx} retained side handle"));
                }
                if slot.unique != 0 {
                    return Err(format!("unoccupied slot {idx} retained unique flag"));
                }
                if slot.layout == POISON_LAYOUT
                    && slot.inline_fields != [POISON_FIELD; INLINE_RECORD_FIELDS]
                {
                    return Err(format!(
                        "poisoned slot {idx} has corrupted inline fields {:?}",
                        slot.inline_fields
                    ));
                }
                if slot.generation == 0 {
                    actual_retired += 1;
                    if free_bit {
                        return Err(format!("retired slot {idx} is marked free in free_bits"));
                    }
                } else if !free_bit {
                    return Err(format!("unoccupied slot {idx} is missing from free_bits"));
                }
                continue;
            }

            actual_allocated += 1;
            if free_bit {
                return Err(format!("occupied slot {idx} is marked free in free_bits"));
            }
            if slot.generation == 0 {
                return Err(format!("occupied slot {idx} has retired generation 0"));
            }
            self.audit_occupied_slot(
                idx,
                slot,
                is_old,
                cap,
                &mut seen_buffers,
                &mut seen_maps,
                &mut seen_overflow,
                &mut total_buffer_bytes,
            )?;
        }

        if actual_allocated != self.allocated as usize {
            return Err(format!(
                "allocated counter mismatch: counted {actual_allocated}, recorded {}",
                self.allocated
            ));
        }
        if actual_retired != self.retired as usize {
            return Err(format!(
                "retired counter mismatch: counted {actual_retired}, recorded {}",
                self.retired
            ));
        }
        if seen_buffers.len() != self.buffers.live_count() {
            return Err(format!(
                "buffer storage live count mismatch: slots reference {}, storage has {}",
                seen_buffers.len(),
                self.buffers.live_count()
            ));
        }
        if total_buffer_bytes != u64::from(self.buffer_bytes) {
            return Err(format!(
                "buffer_bytes mismatch: summed {total_buffer_bytes}, recorded {}",
                self.buffer_bytes
            ));
        }
        if seen_maps.len() != self.maps.live_count() {
            return Err(format!(
                "map storage live count mismatch: slots reference {}, storage has {}",
                seen_maps.len(),
                self.maps.live_count()
            ));
        }
        let expected_overflow = match self.overflow.inline_single_slice() {
            Some(None) => 0,
            Some(Some(_)) => 1,
            None => self.overflow.pool_live_count(),
        };
        if seen_overflow.len() != expected_overflow {
            return Err(format!(
                "overflow storage live count mismatch: slots reference {}, storage has {expected_overflow}",
                seen_overflow.len()
            ));
        }
        Ok(())
    }

    fn audit_bitmap_tails(&self, cap: usize) -> Result<(), String> {
        let tail = cap & 63;
        if tail == 0 {
            return Ok(());
        }
        let valid_mask = (1u64 << tail) - 1;
        let last = FreeBits::len(cap) - 1;
        if (self.free_bits.as_slice(cap)[last] & !valid_mask) != 0 {
            return Err("free_bits has stray bits beyond slot capacity".into());
        }
        if (self.nursery.word(cap, last) & !valid_mask) != 0 {
            return Err("nursery old_bits has stray bits beyond slot capacity".into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_occupied_slot(
        &self,
        idx: usize,
        slot: &Slot,
        is_old: bool,
        cap: usize,
        seen_buffers: &mut HashSet<u32>,
        seen_maps: &mut HashSet<u32>,
        seen_overflow: &mut HashSet<u32>,
        total_buffer_bytes: &mut u64,
    ) -> Result<(), String> {
        if slot.layout == POISON_LAYOUT {
            return Err(format!("occupied slot {idx} carries POISON_LAYOUT"));
        }
        match slot.layout {
            BYTES_LAYOUT => {
                let buf_idx = slot
                    .extra
                    .buffer_index()
                    .ok_or_else(|| format!("bytes slot {idx} missing buffer handle"))?;
                if !seen_buffers.insert(buf_idx) {
                    return Err(format!("duplicate buffer handle {buf_idx} at slot {idx}"));
                }
                let buf = self
                    .buffers
                    .get(buf_idx)
                    .ok_or_else(|| format!("bytes slot {idx} dangling buffer {buf_idx}"))?;
                *total_buffer_bytes += u64::from(buf.charged_bytes);
                let slice = buf.as_slice();
                if slot.inline_fields[0] != slice.as_ptr() as usize as u64
                    || slot.inline_fields[1] != slice.len() as u64
                {
                    return Err(format!(
                        "bytes slot {idx} inline header disagrees with buffer"
                    ));
                }
            }
            STRING_LAYOUT => {
                let buf_idx = slot
                    .extra
                    .buffer_index()
                    .ok_or_else(|| format!("string slot {idx} missing buffer handle"))?;
                if !seen_buffers.insert(buf_idx) {
                    return Err(format!("duplicate buffer handle {buf_idx} at slot {idx}"));
                }
                let buf = self
                    .buffers
                    .get(buf_idx)
                    .ok_or_else(|| format!("string slot {idx} dangling buffer {buf_idx}"))?;
                *total_buffer_bytes += u64::from(buf.charged_bytes);
                let slice = buf.as_slice();
                let text = std::str::from_utf8(slice)
                    .map_err(|_| format!("string slot {idx} holds invalid UTF-8"))?;
                let meta = slot.inline_fields[1];
                let byte_len = (meta as u32) as usize;
                let char_len = (meta >> 32) as usize;
                if slot.inline_fields[0] != slice.as_ptr() as usize as u64
                    || byte_len != slice.len()
                    || char_len != text.chars().count()
                {
                    return Err(format!(
                        "string slot {idx} inline metadata disagrees with buffer"
                    ));
                }
            }
            INT_SLICE_LAYOUT => {
                let meta = slot.inline_fields[1];
                let start = (meta >> 32) as usize;
                let len = (meta as u32) as usize;
                if len == 0 {
                    return Err(format!("int_slice slot {idx} has zero length"));
                }
                let bytes = if let Some(buf_idx) = slot.extra.buffer_index() {
                    if !seen_buffers.insert(buf_idx) {
                        return Err(format!("duplicate buffer handle {buf_idx} at slot {idx}"));
                    }
                    let buf = self
                        .buffers
                        .get(buf_idx)
                        .ok_or_else(|| format!("int_slice slot {idx} dangling buffer {buf_idx}"))?;
                    *total_buffer_bytes += u64::from(buf.charged_bytes);
                    let slice = buf.as_slice();
                    if slot.inline_fields[0] != slice.as_ptr() as usize as u64 {
                        return Err(format!(
                            "int_slice slot {idx} pointer disagrees with buffer"
                        ));
                    }
                    slice
                } else if slot.extra.is_none() {
                    let owner_ref = self.import_reference(slot.inline_fields[0]).map_err(|e| {
                        format!("int_slice tail slot {idx} has invalid owner ref: {e}")
                    })?;
                    let owner_idx = owner_ref.slot as usize;
                    if is_old && !self.nursery.is_old(cap, owner_idx) {
                        return Err(format!(
                            "old int_slice tail slot {idx} references young owner slot {owner_idx}"
                        ));
                    }
                    let owner = &self.slots[owner_idx];
                    if owner.layout != INT_SLICE_LAYOUT {
                        return Err(format!(
                            "int_slice tail slot {idx} points to non-int-slice slot {owner_idx}"
                        ));
                    }
                    let buf_idx = owner.extra.buffer_index().ok_or_else(|| {
                        format!("int_slice tail slot {idx} owner {owner_idx} lacks buffer")
                    })?;
                    self.buffers
                        .get(buf_idx)
                        .ok_or_else(|| {
                            format!("int_slice tail slot {idx} owner dangling buffer {buf_idx}")
                        })?
                        .as_slice()
                } else {
                    return Err(format!("int_slice slot {idx} has unexpected extra handle"));
                };
                let valid_end = start
                    .checked_add(len)
                    .and_then(|end| end.checked_mul(8))
                    .is_some_and(|byte_end| byte_end <= bytes.len());
                if !valid_end {
                    return Err(format!(
                        "int_slice slot {idx} range ({start}..+{len}) exceeds buffer len {}",
                        bytes.len()
                    ));
                }
            }
            MAP_LAYOUT => {
                let map_idx = slot
                    .extra
                    .map_index()
                    .ok_or_else(|| format!("map slot {idx} missing map handle"))?;
                if !seen_maps.insert(map_idx) {
                    return Err(format!("duplicate map handle {map_idx} at slot {idx}"));
                }
                let stored = self
                    .maps
                    .get(map_idx)
                    .ok_or_else(|| format!("map slot {idx} dangling map {map_idx}"))?;
                if slot.inline_fields[0] != stored.len() as u64 {
                    return Err(format!("map slot {idx} cached length disagrees with map"));
                }
                if let Some(root) = &stored.root
                    && (stored.key_is_str() || stored.val_is_ref())
                {
                    let mut error: Option<String> = None;
                    root.visit_window(0, stored.len(), &mut |entry| {
                        if error.is_some() {
                            return;
                        }
                        if stored.key_is_str() {
                            match self.import_reference(entry.key) {
                                Ok(key_ref) => {
                                    let target = key_ref.slot as usize;
                                    if self.slots[target].layout != STRING_LAYOUT {
                                        error = Some(format!(
                                            "map slot {idx} string key points to non-string slot {target}"
                                        ));
                                        return;
                                    }
                                    if is_old && !self.nursery.is_old(cap, target) {
                                        error = Some(format!(
                                            "old map slot {idx} references young string key slot {target}"
                                        ));
                                        return;
                                    }
                                }
                                Err(err) => {
                                    error = Some(format!(
                                        "map slot {idx} has dangling string key ref: {err}"
                                    ));
                                    return;
                                }
                            }
                        }
                        if stored.val_is_ref() {
                            match self.import_reference(entry.value) {
                                Ok(val_ref) => {
                                    let target = val_ref.slot as usize;
                                    if is_old && !self.nursery.is_old(cap, target) {
                                        error = Some(format!(
                                            "old map slot {idx} references young value slot {target}"
                                        ));
                                    }
                                }
                                Err(err) => {
                                    error = Some(format!(
                                        "map slot {idx} has dangling ref value: {err}"
                                    ));
                                }
                            }
                        }
                    });
                    if let Some(err) = error {
                        return Err(err);
                    }
                }
            }
            layout if usize::from(layout) < usize::from(self.layout_count) => {
                let schema = &self.schemas[usize::from(layout)];
                if schema.count > INLINE_RECORD_FIELDS {
                    let ov_idx = slot
                        .extra
                        .overflow_index()
                        .ok_or_else(|| format!("wide record slot {idx} missing overflow handle"))?;
                    if !seen_overflow.insert(ov_idx) {
                        return Err(format!("duplicate overflow handle {ov_idx} at slot {idx}"));
                    }
                } else if !slot.extra.is_none() {
                    return Err(format!(
                        "inline record slot {idx} carries unexpected extra handle"
                    ));
                }
                for (field_idx, &field_ty) in schema.fields[..schema.count].iter().enumerate() {
                    let value = self.slot_field(slot, field_idx);
                    match field_ty {
                        FieldType::Ref => {
                            let target_ref = self.import_reference(value).map_err(|err| {
                                format!(
                                    "record slot {idx} field {field_idx} has dangling ref ({value:#x}): {err}"
                                )
                            })?;
                            let target = target_ref.slot as usize;
                            if is_old && !self.nursery.is_old(cap, target) {
                                return Err(format!(
                                    "old record slot {idx} field {field_idx} references young slot {target}"
                                ));
                            }
                        }
                        FieldType::Bool if value > 1 => {
                            return Err(format!(
                                "record slot {idx} bool field {field_idx} has non-boolean value {value}"
                            ));
                        }
                        _ => {}
                    }
                }
            }
            other => {
                return Err(format!(
                    "occupied slot {idx} has out-of-range layout {other} (layouts={})",
                    self.layout_count
                ));
            }
        }
        Ok(())
    }
}
