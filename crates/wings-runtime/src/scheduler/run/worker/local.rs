use super::*;

#[cfg(test)]
mod tests;

thread_local! {
    static LOCAL_WORKER: std::cell::Cell<Option<(u64, usize)>> = const { std::cell::Cell::new(None) };
}

pub struct LocalWorker {
    worker: Worker,
    next_peer: usize,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for LocalWorker {
    fn drop(&mut self) {
        LOCAL_WORKER.set(None);
    }
}

impl SchedulerSupervisor {
    /// Runs the supervisor and primary worker on a stack-checked thread.
    /// The callback must drive the worker between I/O polls; it cannot block on replies.
    pub fn run_local(
        tenant: &ResourceAccount,
        config: SchedulerConfig,
        children: usize,
        run: impl FnOnce(&mut Self, &mut LocalWorker) -> Result<(), String> + Send,
    ) -> Result<(), String> {
        let mut supervisor = Self::build(tenant, config, children, Scheduler::prepare)?;
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("wings-local".into())
                .stack_size(THREAD_STACK)
                .spawn_scoped(scope, move || {
                    let scheduler = &supervisor.scheduler;
                    let shared = scheduler.handle.shared.clone();
                    // SAFETY: `shared` outlives `_gc_scope` in this thread closure.
                    let _gc_scope =
                        unsafe { crate::latency::GcPauseScope::enter(&shared.latency.gc_pause) };
                    let _reaper = crate::heap::ReaperScope::enter(&shared.hamt_reaper);
                    let _cpu = shared
                        .lock_observations
                        .first()
                        .map(|observer| observer.cpu.begin());
                    shared.run_queues.changed.register_local(&shared.replies);
                    let mut local = LocalWorker::prepare(scheduler, 0)()?;
                    let result = run(&mut supervisor, &mut local);
                    local.close();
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
    pub(in crate::scheduler) fn request_origin(
        pid: SchedulerPid,
        lookup: Option<&SharedMailbox>,
    ) -> Option<usize> {
        let (scheduler, index) = LOCAL_WORKER.get()?;
        if scheduler != pid.scheduler || lookup.is_some_and(SharedMailbox::is_active_or_queued) {
            return None;
        }
        Some(index)
    }

    fn prepare(
        scheduler: &Scheduler,
        index: usize,
    ) -> impl FnOnce() -> Result<Self, String> + Send + 'static {
        let shared = scheduler.handle.shared.clone();
        let preemption = shared
            .observations
            .get(index)
            .map(|observer| observer.token.clone())
            .unwrap_or_default();
        let timer = scheduler._shared_timer.handle(index, preemption.clone());
        move || {
            let worker = Worker::new(
                shared,
                index,
                preemption,
                timer,
                crate::native::stack::check_worker_current,
            )?;
            LOCAL_WORKER.set(Some((worker.shared.identity, index)));
            Ok(Self {
                worker,
                next_peer: 1,
                _thread: std::marker::PhantomData,
            })
        }
    }

    /// Start peers in ascending order. After I/O returns, peers keep driving
    /// admitted work until the primary calls `close`, before joining the scope.
    pub fn spawn_peer<'scope, 'env: 'scope>(
        &mut self,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        supervisor: &SchedulerSupervisor,
        index: usize,
        run: impl FnOnce(&mut Self) -> Result<(), String> + Send + 'scope,
    ) -> Result<std::thread::ScopedJoinHandle<'scope, Result<(), String>>, String> {
        let shared = self.worker.shared.clone();
        if self.worker.index != 0
            || index != self.next_peer
            || index >= shared.config.workers
            || !Arc::ptr_eq(&shared, &supervisor.scheduler.handle.shared)
        {
            return Err("invalid local worker assignment".into());
        }
        let init = Self::prepare(&supervisor.scheduler, index);
        self.next_peer += 1;
        std::thread::Builder::new()
            .name(format!("wings-local-{index}"))
            .stack_size(THREAD_STACK)
            .spawn_scoped(scope, move || {
                let _exit = WorkerExit(shared.clone());
                // SAFETY: `shared` outlives `_gc_scope` in this peer thread closure.
                let _gc_scope =
                    unsafe { crate::latency::GcPauseScope::enter(&shared.latency.gc_pause) };
                let _reaper = crate::heap::ReaperScope::enter(&shared.hamt_reaper);
                let _cpu = shared
                    .lock_observations
                    .get(index)
                    .map(|observer| observer.cpu.begin());
                let mut peer = init()?;
                let result = run(&mut peer);
                shared.run_queues.changed.register(index);
                loop {
                    match peer.worker.turn(1) {
                        Turn::Progress => {}
                        Turn::Idle { .. } => {
                            peer.poll_io(IDLE_PARK_TIMEOUT, std::thread::park_timeout)
                        }
                        Turn::Closed => return result,
                    }
                }
            })
            .map_err(|error| format!("local worker startup: {error}"))
    }

