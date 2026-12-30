use super::*;

impl SchedulerHandle {
    pub fn stop(&self, pid: SchedulerPid) -> Result<(), String> {
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        actor.mailbox.mark_stopping();
        actor.mailbox.inner.cancel();
        let detached = self.shared.fast_slots[pid.slot as usize].detach();
        let unowned = {
            let mut exec = actor.mailbox.exec_lock();
            if exec.owner().is_none() {
                exec.set_retired(true);
                true
            } else {
                false
            }
        };
        let retired = if unowned {
            state.retire_with_reason(self.shared.identity, pid, 0)
        } else {
            None
        };
        let wake = state
            .maintain(self.shared.identity)
            .combine(state.wake_all_parked());
        self.shared.publish_signal(&mut state);
        drop(state);
        if let Some(detached) = detached {
            detached.reclaim(self.shared.fast_slot_contention());
        }
        if let Some(retired) = retired {
            let sup_cleanup = self.shared.cleanup_retired_actor(pid, retired);
            self.shared.process_supervisor_cleanup(sup_cleanup);
        }
        wake.fire(&self.shared.run_queues.changed);
        Ok(())
    }

    pub(super) fn send_typed(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Result<(), crate::RuntimeError> {
        if let Some(result) = self.try_send_values_fast(pid, handler, values, max_steps) {
            let to_enqueue = result?;
            if let Some(mailbox) = to_enqueue {
                self.shared.run_queues.enqueue_fast_pushed(mailbox);
            }
            return Ok(());
        }
        let message = self.host_message(pid, handler, values, false)?;
        self.publish_values(pid, handler, message, max_steps, None)?;
        Ok(())
    }

    pub(super) fn request_typed(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, crate::RuntimeError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(crate::RuntimeError::RequestDeadlineOverflow)?;
        if let Some(result) =
            self.try_request_values_fast(pid, handler, values, max_steps, deadline)
        {
            let (request, to_enqueue) = result?;
            if let Some(mailbox) = to_enqueue {
                self.shared.run_queues.enqueue_request_pushed(mailbox, None);
            }
            return Ok(request);
        }
        let message = self.host_message(pid, handler, values, true)?;
        self.publish_values(pid, handler, message, max_steps, Some(deadline))?
            .ok_or(crate::RuntimeError::Other(
                "host request result was not created",
            ))
    }

    fn copy_host_message(
        &self,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        account: &ResourceAccount,
    ) -> Result<HostMessage, crate::RuntimeError> {
        let max_bytes = self.shared.config.transfer_budget.max_bytes;
        HostMessage::copy_bounded(handler, values, account, max_bytes)
    }

    fn has_heap_payload(values: &[MessageValue<'_>]) -> bool {
        values.iter().any(|value| {
            matches!(
                value,
                MessageValue::IntList(_) | MessageValue::Bytes(_) | MessageValue::String(_)
            )
        })
    }

    fn try_send_values_fast(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Option<Result<Option<SharedMailbox>, crate::RuntimeError>> {
        if self.shared.run_queues.closed.load(Ordering::Acquire)
            || self.shared.identity != pid.scheduler
        {
            return None;
        }
        self.shared
            .fast_slots
            .get(pid.slot as usize)?
            .with_mailbox_or_owned(
                pid.generation,
                self.shared.fast_slot_contention(),
                Self::has_heap_payload(values),
                |mailbox| {
                    let schema = handler.schema();
                    if !Arc::ptr_eq(&mailbox.inner.module.inner, &handler.module.inner)
                        || schema.is_system()
                        || schema.reply.is_some()
                    {
                        return Some(Err(crate::RuntimeError::InvalidHandler));
                    }
                    let message =
                        match self.copy_host_message(handler, values, &mailbox.inner.account) {
                            Ok(message) => message,
                            Err(err) => return Some(Err(err)),
                        };
                    let arguments = &message.arguments[..message.count];
                    let charge_bytes = match mailbox.inner.account.reserve_envelope_raw(
                        std::mem::size_of::<Envelope>() as u64
                            + MessageArguments::overflow_bytes(arguments.len())
                            + message.lists.overflow_bytes(),
                    ) {
                        Ok(bytes) => bytes,
                        Err(err) => return Some(Err(err)),
                    };
                    let fast_eligible =
                        envelope_fast_eligible(handler, &message.lists, &message.bytes);
                    let envelope = match Envelope::from_parts(
                        handler.index as u16,
                        fast_eligible,
                        arguments,
                        max_steps,
                        box_envelope_payload(message.lists, message.bytes),
                        Reply::NONE,
                        EnvelopeAccounting::message(charge_bytes),
                    ) {
                        Ok(envelope) => envelope,
                        Err(err) => {
                            mailbox.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return Some(Err(crate::RuntimeError::Other(err)));
                        }
                    };
                    match mailbox.try_push_fast(&self.shared.run_queues.closed, envelope) {
                        Ok(true) => Some(Ok(None)),
                        Ok(false) => Some(Ok(Some(mailbox.clone()))),
                        Err(FastPushError::ResourceExhausted) => {
                            Some(Err(crate::RuntimeError::ResourceExhausted(
                                mailbox.inner.account.exhaustion(
                                    crate::ResourceDimension::Bytes,
                                    SharedMailboxInner::CHUNK_BYTES,
                                ),
                            )))
                        }
                        Err(FastPushError::ClosedOrStopped) => None,
                    }
                },
            )
            .flatten()
    }

    fn try_request_values_fast(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        deadline: Instant,
    ) -> Option<Result<(IngressRequest, Option<SharedMailbox>), crate::RuntimeError>> {
        if self.shared.run_queues.closed.load(Ordering::Acquire)
            || self.shared.identity != pid.scheduler
        {
            return None;
        }
        self.shared
            .fast_slots
            .get(pid.slot as usize)?
            .with_mailbox_or_owned(
                pid.generation,
                self.shared.fast_slot_contention(),
                Self::has_heap_payload(values),
                |mailbox| {
                    let schema = handler.schema();
                    if !Arc::ptr_eq(&mailbox.inner.module.inner, &handler.module.inner)
                        || schema.is_system()
                    {
                        return Some(Err(crate::RuntimeError::InvalidHandler));
                    }
                    let Some(reply_type) = schema.reply else {
                        return Some(Err(crate::RuntimeError::InvalidHandler));
                    };
                    let message =
                        match self.copy_host_message(handler, values, &mailbox.inner.account) {
                            Ok(message) => message,
                            Err(err) => return Some(Err(err)),
                        };
                    let arguments = &message.arguments[..message.count];
                    let (charge_bytes, request_charge) =
                        match mailbox.inner.account.reserve_request_envelope_raw(
                            std::mem::size_of::<Envelope>() as u64
                                + MessageArguments::overflow_bytes(arguments.len())
                                + message.lists.overflow_bytes(),
                        ) {
                            Ok(charges) => charges,
                            Err(err) => return Some(Err(err)),
                        };
                    let (request, publisher) = match self.shared.replies.start_on(
                        deadline,
                        &mailbox.inner.account,
                        reply_type,
                        self.reply_shard,
                        Some(request_charge),
                        None,
                    ) {
                        Ok(pair) => pair,
                        Err(err) => {
                            mailbox.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return Some(Err(err));
                        }
                    };
                    let fast_eligible =
                        envelope_fast_eligible(handler, &message.lists, &message.bytes);
                    let reply = Reply::external(publisher);
                    let envelope = match Envelope::from_parts(
                        handler.index as u16,
                        fast_eligible,
                        arguments,
                        max_steps,
                        box_envelope_payload(message.lists, message.bytes),
                        reply,
                        EnvelopeAccounting::message(charge_bytes),
                    ) {
                        Ok(envelope) => envelope,
                        Err(err) => {
                            let mut reply = reply;
                            reply.abandon_external(&self.shared.replies);
                            mailbox.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return Some(Err(crate::RuntimeError::Other(err)));
                        }
                    };
                    match mailbox.try_push_fast(&self.shared.run_queues.closed, envelope) {
                        Ok(true) => Some(Ok((request, None))),
                        Ok(false) => Some(Ok((request, Some(mailbox.clone())))),
                        Err(FastPushError::ResourceExhausted) => {
                            Some(Err(crate::RuntimeError::ResourceExhausted(
                                mailbox.inner.account.exhaustion(
                                    crate::ResourceDimension::Bytes,
                                    SharedMailboxInner::CHUNK_BYTES,
                                ),
                            )))
                        }
                        Err(FastPushError::ClosedOrStopped) => None,
                    }
                },
            )
            .flatten()
    }

    pub(super) fn host_message(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        request: bool,
    ) -> Result<HostMessage, crate::RuntimeError> {
        let account = {
            let state = self.shared.lock();
            state.open()?;
            let actor = state.actor(self.shared.identity, pid)?;
            if actor.mailbox.is_stopping() {
                return Err(crate::RuntimeError::StalePid);
            }
            if !Arc::ptr_eq(&actor.module().inner, &handler.module.inner)
                || handler.schema().is_system()
                || handler.schema().reply.is_some() != request
            {
                return Err(crate::RuntimeError::InvalidHandler);
            }
            let max_bytes = self.shared.config.transfer_budget.max_bytes;
            HostMessage::validate_bounded(handler, values, max_bytes)?;
            actor.account().clone()
        };
        self.copy_host_message(handler, values, &account)
    }

    pub(super) fn publish_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        message: HostMessage,
        max_steps: u64,
        deadline: Option<Instant>,
    ) -> Result<Option<IngressRequest>, crate::RuntimeError> {
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        let arguments = &message.arguments[..message.count];
        validate(
            actor,
            handler,
            arguments,
            false,
            &message.lists,
            &message.bytes,
            self.shared.config.transfer_budget,
        )?;
        let mut envelope = envelope(
            actor,
            handler,
            arguments,
            max_steps,
            message.lists,
            message.bytes,
            Reply::NONE,
        )?;
        let request = if let Some(deadline) = deadline {
            let Some(reply_type) = handler.schema().reply else {
                envelope.discard(actor.account(), &self.shared.replies);
                return Err(crate::RuntimeError::InvalidHandler);
            };
            let (request, publisher) = match self.shared.replies.start_on(
                deadline,
                actor.account(),
                reply_type,
                self.reply_shard,
                None,
                None,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    envelope.discard(actor.account(), &self.shared.replies);
                    return Err(err);
                }
            };
            envelope.reply = Reply::external(publisher);
            Some(request)
        } else {
            None
        };
        actor.mailbox.push(envelope)?;
        let wake = state.enqueue(pid);
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        Ok(request)
    }

    /// Releases the last mailbox chunk if the actor is idle. Delivery can resume immediately.
    pub fn trim_idle(&self, pid: SchedulerPid) -> Result<bool, String> {
        let state = self.shared.lock();
        state.open()?;
        let actor = state.actor(self.shared.identity, pid)?;
        Ok(actor.mailbox.trim_if_idle())
    }

    pub fn snapshot(&self, pid: SchedulerPid) -> Result<SchedulerSnapshot, String> {
        let state = self.shared.lock();
        state.open()?;
        let actor = state.actor(self.shared.identity, pid)?;
        let exec = actor.mailbox.exec_lock();
        let owner = exec.owner();
        let last_worker = exec.last_worker();
        let migrations = u64::from(exec.migrations);
        let committed_state = exec.committed_state();
        let exec_snapshot = exec.execution_snapshot();
        drop(exec);
        let execution = if owner.is_some() {
            actor.mailbox.live_execution().or(exec_snapshot)
        } else {
            exec_snapshot
        };
        Ok(SchedulerSnapshot {
            owner,
            last_worker,
            migrations,
            queued: actor.mailbox.queued(),
            stopping: actor.mailbox.is_stopping(),
            execution,
            committed_state,
            resources: actor.account().used(),
        })
    }

    pub fn last_exit(&self) -> Option<SchedulerExitSnapshot> {
        self.shared.lock().last_exit
    }

    /// Exact backlog by walking every live mailbox. O(live actors): used only
    /// where a wrong answer would end a `drain()` early.
    pub(super) fn queued_count(&self) -> usize {
        let live_actors = self.shared.slot_pool.live_count();
        if live_actors == 0 || self.shared.tenant.used().messages == 0 {
            0
        } else {
            let mut queued = 0usize;
            self.shared.slot_pool.for_each_activated_live_slot(|slot| {
                let generation = self.shared.slot_pool.generation(slot);
                if let Some(entry) = self.shared.fast_slots.get(slot)
                    && let Some(count) = entry.with_mailbox(
                        generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| mailbox.queued(),
                    )
                {
                    queued = queued.saturating_add(count);
                }
            });
            queued
        }
    }

    fn latencies(&self) -> crate::telemetry::SchedulerLatencies {
        let (ask_lifecycle, ask_timeout_lag) = self.shared.requests.latency_snapshots();
        crate::telemetry::SchedulerLatencies {
            ask_lifecycle,
            ask_timeout_lag,
            execution_slice: self.shared.latency.execution_slice.snapshot(),
            schedule_delay: self.shared.latency.schedule_delay.snapshot(),
            gc_pause: self.shared.latency.gc_pause.snapshot(),
        }
    }

    pub fn metrics(&self) -> crate::SchedulerMetrics {
        let closed = self.shared.run_queues.closed.load(Ordering::Acquire);
        let live_actors = self.shared.slot_pool.live_count();
        let queued_messages = self.shared.queue_gauge.total();
        let delivered = self.shared.requests.delivered_totals();
        let alloc = crate::global_allocator_stats();
        let rss = crate::sample_process_memory().map(|m| m.resident_bytes);
        crate::SchedulerMetrics {
            reactor_wake_writes: self.shared.replies.wake_writes(),
            workers: self.shared.run_queues.worker_count(),
            draining: self.shared.run_queues.draining.load(Ordering::Acquire),
            closed,
            live_actors,
            active_actors: self.shared.run_queues.total_active()
                + self.shared.suspended_steal_count.load(Ordering::Acquire),
            queued_messages,
            host_io_inflight: self.shared.async_driver.inflight(),
            outbound_tcp_denied: self.shared.async_driver.outbound_tcp_denied(),
            completed_messages: self.shared.run_queues.total_completed(),
            failed_messages: self.shared.run_queues.total_failed(),
            rejected_messages: self.shared.run_queues.total_rejected(),
            rejections: self.shared.run_queues.rejection_metrics(),
            ingress_replies_active: self.shared.replies.active_count(),
            requests_active: self.shared.requests.pending_count(),
            requests_ready: self.shared.requests.ready_count(),
            requests_replied: delivered[0],
            requests_timed_out: delivered[1],
            requests_cancelled: delivered[2],
            requests_failed: delivered[3],
            timers_pending: self.shared.timers.pending_count(),
            latencies: self.latencies(),
            handlers: self.shared.handler_latency.snapshot(),
            fault_reports_recorded: self.shared.fault_log.total(),
            allocator_requested_bytes: alloc.requested_bytes,
            allocator_usable_bytes: alloc.usable_bytes,
            allocator_slack_bytes: alloc.fragmentation_bytes,
            process_rss_bytes: rss,
        }
    }

    pub fn begin_drain(&self) {
        self.shared
            .run_queues
            .draining
            .store(true, Ordering::Release);
    }

    pub fn is_draining(&self) -> bool {
        self.shared.run_queues.draining.load(Ordering::Acquire)
    }

    /// Waits for admitted work. Calls racing with `begin_drain` must be
    /// quiesced by the caller before waiting for drain to finish.
    pub fn drain(&self, timeout: Duration) -> crate::DrainReport {
        self.begin_drain();
        let started = Instant::now();
        let deadline = started.checked_add(timeout);
        loop {
            let queues = &self.shared.run_queues;
            let before = (queues.total_completed(), queues.total_failed());
            let remaining_monitor_notifications = self.shared.lock().monitors.pending_count();
            let remaining_timers = self.shared.timers.pending_count();
            let remaining_requests = self.shared.requests.pending_count();
            let remaining_host_io = self.shared.async_driver.inflight();
            let remaining_deferred_replies = self.shared.deferred_replies.pending_count();
            let remaining_active = self.shared.active_for_drain();
            // The exact mailbox scan is O(live actors), so run it only once
            // every cheaper condition already holds.
            let others_idle = remaining_active == 0
                && remaining_timers == 0
                && remaining_requests == 0
                && remaining_host_io == 0
                && remaining_deferred_replies == 0
                && remaining_monitor_notifications == 0;
            let remaining_queued = if others_idle || deadline.is_some_and(|l| Instant::now() >= l) {
                self.queued_count()
            } else {
                0
            };
            let drained = others_idle
                && remaining_queued == 0
                && before == (queues.total_completed(), queues.total_failed());
            if drained || deadline.is_none_or(|limit| Instant::now() >= limit) {
                return crate::DrainReport {
                    drained,
                    elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    remaining_active,
                    remaining_queued,
                    remaining_timers,
                    remaining_requests,
                    remaining_host_io,
                    remaining_deferred_replies,
                    remaining_monitor_notifications,
                };
            }
            let remaining = deadline
                .map(|limit| limit.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            self.shared
                .run_queues
                .wait_drain_tick(remaining.min(Duration::from_millis(5)));
        }
    }

    pub fn recent_faults(&self) -> Vec<crate::FaultReport> {
        self.shared.fault_log.snapshot()
    }

    /// Returns cumulative `RequestHub::retire_actor` scan and shard-lock wait counters.
    pub fn retire_probe_stats(&self) -> crate::RetireProbeStats {
        self.shared.requests.retire_probe_stats()
    }

    pub fn register_host_capability(&self, capability: Arc<dyn crate::HostCapability>) {
        self.shared.host_capabilities.register(capability);
    }

    pub fn grant_default_capability(&self, capability: &str) {
        let mut grant = self
            .shared
            .default_capability_grant
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *grant = grant.clone().allow(capability);
    }

    pub fn byte_state_snapshot(
        &self,
        pid: SchedulerPid,
    ) -> Result<Option<crate::ByteStateSnapshot>, String> {
        let state = self.shared.lock();
        state.open()?;
        let actor = state.actor(self.shared.identity, pid)?;
        let exec = actor.mailbox.exec_lock();
        if exec.owner().is_some() {
            return Err("byte state snapshot requires an idle actor".into());
        }
        if actor.module().manifest().state != wings_abi::ValueType::BytesRef {
            return Ok(None);
        }
        Ok(exec
            .live_heap()
            .and_then(crate::aot_heap::AotHeap::byte_state_snapshot))
    }
}
