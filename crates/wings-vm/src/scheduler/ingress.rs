use super::*;

impl SchedulerHandle {
    fn admit_ingress<T>(&self, submit: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let result = if self.shared.run_queues.draining.load(Ordering::Acquire) {
            Err(crate::VmError::SchedulerDraining.into())
        } else {
            submit()
        };
        result.inspect_err(|error| {
            if error == crate::VmError::SchedulerDraining.as_str()
                || crate::VmError::is_backpressure(error)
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
        self.admit_ingress(|| self.request_scalar(pid, handler, arguments, max_steps, timeout))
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
