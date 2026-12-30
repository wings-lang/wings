use super::*;

const MAX_SYNC_HOSTCALL_TIMEOUT_MS: i64 = 30_000;

impl Shared {
    pub(super) fn execute_hostcall(
        &self,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
    ) -> Result<Box<[u8]>, u32> {
        let args = effect.arguments.as_slice();
        if args.len() != 2
            || effect.timeout_ms < 0
            || effect.timeout_ms > MAX_SYNC_HOSTCALL_TIMEOUT_MS
            || !effect
                .bytes
                .valid_with_limit(args, 0b11, crate::MAX_HOSTCALL_PAYLOAD_BYTES)
            || effect.bytes.string_mask != 0b01
        {
            return Err(wings_abi::STATUS_INVALID_CONTROL);
        }
        let cap_raw = effect.bytes.segment_slice(0, args[0]);
        let payload = effect.bytes.segment_slice(1, args[1]);
        let capability =
            std::str::from_utf8(cap_raw).map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
        let (account, grant, cancellation) = {
            let state = self.lock();
            if state.closed {
                return Err(wings_abi::STATUS_CANCELLED);
            }
            let Ok(actor) = state.actor(self.identity, pid) else {
                return Err(wings_abi::STATUS_HOSTCALL_REJECTED);
            };
            if actor.mailbox.is_stopping() {
                return Err(wings_abi::STATUS_CANCELLED);
            }
            let grant = state
                .capability_grant(pid.slot)
                .cloned()
                .ok_or(wings_abi::STATUS_HOSTCALL_REJECTED)?;
            (
                actor.account().clone(),
                grant,
                actor.mailbox.inner.cancellation_token(),
            )
        };
        let timeout = Duration::from_millis(effect.timeout_ms as u64);
        let response = match self.host_capabilities.call(
            &grant,
            &account,
            &cancellation,
            timeout,
            capability,
            payload,
        ) {
            Ok(response) => Ok(response.as_slice().to_vec().into_boxed_slice()),
            Err(crate::HostcallError::Cancelled) => Err(wings_abi::STATUS_CANCELLED),
            Err(crate::HostcallError::ResourceExhausted(_)) => {
                Err(wings_abi::STATUS_HEAP_EXHAUSTED)
            }
            Err(_) => Err(wings_abi::STATUS_HOSTCALL_REJECTED),
        };
        if let Some(trace) = &self.trace {
            trace.record(TraceEvent::HostInput {
                capability: capability.to_string(),
                payload_len: payload.len(),
                status: match &response {
                    Ok(_) => wings_abi::STATUS_OK,
                    Err(code) => *code,
                },
                at_ms: self.clock.elapsed_ms(),
            });
        }
        response
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn fast_slot_contention(&self) -> Option<&locks::ContentionCounters> {
        self.contention_observation
            .as_deref()
            .map(|observation| &observation.fast_slot)
    }

    pub(super) fn registered_module(&self, actor_idx: usize) -> Option<ScalarModule> {
        self.registered_modules
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|mods| mods.get(actor_idx).cloned())
    }

