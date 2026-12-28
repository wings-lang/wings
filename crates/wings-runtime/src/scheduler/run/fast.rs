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

/// Envelope charges and completion counts accumulated in stack registers across
/// messages that finish inside a single fast-claim batch, flushed together on
/// batch exit or failure.
#[derive(Default)]
struct BatchAccounting {
    bytes: u64,
    msgs: u64,
    gated: bool,
    completed: u64,
}

impl BatchAccounting {
    #[inline]
    fn flush(&mut self, shared: &Shared, index: usize, mailbox: &SharedMailbox) {
        if self.completed > 0 {
            shared.run_queues.add_completed(index, self.completed);
            self.completed = 0;
        }
        if self.bytes != 0 || self.msgs != 0 {
            mailbox
                .inner
                .account
                .release_envelope_raw(self.bytes, self.msgs, self.gated);
            self.bytes = 0;
            self.msgs = 0;
            self.gated = false;
        }
    }

    #[inline]
    fn finish_in_batch(
        &mut self,
        shared: &Shared,
        index: usize,
        mailbox: &SharedMailbox,
        reply: &mut Reply,
        raw_charge: (u32, u64, bool),
        mapped: Result<Option<RequestOutcome>, String>,
    ) {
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
            reply.complete_fast(shared, mailbox, Some(index), outcome);
        } else {
            self.bytes += u64::from(raw_charge.0);
            self.msgs += raw_charge.1;
            self.gated |= raw_charge.2;
        }
        self.completed += 1;
    }
}

type FastStepOutcome = (
    Result<
        (
            super::mailbox::ClaimedImage,
            ExecutionSnapshot,
            Result<ExecutionStatus, String>,
        ),
        Box<ScalarTask>,
    >,
    usize,
    u64,
    Reply,
    (u32, u64, bool),
    Option<Instant>,
    Option<Instant>,
);

#[derive(Clone, Copy)]
struct BatchCursor {
    scheduler_open: bool,
    step: usize,
    max_batch: usize,
}

#[inline]
fn try_pop_next_in_batch(
    shared: &Shared,
    index: usize,
    mailbox: &SharedMailbox,
    image: &super::mailbox::ClaimedImage,
    snapshot: &mut ExecutionSnapshot,
    reply: &Reply,
    cursor: BatchCursor,
) -> Option<Envelope> {
    let BatchCursor {
        scheduler_open,
        step: batch_step,
        max_batch,
    } = cursor;
    // Sibling pressure only counts actors queued for *this* worker; the global
    // bit merely signals pending request completions and must not suppress batching.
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
        .then(|| mailbox.try_pop_batch_fast(fast_threshold, max_batch - batch_step - 1))
        .flatten()
    {
        return Some(next_msg);
    }

    // Fused finish + claim for a non-empty mailbox: when replying to an
    // in-runtime `ask` (Language reply) or when no sibling is ready, keep
    // ownership and pop the next message in place without touching `Mutex<State>`.
    let can_fuse = scheduler_open
        && (!sibling_ready || reply.is_language())
        && !mailbox.is_stopping()
        && mailbox.queued() > 0
        && mailbox.front_is_fast();
    if can_fuse && !shared.run_queues.closed.load(Ordering::Acquire) && !mailbox.is_stopping() {
        let committed_state =
            (!mailbox.inner.module.manifest().state.is_reference()).then_some(image.state);
        let next_msg = mailbox.pop_for_claim();
        if snapshot.heap.is_none() {
            snapshot.heap = image.heap_stats();
        }
        {
            let mut exec = mailbox.exec_lock();
            exec.set_execution(Some(*snapshot));
            exec.set_committed_state(committed_state);
        }
        return Some(next_msg);
    }
    None
}

struct DirectStepState<'a> {
    direct: &'a PreparedDirect,
    inline: &'a mut Option<EffectSendTarget>,
    batch_ctx: &'a mut crate::execution::DirectBatchContext,
}

#[inline]
fn run_direct_step(
    shared: &Arc<Shared>,
    index: usize,
    mailbox: &SharedMailbox,
    mut image: super::mailbox::ClaimedImage,
    mut message: Envelope,
    state: DirectStepState<'_>,
) -> FastStepOutcome {
    let capability = mailbox.inner.capability();
    let DirectStepState {
        direct,
        inline,
        batch_ctx,
    } = state;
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
            &*inline
                .get_or_insert_with(|| EffectSendTarget::new(shared, mailbox, capability, index))
        });
    reply.trace(
        &shared.replies,
        crate::request_trace::PHASE_SLICE_BEGIN,
        Some(index),
        0,
    );
    let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
    let (snapshot, result) = direct.run_parts(
        crate::execution::ProcessStateMut {
            module: &mailbox.inner.module,
            state: &mut image.state,
            failed: &mut image.failed,
            heap: &mut image.heap,
        },
        crate::execution::DirectCall {
            handler,
            arguments: message.arguments(),
            max_steps,
            slice_steps: shared.config.slice_steps,
            cancellation: mailbox.inner.cancellation_word(),
            inline: direct_inline,
        },
        batch_ctx,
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
}

