use super::ready::WakeSignal;
use super::*;
use crate::RequestOutcome;

impl State {
    pub(super) fn open(&self) -> Result<(), crate::RuntimeError> {
        if self.closed {
            Err(crate::RuntimeError::SchedulerClosed)
        } else {
            Ok(())
        }
    }

    pub(super) fn pid(&self, scheduler: u64, index: usize) -> SchedulerPid {
        SchedulerPid {
            scheduler,
            slot: index as u32,
            generation: self.slots[index].generation,
        }
    }

    pub(super) fn actor(
        &self,
        identity: u64,
        pid: SchedulerPid,
    ) -> Result<&Actor, crate::RuntimeError> {
        if identity != pid.scheduler {
            return Err(crate::RuntimeError::ForeignPid);
        }
        self.slots
            .get(pid.slot as usize)
            .filter(|slot| slot.generation == pid.generation)
            .and_then(|slot| slot.actor.as_ref())
            .ok_or(crate::RuntimeError::StalePid)
    }

    pub(super) fn actor_mut(
        &mut self,
        identity: u64,
        pid: SchedulerPid,
    ) -> Result<&mut Actor, crate::RuntimeError> {
        if identity != pid.scheduler {
            return Err(crate::RuntimeError::ForeignPid);
        }
        self.slots
            .get_mut(pid.slot as usize)
            .filter(|slot| slot.generation == pid.generation)
            .and_then(|slot| slot.actor.as_mut())
            .ok_or(crate::RuntimeError::StalePid)
    }

    pub(super) fn record_exit(&mut self, capability: i64, reason: i64) {
        let idx = self.recent_exit_cursor % self.recent_exits.len();
        self.recent_exits[idx] = (capability, reason);
        self.recent_exit_cursor = self.recent_exit_cursor.wrapping_add(1);
    }

    pub(super) fn lookup_recent_exit(&self, capability: i64) -> Option<i64> {
        let len = self.recent_exits.len();
        for offset in 0..len {
            let idx = self.recent_exit_cursor.wrapping_add(len - 1 - offset) % len;
            let (cap, reason) = self.recent_exits[idx];
            if cap == capability && cap > 0 {
                return Some(reason);
            }
        }
        None
    }

    #[cfg(test)]
    pub(super) fn retire(
        &mut self,
        identity: u64,
        pid: SchedulerPid,
    ) -> Option<RetiredActorHandle> {
        self.retire_with_reason(identity, pid, 0)
            .map(RetiredActor::into_handle)
    }

    #[inline]
    pub(super) fn capability_grant(&self, slot: u32) -> Option<&Arc<crate::CapabilityGrant>> {
        self.actor_meta
            .get(&slot)
            .and_then(|meta| meta.capability_grant.as_ref())
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn termination_mut(&mut self, slot: u32) -> Option<&mut supervisor::ExitPublisher> {
        self.actor_meta
            .get_mut(&slot)
            .and_then(|meta| meta.termination.as_mut())
    }

    #[inline]
    pub(super) fn take_termination(&mut self, slot: u32) -> Option<supervisor::ExitPublisher> {
        let publisher = self
            .actor_meta
            .get_mut(&slot)
            .and_then(|meta| meta.termination.take());
        if self
            .actor_meta
            .get(&slot)
            .is_some_and(|meta| meta.capability_grant.is_none() && meta.termination.is_none())
        {
            self.actor_meta.remove(&slot);
        }
        publisher
    }

    pub(super) fn retire_with_reason(
        &mut self,
        identity: u64,
        pid: SchedulerPid,
        exit_reason: i64,
    ) -> Option<RetiredActor> {
        let dead_capability = self.actor(identity, pid).ok()?.capability();
        self.record_exit(dead_capability, exit_reason);
        let slot = &mut self.slots[pid.slot as usize];
        let actor = slot.actor.take()?;
        let meta = self.actor_meta.remove(&pid.slot);
        actor.mailbox.mark_retired();
        let was_queued = {
            let mut exec = actor.mailbox.exec_lock();
            exec.set_retired(true);
            let queued = exec.queued() || actor.mailbox.is_active_or_queued();
            exec.set_queued(false);
            queued
        };
        if was_queued {
            self.run_queues.remove_ready_mailbox(&actor.mailbox);
        }
        // Retire the slot permanently once its generation would leave the
        // capability field, so no stale capability can ever match again.
        let next_gen = slot
            .generation
            .checked_add(1)
            .filter(|&next| next <= wings_abi::MAX_ACTOR_GENERATION)
            .unwrap_or(0);
        slot.generation = next_gen;
        slot.creating = false;
        self.slot_pool.retire_slot(pid.slot as usize, next_gen);
        let now = self.clock.now();
        self.requests.retire_actor(pid, now);
        let retired_timers = Vec::new();
        let retired_monitors = self
            .monitors
            .on_actor_retire(&mut self.slots, pid, exit_reason);
        let sup_cleanup = self
            .sup_tree
            .on_actor_retire(pid, exit_reason, self.closed, now);
        if self.run_queues.maintain_retry_armed() || self.monitors.has_pending() {
            self.run_queues.notify_maintain_work();
        }
        Some(RetiredActor {
            actor,
            _meta: meta,
            timers: retired_timers,
            monitors: retired_monitors,
            sup_cleanup,
        })
    }

    pub(super) fn finish(&mut self, key: RequestKey, outcome: RequestOutcome) {
        self.requests.finish_in_state(key, outcome);
    }

    pub(super) fn cancel(
        &mut self,
        owner: SchedulerPid,
        capability: i64,
    ) -> Result<(), crate::RuntimeError> {
        self.requests.cancel_in_state(owner, capability)
    }

    pub(super) fn maintain(&mut self, identity: u64) -> WakeSignal {
        let now = self.clock.now();
        if !self.requests.has_maintain_work(now) && !self.monitors.has_pending() {
            self.run_queues.clear_maintain_retry();
            return WakeSignal::NONE;
        }
        let epoch = self.run_queues.maintain_epoch();
        let outcome = self
            .deliver_pending_monitors(identity)
            .combine(self.maintain_requests(identity, now));
        if !self.global_signal_needed() {
            self.run_queues.clear_maintain_retry();
        } else if outcome.blocked && !self.closed {
            self.run_queues
                .schedule_maintain_retry_if_unchanged(epoch, now, outcome.progressed);
        }
        outcome.wake
    }

    pub(super) fn target(
        &self,
        identity: u64,
        capability: i64,
    ) -> Result<SchedulerPid, crate::RuntimeError> {
        let (index, generation) = wings_abi::decode_capability(identity, capability)
            .ok_or(crate::RuntimeError::InvalidCapability)?;
        let slot = self
            .slots
            .get(index)
            .filter(|slot| slot.generation == generation)
            .ok_or(crate::RuntimeError::InvalidCapability)?;
        if slot
            .actor
            .as_ref()
            .is_some_and(|actor| !actor.mailbox.is_stopping())
        {
            Ok(self.pid(identity, index))
        } else {
            Err(crate::RuntimeError::InvalidCapability)
        }
    }
}
