use super::*;

impl SchedulerHandle {
    fn admit_ingress<T>(
        &self,
        submit: impl FnOnce() -> Result<T, crate::RuntimeError>,
    ) -> Result<T, crate::RuntimeError> {
        let result = if self.shared.run_queues.draining.load(Ordering::Acquire) {
            Err(crate::RuntimeError::SchedulerDraining)
        } else {
            submit()
        };
        result.inspect_err(|&error| {
            if error == crate::RuntimeError::SchedulerDraining || error.is_backpressure() {
                self.shared.run_queues.inc_rejected_reason(error);
            }
        })
    }

    pub fn send(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<(), crate::RuntimeError> {
        self.admit_ingress(|| self.send_scalar(pid, handler, arguments, max_steps))
    }

    pub fn send_batch<const ARITY: usize>(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        rows: &[[i64; ARITY]],
        max_steps: u64,
    ) -> Result<usize, crate::RuntimeError> {
        self.admit_ingress(|| {
            if rows.is_empty()
                || rows.len() > MAILBOX_CHUNK_SIZE
                || ARITY > crate::message_values::INLINE_MESSAGE_ARGUMENTS
            {
                return Err(crate::RuntimeError::InvalidArguments(
                    "expected 1..=8 rows of up to four scalars",
                ));
            }
            if self.shared.identity != pid.scheduler {
                return Err(crate::RuntimeError::ForeignPid);
            }
            if self.shared.run_queues.closed.load(Ordering::Acquire) {
                return Err(crate::RuntimeError::SchedulerClosed);
            }
            let slot = self
                .shared
                .fast_slots
                .get(pid.slot as usize)
                .ok_or(crate::RuntimeError::StalePid)?;
            let submit = |mailbox: &SharedMailbox| -> Result<_, crate::RuntimeError> {
                if mailbox.is_stopping() || mailbox.is_retired() {
                    return Err(crate::RuntimeError::StalePid);
                }
                if handler.fast_meta().reply.is_some() {
                    return Err(crate::RuntimeError::OneWayHandlerRequired);
                }
                for row in rows {
                    validate_scalar_module(&mailbox.inner.module, false, handler, row)?;
                    if handler.fast_meta().all_plain_int() {
                        break;
                    }
                }
                if self.shared.run_queues.closed.load(Ordering::Acquire) {
                    return Err(crate::RuntimeError::SchedulerClosed);
                }
                let (count, active) = mailbox.push_batch(handler, rows, max_steps)?;
                Ok((count, (!active).then(|| mailbox.clone())))
            };
            let (count, wake) = slot
                .with_mailbox(pid.generation, self.shared.fast_slot_contention(), submit)
                .unwrap_or_else(|| {
                    let state = self.shared.lock();
                    state.open()?;
                    let actor = state.actor(self.shared.identity, pid)?;
                    submit(&actor.mailbox)
                })?;
            if let Some(mailbox) = wake {
                self.shared.run_queues.enqueue_fast_pushed(mailbox);
            }
            Ok(count)
        })
    }

    pub fn request(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, crate::RuntimeError> {
        self.admit_ingress(|| {
            let deadline = Instant::now()
                .checked_add(timeout)
                .ok_or(crate::RuntimeError::RequestDeadlineOverflow)?;
            self.request_scalar(pid, handler, arguments, max_steps, deadline, None)
        })
    }

    /// Runs a PID lookup and attempts a no-argument request on the returned peer.
    /// After consumption, `reply_type()` is the target type if submitted, or
    /// `Pid` if the caller must handle the original lookup result itself.
    pub fn request_lookup(
        &self,
        registry: SchedulerPid,
        lookup: &HandlerId,
        key: i64,
        target: &HandlerId,
        max_steps: u64,
        deadline: Instant,
    ) -> Result<IngressRequest, crate::RuntimeError> {
        use wings_abi::ValueType;
        let meta = target.fast_meta();
        if lookup.fast_meta().reply != Some(ValueType::Pid)
            || meta.is_system()
            || meta.param_count != 0
            || !meta.has_supported_reply()
            || matches!(meta.reply, None | Some(ValueType::Pid))
        {
            return Err(crate::RuntimeError::InvalidArguments(
                "expected PID lookup and zero-argument non-PID target",
            ));
        }
        self.admit_ingress(|| {
            self.request_scalar(registry, lookup, &[key], max_steps, deadline, Some(target))
        })
    }

    pub fn send_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Result<(), crate::RuntimeError> {
        self.admit_ingress(|| self.send_typed(pid, handler, values, max_steps))
    }

    pub fn request_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, crate::RuntimeError> {
        self.admit_ingress(|| self.request_typed(pid, handler, values, max_steps, timeout))
    }
}
