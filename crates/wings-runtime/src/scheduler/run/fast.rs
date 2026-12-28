use super::*;

const DEEP_QUEUE_BATCH: usize = 8;
const DEEP_QUEUE_MIN_MESSAGES: usize = MAX_BACKLOG_BATCH;
const DEEP_QUEUE_MIN_PEERS: usize = 8;

struct BatchTimerGuard<'a>(&'a SharedTimerHandle);

impl Drop for BatchTimerGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.disarm();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_fast_claim(
    shared: &Arc<Shared>,
    index: usize,
    claim: Claim,
    pool: &StackPool,
    timer: &SharedTimerHandle,
    fibers: &mut WorkerFibers,
    local: &mut VecDeque<Running>,
    sampler: &mut SliceSampler,
    yield_observed: bool,
    max_batch: usize,
) -> (bool, Option<Claim>) {
    if claim.image.is_failed() {
        rollback_failed_start(shared, index, claim);
        return (false, None);
    }
    let mut image = claim.image;
    let mailbox = claim.mailbox;
    let pid = mailbox.inner.pid();
    let capability = mailbox.inner.capability();
    let mut inline: Option<EffectSendTarget> = None;
    let mut cached_direct: Option<PreparedDirect> = None;
    let mut batch_ctx = crate::execution::DirectBatchContext::new();
    let mut current_message = Some(claim.message);
    // Envelope charges of messages that complete inside this batch are accumulated
    // in stack registers and released in one call when the batch ends.
    let mut batch_bytes: u64 = 0;
    let mut batch_msgs: u64 = 0;
    let mut batch_gated = false;
    let _batch_timer = BatchTimerGuard(timer);
    let mut batch_completed: u64 = 0;
    // `closed` only transitions once; hoisting the load out of the batch loop
    // lets a closed scheduler finish the current batch (bounded by
    // `max_batch`) before the worker unwinds through `finish_process`.
    let scheduler_open = !shared.run_queues.closed.load(Ordering::Acquire);
    for batch_step in 0..max_batch {
        let Some(mut message) = current_message.take() else {
            break;
        };
        // The direct gate is re-checked for every message — including the
        // first, which may carry a `fused_direct` lease from the claim —
        // unless `try_pop_batch_fast_with` already verified `can_run_direct`
        // with an active `cached_direct` lease and skipped the `claimed` RMW.
        let flush_batch = |batch_bytes: &mut u64,
                           batch_msgs: &mut u64,
                           batch_gated: &mut bool,
                           batch_completed: &mut u64| {
            if *batch_completed > 0 {
                shared.run_queues.add_completed(index, *batch_completed);
                *batch_completed = 0;
            }
            if *batch_bytes != 0 || *batch_msgs != 0 {
                mailbox
                    .inner
                    .account
                    .release_envelope_raw(*batch_bytes, *batch_msgs, *batch_gated);
                *batch_bytes = 0;
                *batch_msgs = 0;
                *batch_gated = false;
            }
        };
        let sampled = sampler.sample().then(Instant::now);
        let run_direct = if message.payload.is_none()
            && fibers.can_run_direct_parts(
                &mailbox.inner.module,
                image.heap.as_deref(),
                message.handler_index(),
                message.max_steps,
                shared.config.slice_steps,
                yield_observed,
            ) {
            if cached_direct.is_none() {
                match fibers.prepare_direct_parts(image.failed, &mailbox.inner.account) {
                    Ok(prepared) => cached_direct = Some(prepared),
                    Err(_) => {
                        flush_batch(
                            &mut batch_bytes,
                            &mut batch_msgs,
                            &mut batch_gated,
                            &mut batch_completed,
                        );
                        rollback_failed_start(
                            shared,
                            index,
                            Claim {
                                image,
                                message,
                                mailbox,
                            },
                        );
                        return (batch_step > 0, None);
                    }
                }
            }
            true
        } else {
            if let Some(prepared) = cached_direct.take() {
                prepared.release(fibers, &mailbox.inner.account);
            }
            false
        };

        if let Some(trace) = &shared.trace {
            trace.record(super::TraceEvent::Schedule {
                worker: index,
                slot: pid.slot,
                generation: pid.generation,
                handler: message.handler_index() as u16,
            });
        }
        let step = if let Some(direct) = run_direct.then_some(cached_direct.as_ref()).flatten() {
            #[cfg(feature = "transfer-probe")]
            crate::stack_pool::probe::record_direct_run();
            let handler = message.handler_index();
            let max_steps = message.max_steps;
            let reply = message.reply;
            let raw_charge = message.take_charge();
            let direct_inline = mailbox
                .inner
                .module
                .direct_uses_inline_effects(handler)
                .then(|| {
                    &*inline.get_or_insert_with(|| {
                        EffectSendTarget::new(shared, &mailbox, capability, index)
                    })
                });
            reply.trace(
                &shared.replies,
                crate::request_trace::PHASE_SLICE_BEGIN,
                Some(index),
                0,
            );
            let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
            let (snapshot, result) = direct.run_parts(
                &mailbox.inner.module,
                &mut image.state,
                &mut image.failed,
                &mut image.heap,
                handler,
                message.arguments(),
                max_steps,
                shared.config.slice_steps,
                mailbox.inner.cancellation_word(),
                direct_inline,
                &mut batch_ctx,
            );
            let returned_at = started_at.map(|_| Instant::now());
            reply.trace(
                &shared.replies,
                crate::request_trace::PHASE_SLICE_END,
                Some(index),
                0,
            );
            (
                Ok((image, snapshot, result)),
                handler,
                max_steps,
                reply,
                raw_charge,
                started_at,
                returned_at,
            )
        } else {
            batch_ctx.invalidate();
            let process = image
                .into_detached(&mailbox.inner.module, &mailbox.inner.account)
                .attach_trusted_scheduled()
                .expect("checked !image.is_failed()");
            let prepared = match fibers.prepare(&process, &mailbox.inner.account) {
                Ok(prepared) => prepared,
                Err(_) => {
                    flush_batch(
                        &mut batch_bytes,
                        &mut batch_msgs,
                        &mut batch_gated,
                        &mut batch_completed,
                    );
                    rollback_failed_start(
                        shared,
                        index,
                        Claim {
                            image: super::mailbox::ClaimedImage::from_detached(process.detach()),
                            message,
                            mailbox,
                        },
                    );
                    return (batch_step > 0, None);
                }
            };
            let inline_target = inline
                .get_or_insert_with(|| EffectSendTarget::new(shared, &mailbox, capability, index));
            let handler = message.handler_index();
            let max_steps = message.max_steps;
            let reply = message.reply;
            let raw_charge = message.take_charge();
            let arm_result = if yield_observed {
                timer.arm_after(shared.config.quantum)
            } else {
                timer.ensure_armed_for_batch(shared.config.quantum)
            };
            if arm_result.is_err() {
                drop(prepared);
                flush_batch(
                    &mut batch_bytes,
                    &mut batch_msgs,
                    &mut batch_gated,
                    &mut batch_completed,
                );
                finish_process(
                    shared,
                    index,
                    mailbox,
                    process,
                    None,
                    handler,
                    reply,
                    raw_charge,
                    Err(crate::RuntimeError::TimerFailure.into()),
                    false,
                );
                return (true, None);
            }
            reply.trace(
                &shared.replies,
                crate::request_trace::PHASE_SLICE_BEGIN,
                Some(index),
                0,
            );
            let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
            let payload = message.payload.take();
            #[cfg(feature = "transfer-probe")]
            crate::stack_pool::probe::record_fiber_run();
            let outcome = prepared
                .run_first_slice(
                    fibers,
                    process,
                    handler,
                    message.arguments(),
                    payload,
                    max_steps,
                    shared.config.slice_steps,
                    mailbox.inner.cancellation_word(),
                    || mailbox.inner.cancellation_token(),
                    Some(inline_target.clone()),
                )
                .map(|(next_process, snapshot, result)| {
                    (
                        super::mailbox::ClaimedImage::from_detached(next_process.detach()),
                        snapshot,
                        result,
                    )
                });
            let returned_at = started_at.map(|_| Instant::now());
            reply.trace(
                &shared.replies,
                crate::request_trace::PHASE_SLICE_END,
                Some(index),
                0,
            );
            if yield_observed {
                timer.disarm();
            }
            (
                outcome,
                handler,
                max_steps,
                reply,
                raw_charge,
                started_at,
                returned_at,
            )
        };

        let (step_result, handler, max_steps, mut reply, raw_charge, started_at, returned_at) =
            step;
        if let Some(sampled) = sampled {
            let elapsed = sampled.elapsed();
            shared.run_queues.observe_slice(index, elapsed);
            shared.latency.execution_slice.record(elapsed);
            shared
                .handler_latency
                .record(index, &mailbox.inner.module, handler, elapsed);
        }

        match step_result {
            Ok((next_image, mut snapshot, result)) => {
                image = next_image;
                if let (Some(started_at), Some(returned_at)) = (started_at, returned_at) {
                    shared.slice_observations[index].record(
                        pid,
                        index,
                        started_at,
                        returned_at,
                        &result,
                    );
                }
                if let Some(observer) = shared.observations.get(index) {
                    observer.record(pid, index);
                }
                let mapped = map_outcome(result);
                if batch_step + 1 < max_batch && mapped.is_ok() && !timer.preemption_triggered() {
                    // Sibling pressure only counts actors queued for *this*
                    // worker; the global bit merely signals pending request
                    // completions and must not suppress batching.
                    let sibling_ready = !shared.run_queues.is_empty(index);
                    let can_batch_fast = scheduler_open
                        && (!sibling_ready
                            || batch_step < SIBLING_BATCH_THRESHOLD
                            || (batch_step + 1 < DEEP_QUEUE_BATCH
                                && !reply.is_some()
                                && !shared.run_queues.request_waiting(index)
                                && mailbox.queued() >= DEEP_QUEUE_MIN_MESSAGES
                                && shared.run_queues.local_len(index) >= DEEP_QUEUE_MIN_PEERS));
                    let fast_threshold = if sibling_ready && batch_step >= SIBLING_BATCH_THRESHOLD {
                        SIBLING_BATCH_THRESHOLD
                    } else {
                        1
                    };
                    if let Some(next_msg) = can_batch_fast
                        .then(|| {
                            mailbox.try_pop_batch_fast(fast_threshold, max_batch - batch_step - 1)
                        })
                        .flatten()
                    {
                        if reply.is_some() {
                            if raw_charge.0 != 0 || raw_charge.1 != 0 {
                                mailbox.inner.account.release_envelope_raw(
                                    u64::from(raw_charge.0),
                                    raw_charge.1,
                                    raw_charge.2,
                                );
                            }
                            let outcome = match mapped {
                                Ok(Some(value)) => value,
                                _ => RequestOutcome::Failed,
                            };
                            reply.complete_fast(shared, &mailbox, Some(index), outcome);
                        } else {
                            batch_bytes += u64::from(raw_charge.0);
                            batch_msgs += raw_charge.1;
                            batch_gated |= raw_charge.2;
                        }
                        batch_completed += 1;
                        current_message = Some(next_msg);
                        continue;
                    }

                    // Fused finish + claim for a non-empty mailbox: when
                    // replying to an in-runtime `ask` (Language reply) or when no
                    // sibling is ready, keep ownership and pop the next message
                    // in place without touching `Mutex<State>`.
                    let can_fuse = scheduler_open
                        && (!sibling_ready || reply.is_language())
                        && !mailbox.is_stopping()
                        && mailbox.queued() > 0
                        && mailbox.front_is_fast();
                    if can_fuse
                        && !shared.run_queues.closed.load(Ordering::Acquire)
                        && !mailbox.is_stopping()
                    {
                        let committed_state =
                            (!mailbox.inner.module.manifest().state.is_reference())
                                .then_some(image.state);
                        let next_msg = mailbox.pop_for_claim();
                        if snapshot.heap.is_none() {
                            snapshot.heap = image.heap_stats();
                        }
                        {
                            let mut exec = mailbox.exec_lock();
                            exec.set_execution(Some(snapshot));
                            exec.set_committed_state(committed_state);
                        }
                        if reply.is_some() {
                            if raw_charge.0 != 0 || raw_charge.1 != 0 {
                                mailbox.inner.account.release_envelope_raw(
                                    u64::from(raw_charge.0),
                                    raw_charge.1,
                                    raw_charge.2,
                                );
                            }
                            let outcome = match mapped {
                                Ok(Some(value)) => value,
                                _ => RequestOutcome::Failed,
                            };
                            reply.complete_fast(shared, &mailbox, Some(index), outcome);
                        } else {
                            batch_bytes += u64::from(raw_charge.0);
                            batch_msgs += raw_charge.1;
                            batch_gated |= raw_charge.2;
                        }
                        batch_completed += 1;
                        current_message = Some(next_msg);
                        continue;
                    }
                }
                if batch_completed > 0 {
                    shared.run_queues.add_completed(index, batch_completed);
                }
                if let Some(prepared) = cached_direct.take() {
                    prepared.release(fibers, &mailbox.inner.account);
                }
                drop(inline);
                // Refund accumulated envelope charges from earlier messages in this
                // batch before `finish_claimed_process` publishes the final reply so a
                // woken caller observes zero residual message charge.
                mailbox
                    .inner
                    .account
                    .release_envelope_raw(batch_bytes, batch_msgs, batch_gated);
                // Suspended work in `local` must interleave with the hot
                // actor, so only fuse when no older task is queued behind it.
                if snapshot.heap.is_none() {
                    snapshot.heap = image.heap_stats();
                }
                let continued = finish_claimed_process(
                    shared,
                    index,
                    mailbox,
                    image,
                    Some(snapshot),
                    handler,
                    reply,
                    raw_charge,
                    mapped,
                    local.is_empty(),
                );
                return (true, continued);
            }
            Err(boxed_task) => {
                if batch_completed > 0 {
                    shared.run_queues.add_completed(index, batch_completed);
                }
                mailbox
                    .inner
                    .account
                    .release_envelope_raw(batch_bytes, batch_msgs, batch_gated);
                let mut task = *boxed_task;
                if let (Some(started_at), Some(returned_at)) = (started_at, returned_at) {
                    let suspended_status = Ok(ExecutionStatus::Suspended);
                    shared.slice_observations[index].record(
                        pid,
                        index,
                        started_at,
                        returned_at,
                        &suspended_status,
                    );
                }
                if let Some(observer) = shared.observations.get(index) {
                    observer.record(pid, index);
                }
                if let Some(effect) = task.take_effect() {
                    #[cfg(feature = "transfer-probe")]
                    crate::stack_pool::probe::record_effect_suspend();
                    if effect.operation == wings_abi::EFFECT_HOSTCALL {
                        match shared.execute_hostcall(pid, effect) {
                            Ok(bytes) => {
                                task.acknowledge_effect_bytes(wings_abi::STATUS_OK, bytes);
                            }
                            Err(status) => task.acknowledge_effect(status, 0),
                        }
                    } else if wings_abi::effect_base_op(effect.operation)
                        == wings_abi::EFFECT_ASYNC_HOSTCALL
                    {
                        let (status, req_id) =
                            shared.execute_async_hostcall(pid, effect, max_steps);
                        task.acknowledge_effect(status, req_id);
                    } else if effect.operation == wings_abi::EFFECT_DEFER_REPLY {
                        let (status, cap) =
                            shared.defer_active_reply(pid, &mailbox, handler, &mut reply);
                        task.acknowledge_effect(status, cap);
                    } else if effect.operation == wings_abi::EFFECT_COMPLETE_REPLY {
                        let (status, ok) = shared.complete_deferred_reply(
                            pid,
                            &mailbox,
                            Some(index),
                            effect.target,
                            effect.arguments.as_slice(),
                            effect.lists,
                            effect.bytes,
                        );
                        task.acknowledge_effect(status, ok);
                    } else {
                        let (status, value) = shared.effect(pid, effect, max_steps, pool);
                        task.acknowledge_effect(status, value);
                    }
                } else {
                    #[cfg(feature = "transfer-probe")]
                    crate::stack_pool::probe::record_preemption_suspend();
                }
                let snapshot = task.snapshot();
                mailbox.set_live_execution(snapshot);
                mailbox.exec_lock().set_execution(snapshot);
                let charge = crate::resources::EnvelopeCharge::from_raw(
                    &mailbox.inner.account,
                    raw_charge.0,
                    raw_charge.1 != 0,
                    raw_charge.2,
                );
                local.push_back(Running {
                    pid,
                    task,
                    mailbox,
                    handler,
                    max_steps,
                    reply,
                    snapshot_published: true,
                    _charge: charge,
                });
                return (true, None);
            }
        }
    }
    unreachable!("batch loop exits via finish_process or suspension")
}
