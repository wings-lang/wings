use super::*;

#[derive(Clone)]
pub struct SchedulerHandle {
    pub(super) shared: Arc<Shared>,
    pub(super) reply_shard: u8,
}

impl SchedulerPid {
    pub fn decode_peer(&self, cap: i64) -> Option<Self> {
        let (slot, generation) = wings_abi::decode_capability(self.scheduler, cap)?;
        Some(Self {
            scheduler: self.scheduler,
            slot: slot as u32,
            generation,
        })
    }
}

impl SchedulerHandle {
    pub(crate) fn register_port(&self, config: crate::port::PortConfig) -> Result<(), String> {
        self.shared.async_driver.register_port(config)
    }

    pub fn validate_capabilities(&self, module: &ScalarModule) -> Result<(), String> {
        self.shared.module_grant(module).map(drop)
    }

    pub(super) fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            reply_shard: 0,
        }
    }

    #[inline]
    pub fn register_async_capability(&self, capability: Arc<dyn crate::AsyncHostCapability>) {
        self.shared.async_driver.register(capability);
    }

    /// Queues `capability` on the async I/O driver and arms a hub request:
    /// the result arrives as a standard completion `(req, status, value)`
    /// message to the `on reply` bridge handler `callback`, which must accept
    /// `(req, int, bytes)` without context arguments. The returned id is an
    /// encoded request capability subject to the shared request-table
    /// deadline and `cancel` semantics: expiring or cancelling the request
    /// retires the slot and discards the driver's late completion. Every
    /// accepted submission completes exactly once, including jobs still
    /// queued at scheduler shutdown (completion `Cancelled`).
    ///
    /// `timeout` bounds the request from submission: hub maintenance expires
    /// overdue requests even when the driver job is still running, so
    /// completions never arrive later than `timeout`. The native job itself
    /// is not interruptible — cooperative capabilities observe the actor's
    /// cancellation token and deadline through their `HostcallContext`.
    pub fn submit_async_io(
        &self,
        pid: SchedulerPid,
        callback: &HandlerId,
        capability: &str,
        payload: &[u8],
        timeout: Duration,
        max_steps: u64,
    ) -> Result<i64, crate::HostcallError> {
        self.shared.submit_async_io(
            pid,
            callback.index,
            capability,
            payload,
            timeout,
            max_steps,
            None,
        )
    }

    pub fn worker_count(&self) -> usize {
        self.shared.config.workers
    }

    /// Enable selected external-request tracing after setup traffic is done.
    pub fn enable_request_trace(&self) {
        self.shared.replies.enable_request_trace();
    }

    pub fn request_trace_snapshot(&self) -> Option<crate::RequestTraceSnapshot> {
        self.shared.replies.request_trace_snapshot()
    }

    pub fn for_reactor_shard(&self, shard: u8) -> Result<Self, String> {
        if usize::from(shard) >= crate::MAX_REACTOR_SHARDS {
            return Err("reactor shard out of range".into());
        }
        Ok(Self {
            shared: self.shared.clone(),
            reply_shard: shard,
        })
    }

    pub fn set_reply_wake_fd_shard(&self, shard: usize, fd: i32) {
        self.shared.replies.set_reactor_wake_fd_shard(shard, fd);
    }

    /// Wakes a reactor shard through the refcount-guarded pipe path: the
    /// descriptor write provably completes before the pipe owner may close
    /// it, unlike a cached raw fd which can race teardown and land in a
    /// since-reused descriptor.
    #[cfg(unix)]
    pub fn notify_reactor_shard(&self, shard: usize) {
        self.shared.replies.notify_reactor_shard(shard);
    }

    #[cfg(unix)]
    pub fn ack_reply_wake_shard(&self, shard: usize) {
        self.shared.replies.ack_reactor_wake_shard(shard);
    }

    pub fn arm_reactor_wait(&self) -> bool {
        self.shared
            .replies
            .arm_reactor_wait(self.reply_shard as usize)
    }

    pub fn register_modules(&self, modules: &[ScalarModule]) -> Result<(), String> {
        if modules.is_empty() || modules.len() > wings_artifact::MAX_BUNDLE_ACTORS {
            return Err("scheduler module registry requires 1..=32 modules".into());
        }
        let bytes = std::mem::size_of_val(modules);
        let charge = self.shared.tenant.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(modules.len())
            .map_err(|error| error.to_string())?;
        if owned.capacity() != modules.len() {
            return Err("allocator changed scheduler module registry capacity".into());
        }
        owned.extend_from_slice(modules);
        let shared_mods: Arc<[ScalarModule]> = Arc::from(owned.into_boxed_slice());
        let mut state = self.shared.lock();
        if state.closed {
            return Err(crate::RuntimeError::SchedulerClosed.into());
        }
        *self
            .shared
            .registered_modules
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared_mods));
        state.modules = Some((shared_mods, charge));
        Ok(())
    }

    /// Configures per-actor-type heap and resource ceilings used by
    /// language-level `spawn` for `module`.
    pub fn set_actor_policy(
        &self,
        module: &ScalarModule,
        policy: ActorSpawnPolicy,
    ) -> Result<(), String> {
        module.validate_runtime(&self.shared.tenant)?;
        if let Some(records) = policy.heap_records {
            if !(1..=crate::heap::MAX_RECORDS).contains(&records) {
                return Err(format!(
                    "actor policy heap_records requires 1..={}",
                    crate::heap::MAX_RECORDS
                ));
            }
        }
        let mut policies = self
            .shared
            .actor_policies
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, slot)) = policies
            .iter_mut()
            .find(|(existing, _)| Arc::ptr_eq(&existing.inner, &module.inner))
        {
            *slot = policy;
        } else {
            policies.push((module.clone(), policy));
        }
        Ok(())
    }

    pub fn take_slice_sample(&self, worker: usize) -> Result<Option<SchedulerSliceSample>, String> {
        if worker >= self.shared.config.workers {
            return Err(crate::RuntimeError::WorkerIndexOutOfRange.into());
        }
        Ok(self
            .shared
            .slice_observations
            .get(worker)
            .and_then(slices::WorkerSliceObservation::take))
    }

    pub fn slice_statistics(
        &self,
        worker: usize,
    ) -> Result<Option<SchedulerSliceStatistics>, String> {
        if worker >= self.shared.config.workers {
            return Err(crate::RuntimeError::WorkerIndexOutOfRange.into());
        }
        Ok(self
            .shared
            .slice_observations
            .get(worker)
            .map(slices::WorkerSliceObservation::statistics))
    }

    pub fn lock_statistics(
        &self,
        worker: usize,
    ) -> Result<Option<SchedulerLockStatistics>, String> {
        if worker >= self.shared.config.workers {
            return Err(crate::RuntimeError::WorkerIndexOutOfRange.into());
        }
        Ok(self
            .shared
            .lock_observations
            .get(worker)
            .map(locks::WorkerLockObservation::snapshot))
    }

    pub fn contention_statistics(&self) -> Option<SchedulerContentionStatistics> {
        self.shared
            .contention_observation
            .as_deref()
            .map(locks::LockContentionObservation::snapshot)
    }

    pub fn take_yield_sample(&self, worker: usize) -> Result<Option<SchedulerYieldSample>, String> {
        if worker >= self.shared.config.workers {
            return Err(crate::RuntimeError::WorkerIndexOutOfRange.into());
        }
        Ok(self
            .shared
            .observations
            .get(worker)
            .and_then(yields::WorkerObservation::take))
    }

    pub fn yield_statistics(
        &self,
        worker: usize,
    ) -> Result<Option<SchedulerYieldStatistics>, String> {
        if worker >= self.shared.config.workers {
            return Err(crate::RuntimeError::WorkerIndexOutOfRange.into());
        }
        Ok(self
            .shared
            .observations
            .get(worker)
            .map(yields::WorkerObservation::statistics))
    }

    pub fn spawn(&self, module: &ScalarModule, limits: Resources) -> Result<SchedulerPid, String> {
        self.spawn_with_options(module, limits, None, None, None)
    }

    pub fn spawn_with_heap(
        &self,
        module: &ScalarModule,
        limits: Resources,
        records: usize,
    ) -> Result<SchedulerPid, String> {
        self.spawn_with_options(module, limits, Some(records), None, None)
    }

    pub fn spawn_with_heap_in_pool(
        &self,
        module: &ScalarModule,
        limits: Resources,
        records: usize,
        pool: &StackPool,
    ) -> Result<SchedulerPid, String> {
        self.spawn_with_options(module, limits, Some(records), Some(pool), None)
    }

    pub(super) fn spawn_with_options(
        &self,
        module: &ScalarModule,
        limits: Resources,
        heap_records: Option<usize>,
        pool: Option<&StackPool>,
        termination: Option<supervisor::ExitPublisher>,
    ) -> Result<SchedulerPid, String> {
        self.shared
            .spawn_actor(module, limits, heap_records, pool, termination)
            .map(|(pid, _)| pid)
    }
}

