use super::*;

impl RequestHub {
    /// Atomically claims a free request slot and stages a `Pending` record
    /// (`delivering = true`) under a single shard lock acquisition, eliminating
    /// the double-lock round-trip of `claim_slot` followed by `stage_claim`.
    pub(in crate::scheduler) fn claim_and_stage<F>(
        &self,
        worker_hint: usize,
        identity: u64,
        build_pending: F,
    ) -> Option<(usize, u64, i64)>
    where
        F: FnOnce(i64) -> Pending,
    {
        let count = self.shards.len();
        let start = worker_hint & self.shard_mask;
        let mut denied = false;
        for offset in 0..count {
            let shard_idx = (start + offset) & self.shard_mask;
            let shard = &self.shards[shard_idx];
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.words == 0 {
                continue;
            }
            for w_off in 0..inner.words {
                let w = (inner.free_hint + w_off) % inner.words;
                let mut bits = inner.free_bits[w];
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    let local_idx = (w << 6) + bit;
                    if denied
                        && (w + 1) * 64 <= inner.slots.len()
                        && inner.slots.get(local_idx).is_none()
                    {
                        break;
                    }
                    let Ok(slot) = inner.slots.ensure(local_idx) else {
                        denied = true;
                        break;
                    };
                    if slot.generation != 0 && slot.pending.is_none() {
                        let generation = slot.generation;
                        let global_index = self.join_index(shard_idx, local_idx);
                        let capability = wings_abi::encode_request_capability(
                            identity,
                            global_index as u32,
                            generation,
                        )?;
                        let mut pending = build_pending(capability);
                        pending.delivering = true;
                        let owner_slot = pending.owner.slot;
                        let target_slot = pending.target.slot;
                        if pending.completion.is_some() {
                            self.completions_pending.fetch_add(1, Ordering::AcqRel);
                        }
                        inner.free_bits[w] &= !(1u64 << bit);
                        inner.free_hint = w;
                        inner.slots[local_idx].pending = Some(pending);
                        inner.refresh_slot_bits_indexed(self, local_idx);
                        self.record_shard_actor(shard, owner_slot);
                        self.record_shard_actor(shard, target_slot);
                        self.sync_shard_counts(shard, &inner);
                        drop(inner);
                        // Dekker barrier with `retire_actor` (paired with `mark_retired` + `detach`):
                        // ensures either `retire_actor` observes our bloom/count writes, or our
                        // subsequent target mailbox check observes `stopping`/`retired`/detached.
                        std::sync::atomic::fence(Ordering::SeqCst);
                        return Some((global_index, generation, capability));
                    }
                    bits &= bits - 1;
                }
            }
        }
        None
    }

    pub(in crate::scheduler) fn claim_slot(&self, worker_hint: usize) -> Option<(usize, u64)> {
        let count = self.shards.len();
        let start = worker_hint & self.shard_mask;
        let mut denied = false;
        for offset in 0..count {
            let shard_idx = (start + offset) & self.shard_mask;
            let shard = &self.shards[shard_idx];
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.words == 0 {
                continue;
            }
            for w_off in 0..inner.words {
                let w = (inner.free_hint + w_off) % inner.words;
                let mut bits = inner.free_bits[w];
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    let local_idx = (w << 6) + bit;
                    if denied
                        && (w + 1) * 64 <= inner.slots.len()
                        && inner.slots.get(local_idx).is_none()
                    {
                        break;
                    }
                    let Ok(slot) = inner.slots.ensure(local_idx) else {
                        denied = true;
                        break;
                    };
                    if slot.generation != 0 && slot.pending.is_none() {
                        let generation = slot.generation;
                        inner.free_bits[w] &= !(1u64 << bit);
                        inner.free_hint = w;
                        return Some((self.join_index(shard_idx, local_idx), generation));
                    }
                    bits &= bits - 1;
                }
            }
        }
        None
    }

    pub(in crate::scheduler) fn abort_claim(&self, global_index: usize) {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.sync_shard_counts(shard, &inner);
    }

    /// Stages a claimed request with `delivering = true` before pushing the
    /// request envelope to the target mailbox so concurrent maintenance/expiry
    /// cannot deliver a completion unless the push succeeds.
    pub(in crate::scheduler) fn stage_claim(&self, global_index: usize, mut pending: Pending) {
        pending.delivering = true;
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let owner_slot = pending.owner.slot;
        let target_slot = pending.target.slot;
        if pending.completion.is_some() {
            self.completions_pending.fetch_add(1, Ordering::AcqRel);
        }
        inner.slots[local_idx].pending = Some(pending);
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.record_shard_actor(shard, owner_slot);
        self.record_shard_actor(shard, target_slot);
        self.sync_shard_counts(shard, &inner);
        drop(inner);
        // Dekker barrier with `retire_actor`: see `claim_and_stage`.
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Commits a staged request after the target mailbox accepted its envelope.
    /// If a fast peer worker already completed the reply (or target retired)
    /// during the push window, returns `Some(ReadyDelivery)` for immediate delivery.
    pub(in crate::scheduler) fn finish_stage(
        &self,
        global_index: usize,
    ) -> (Option<ReadyDelivery>, bool) {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot_generation = inner.slots[local_idx].generation;
        let mut ready = None;
        if let Some(pending) = &mut inner.slots[local_idx].pending {
            pending.delivering = false;
            if pending.outcome.is_some()
                && !pending.owner_retired
                && let Some(completion) = pending.completion.take()
            {
                pending.delivering = true;
                ready = Some(ReadyDelivery {
                    global_index,
                    generation: slot_generation,
                    owner: pending.owner,
                    capability: pending.capability,
                    created_ns: pending.created_ns,
                    outcome: pending.outcome.clone().expect("completed staged outcome"),
                    completion,
                });
            }
        }
        inner.retire_local(self, local_idx);
        let deadline_changed = self.sync_shard_counts(shard, &inner);
        (ready, deadline_changed)
    }

    pub(in crate::scheduler) fn disarm_and_abort(&self, global_index: usize) -> Option<Pending> {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let taken = inner.slots[local_idx].pending.take();
        if let Some(ref p) = taken
            && p.completion.is_some()
        {
            self.completions_pending.fetch_sub(1, Ordering::AcqRel);
        }
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.sync_shard_counts(shard, &inner);
        taken
    }
}