pub(super) fn run_fast_claim(
    ctx: &mut WorkerRunCtx<'_>,
    claim: Claim,
    yield_observed: bool,
    max_batch: usize,
) -> (bool, Option<Claim>) {
    let shared = ctx.shared;
    let index = ctx.index;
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
    let mut batch = BatchAccounting::default();
    let _batch_timer = BatchTimerGuard(ctx.timer);
    // `closed` only transitions once; hoisting the load out of the batch loop
    // lets a closed scheduler finish the current batch (bounded by
    // `max_batch`) before the worker unwinds through `finish_process`.
    let scheduler_open = !shared.run_queues.closed.load(Ordering::Acquire);
    for batch_step in 0..max_batch {
        let Some(mut message) = current_message.take() else {
            break;
        };
        let sampled = ctx.sampler.sample().then(Instant::now);
        // The direct gate is re-checked for every message — including the
        // first, which may carry a `fused_direct` lease from the claim.
        let run_direct = if message.payload.is_none()
            && ctx.fibers.can_run_direct_parts(
                &mailbox.inner.module,
                image.heap.as_deref(),
                message.handler_index(),
                message.max_steps,
                shared.config.slice_steps,
                yield_observed,
            ) {
            if cached_direct.is_none() {
                match ctx
                    .fibers
                    .prepare_direct_parts(image.failed, &mailbox.inner.account)
                {
                    Ok(prepared) => cached_direct = Some(prepared),
                    Err(_) => {
                        batch.flush(shared, index, &mailbox);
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
                prepared.release(ctx.fibers, &mailbox.inner.account);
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
        let step: FastStepOutcome = if let Some(direct) =
            run_direct.then_some(cached_direct.as_ref()).flatten()
        {
            run_direct_step(
                shared,
                index,
                &mailbox,
                image,
                message,
                DirectStepState {
                    direct,
                    inline: &mut inline,
                    batch_ctx: &mut batch_ctx,
                },
            )
        } else {
            batch_ctx.invalidate();
            let process = image
                .into_detached(&mailbox.inner.module, &mailbox.inner.account)
                .attach_trusted_scheduled()
                .expect("checked !image.is_failed()");
            let prepared = match ctx.fibers.prepare(&process, &mailbox.inner.account) {
                Ok(prepared) => prepared,
                Err(_) => {
                    batch.flush(shared, index, &mailbox);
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
                ctx.timer.arm_after(shared.config.quantum)
            } else {
                ctx.timer.ensure_armed_for_batch(shared.config.quantum)
            };
            if arm_result.is_err() {
                drop(prepared);
                batch.flush(shared, index, &mailbox);
                finish_process(
                    shared,
                    index,
                    mailbox,
                    process,
                    FinishContext {
                        snapshot: None,
                        handler,
                        reply,
                        raw_charge,
                        result: Err(crate::RuntimeError::TimerFailure.into()),
                        allow_continue: false,
                    },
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
                    ctx.fibers,
                    process,
                    crate::execution::FiberCall {
                        handler,
                        arguments: message.arguments(),
                        payload,
                        max_steps,
                        inline: Some(inline_target.clone()),
                    },
                    crate::execution::FirstSliceControl {
                        slice_steps: shared.config.slice_steps,
                        cancellation: mailbox.inner.cancellation_word(),
                    },
                    || mailbox.inner.cancellation_token(),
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
                ctx.timer.disarm();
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
                if batch_step + 1 < max_batch
                    && mapped.is_ok()
                    && !ctx.timer.preemption_triggered()
                    && let Some(next_msg) = try_pop_next_in_batch(
                        shared,
                        index,
                        &mailbox,
                        &image,
                        &mut snapshot,
                        &reply,
                        BatchCursor {
                            scheduler_open,
                            step: batch_step,
                            max_batch,
                        },
                    )
                {
                    batch.finish_in_batch(shared, index, &mailbox, &mut reply, raw_charge, mapped);
                    current_message = Some(next_msg);
                    continue;
                }
                if let Some(prepared) = cached_direct.take() {
                    prepared.release(ctx.fibers, &mailbox.inner.account);
                }
                drop(inline);
                // Refund accumulated envelope charges from earlier messages in this
                // batch before `finish_claimed_process` publishes the final reply so a
                // woken caller observes zero residual message charge.
                batch.flush(shared, index, &mailbox);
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
                    FinishContext {
                        snapshot: Some(snapshot),
                        handler,
                        reply,
                        raw_charge,
                        result: mapped,
                        allow_continue: ctx.local.is_empty(),
                    },
                );
                return (true, continued);
            }
            Err(boxed_task) => {
                batch.flush(ctx.shared, ctx.index, &mailbox);
                park_suspended_fast_step(
                    ctx,
                    *boxed_task,
                    SuspendedFastStep {
                        pid,
                        mailbox,
                        handler,
                        max_steps,
                        reply,
                        raw_charge,
                        started_at,
                        returned_at,
                    },
                );
                return (true, None);
            }
        }
    }
    unreachable!("batch loop exits via finish_process or suspension")
}
