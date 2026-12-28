use super::*;

pub(super) fn start(
    shared: &Arc<Shared>,
    index: usize,
    mut claim: Claim,
    pool: &StackPool,
    preemption: &PreemptionToken,
    fibers: &mut WorkerFibers,
) -> Option<Running> {
    let pid = claim.mailbox.inner.pid();
    let capability = claim.mailbox.inner.capability();
    if claim.message.fast_eligible() {
        if claim.image.is_failed() {
            rollback_failed_start(shared, index, claim);
            return None;
        }
        let process = claim
            .image
            .into_detached(&claim.mailbox.inner.module, &claim.mailbox.inner.account)
            .attach_trusted_scheduled()
            .expect("checked !claim.image.is_failed()");
        let prepared = match fibers.prepare(&process, &claim.mailbox.inner.account) {
            Ok(prepared) => prepared,
            Err(_) => {
                claim.image = super::mailbox::ClaimedImage::from_detached(process.detach());
                rollback_failed_start(shared, index, claim);
                return None;
            }
        };
        let payload = claim.message.payload.take();
        return match prepared.into_ready_task(
            fibers,
            process,
            crate::execution::FiberCall {
                handler: claim.message.handler_index(),
                arguments: claim.message.arguments(),
                payload,
                max_steps: claim.message.max_steps,
                inline: Some(EffectSendTarget::new(
                    shared,
                    &claim.mailbox,
                    capability,
                    index,
                )),
            },
            &claim.mailbox.inner.cancellation_token(),
        ) {
            Ok(task) => {
                #[cfg(feature = "transfer-probe")]
                crate::stack_pool::probe::record_fiber_run();
                let handler = claim.message.handler_index();
                let max_steps = claim.message.max_steps;
                let reply = claim.message.reply;
                let _charge = claim
                    .message
                    .take_charge_handle(&claim.mailbox.inner.account);
                Some(Running {
                    pid,
                    task,
                    mailbox: claim.mailbox,
                    handler,
                    max_steps,
                    reply,
                    snapshot_published: false,
                    _charge,
                })
            }
            Err((process, payload, _)) => {
                claim.message.payload = payload;
                claim.image = super::mailbox::ClaimedImage::from_detached(process.detach());
                rollback_failed_start(shared, index, claim);
                None
            }
        };
    }
    if claim.image.is_failed()
        || claim
            .mailbox
            .inner
            .module
            .validate_runtime(&claim.mailbox.inner.account)
            .is_err()
    {
        rollback_failed_start(shared, index, claim);
        return None;
    }
    let Ok(bound) = pool.for_process(&claim.mailbox.inner.account) else {
        rollback_failed_start(shared, index, claim);
        return None;
    };
    let process = claim
        .image
        .into_detached(&claim.mailbox.inner.module, &claim.mailbox.inner.account)
        .attach_trusted_scheduled()
        .expect("checked !claim.image.is_failed()");
    let mut task = ScalarTask::new(process);
    task.enable_effects();
    let handler_index = claim.message.handler_index();
    let max_steps = claim.message.max_steps;
    let mut empty_bytes = BytePayload::default();
    let (args_ref, payload_mut) = claim.message.arguments_and_payload_mut();
    let (lists_ref, bytes_mut) = match payload_mut {
        Some(payload) => {
            let (lists_ref, bytes_opt) = payload.parts_mut();
            (lists_ref, bytes_opt.unwrap_or(&mut empty_bytes))
        }
        None => (ListPayload::empty_ref(), &mut empty_bytes),
    };
    match task.start_scheduled(
        handler_index,
        crate::execution::TaskCallInput {
            arguments: args_ref,
            max_steps,
            lists: lists_ref,
            bytes: bytes_mut,
        },
        || (claim.mailbox.inner.cancellation_token(), preemption.clone()),
        &bound,
    ) {
        Ok(()) => {
            #[cfg(feature = "transfer-probe")]
            crate::stack_pool::probe::record_fiber_run();
            let handler = claim.message.handler_index();
            let max_steps = claim.message.max_steps;
            let reply = claim.message.reply;
            let _charge = claim
                .message
                .take_charge_handle(&claim.mailbox.inner.account);
            Some(Running {
                pid,
                task,
                mailbox: claim.mailbox,
                handler,
                max_steps,
                reply,
                snapshot_published: false,
                _charge,
            })
        }
        Err(_) => {
            claim.image = super::mailbox::ClaimedImage::from_detached(task.into_process().detach());
            rollback_failed_start(shared, index, claim);
            None
        }
    }
}

