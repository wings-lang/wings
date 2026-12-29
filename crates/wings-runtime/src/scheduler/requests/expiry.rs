use super::*;

impl RequestShardInner {
    /// Take one armed entry, discarding stale deadline keys.
    pub(super) fn pop_due_deadline(&mut self, now_ns: u64) -> Option<usize> {
        while let Some((&(key_ns, seq), &(idx, generation))) = self.deadline_index.first_key_value()
        {
            if key_ns > now_ns {
                break;
            }
            self.deadline_index.pop_first();
            let local_idx = idx as usize;
            if local_idx >= self.slots.len() {
                continue;
            }
            let slot = &mut self.slots[local_idx];
            if slot.generation != generation || slot.deadline_key != Some((key_ns, seq)) {
                continue;
            }
            slot.deadline_key = None;
            if slot.pending.as_ref().is_some_and(Self::is_armed) {
                return Some(local_idx);
            }
        }
        None
    }
}

impl RequestHub {
    pub(in crate::scheduler) fn pop_expired_for_fast_delivery(
        &self,
        now: Instant,
        out: &mut [Option<ReadyDelivery>; EXPIRY_BATCH],
    ) {
        let now_ns = self.deadline_ns(now);
        let first = self.expiry_cursor.fetch_add(1, Ordering::Relaxed);
        let mut count = 0;
        for offset in 0..self.shards.len() {
            let shard_idx = first.wrapping_add(offset) & self.shard_mask;
            let shard = &self.shards[shard_idx];
            if shard.earliest_ns.load(Ordering::Acquire) > now_ns {
                continue;
            }
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut cancels = Vec::new();
            while count < EXPIRY_BATCH {
                let Some(local_idx) = inner.pop_due_deadline(now_ns) else {
                    break;
                };
                let slot_generation = inner.slots[local_idx].generation;
                if let Some(pending) = &mut inner.slots[local_idx].pending
                    && pending.outcome.is_none()
                    && pending.completion.is_some()
                    && !pending.delivering
                    && !pending.owner_retired
                    && now >= pending.deadline
                {
                    if let Some(cancel) = pending.io_cancel_token() {
                        cancels.push(cancel);
                    }
                    pending.outcome = Some(RequestOutcome::TimedOut);
                    self.record_timeout_lag(now.saturating_duration_since(pending.deadline));
                    let completion = pending.completion.take().expect("armed completion");
                    pending.delivering = true;
                    out[count] = Some(ReadyDelivery {
                        global_index: self.join_index(shard_idx, local_idx),
                        generation: slot_generation,
                        owner: pending.owner,
                        capability: pending.capability,
                        created_ns: pending.created_ns,
                        outcome: RequestOutcome::TimedOut,
                        completion,
                    });
                    count += 1;
                    inner.refresh_slot_bits_indexed(self, local_idx);
                }
            }
            // Stale entries may have been lazily dropped even when nothing
            // expired, so republish the shard summary unconditionally.
            self.sync_shard_counts(shard, &inner);
            drop(inner);
            for cancel in cancels {
                cancel.cancel();
            }
            if count == EXPIRY_BATCH {
                break;
            }
        }
    }
}

impl Shared {
    pub(in crate::scheduler) fn drain_due_requests(&self, now: Instant) {
        if self.requests.completions_pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut expired = [const { None }; EXPIRY_BATCH];
        self.requests
            .pop_expired_for_fast_delivery(now, &mut expired);
        for item in expired.into_iter().flatten() {
            if let Some(trace) = &self.trace {
                trace.record(crate::scheduler::TraceEvent::RequestTimedOut {
                    slot: item.owner.slot,
                    generation: item.owner.generation,
                    at_ms: self.clock.elapsed_ms(),
                });
            }
            self.deliver_ready_completion(None, item);
        }
    }
}