impl SchedulerHandle {
    pub(super) fn send_scalar(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<(), String> {
        if !self.shared.run_queues.closed.load(Ordering::Acquire)
            && self.shared.identity == pid.scheduler
        {
            let fast_outcome = self
                .shared
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(
                        pid.generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| {
                            if let Err(error) = validate_scalar_module(
                                &mailbox.inner.module,
                                false,
                                handler,
                                arguments,
                            ) {
                                return Some(Err(error));
                            }
                            let meta = handler.fast_meta();
                            if meta.reply.is_some() {
                                return Some(
                                    Err(crate::RuntimeError::OneWayHandlerRequired.into()),
                                );
                            }
                            let charge_bytes = match mailbox.inner.account.reserve_envelope_raw(
                                std::mem::size_of::<Envelope>() as u64
                                    + MessageArguments::overflow_bytes(arguments.len()),
                            ) {
                                Ok(bytes) => bytes,
                                Err(error) => return Some(Err(String::from(error))),
                            };
                            let message = match Envelope::from_parts(
                                handler.index as u16,
                                meta.fast_scalar(),
                                arguments,
                                max_steps,
                                None,
                                Reply::NONE,
                                charge_bytes,
                                true,
                                false,
                            ) {
                                Ok(message) => message,
                                Err(error) => {
                                    mailbox.inner.account.release_envelope_raw(
                                        u64::from(charge_bytes),
                                        1,
                                        false,
                                    );
                                    return Some(Err(String::from(error)));
                                }
                            };
                            match mailbox.try_push_fast(&self.shared.run_queues.closed, message) {
                                Ok(true) => Some(Ok(None)),
                                Ok(false) => Some(Ok(Some(mailbox.clone()))),
                                Err(FastPushError::ResourceExhausted) => {
                                    Some(Err(crate::RuntimeError::ResourceExhausted(
                                        mailbox.inner.account.level(),
                                    )
                                    .into()))
                                }
                                Err(FastPushError::ClosedOrStopped) => None,
                            }
                        },
                    )
                })
                .flatten();
            if let Some(result) = fast_outcome {
                let to_enqueue = result?;
                if let Some(mailbox) = to_enqueue {
                    self.shared.run_queues.enqueue_fast_pushed(mailbox);
                }
                return Ok(());
            }
        }
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        validate_scalar(actor, handler, arguments)?;
        if handler.fast_meta().reply.is_some() {
            return Err(crate::RuntimeError::OneWayHandlerRequired.into());
        }
        let message = envelope_precopied(actor, handler, arguments, max_steps, Reply::NONE)?;
        actor.mailbox.push(message)?;
        let wake = state.enqueue(pid);
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        Ok(())
    }

    pub(super) fn request_scalar(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        deadline: Instant,
        forward: Option<&HandlerId>,
    ) -> Result<IngressRequest, String> {
        if !self.shared.run_queues.closed.load(Ordering::Acquire)
            && self.shared.identity == pid.scheduler
        {
            let fast_outcome = self
                .shared
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(
                        pid.generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| {
                            if let Err(error) = validate_scalar_module(
                                &mailbox.inner.module,
                                false,
                                handler,
                                arguments,
                            ) {
                                return Some(Err(error));
                            }
                            let meta = handler.fast_meta();
                            let Some(reply) = meta.reply.filter(|_| meta.has_supported_reply())
                            else {
                                return Some(Err(
                                    "request requires a scalar, Pid, IntList, Bytes, String or Record reply".into(),
                                ));
                            };
                            let (charge_bytes, request_charge) = match mailbox
                                .inner
                                .account
                                .reserve_request_envelope_raw(
                                    std::mem::size_of::<Envelope>() as u64
                                        + MessageArguments::overflow_bytes(arguments.len()),
                                ) {
                                Ok(charges) => charges,
                                Err(error) => return Some(Err(String::from(error))),
                            };
                            let forward = forward.filter(|_| !self.shared.replies.request_trace_enabled());
                            let (request, publisher) = match self.shared.replies.start_on(
                                deadline,
                                &mailbox.inner.account,
                                reply,
                                self.reply_shard,
                                Some(request_charge),
                                forward.map(|target| (target, max_steps)),
                            ) {
                                Ok(pair) => pair,
                                Err(error) => {
                                    mailbox.inner.account.release_envelope_raw(
                                        u64::from(charge_bytes),
                                        1,
                                        false,
                                    );
                                    return Some(Err(error));
                                }
                            };
                            self.shared
                                .replies
                                .select_request_trace(&request, arguments);
                            let mut reply_handle = Reply::external(publisher);
                            if forward.is_some() {
                                reply_handle.mark_lookup();
                            }
                            let message = match Envelope::from_parts(
                                handler.index as u16,
                                meta.fast_scalar(),
                                arguments,
                                max_steps,
                                None,
                                reply_handle,
                                charge_bytes,
                                true,
                                false,
                            ) {
                                Ok(message) => message,
                                Err(error) => {
                                    reply_handle.abandon_external(&self.shared.replies);
                                    mailbox.inner.account.release_envelope_raw(
                                        u64::from(charge_bytes),
                                        1,
                                        false,
                                    );
                                    return Some(Err(String::from(error)));
                                }
                            };
                            match mailbox.try_push_fast(&self.shared.run_queues.closed, message) {
                                Ok(true) => {
                                    self.shared.replies.trace_request_phase(
                                        &request,
                                        crate::request_trace::PHASE_MAILBOX_PUBLISH,
                                        None,
                                        1,
                                    );
                                    self.shared.replies.trace_request_phase(
                                        &request,
                                        crate::request_trace::PHASE_READY_NOOP,
                                        None,
                                        1,
                                    );
                                    Some(Ok((request, None)))
                                }
                                Ok(false) => {
                                    self.shared.replies.trace_request_phase(
                                        &request,
                                        crate::request_trace::PHASE_MAILBOX_PUBLISH,
                                        None,
                                        0,
                                    );
                                    Some(Ok((request, Some(mailbox.clone()))))
                                }
                                Err(FastPushError::ResourceExhausted) => Some(Err(
                                    crate::RuntimeError::ResourceExhausted(
                                        mailbox.inner.account.level(),
                                    )
                                    .into(),
                                )),
                                Err(FastPushError::ClosedOrStopped) => None,
                            }
                        },
                    )
                })
                .flatten();
            if let Some(result) = fast_outcome {
                let (request, to_enqueue) = result?;
                if let Some(mailbox) = to_enqueue {
                    self.shared.run_queues.enqueue_request_pushed(mailbox, None);
                    self.shared.replies.trace_request_phase(
                        &request,
                        crate::request_trace::PHASE_READY_ENQUEUE,
                        None,
                        0,
                    );
                }
                self.shared.replies.trace_request_phase(
                    &request,
                    crate::request_trace::PHASE_SEND_RETURN,
                    None,
                    0,
                );
                return Ok(request);
            }
        }
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        validate_scalar(actor, handler, arguments)?;
        let meta = handler.fast_meta();
        let Some(reply) = meta.reply.filter(|_| meta.has_supported_reply()) else {
            return Err(
                "request requires a scalar, Pid, IntList, Bytes, String or Record reply".into(),
            );
        };
        let mut message = envelope_precopied(actor, handler, arguments, max_steps, Reply::NONE)?;
        let (request, publisher) = match self.shared.replies.start_on(
            deadline,
            actor.account(),
            reply,
            self.reply_shard,
            None,
            None,
        ) {
            Ok(pair) => pair,
            Err(error) => {
                message.discard(actor.account(), &self.shared.replies);
                return Err(error);
            }
        };
        message.reply = Reply::external(publisher);
        self.shared
            .replies
            .select_request_trace(&request, arguments);
        actor.mailbox.push(message)?;
        self.shared.replies.trace_request_phase(
            &request,
            crate::request_trace::PHASE_MAILBOX_PUBLISH,
            None,
            0,
        );
        let wake = state.enqueue(pid);
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        self.shared.replies.trace_request_phase(
            &request,
            crate::request_trace::PHASE_SEND_RETURN,
            None,
            0,
        );
        Ok(request)
    }
}
