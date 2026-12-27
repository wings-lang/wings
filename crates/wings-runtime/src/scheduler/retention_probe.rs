//! Transfer-probe snapshot of scheduler-wide actor heap retention.

use std::sync::Arc;

use super::SchedulerHandle;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerHeapRetentionSnapshot {
    pub live_actors: u64,
    pub no_heap_actors: u64,
    pub template_actors: u64,
    pub materialized_actors: u64,
    pub dormant_actors: u64,
    pub in_flight_actors: u64,
    pub active_mailbox_count: u64,
    pub active_mailbox_struct_bytes: u64,
    pub live_chunk_count: u64,
    pub spare_chunk_count: u64,
    pub chunk_bytes: u64,
    pub prefetch_stash_count: u64,
    pub prefetch_stash_bytes: u64,
    pub shared_template_retained_bytes: u64,
    pub materialized_table_charged_bytes: u64,
    pub materialized_overflow_charged_bytes: u64,
    pub materialized_buffer_charged_bytes: u64,
    pub materialized_map_charged_bytes: u64,
    pub materialized_spare_buffer_charged_bytes: u64,
    pub materialized_spare_buffer_count: u64,
    pub materialized_overflow_free_entries: u64,
    pub materialized_overflow_free_entry_bytes: u64,
    pub materialized_overflow_live_width_waste_bytes: u64,
    pub dormant_retained_bytes: u64,
    pub dormant_charged_bytes: u64,
}

impl SchedulerHandle {
    pub fn heap_retention_snapshot(&self) -> Result<SchedulerHeapRetentionSnapshot, String> {
        let state = self.shared.lock();
        state.open()?;
        let mut snap = SchedulerHeapRetentionSnapshot::default();
        let mut seen_layouts = std::collections::HashSet::new();
        state.slots.for_each(|_, slot| {
            let Some(actor) = slot.actor.as_ref() else {
                return;
            };
            snap.live_actors += 1;
            let exec = actor.mailbox.exec_lock();
            if exec.owner().is_some() {
                snap.in_flight_actors += 1;
                return;
            }
            if let Some(queue) = actor.mailbox.inner.active_queue() {
                snap.active_mailbox_count += 1;
                snap.active_mailbox_struct_bytes +=
                    super::mailbox::SharedMailboxInner::ACTIVE_BYTES as u64;
                let total_chunks = queue
                    .chunk_tokens
                    .load(std::sync::atomic::Ordering::Acquire)
                    as u64;
                let has_spare = !queue
                    .spare_chunk
                    .load(std::sync::atomic::Ordering::Acquire)
                    .is_null();
                let spare = u64::from(has_spare);
                let live = total_chunks.saturating_sub(spare);
                snap.live_chunk_count += live;
                snap.spare_chunk_count += spare;
                snap.chunk_bytes +=
                    total_chunks * super::mailbox::SharedMailboxInner::CHUNK_STRUCT_BYTES as u64;
                let stash_cap = actor.mailbox.stash_capacity();
                if stash_cap > 0 {
                    snap.prefetch_stash_count += 1;
                    snap.prefetch_stash_bytes +=
                        (super::mailbox::SharedMailboxInner::PREFETCH_HEADER_BYTES
                            + stash_cap * super::mailbox::SharedMailboxInner::ENVELOPE_BYTES)
                            as u64;
                }
            }
            if exec.is_template_heap() {
                snap.template_actors += 1;
                if let Ok(layouts) = actor.module().shared_aot_layouts() {
                    let ptr = Arc::as_ptr(&layouts) as usize;
                    if seen_layouts.insert(ptr)
                        && let Some(template) = layouts.init_template()
                    {
                        snap.shared_template_retained_bytes += template.retained_bytes();
                    }
                }
            } else if let Some(heap) = exec.live_heap() {
                snap.materialized_actors += 1;
                let breakdown = heap.charge_breakdown();
                snap.materialized_table_charged_bytes += breakdown.table_charged_bytes;
                snap.materialized_overflow_charged_bytes += breakdown.overflow_charged_bytes;
                snap.materialized_buffer_charged_bytes += breakdown.buffer_charged_bytes;
                snap.materialized_map_charged_bytes += breakdown.map_charged_bytes;
                snap.materialized_spare_buffer_charged_bytes +=
                    breakdown.spare_buffer_charged_bytes;
                snap.materialized_spare_buffer_count += heap.spare_buffer_count() as u64;
                let ov = heap.overflow_snapshot();
                snap.materialized_overflow_free_entries += ov.free_entries as u64;
                snap.materialized_overflow_free_entry_bytes += ov.free_entry_bytes;
                snap.materialized_overflow_live_width_waste_bytes += ov.live_width_waste_bytes;
            } else if let Some(dormant) = exec.dormant_heap() {
                snap.dormant_actors += 1;
                snap.dormant_retained_bytes += dormant.retained_bytes();
                snap.dormant_charged_bytes += dormant.charged_bytes();
            } else {
                snap.no_heap_actors += 1;
            }
        });
        Ok(snap)
    }
}
