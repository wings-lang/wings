mod drain;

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