/// Bundled per-message completion inputs for `finish_process` / `finish_claimed_process`.
pub(super) struct FinishContext {
    pub(super) snapshot: Option<ExecutionSnapshot>,
    pub(super) handler: usize,
    pub(super) reply: Reply,
    pub(super) raw_charge: (u32, u64, bool),
    pub(super) result: Result<Option<RequestOutcome>, String>,
    pub(super) allow_continue: bool,
}

pub(super) fn finish(
    shared: &Arc<Shared>,
    index: usize,
    active: Running,
    result: Result<Option<RequestOutcome>, String>,
    allow_continue: bool,
) -> Option<Claim> {
    let Running {
        pid: _,
        task,
        mailbox,
        handler,
        max_steps: _,
        reply,
        snapshot_published: _,
        _charge,
    } = active;
    mailbox.set_live_execution(None);
    let snapshot = task.snapshot();
    let process = task.into_process();
    let (bytes, has_msg, gated) = _charge.into_raw();
    finish_process(
        shared,
        index,
        mailbox,
        process,
        FinishContext {
            snapshot,
            handler,
            reply,
            raw_charge: (bytes, u64::from(has_msg), gated),
            result,
            allow_continue,
        },
    )
}

/// Releases the retained execution snapshot once an actor drains its mailbox.
pub(super) fn hibernate_idle_actor(mailbox: &SharedMailbox) {
    let mut exec = mailbox.exec_lock();
    if exec.owner().is_none() && !exec.retired() && mailbox.owner_is_empty() {
        exec.set_execution(None);
    }
}

/// Commits one completed message and releases ownership off global `Mutex<State>` when healthy.
pub(super) fn finish_process(
    shared: &Arc<Shared>,
    index: usize,
    mailbox: SharedMailbox,
    process: ScalarProcess,
    ctx: FinishContext,
) -> Option<Claim> {
    finish_claimed_process(
        shared,
        index,
        mailbox,
        super::mailbox::ClaimedImage::from_detached(process.detach()),
        ctx,
    )
}

