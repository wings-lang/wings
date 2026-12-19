use super::*;

pub(super) fn rollback_failed_start(shared: &Shared, index: usize, claim: Claim) {
    let pid = claim.mailbox.inner.pid();
    let mut state = shared.worker_lock(index, LockPhase::Start);
    shared.run_queues.dec_active(index);
    let closed = state.closed;
    let Ok(actor) = state.actor_mut(shared.identity, pid) else {
        claim
            .message
            .discard(&claim.mailbox.inner.account, &shared.replies);
        drop(claim.mailbox);
        let wake = state.maintain(shared.identity);
        drop(state);
        wake.fire(&shared.run_queues.changed);
        return;
    };
    // A permanently failed process image can never start again — every fiber
    // preparation path rejects it — so retrying the claim would loop forever.
    // Retire the actor like any other failed execution instead of re-enqueue.
    let image_failed = claim.image.is_failed();
    actor.mailbox.restore(claim.message);
    {
        let mut exec = actor.mailbox.exec_lock();
        exec.set_owner(None);
        exec.put_claimed_image(claim.image);
    }
    let mut closed_termination = if closed {
        state.take_termination(pid.slot)
    } else {
        None
    };
    let failed = state
        .actor(shared.identity, pid)
        .map_or(true, |actor| actor.mailbox.is_stopping())
        || closed
        || image_failed;
    let detached = failed
        .then(|| shared.fast_slots[pid.slot as usize].detach())
        .flatten();
    let exit_reason = if closed {
        i64::from(wings_abi::STATUS_CANCELLED)
    } else if state.sup_tree.take_escalating(pid) {
        i64::from(wings_abi::STATUS_FAILED)
    } else {
        0
    };
    let retired = if failed {
        state.retire_with_reason(shared.identity, pid, exit_reason)
    } else {
        None
    };
    let wake = state
        .finish_enqueue(pid, failed)
        .combine(state.maintain(shared.identity));
    drop(state);
    if let Some(detached) = detached {
        detached.reclaim(shared.fast_slot_contention());
    }
    if let Some(mut retired) = retired {
        let had_timers = retired
            .actor
            .mailbox
            .inner
            .has_scheduled_timer
            .load(Ordering::Acquire);
        retired.actor.mailbox.retire_clear();
        if had_timers {
            shared.timers.drain_for_target(pid, &mut retired.timers);
            if !retired.timers.is_empty() {
                shared.publish_next_deadline();
            }
        }
        clear_timers(&mut retired.timers);
        clear_monitors(&mut retired.monitors);
        let sup_cleanup = retired.sup_cleanup;
        drop(retired.actor);
        shared.process_supervisor_cleanup(sup_cleanup);
    }
    drop(claim.mailbox);
    if let Some(mut publisher) = closed_termination.take() {
        publisher.set(SchedulerTermination::Closed);
    }
    wake.fire(&shared.run_queues.changed);
}
