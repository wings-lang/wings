use super::*;

pub(crate) struct TaskCallInput<'a> {
    pub arguments: &'a [i64],
    pub max_steps: u64,
    pub lists: &'a ListPayload,
    pub bytes: &'a mut BytePayload,
}

pub(crate) struct DirectCall<'a> {
    pub handler: usize,
    pub arguments: &'a [i64],
    pub max_steps: u64,
    pub slice_steps: u64,
    pub cancellation: &'a crate::control_flag::FlagWord,
    pub inline: Option<&'a crate::scheduler::EffectSendTarget>,
}

pub(crate) struct FiberCall<'a> {
    pub handler: usize,
    pub arguments: &'a [i64],
    pub payload: Option<crate::scheduler::BoxedEnvelopePayload>,
    pub max_steps: u64,
    pub inline: Option<crate::scheduler::EffectSendTarget>,
}

pub(crate) struct FirstSliceControl<'a> {
    pub slice_steps: u64,
    pub cancellation: &'a crate::control_flag::FlagWord,
}

impl ScalarTask {
    pub fn new(process: ScalarProcess) -> Self {
        Self {
            invocation: None,
            process,
            last: None,
            effects_enabled: false,
        }
    }

    pub(crate) fn enable_effects(&mut self) {
        self.effects_enabled = true;
    }

    pub(crate) fn take_effect(&mut self) -> Option<ProcessEffect> {
        self.invocation
            .as_mut()
            .and_then(|active| active.effect.take())
            .map(|effect| *effect)
    }

    pub(crate) fn acknowledge_effect(&mut self, status: u32, value: i64) {
        self.invocation
            .as_mut()
            .expect("active effect invocation")
            .acknowledgement = Some((status, value, None));
    }

    pub(crate) fn acknowledge_effect_bytes(&mut self, status: u32, bytes: Box<[u8]>) {
        self.invocation
            .as_mut()
            .expect("active effect invocation")
            .acknowledgement = Some((status, 0, Some(bytes)));
    }

    pub fn module(&self) -> &ScalarModule {
        self.process.module()
    }

    pub fn is_active(&self) -> bool {
        self.invocation.is_some()
    }

    pub fn snapshot(&self) -> Option<ExecutionSnapshot> {
        self.invocation
            .as_ref()
            .map(|active| active.snapshot)
            .or(self.last)
    }

    pub fn heap_stats(&self) -> Option<HeapStats> {
        match self.invocation.as_ref() {
            Some(active) => active.snapshot.heap,
            None => self.process.heap_stats(),
        }
    }

    #[cfg(test)]
    pub(crate) fn committed_state(&self) -> i64 {
        self.process.state
    }

    pub fn start(
        &mut self,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        cancellation: &CancellationToken,
        preemption: &PreemptionToken,
        pool: &StackPool,
    ) -> Result<(), String> {
        let mut empty_bytes = BytePayload::default();
        self.start_kind(
            handler,
            TaskCallInput {
                arguments,
                max_steps,
                lists: ListPayload::empty_ref(),
                bytes: &mut empty_bytes,
            },
            false,
            || (cancellation.clone(), preemption.clone()),
            pool,
        )
    }

    pub(crate) fn start_kind(
        &mut self,
        handler: &HandlerId,
        input: TaskCallInput<'_>,
        system: bool,
        controls: impl FnOnce() -> (CancellationToken, PreemptionToken),
        pool: &StackPool,
    ) -> Result<(), String> {
        if self.is_active() {
            return Err("scalar task already has an active invocation".into());
        }
        let handler = self.process.validate_handler_payload_internal(
            handler,
            input.arguments,
            system,
            self.effects_enabled,
            input.lists,
            input.bytes,
        )?;
        self.invocation = Some(Invocation::new(
            &mut self.process,
            InvocationOptions {
                handler,
                inline_small: false,
                effects_enabled: self.effects_enabled,
            },
            input,
            controls,
            pool,
        )?);
        Ok(())
    }

    pub(crate) fn start_scheduled(
        &mut self,
        handler_index: usize,
        input: TaskCallInput<'_>,
        controls: impl FnOnce() -> (CancellationToken, PreemptionToken),
        pool: &StackPool,
    ) -> Result<(), String> {
        if self.is_active() {
            return Err("scalar task already has an active invocation".into());
        }
        if self.process.failed {
            return Err(crate::RuntimeError::ProcessFailed.into());
        }
        if handler_index >= self.process.module.inner.entries.len() {
            return Err("handler belongs to a different module".into());
        }
        self.invocation = Some(Invocation::new(
            &mut self.process,
            InvocationOptions {
                handler: handler_index,
                inline_small: true,
                effects_enabled: self.effects_enabled,
            },
            input,
            controls,
            pool,
        )?);
        Ok(())
    }

    pub fn resume(&mut self, max_slice_steps: u64) -> Result<ExecutionStatus, String> {
        resume_invocation(
            &mut self.process,
            &mut self.invocation,
            &mut self.last,
            max_slice_steps,
            None,
        )
    }

    pub(crate) fn resume_with_fibers(
        &mut self,
        max_slice_steps: u64,
        fibers: &mut WorkerFibers,
    ) -> Result<ExecutionStatus, String> {
        resume_invocation(
            &mut self.process,
            &mut self.invocation,
            &mut self.last,
            max_slice_steps,
            Some(fibers),
        )
    }

    pub fn into_process(mut self) -> ScalarProcess {
        if self.invocation.is_some() {
            self.process.failed = true;
            self.invocation.take();
        }
        self.process
    }
}
