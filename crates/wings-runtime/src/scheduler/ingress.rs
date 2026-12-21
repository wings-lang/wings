use super::*;

impl SchedulerHandle {
    fn admit_ingress<T>(&self, submit: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let result = if self.shared.run_queues.draining.load(Ordering::Acquire) {
            Err(crate::RuntimeError::SchedulerDraining.into())
        } else {
            submit()
        };
        result.inspect_err(|error| {
            if error == crate::RuntimeError::SchedulerDraining.as_str()
                || crate::RuntimeError::is_backpressure(error)
            {
                self.shared.run_queues.inc_rejected();
            }
        })
    }

    pub fn send(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<(), String> {
        self.admit_ingress(|| self.send_scalar(pid, handler, arguments, max_steps))
    }

    pub fn request(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, String> {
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
    ) -> Result<IngressRequest, String> {
        use wings_abi::ValueType;
        let meta = target.fast_meta();
        if lookup.fast_meta().reply != Some(ValueType::Pid)
            || meta.is_system()
            || meta.param_count != 0
            || !meta.has_supported_reply()
            || matches!(meta.reply, None | Some(ValueType::Pid))
        {
            return Err("expected PID lookup and zero-argument non-PID target".into());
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
    ) -> Result<(), String> {
        self.admit_ingress(|| self.send_typed(pid, handler, values, max_steps))
    }

    pub fn request_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, String> {
        self.admit_ingress(|| self.request_typed(pid, handler, values, max_steps, timeout))
    }
}
