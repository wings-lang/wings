use std::sync::atomic::Ordering;
use std::time::Instant;

use super::super::ready::MaintainOutcome;
use super::super::*;
use super::delivery::{build_completion_envelope, restore_completion_from_envelope};
use super::{RequestHub, RequestShardInner};
use crate::RequestOutcome;

impl State {
    pub(in crate::scheduler) fn maintain_requests(
        &mut self,
        identity: u64,
        now: Instant,
    ) -> MaintainOutcome {
        if !self.requests.has_maintain_work(now) {
            return MaintainOutcome::EMPTY;
        }
        let requests = self.requests.clone();
        let mut maintain = MaintainOutcome::EMPTY;
        let shard_count = requests.shards.len();
        let now_ns = requests.deadline_ns(now);
        for shard_idx in 0..shard_count {
            let shard = &requests.shards[shard_idx];
            if shard.ready_len.load(Ordering::Acquire) == 0
                && shard.earliest_ns.load(Ordering::Acquire) > now_ns
            {
                continue;
            }
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut cancels = Vec::new();
            // Candidates come from two bounded sources instead of a full
            // `maybe_active` scan: the ready bitmap (replies already armed
            // for delivery) and the deadline-ordered index's due prefix
            // (timeouts). Work is proportional to what actually needs it.
            let mut candidates = Vec::new();
            if inner.ready_count > 0 {
                for w in 0..inner.words {
                    let mut bits = inner.ready_bits[w];
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let local_idx = (w << 6) + bit;
                        if local_idx < inner.slots.len() {
                            candidates.push(local_idx);
                        }
                    }
                }
            }
            let ready = candidates.len();
            for _ in 0..super::EXPIRY_BATCH {
                let Some(index) = inner.pop_due_deadline(now_ns) else {
                    break;
                };
                candidates.push(index);
            }
            for &local_idx in &candidates[ready..] {
                if let Some(pending) = inner.slots[local_idx].pending.as_mut()
                    && RequestShardInner::is_armed(pending)
                    && now >= pending.deadline
                {
                    if let Some(cancel) = pending.io_cancel_token() {
                        cancels.push(cancel);
                    }
                    pending.outcome = Some(RequestOutcome::TimedOut);
                    requests.record_timeout_lag(now.saturating_duration_since(pending.deadline));
                    inner.refresh_slot_bits_indexed(&requests, local_idx);
                }
            }
            let mut to_enqueue = Vec::new();
            for local_idx in candidates {
                let Some(pending) = inner.slots[local_idx].pending.as_ref() else {
                    continue;
                };
                let owner = pending.owner;
                let Ok(actor) = self.actor(identity, owner) else {
                    if let Some(cancel) = pending.io_cancel_token() {
                        cancels.push(cancel);
                    }
                    let pending_mut = inner.slots[local_idx]
                        .pending
                        .as_mut()
                        .expect("pending completion");
                    if pending_mut.completion.take().is_some() {
                        self.requests
                            .completions_pending
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                    pending_mut.owner_retired = true;
                    pending_mut.publisher = false;
                    inner.retire_local(&requests, local_idx);
                    maintain.progressed = true;
                    continue;
                };
                if actor.mailbox.is_stopping() {
                    if let Some(cancel) = pending.io_cancel_token() {
                        cancels.push(cancel);
                    }
                    let pending_mut = inner.slots[local_idx]
                        .pending
                        .as_mut()
                        .expect("pending completion");
                    if pending_mut.completion.take().is_some() {
                        self.requests
                            .completions_pending
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                    pending_mut.owner_retired = true;
                    pending_mut.publisher = false;
                    inner.retire_local(&requests, local_idx);
                    maintain.progressed = true;
                    continue;
                }
                if pending.outcome.is_none() {
                    inner.refresh_slot_bits_indexed(&requests, local_idx);
                    continue;
                }
                let pending_mut = inner.slots[local_idx]
                    .pending
                    .as_mut()
                    .expect("ready completion");
                let completion = pending_mut.completion.take().expect("completion route");
                let capability = pending_mut.capability;
                let created_ns = pending_mut.created_ns;
                let outcome = pending_mut.outcome.clone().expect("terminal completion");
                let kind = RequestHub::outcome_kind(&outcome);
                let owner_account = completion.owner_account.clone();
                let handler_clone = completion.handler.clone();
                let max_steps = completion.max_steps;
                let message = build_completion_envelope(capability, outcome, completion);
                let owner_actor = self.actor_mut(identity, owner).expect("completion owner");
                match owner_actor.mailbox.push_admitted(message) {
                    None => {
                        requests.record_delivered(kind, created_ns);
                        if let Some(pending_mut) = inner.slots[local_idx].pending.as_mut() {
                            pending_mut.publisher = false;
                        }
                        self.requests
                            .completions_pending
                            .fetch_sub(1, Ordering::AcqRel);
                        inner.retire_local(&requests, local_idx);
                        maintain.progressed = true;
                        to_enqueue.push(owner);
                    }
                    Some(mut returned) => {
                        inner.slots[local_idx]
                            .pending
                            .as_mut()
                            .expect("ready completion")
                            .completion = Some(restore_completion_from_envelope(
                            owner_account,
                            handler_clone,
                            max_steps,
                            &mut returned,
                        ));
                        inner.refresh_slot_bits_indexed(&requests, local_idx);
                        maintain.blocked = true;
                    }
                }
            }
            requests.sync_shard_counts(shard, &inner);
            drop(inner);
            for cancel in cancels {
                cancel.cancel();
            }
            for owner in to_enqueue {
                maintain.wake = maintain.wake.combine(self.enqueue(owner));
            }
        }
        maintain
    }
}