    pub fn close(&self) {
        if !self.worker.shared.run_queues.closed.load(Ordering::Acquire) {
            self.worker.shared.close();
        }
    }

    /// Executes a pure-scalar direct handler inline on the local worker when the
    /// target actor is idle and has no queued messages, preserving resource
    /// admission, cancellation, and state commit semantics. Returns `None` if
    /// the request must fall back to the full asynchronous ingress path.
    pub fn try_request_direct_scalar(
        &mut self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Option<Result<(wings_abi::ValueType, i64), crate::RuntimeError>> {
        let shared = &self.worker.shared;
        if shared.run_queues.draining.load(Ordering::Acquire)
            || shared.run_queues.closed.load(Ordering::Acquire)
            || shared.identity != pid.scheduler
            || shared.trace.is_some()
            || shared.replies.request_trace_enabled()
            || !shared.observations.is_empty()
            || !shared.slice_observations.is_empty()
            || self.worker.pending_claim.is_some()
            || !self.worker.local.is_empty()
        {
            return None;
        }
        let meta = handler.fast_meta();
        let reply_type = meta.reply?;
        if !matches!(
            reply_type,
            wings_abi::ValueType::Int
                | wings_abi::ValueType::Float
                | wings_abi::ValueType::Bool
                | wings_abi::ValueType::Unit
                | wings_abi::ValueType::Pid
        ) {
            return None;
        }
        let slot = shared.fast_slots.get(pid.slot as usize)?;
        let index = self.worker.index;
        let fibers = &mut self.worker.fibers;
        let sampler = &mut self.worker.sampler;
        let slice_steps = shared.config.slice_steps;
        let mut to_requeue: Option<SharedMailbox> = None;
        let outcome = slot
            .with_mailbox(pid.generation, shared.fast_slot_contention(), |mailbox| {
                if let Err(error) = super::super::validate_scalar_module(
                    &mailbox.inner.module,
                    false,
                    handler,
                    arguments,
                ) {
                    return Some(Err(error));
                }
                let direct_entry = mailbox
                    .inner
                    .module
                    .inner
                    .direct_entries
                    .get(handler.index)
                    .copied()
                    .flatten()?;
                if mailbox
                    .inner
                    .module
                    .direct_uses_inline_effects(handler.index)
                    || !fibers.can_run_direct_parts(
                        &mailbox.inner.module,
                        None,
                        handler.index,
                        max_steps,
                        slice_steps,
                        false,
                    )
                {
                    return None;
                }
                if mailbox.is_stopping() || mailbox.is_retired() {
                    return None;
                }
                if mailbox
                    .inner
                    .active_or_queued
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return None;
                }
                let mut exec = mailbox.exec_lock();
                if exec.owner().is_some()
                    || exec.retired()
                    || exec.queued()
                    || !mailbox.owner_is_empty()
                    || !exec.has_clean_scalar_image()
                {
                    let requeue = mailbox.release_active_direct_owner();
                    if requeue {
                        exec.set_queued(true);
                        to_requeue = Some(mailbox.clone());
                    }
                    return None;
                }
                let Ok(prepared) = fibers.prepare_direct_parts(false, &mailbox.inner.account)
                else {
                    let requeue = mailbox.release_active_direct_owner();
                    if requeue {
                        exec.set_queued(true);
                        to_requeue = Some(mailbox.clone());
                    }
                    return None;
                };
                let sampled = sampler.sample().then(Instant::now);
                #[cfg(feature = "transfer-probe")]
                crate::stack_pool::probe::record_direct_run();
                let initial_budget = max_steps.min(slice_steps);
                let mut io = wings_abi::DirectScalarIo {
                    output: wings_abi::ScalarOutput::default(),
                    budget: initial_budget,
                    args_ptr: arguments.as_ptr(),
                };
                // SAFETY: `direct_entry` belongs to this actor's validated module, `arguments`
                // matches its scalar ABI signature, `exec` is held exclusively with a clean scalar
                // image, and `io` plus the cancellation atomic remain valid for the call.
                let status = unsafe {
                    wings_abi::call_direct_scalar_entry(
                        direct_entry,
                        exec.state,
                        arguments,
                        mailbox.inner.cancellation_word().as_atomic(),
                        &mut io,
                    )
                };
                if let Some(sampled) = sampled {
                    let elapsed = sampled.elapsed();
                    shared.run_queues.observe_slice(index, elapsed);
                    shared.latency.execution_slice.record(elapsed);
                    shared.handler_latency.record(
                        index,
                        &mailbox.inner.module,
                        handler.index,
                        elapsed,
                    );
                }
                prepared.release(fibers, &mailbox.inner.account);
                let ok = status == wings_abi::STATUS_OK
                    && (reply_type.accepts(io.output.reply)
                        || (reply_type == wings_abi::ValueType::Pid && io.output.reply >= 0));
                if ok {
                    exec.state = io.output.state;
                    exec.set_committed_state(Some(io.output.state));
                    exec.set_last_worker(Some(index));
                }
                let requeue = mailbox.release_active_direct_owner();
                if requeue {
                    exec.set_queued(true);
                    to_requeue = Some(mailbox.clone());
                }
                drop(exec);
                if ok {
                    shared.run_queues.add_completed(index, 1);
                    Some(Ok((reply_type, io.output.reply)))
                } else {
                    None
                }
            })
            .flatten();
        if let Some(mailbox) = to_requeue {
            shared.run_queues.push_and_wake(index, mailbox);
        }
        outcome
    }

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

    /// The worker's reply pipe must be installed and armed before a blocking poll.
    pub fn poll_io(&mut self, limit: Duration, poll: impl FnOnce(Duration)) {
        let worker = &self.worker;
        let queues = &worker.shared.run_queues;
        if limit.is_zero()
            || worker.pending_claim.is_some()
            || !worker.local.is_empty()
            || !queues.is_empty(worker.index)
        {
            return poll(Duration::ZERO);
        }
        let bit = 1u32 << worker.index;
        queues.changed.mark_parked(bit);
        // Pair with wake_bits after publishing the parked bit, including work
        // submitted by a pipelined request between drive() and this wait.
        let wait = if !queues.is_empty_seqcst(worker.index)
            || queues.ready_mask.load(Ordering::SeqCst) & (bit | WAKE_GLOBAL_BIT) != 0
            || queues.has_stealable(worker.index)
            || queues.closed.load(Ordering::SeqCst)
            || worker.shared.has_stealable_suspended()
            || worker.shared.hamt_reaper.has_pending_seqcst()
        {
            Duration::ZERO
        } else {
            queues.next_timer_wait(limit).unwrap_or_default()
        };
        poll(wait);
        queues.changed.clear_parked(bit);
    }
}