    pub(super) fn publish_signal(&self, state: &mut State) {
        let global = state.global_signal_active();
        let mask_has_global =
            (self.run_queues.ready_mask.load(Ordering::Acquire) & ready::WAKE_GLOBAL_BIT) != 0;
        if global {
            state.published_signals |= ready::WAKE_GLOBAL_BIT;
            if !mask_has_global {
                self.run_queues
                    .ready_mask
                    .fetch_or(ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
            }
        } else {
            state.published_signals &= !ready::WAKE_GLOBAL_BIT;
            if mask_has_global {
                self.run_queues
                    .ready_mask
                    .fetch_and(!ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
                if state.global_signal_active() {
                    state.published_signals |= ready::WAKE_GLOBAL_BIT;
                    self.run_queues
                        .ready_mask
                        .fetch_or(ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
                }
            }
        }
        self.publish_next_deadline();
    }

    pub(super) fn next_park_timeout(&self, default: Duration) -> Duration {
        if self.clock.is_virtual() {
            return default;
        }
        match self.earliest_deadline() {
            Some(deadline) => deadline
                .saturating_duration_since(self.clock.now())
                .min(default),
            None => default,
        }
    }

    /// Harvests due timers and timed-out requests from sharded hubs and delivers
    /// them through lock-free `FastSlot` mailboxes without global `Mutex<State>`.
    pub(super) fn drain_due_timers(&self, now: Instant) {
        if self.run_queues.take_due_maintain_retry(now) {
            self.run_queues
                .ready_mask
                .fetch_or(ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
        }
        self.drain_due_requests(now);
        if self.timers.is_empty() {
            self.publish_next_deadline();
            return;
        }
        let mut due = Vec::new();
        self.timers.pop_due_into(now, &mut due);
        if due.is_empty() {
            self.publish_next_deadline();
            return;
        }
        let mut deferred = Vec::new();
        for mut entry in due {
            let target = entry.0.target;
            if self.identity != target.scheduler || self.run_queues.closed.load(Ordering::Acquire) {
                drop(entry);
                self.timers.release_slot();
                continue;
            }
            let mut envelope = entry.0.envelope.take();
            let handler_index = envelope.as_ref().map_or(0, Envelope::handler_index) as u16;
            let outcome = self.fast_slots.get(target.slot as usize).and_then(|slot| {
                slot.with_mailbox(target.generation, self.fast_slot_contention(), |mailbox| {
                    let msg = envelope.take().expect("timer envelope");
                    match mailbox.try_push_fast_returning(&self.run_queues.closed, msg) {
                        Ok(true) => Ok(None),
                        Ok(false) => Ok(Some(mailbox.clone())),
                        Err((FastPushError::ResourceExhausted, returned)) => Err(Some(returned)),
                        Err((FastPushError::ClosedOrStopped, returned)) => {
                            returned.discard(&mailbox.inner.account, &mailbox.inner.shared.replies);
                            Err(None)
                        }
                    }
                })
            });
            match outcome {
                Some(Ok(Some(mailbox))) => {
                    if let Some(trace) = &self.trace {
                        trace.record(TraceEvent::TimerFired {
                            slot: target.slot,
                            generation: target.generation,
                            handler: handler_index,
                            at_ms: self.clock.elapsed_ms(),
                        });
                    }
                    self.run_queues.enqueue_fast_pushed(mailbox);
                }
                Some(Ok(None)) => {
                    if let Some(trace) = &self.trace {
                        trace.record(TraceEvent::TimerFired {
                            slot: target.slot,
                            generation: target.generation,
                            handler: handler_index,
                            at_ms: self.clock.elapsed_ms(),
                        });
                    }
                }
                Some(Err(None)) => {}
                Some(Err(Some(returned))) => {
                    entry.0.envelope = Some(returned);
                    deferred.push(entry);
                    continue;
                }
                None => entry.0.envelope = envelope,
            }
            drop(entry);
            self.timers.release_slot();
        }
        if !deferred.is_empty() {
            self.timers.requeue_deferred(deferred, now);
        }
        self.publish_next_deadline();
    }

    pub(in crate::scheduler) fn admit_and_push_fast(
        &self,
        target: &SharedMailbox,
        handler: &HandlerId,
        message: FastMessage<'_>,
    ) -> Result<Option<SharedMailbox>, Option<i64>> {
        let FastMessage {
            arguments,
            lists,
            mut bytes,
            budget,
            reply,
        } = message;
        let Ok(charge_bytes) = bytes.admit_into_envelope(
            &target.inner.account,
            std::mem::size_of::<Envelope>() as u64
                + MessageArguments::overflow_bytes(arguments.len())
                + lists.overflow_bytes(),
        ) else {
            return Err(Some(wings_abi::SUBMIT_REJECT_TARGET_FULL));
        };
        let fast_eligible = envelope_fast_eligible(handler, &lists, &bytes);
        let Ok(message) = Envelope::from_parts(
            handler.index as u16,
            fast_eligible,
            arguments,
            budget,
            box_envelope_payload(lists, bytes),
            reply,
            EnvelopeAccounting::message(charge_bytes),
        ) else {
            target
                .inner
                .account
                .release_envelope_raw(u64::from(charge_bytes), 1, false);
            return Err(Some(wings_abi::SUBMIT_REJECT_TARGET_FULL));
        };
        match target.try_push_fast(&self.run_queues.closed, message) {
            Ok(already_active) => Ok((!already_active).then(|| target.clone())),
            Err(FastPushError::ResourceExhausted) => {
                Err(Some(wings_abi::SUBMIT_REJECT_TARGET_FULL))
            }
            Err(FastPushError::ClosedOrStopped) => {
                if self.run_queues.closed.load(Ordering::Acquire) {
                    Err(None)
                } else {
                    Err(Some(wings_abi::SUBMIT_REJECT_TARGET_DEAD))
                }
            }
        }
    }

    pub(super) fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        self.run_queues.closed.store(true, Ordering::Release);
        let mut detached = Vec::new();
        self.fast_slots.for_each(|_, slot| {
            if let Some(slot) = slot.detach() {
                detached.push(slot);
            }
        });
        state.slots.for_each(|_, slot| {
            if let Some(actor) = slot.actor.as_ref() {
                actor.mailbox.mark_stopping();
                actor.mailbox.inner.cancel();
            }
        });
        let wake = state.wake_all_parked();
        self.publish_signal(&mut state);
        drop(state);
        DetachedFastSlot::reclaim_batch(detached, self.fast_slot_contention());
        wake.fire(&self.run_queues.changed);
        self.async_driver.shutdown();
    }
}

/// Lock-free effect context for a claimed actor: `EFFECT_SELF_PID`,
/// `EFFECT_SEND_SELF`, and `EFFECT_SEND` resolve through the fast slot table
/// and the target mailbox's atomics instead of suspending to the global
/// `Mutex<State>` effect path. Every returned status is identical to what
/// `Shared::effect` would produce; requests for other effects return `None`
/// and suspend as before.
#[derive(Clone)]
pub(crate) struct EffectSendTarget {
    pub(in crate::scheduler) shared: Arc<Shared>,
    pub(in crate::scheduler) mailbox: SharedMailbox,
    pub(in crate::scheduler) capability: i64,
    pub(in crate::scheduler) worker_index: usize,
}

impl EffectSendTarget {
    pub(crate) fn new(
        shared: &Arc<Shared>,
        mailbox: &SharedMailbox,
        capability: i64,
        worker_index: usize,
    ) -> Self {
        Self {
            shared: shared.clone(),
            mailbox: mailbox.clone(),
            capability,
            worker_index,
        }
    }

    #[inline]
    pub(crate) fn inline_self_pid(&self) -> i64 {
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            0
        } else {
            self.capability
        }
    }

    /// Returns `Some(status)` when the effect completed inline, or `None` to
    /// fall back to the suspended scheduler path.
    ///
    /// # Safety
    /// `context` must point to the running actor's live `AotHeap`, `request`
    /// must carry valid ABI effect payload descriptors for `context`, and
    /// `output` must be valid, aligned, and uniquely writable for this call.
    pub(crate) unsafe fn try_effect(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
        on_host_stack: bool,
    ) -> Option<u32> {
        // SAFETY: Caller guarantees `output` is non-null, aligned, and uniquely writable;
        // `MaybeUninit<i64>` permits an uninitialized caller stack slot.
        let output = unsafe { &mut *output.cast::<std::mem::MaybeUninit<i64>>() };
        let Ok(decoded) = wings_abi::DecodedEffectOp::try_from(request.operation) else {
            return Some(wings_abi::STATUS_INVALID_CONTROL);
        };
        let is_try = decoded.is_try;
        let base_op = decoded.op;
        let reject = |output: &mut std::mem::MaybeUninit<i64>, code: i64| {
            if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
                wings_abi::STATUS_CANCELLED
            } else if is_try {
                output.write(code);
                wings_abi::STATUS_OK
            } else {
                wings_abi::STATUS_SEND_REJECTED
            }
        };
        match base_op {
            wings_abi::EffectOp::SelfPid => {
                if request.count != 0
                    || request.list_mask != 0
                    || request.bytes_mask != 0
                    || request.string_mask != 0
                {
                    // Mirrors the slow path: a `self_pid` carrying arguments is
                    // not a send, so it reports the generic control status.
                    return Some(wings_abi::STATUS_INVALID_CONTROL);
                }
                if self.mailbox.is_retired()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(wings_abi::STATUS_CANCELLED);
                }
                if self.mailbox.is_stopping() {
                    return Some(wings_abi::STATUS_INVALID_CONTROL);
                }
                output.write(self.capability);
                Some(wings_abi::STATUS_OK)
            }
            wings_abi::EffectOp::SpawnSelf | wings_abi::EffectOp::SpawnActor => {
                if !on_host_stack
                    || request.count != 0
                    || request.list_mask != 0
                    || request.bytes_mask != 0
                    || request.string_mask != 0
                {
                    return None;
                }
                if self.mailbox.is_retired()
                    || self.mailbox.is_stopping()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(if is_try {
                        if self.shared.run_queues.closed.load(Ordering::Acquire)
                            || self.mailbox.is_retired()
                        {
                            wings_abi::STATUS_CANCELLED
                        } else {
                            output.write(wings_abi::SUBMIT_REJECT_OTHER);
                            wings_abi::STATUS_OK
                        }
                    } else {
                        wings_abi::STATUS_SPAWN_REJECTED
                    });
                }
                let spawned = if base_op == wings_abi::EffectOp::SpawnSelf {
                    self.shared
                        .spawn_child(&self.mailbox.inner.module, &self.mailbox)
                } else {
                    let Some(target_mod) = self.shared.registered_module(request.handler as usize)
                    else {
                        return Some(if is_try {
                            output.write(wings_abi::SUBMIT_REJECT_OTHER);
                            wings_abi::STATUS_OK
                        } else {
                            wings_abi::STATUS_SPAWN_REJECTED
                        });
                    };
                    self.shared.spawn_child(&target_mod, &self.mailbox)
                };
                match spawned {
                    Ok((_, child_capability)) => {
                        output.write(child_capability);
                        Some(wings_abi::STATUS_OK)
                    }
                    Err(_) => Some(if is_try {
                        output.write(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
                        wings_abi::STATUS_OK
                    } else {
                        wings_abi::STATUS_SPAWN_REJECTED
                    }),
                }
            }
            wings_abi::EffectOp::SendSelf | wings_abi::EffectOp::Send => {
                if self.mailbox.is_retired()
                    || self.mailbox.is_stopping()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(reject(output, wings_abi::SUBMIT_REJECT_OTHER));
                }
                let mut deliver = |target: &SharedMailbox,
                                   output: &mut std::mem::MaybeUninit<i64>|
                 -> (u32, Option<SharedMailbox>) {
                    // SAFETY: `context` holds this actor's active `AotHeap` and valid `request` payload.
                    let payload_res = unsafe {
                        crate::aot_heap::AotHeap::sync_from_context_ptr(context);
                        let res = crate::execution::copy_effect_payload(context, decoded, request);
                        crate::aot_heap::AotHeap::sync_to_context_ptr(context);
                        res
                    };
                    let (arguments, lists, bytes, _) = match payload_res {
                        Ok(payload) => payload,
                        Err(status) => return (status, None),
                    };
                    let handler = match target
                        .inner
                        .module
                        .handler_by_index(request.handler as usize)
                    {
                        Ok(handler) => handler,
                        Err(_) => return (reject(output, wings_abi::SUBMIT_REJECT_OTHER), None),
                    };
                    let schema = handler.schema();
                    if target.is_stopping() || target.is_retired() {
                        return (reject(output, wings_abi::SUBMIT_REJECT_TARGET_DEAD), None);
                    }
                    if handler.fast_meta().is_system()
                        || schema.reply.is_some()
                        || crate::message_values::validate_message_payload_with_budget(
                            &schema.parameters,
                            arguments.as_slice(),
                            false,
                            true,
                            &lists,
                            &bytes,
                            target.inner.module.manifest().schema_set(),
                            self.shared.config.transfer_budget,
                        )
                        .is_err()
                        || !Arc::ptr_eq(
                            &target.inner.module.inner,
                            &self.mailbox.inner.module.inner,
                        )
                    {
                        return (reject(output, wings_abi::SUBMIT_REJECT_OTHER), None);
                    }
                    match self.shared.admit_and_push_fast(
                        target,
                        &handler,
                        FastMessage {
                            arguments: arguments.as_slice(),
                            lists,
                            bytes,
                            budget,
                            reply: Reply::NONE,
                        },
                    ) {
                        Ok(to_enqueue) => {
                            output.write(0);
                            (wings_abi::STATUS_OK, to_enqueue)
                        }
                        Err(None) => (wings_abi::STATUS_CANCELLED, None),
                        Err(Some(code)) => (reject(output, code), None),
                    }
                };
                let (status, to_enqueue) = if base_op == wings_abi::EffectOp::SendSelf {
                    deliver(&self.mailbox, output)
                } else {
                    let Some((slot, generation)) =
                        wings_abi::decode_capability(self.shared.identity, request.target)
                    else {
                        return Some(reject(output, wings_abi::SUBMIT_REJECT_TARGET_DEAD));
                    };
                    let Some(entry) = self.shared.fast_slots.get(slot) else {
                        return Some(reject(output, wings_abi::SUBMIT_REJECT_TARGET_DEAD));
                    };
                    let detach =
                        (request.list_mask | request.bytes_mask | request.string_mask) != 0;
                    let Some(outcome) = entry.with_mailbox_or_owned(
                        generation,
                        self.shared.fast_slot_contention(),
                        detach,
                        |mb| deliver(mb, output),
                    ) else {
                        return Some(reject(output, wings_abi::SUBMIT_REJECT_TARGET_DEAD));
                    };
                    outcome
                };
                if let Some(target) = to_enqueue {
                    self.shared
                        .run_queues
                        .enqueue_lifo_pushed(self.worker_index, target);
                }
                Some(status)
            }
            // SAFETY: Caller upheld the `try_effect` contract for `context` and `request`.
            _ => unsafe {
                self.try_actor_or_request_effect(context, decoded, request, output, budget)
            },
        }
    }
}

