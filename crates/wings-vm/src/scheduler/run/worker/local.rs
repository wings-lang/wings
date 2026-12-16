use super::*;

#[cfg(test)]
mod tests;

pub struct LocalWorker {
    worker: Worker,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl SchedulerSupervisor {
    /// Runs the supervisor and its only worker on a single stack-checked thread.
    /// The callback must drive the worker between I/O polls; it cannot block on replies.
    pub fn run_local(
        tenant: &ResourceAccount,
        config: SchedulerConfig,
        children: usize,
        run: impl FnOnce(&mut Self, &mut LocalWorker) -> Result<(), String> + Send,
    ) -> Result<(), String> {
        if config.workers != 1 {
            return Err("local execution requires exactly one worker".into());
        }
        let mut supervisor = Self::build(tenant, config, children, Scheduler::prepare)?;
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("wings-local".into())
                .stack_size(THREAD_STACK)
                .spawn_scoped(scope, move || {
                    let scheduler = &supervisor.scheduler;
                    let shared = scheduler.handle.shared.clone();
                    let _cpu = shared
                        .lock_observations
                        .first()
                        .map(|observer| observer.cpu.begin());
                    let preemption = shared
                        .observations
                        .first()
                        .map(|observer| observer.token.clone())
                        .unwrap_or_default();
                    let timer = scheduler._shared_timer.handle(0, preemption.clone());
                    shared.run_queues.changed.register_local(&shared.replies);
                    let mut local = LocalWorker {
                        worker: Worker::new(
                            shared.clone(),
                            0,
                            preemption,
                            timer,
                            crate::native_stack::check_worker_current,
                        )?,
                        _thread: std::marker::PhantomData,
                    };
                    let result = run(&mut supervisor, &mut local);
                    shared.close();
                    while !matches!(local.worker.turn(1), Turn::Closed) {}
                    result
                })
                .map_err(|error| format!("local worker startup: {error}"))?
                .join()
                .map_err(|_| "local worker failed")?
        })
    }
}

impl LocalWorker {
    /// Check the I/O budget between individual claims, including fused continuations.
    pub fn drive(&mut self) -> Result<(), String> {
        self.drive_batch().map(|_| ())
    }

    fn drive_batch(&mut self) -> Result<bool, String> {
        let started = Instant::now();
        for turn in 0..64 {
            match self.worker.turn(1) {
                Turn::Closed => return Err("local scheduler closed".into()),
                Turn::Idle { .. } => return Ok(turn != 0),
                Turn::Progress if started.elapsed() >= Duration::from_micros(100) => break,
                Turn::Progress => {}
            }
        }
        Ok(true)
    }

    /// Continue executing admitted messages after the socket loop has stopped.
    pub fn drain(&mut self, timeout: Duration) -> Result<crate::DrainReport, String> {
        let handle = SchedulerHandle::new(self.worker.shared.clone());
        let started = Instant::now();
        handle.begin_drain();
        loop {
            if started.elapsed() >= timeout || !self.drive_batch()? {
                let mut report = handle.drain(Duration::ZERO);
                report.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let remaining = timeout.saturating_sub(started.elapsed());
                if report.drained || remaining.is_zero() {
                    return Ok(report);
                }
                let limit = remaining.min(Duration::from_millis(1));
                if let Some(wait) = self.worker.shared.run_queues.next_timer_wait(limit) {
                    std::thread::sleep(wait);
                }
            }
        }
    }

    /// Shard zero's reply pipe must be installed and armed before a blocking poll.
    pub fn poll_io(&mut self, limit: Duration, poll: impl FnOnce(Duration)) {
        let worker = &self.worker;
        if limit.is_zero() || worker.pending_claim.is_some() || !worker.local.is_empty() {
            return poll(Duration::ZERO);
        }
        let queues = &worker.shared.run_queues;
        queues.changed.mark_parked(1);
        // Pair with wake_bits after publishing the parked bit, including work
        // submitted by a pipelined request between drive() and this wait.
        let wait = if !queues.is_empty_seqcst(0)
            || queues.ready_mask.load(Ordering::SeqCst) != 0
            || queues.closed.load(Ordering::SeqCst)
            || worker.shared.has_stealable_suspended()
        {
            Duration::ZERO
        } else {
            queues.next_timer_wait(limit).unwrap_or_default()
        };
        poll(wait);
        queues.changed.clear_parked(1);
    }
}