/// Commits one completed message from a `ClaimedImage` without cloning/dropping
/// `ScalarModule` or `ResourceAccount` `Arc`s on the healthy fast path.
pub(super) fn finish_claimed_process(
    shared: &Arc<Shared>,
    index: usize,
    mailbox: SharedMailbox,
    image: super::mailbox::ClaimedImage,
    ctx: FinishContext,
) -> Option<Claim> {
    let FinishContext {
        snapshot,
        handler,
        mut reply,
        raw_charge,
        result,
        allow_continue,
    } = ctx;
    let pid = mailbox.inner.pid();
    let is_ref_state = mailbox.inner.module.manifest().state.is_reference();
    let committed_state = (!is_ref_state).then_some(image.state);
    let mut image = Some(image);
    let mut hibernated = false;
    if matches!(result, Ok(Some(_)) | Ok(None))
        && mailbox.owner_is_empty()
        && let Some(ref mut detached) = image
    {
        hibernated = detached.hibernate_if_expanded(is_ref_state);
    }

    // Fast path: healthy completion without actor stop / scheduler close.
    // Both external and language replies complete off global `Mutex<State>`.
    if result.is_ok() && !shared.run_queues.closed.load(Ordering::Acquire) && !mailbox.is_stopping()
    {
        let mut exec = mailbox.exec_lock();
        if !exec.retired()
            && !mailbox.is_stopping()
            && !shared.run_queues.closed.load(Ordering::Acquire)
        {
            assert_eq!(exec.owner(), Some(index));
            exec.set_committed_state(committed_state);
            if allow_continue
                && shared.run_queues.is_empty(index)
                && !mailbox.owner_is_empty()
                && mailbox.front_is_fast()
                && let Some(claim_image) = image.take()
            {
                let next_msg = mailbox.pop_for_claim();
                exec.set_execution(snapshot);
                drop(exec);
                shared.run_queues.add_completed(index, 1);
                mailbox.inner.account.release_envelope_raw(
                    u64::from(raw_charge.0),
                    raw_charge.1,
                    raw_charge.2,
                );
                if reply.is_some() {
                    let outcome = match result {
                        Ok(Some(value)) => value,
                        _ => RequestOutcome::Failed,
                    };
                    reply.complete_fast(shared, &mailbox, Some(index), outcome);
                }
                return Some(Claim {
                    image: claim_image,
                    message: next_msg,
                    mailbox,
                });
            }
            exec.set_owner(None);
            exec.set_claimed_image(image.take());
            if hibernated {
                exec.park_heap();
            }
            let requeue = !exec.queued() && mailbox.release_active_if_empty_owner(hibernated);
            if requeue {
                exec.set_queued(true);
            } else {
                exec.record_heap_idle();
            }
            let retained = if exec.queued() { snapshot } else { None };
            exec.set_execution(retained);
            drop(exec);
            shared.run_queues.add_completed(index, 1);
            mailbox.inner.account.release_envelope_raw(
                u64::from(raw_charge.0),
                raw_charge.1,
                raw_charge.2,
            );
            // Reply-before-cleanup: publish the external or language reply as
            // soon as state, metrics, and envelope charge refund are committed,
            // before active-count decrement and mailbox re-enqueue/drop.
            if reply.is_some() {
                let outcome = match result {
                    Ok(Some(value)) => value,
                    _ => RequestOutcome::Failed,
                };
                reply.complete_fast(shared, &mailbox, Some(index), outcome);
            }
            shared.run_queues.dec_active(index);
            if requeue {
                shared.run_queues.push_and_wake(index, mailbox);
            } else {
                shared.cool_mailbox(index, &mailbox);
                drop(mailbox);
            }
            return None;
        }
    }

    let byte_state = (result.is_err()
        && mailbox.inner.module.manifest().state == wings_abi::ValueType::BytesRef)
        .then(|| image.as_ref().and_then(|image| image.byte_state_snapshot()))
        .flatten();
    let mut state = shared.worker_lock(index, LockPhase::Finish);
    let closed = state.closed;
    let failed = result.is_err()
        || closed
        || state
            .actor(shared.identity, pid)
            .map_or(true, |actor| actor.mailbox.is_stopping());
    // Fused continuation: keep `exec.owner()` and pop the next fast message in
    // the same critical section instead of re-linking the ready queue.
    let continuation = if !failed && allow_continue && shared.run_queues.is_empty(index) {
        let exec = mailbox.exec_lock();
        debug_assert_eq!(exec.owner(), Some(index));
        if !mailbox.is_stopping() && mailbox.queued() > 0 && mailbox.front_is_fast() {
            let next_msg = mailbox.pop_for_claim();
            drop(exec);
            Some(next_msg)
        } else {
            None
        }
    } else {
        None
    };
    let escalating = state.sup_tree.take_escalating(pid);
    let exit_reason;
    let mut termination = None;
    let mut detached = None;
    let diagnostic;
    let release;
    {
        let actor = state
            .actor_mut(shared.identity, pid)
            .expect("finishing actor");
        let mut exec = actor.mailbox.exec_lock();
        assert_eq!(exec.owner(), Some(index));
        exit_reason = if closed {
            i64::from(wings_abi::STATUS_CANCELLED)
        } else if actor.mailbox.is_stopping() {
            if escalating {
                i64::from(wings_abi::STATUS_FAILED)
            } else {
                0
            }
        } else if result.is_err() {
            snapshot
                .and_then(|execution| execution.fault)
                .map_or(i64::from(wings_abi::STATUS_INVALID_CONTROL), |fault| {
                    fault.exit_code()
                })
        } else {
            0
        };
        diagnostic = if result.is_err() && !actor.mailbox.is_stopping() && !closed {
            let manifest = actor.module().manifest();
            let handler_meta = &manifest.handlers[handler];
            let name = &handler_meta.name;
            let source_line = handler_meta.source_line;
            let mut call_stack: Vec<crate::FaultFrame> = snapshot
                .map(|execution| {
                    execution
                        .fault_stack
                        .frames()
                        .filter_map(|id| manifest.frame(id))
                        .map(|(function, source_line)| crate::FaultFrame {
                            function: function.to_string(),
                            source_line,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if call_stack.is_empty() {
                call_stack.push(crate::FaultFrame {
                    function: name.clone(),
                    source_line,
                });
            }
            let mut handler_name = [0; 256];
            let mut copy_len = name.len().min(handler_name.len());
            while copy_len > 0 && !name.is_char_boundary(copy_len) {
                copy_len -= 1;
            }
            handler_name[..copy_len].copy_from_slice(&name.as_bytes()[..copy_len]);
            let reason_text = result.as_ref().err().cloned().unwrap_or_default();
            let (fault, steps_consumed, max_steps, heap_allocated, heap_collections) =
                match snapshot {
                    Some(exec_snap) => (
                        exec_snap.fault,
                        exec_snap
                            .max_steps
                            .saturating_sub(exec_snap.remaining_steps),
                        exec_snap.max_steps,
                        exec_snap.heap.map(|h| h.allocated),
                        exec_snap.heap.map(|h| h.collections),
                    ),
                    None => (None, 0, 0, None, None),
                };
            shared.fault_log.record(crate::FaultReport::new(
                crate::telemetry::FaultReportInput {
                    pid_slot: pid.slot,
                    pid_generation: pid.generation,
                    actor: actor.module().manifest().process.clone(),
                    handler: Some(name.clone()),
                    source_line,
                    call_stack,
                    reason: reason_text,
                    fault,
                    steps_consumed,
                    max_steps,
                    heap_allocated,
                    heap_collections,
                    elapsed_ms: shared.run_queues.elapsed_ms(),
                },
            ));
            shared.run_queues.inc_failed(index);
            Some(SchedulerExitSnapshot {
                pid,
                worker: index,
                reason: snapshot
                    .and_then(|execution| execution.fault)
                    .map(SchedulerExitReason::Managed)
                    .unwrap_or(SchedulerExitReason::ExecutionControl),
                execution: snapshot,
                state_type: actor.module().manifest().state,
                committed_state,
                byte_state,
                queued: actor.mailbox.queued(),
                resources_before_cleanup: actor.account().used(),
                handler: handler_name,
                handler_len: copy_len,
            })
        } else {
            None
        };
        release = continuation.is_none();
        exec.set_execution(snapshot);
        exec.set_committed_state(committed_state);
        if release {
            exec.set_owner(None);
            exec.set_claimed_image(image.take());
        }
        drop(exec);
        if failed {
            detached = shared.fast_slots[pid.slot as usize].detach();
            termination = state.take_termination(pid.slot).map(|publisher| {
                (
                    publisher,
                    if closed {
                        SchedulerTermination::Closed
                    } else if let Some(diagnostic) = diagnostic {
                        SchedulerTermination::Failed(diagnostic)
                    } else {
                        SchedulerTermination::Stopped
                    },
                )
            });
        }
    }
    let mut deferred_charge = Some(raw_charge);
    if failed {
        if let Some((bytes, msgs, gated)) = deferred_charge.take() {
            mailbox
                .inner
                .account
                .release_envelope_raw(u64::from(bytes), msgs, gated);
        }
    } else {
        shared.run_queues.add_completed(index, 1);
    }
    if let Some(diagnostic) = diagnostic {
        state.last_exit = Some(diagnostic);
    }
    let outcome = match result {
        Ok(Some(value)) if !failed => value,
        _ => RequestOutcome::Failed,
    };
    let mut external_reply = None;
    if let Some((slot, generation)) = reply.take_external_parts() {
        external_reply = Some((slot, generation, outcome));
    } else if let Some(key) = reply.take_language() {
        state.finish(key, outcome);
    }
    let retired = if failed {
        state.retire_with_reason(shared.identity, pid, exit_reason)
    } else {
        None
    };
    let wake = if continuation.is_some() {
        state.maintain(shared.identity)
    } else {
        state
            .finish_enqueue(pid, failed)
            .combine(state.maintain(shared.identity))
    };
    drop(state);
    if let Some((bytes, msgs, gated)) = deferred_charge.take() {
        mailbox
            .inner
            .account
            .release_envelope_raw(u64::from(bytes), msgs, gated);
    }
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
        shared.fail_deferred_for_owner(pid, &retired.actor.mailbox);
        let sup_cleanup = retired.sup_cleanup;
        drop(retired.actor);
        shared.process_supervisor_cleanup(sup_cleanup);
    }
    let continued = continuation.and_then(|message| {
        image.take().map(|claim_image| Claim {
            image: claim_image,
            message,
            mailbox: mailbox.clone(),
        })
    });
    if !failed && continued.is_none() {
        hibernate_idle_actor(&mailbox);
    }
    drop(mailbox);
    if let Some((slot, generation, outcome)) = external_reply {
        // Failed and stopping actors reach this delayed completion path.
        // Keep its phase ordering identical to the healthy fast path.
        shared.replies.record_trace(
            slot,
            generation,
            crate::request_trace::PHASE_REPLY_PUBLISH,
            Some(index),
            0,
        );
        shared.replies.complete(slot, generation, outcome);
    }
    if let Some((mut publisher, reason)) = termination {
        publisher.set(reason);
    }
    if release {
        shared.run_queues.dec_active(index);
    }
    wake.fire(&shared.run_queues.changed);
    continued
}
