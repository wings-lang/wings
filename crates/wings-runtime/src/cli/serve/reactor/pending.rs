use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use super::*;

const NONE_POS: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct PendingScanStats {
    pub ready_queue_polls: u64,
    pub ready_queue_items: u64,
    pub full_scan_draining: u64,
    pub full_scan_draining_items: u64,
    pub full_scan_no_wake: u64,
    pub full_scan_no_wake_items: u64,
    pub full_scan_deadline: u64,
    pub full_scan_deadline_items: u64,
    pub full_scan_overflow: u64,
    pub full_scan_overflow_items: u64,
}

struct PendingScanCounters {
    ready_queue_polls: AtomicU64,
    ready_queue_items: AtomicU64,
    full_scan_draining: AtomicU64,
    full_scan_draining_items: AtomicU64,
    full_scan_no_wake: AtomicU64,
    full_scan_no_wake_items: AtomicU64,
    full_scan_deadline: AtomicU64,
    full_scan_deadline_items: AtomicU64,
    full_scan_overflow: AtomicU64,
    full_scan_overflow_items: AtomicU64,
}

impl PendingScanCounters {
    const fn new() -> Self {
        Self {
            ready_queue_polls: AtomicU64::new(0),
            ready_queue_items: AtomicU64::new(0),
            full_scan_draining: AtomicU64::new(0),
            full_scan_draining_items: AtomicU64::new(0),
            full_scan_no_wake: AtomicU64::new(0),
            full_scan_no_wake_items: AtomicU64::new(0),
            full_scan_deadline: AtomicU64::new(0),
            full_scan_deadline_items: AtomicU64::new(0),
            full_scan_overflow: AtomicU64::new(0),
            full_scan_overflow_items: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> PendingScanStats {
        PendingScanStats {
            ready_queue_polls: self.ready_queue_polls.load(Ordering::Relaxed),
            ready_queue_items: self.ready_queue_items.load(Ordering::Relaxed),
            full_scan_draining: self.full_scan_draining.load(Ordering::Relaxed),
            full_scan_draining_items: self.full_scan_draining_items.load(Ordering::Relaxed),
            full_scan_no_wake: self.full_scan_no_wake.load(Ordering::Relaxed),
            full_scan_no_wake_items: self.full_scan_no_wake_items.load(Ordering::Relaxed),
            full_scan_deadline: self.full_scan_deadline.load(Ordering::Relaxed),
            full_scan_deadline_items: self.full_scan_deadline_items.load(Ordering::Relaxed),
            full_scan_overflow: self.full_scan_overflow.load(Ordering::Relaxed),
            full_scan_overflow_items: self.full_scan_overflow_items.load(Ordering::Relaxed),
        }
    }
}

static PENDING_SCAN_COUNTERS: PendingScanCounters = PendingScanCounters::new();

pub(crate) fn pending_scan_stats() -> PendingScanStats {
    PENDING_SCAN_COUNTERS.snapshot()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FullScanReason {
    Draining,
    NoWake,
    Deadline,
    Overflow,
}

#[derive(Clone, Copy)]
struct PendingEntry {
    token: usize,
    req_slot: u16,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct PendingTracker {
    entries: ChargedVec<PendingEntry>,
    slot_to_pos: Vec<u32>,
    slot_map_charge: Option<wings_runtime::Reservation>,
    min_deadline: Option<Instant>,
}

impl PendingTracker {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.items.is_empty()
    }

    fn ensure_slot_map(&mut self, storage: &ResourceAccount, slot_idx: usize) -> Result<(), ()> {
        if slot_idx < self.slot_to_pos.len() {
            return Ok(());
        }
        let new_len = (slot_idx + 1).next_power_of_two().max(64);
        let bytes = (new_len * std::mem::size_of::<u32>()) as u64;
        let charge = storage
            .reserve(Resources {
                bytes,
                ..Resources::default()
            })
            .map_err(|_| ())?;
        let mut next = Vec::new();
        next.try_reserve_exact(new_len).map_err(|_| ())?;
        next.extend_from_slice(&self.slot_to_pos);
        next.resize(new_len, NONE_POS);
        self.slot_to_pos = next;
        self.slot_map_charge = Some(charge);
        Ok(())
    }

    pub(super) fn push(
        &mut self,
        storage: &ResourceAccount,
        token: usize,
        req_slot: u16,
        deadline: Instant,
    ) -> Result<(), ()> {
        let slot_idx = usize::from(req_slot);
        self.ensure_slot_map(storage, slot_idx)?;
        let pos = self.entries.items.len();
        self.entries
            .push(
                storage,
                PendingEntry {
                    token,
                    req_slot,
                    deadline,
                },
            )
            .map_err(|_| ())?;
        self.slot_to_pos[slot_idx] = pos as u32;
        self.min_deadline = Some(match self.min_deadline {
            Some(cur) => cur.min(deadline),
            None => deadline,
        });
        Ok(())
    }

    #[inline]
    fn remove_at(&mut self, pos: usize) {
        let removed = self.entries.items.swap_remove(pos);
        let r_slot = usize::from(removed.req_slot);
        if r_slot < self.slot_to_pos.len() && self.slot_to_pos[r_slot] == pos as u32 {
            self.slot_to_pos[r_slot] = NONE_POS;
        }
        if pos < self.entries.items.len() {
            let moved_slot = usize::from(self.entries.items[pos].req_slot);
            if moved_slot < self.slot_to_pos.len() {
                self.slot_to_pos[moved_slot] = pos as u32;
            }
        }
        if self.entries.items.is_empty() {
            self.min_deadline = None;
        }
    }

    #[inline]
    fn update_slot(
        &mut self,
        storage: &ResourceAccount,
        pos: usize,
        new_slot: u16,
        new_deadline: Instant,
    ) {
        let old_slot = usize::from(self.entries.items[pos].req_slot);
        if old_slot < self.slot_to_pos.len() && self.slot_to_pos[old_slot] == pos as u32 {
            self.slot_to_pos[old_slot] = NONE_POS;
        }
        let slot_idx = usize::from(new_slot);
        let _ = self.ensure_slot_map(storage, slot_idx);
        self.entries.items[pos].req_slot = new_slot;
        self.entries.items[pos].deadline = new_deadline;
        if slot_idx < self.slot_to_pos.len() {
            self.slot_to_pos[slot_idx] = pos as u32;
        }
        self.min_deadline = Some(match self.min_deadline {
            Some(cur) => cur.min(new_deadline),
            None => new_deadline,
        });
    }

    #[inline]
    fn pos_for_slot(&self, req_slot: u16) -> Option<usize> {
        let pos = *self.slot_to_pos.get(usize::from(req_slot))?;
        if pos == NONE_POS {
            None
        } else {
            let idx = pos as usize;
            (idx < self.entries.items.len() && self.entries.items[idx].req_slot == req_slot)
                .then_some(idx)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn poll_entry_at(
    idx: usize,
    now: Instant,
    protocol: ServeProtocol,
    adapter: &cli::Adapter,
    entry: Option<ShardEntry<'_>>,
    handle: &SchedulerHandle,
    storage: &ResourceAccount,
    max_steps: u64,
    draining: bool,
    slab: &mut ConnSlab,
    tracker: &mut PendingTracker,
    flush_queue: &mut FlushQueue,
    poller: &mut ReactorPoller,
    bufs: &mut ReactorBuffers,
) -> bool {
    let token = tracker.entries.items[idx].token;
    let Some((slot, conn)) = slab.get_mut_by_token(token) else {
        tracker.remove_at(idx);
        return true;
    };
    let Some(pending) = conn.pending.as_mut() else {
        conn.set_in_pending_list(false);
        tracker.remove_at(idx);
        return true;
    };
    let Some(outcome) = pending.request.poll(now).transpose() else {
        return false;
    };
    let mut pending = conn.pending.take().expect("polled a pending response");
    match pending.finish(outcome, entry, conn, adapter, handle, max_steps, bufs, now) {
        Ok(false) => {
            let next_slot = pending.request.slot();
            let next_deadline = pending.request.deadline();
            conn.pending = Some(pending);
            tracker.update_slot(storage, idx, next_slot, next_deadline);
            return false;
        }
        Ok(true) => match protocol.http {
            false => conn.queue_bytes(&[], &bufs.out),
            true => {
                conn.queue_http_json(200, "OK", &bufs.out, pending.http_close, now);
            }
        },
        Err(err) => conn.queue_rpc_error(protocol, &err, pending.http_close, &mut bufs.out, now),
    }
    conn.set_mute_read_while_pending(false);
    let mut alive = true;
    if !draining
        && !conn.close_after_write()
        && conn.pending_write_len() < REACTOR_WRITE_COALESCE_BYTES
        && conn.has_unconsumed_read()
    {
        alive = drain_buffered_frames(
            protocol, conn, adapter, entry, handle, max_steps, bufs, None, now,
        );
    }
    if alive && conn.eof_seen() && conn.pending.is_none() && !conn.has_write_pending() {
        alive = false;
    }
    if !alive {
        conn.set_in_pending_list(false);
        tracker.remove_at(idx);
        slab.close_slot(slot, poller);
        true
    } else if let Some(next_pending) = conn.pending.as_ref() {
        let next_slot = next_pending.request.slot();
        let next_deadline = next_pending.request.deadline();
        tracker.update_slot(storage, idx, next_slot, next_deadline);
        flush_queue.enqueue(token, conn);
        false
    } else {
        conn.set_in_pending_list(false);
        tracker.remove_at(idx);
        flush_queue.enqueue(token, conn);
        true
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn poll_pending_requests(
    protocol: ServeProtocol,
    adapter: &cli::Adapter,
    entry: Option<ShardEntry<'_>>,
    handle: &SchedulerHandle,
    storage: &ResourceAccount,
    max_steps: u64,
    draining: bool,
    has_reply_wake: bool,
    slab: &mut ConnSlab,
    tracker: &mut PendingTracker,
    flush_queue: &mut FlushQueue,
    poller: &mut ReactorPoller,
    bufs: &mut ReactorBuffers,
    now: Instant,
) {
    if tracker.is_empty() {
        return;
    }
    let mut full_scan_reason = if draining {
        Some(FullScanReason::Draining)
    } else if !has_reply_wake {
        Some(FullScanReason::NoWake)
    } else if tracker.min_deadline.is_some_and(|min_dl| now >= min_dl) {
        Some(FullScanReason::Deadline)
    } else {
        None
    };

    #[cfg(unix)]
    if has_reply_wake {
        let mut ready = [0u16; wings_runtime::REACTOR_READY_QUEUE_CAP];
        let (count, overflow) = handle.drain_ready_reply_slots(&mut ready);
        if overflow {
            full_scan_reason.get_or_insert(FullScanReason::Overflow);
        } else if full_scan_reason.is_none() {
            if count > 0 {
                PENDING_SCAN_COUNTERS
                    .ready_queue_polls
                    .fetch_add(1, Ordering::Relaxed);
                PENDING_SCAN_COUNTERS
                    .ready_queue_items
                    .fetch_add(count as u64, Ordering::Relaxed);
            }
            for &req_slot in &ready[..count] {
                if let Some(idx) = tracker.pos_for_slot(req_slot) {
                    poll_entry_at(
                        idx,
                        now,
                        protocol,
                        adapter,
                        entry,
                        handle,
                        storage,
                        max_steps,
                        draining,
                        slab,
                        tracker,
                        flush_queue,
                        poller,
                        bufs,
                    );
                }
            }
            return;
        }
    }

    let Some(reason) = full_scan_reason else {
        return;
    };

    let mut scanned_items: u64 = 0;
    let mut next_min_deadline: Option<Instant> = None;
    let mut i = 0;
    while i < tracker.entries.items.len() {
        scanned_items += 1;
        let removed = poll_entry_at(
            i,
            now,
            protocol,
            adapter,
            entry,
            handle,
            storage,
            max_steps,
            draining,
            slab,
            tracker,
            flush_queue,
            poller,
            bufs,
        );
        if !removed {
            let dl = tracker.entries.items[i].deadline;
            next_min_deadline = Some(match next_min_deadline {
                Some(cur) => cur.min(dl),
                None => dl,
            });
            i += 1;
        }
    }
    tracker.min_deadline = next_min_deadline;
    match reason {
        FullScanReason::Draining => {
            PENDING_SCAN_COUNTERS
                .full_scan_draining
                .fetch_add(1, Ordering::Relaxed);
            PENDING_SCAN_COUNTERS
                .full_scan_draining_items
                .fetch_add(scanned_items, Ordering::Relaxed);
        }
        FullScanReason::NoWake => {
            PENDING_SCAN_COUNTERS
                .full_scan_no_wake
                .fetch_add(1, Ordering::Relaxed);
            PENDING_SCAN_COUNTERS
                .full_scan_no_wake_items
                .fetch_add(scanned_items, Ordering::Relaxed);
        }
        FullScanReason::Deadline => {
            PENDING_SCAN_COUNTERS
                .full_scan_deadline
                .fetch_add(1, Ordering::Relaxed);
            PENDING_SCAN_COUNTERS
                .full_scan_deadline_items
                .fetch_add(scanned_items, Ordering::Relaxed);
        }
        FullScanReason::Overflow => {
            PENDING_SCAN_COUNTERS
                .full_scan_overflow
                .fetch_add(1, Ordering::Relaxed);
            PENDING_SCAN_COUNTERS
                .full_scan_overflow_items
                .fetch_add(scanned_items, Ordering::Relaxed);
        }
    }
}