pub(super) fn next_identity(counter: &AtomicU64) -> Result<u64, String> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= i64::MAX as u64 {
            return Err("scheduler identity exhausted".into());
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(current),
            Err(value) => current = value,
        }
    }
}

pub(super) fn storage<Value>(
    capacity: usize,
    mut initialize: impl FnMut() -> Value,
) -> Result<Box<[Value]>, String> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|error| error.to_string())?;
    if values.capacity() != capacity {
        return Err("allocator changed scheduler fixed capacity".into());
    }
    values.resize_with(capacity, &mut initialize);
    Ok(values.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::{next_identity, storage};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn next_identity_hands_out_increasing_ids_and_rejects_exhaustion() {
        let counter = AtomicU64::new(7);
        assert_eq!(next_identity(&counter).unwrap(), 7);
        assert_eq!(next_identity(&counter).unwrap(), 8);
        assert_eq!(counter.load(Ordering::Relaxed), 9);

        let exhausted = AtomicU64::new(i64::MAX as u64);
        assert_eq!(
            next_identity(&exhausted).unwrap_err(),
            "scheduler identity exhausted"
        );
        // The counter is never advanced past the saturation point.
        assert_eq!(exhausted.load(Ordering::Relaxed), i64::MAX as u64);
        assert!(next_identity(&exhausted).is_err());
    }

    #[test]
    fn storage_initializes_exact_capacity_and_zero_capacity_boxes() {
        let mut calls = 0usize;
        let values: Box<[usize]> = storage(3, || {
            calls += 1;
            calls * 10
        })
        .unwrap();
        assert_eq!(values.as_ref(), [10, 20, 30]);
        assert_eq!(calls, 3);

        let empty: Box<[u8]> = storage(0, || 1).unwrap();
        assert!(empty.is_empty());
    }
}
