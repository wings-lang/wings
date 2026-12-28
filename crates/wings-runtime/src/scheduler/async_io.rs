//! Asynchronous host capability I/O: submission, hub integration, and the
//! `EFFECT_ASYNC_HOSTCALL` effect entry point. Jobs run on the dedicated
//! driver pool; completion, timeout, and cancellation flow through the shared
//! request table exactly like `.ask` replies.

use super::requests::thread_request_hint;
use super::*;

impl SchedulerHandle {
    /// Configures the deployment-wide outbound TCP destination ceiling for `io.tcp`.
    ///
    /// Must be set explicitly before spawning any actor that requires `io.tcp`.
    /// The policy is immutable once set and remains fixed until process exit.
    pub fn set_outbound_tcp_policy(&self, policy: crate::OutboundTcpPolicy) -> Result<(), String> {
        self.shared.async_driver.set_outbound_tcp_policy(policy)
    }
}

#[cfg(test)]
#[test]
fn driver_rejection_rolls_back_staged_requests_without_a_callback() {
    use crate::tests::async_io::{BlockingEcho, completion_module};
    let limits = Resources {
        bytes: 64 << 20,
        processes: 8,
        messages: 8,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    handle.register_async_capability(Arc::new(BlockingEcho));
    handle.grant_default_capability("io.echo");
    let mut module = completion_module();
    Arc::get_mut(&mut module.inner)
        .unwrap()
        .manifest
        .capabilities
        .push(("io.echo".into(), true));
    let pid = handle.spawn(&module, limits).unwrap();
    let callback = module.handler("IoDone").unwrap();
    let guards: Vec<_> = (0..crate::AsyncDriverConfig::default().max_inflight)
        .map(|_| handle.shared.async_driver.admit_network().unwrap())
        .collect();
    let usage = || {
        [
            handle.snapshot(pid).unwrap().resources,
            tenant.used(),
            runtime.used(),
        ]
    };
    let submit = || {
        handle.submit_async_io(
            pid,
            &callback,
            "io.echo",
            b"payload",
            Duration::from_secs(10),
            1024,
        )
    };
    let reject = || {
        assert!(
            matches!(submit(), Err(crate::HostcallError::ResourceExhausted(reason))
            if reason.contains("driver inflight limit"))
        );
        assert!(handle.shared.requests.test_all_empty());
        assert!(handle.shared.requests.next_deadline().is_none());
        let metrics = handle.metrics();
        assert_eq!(
            (
                metrics.queued_messages,
                metrics.completed_messages,
                metrics.failed_messages
            ),
            (0, 0, 0)
        );
    };
    let before = usage();
    reject();
    let warm = usage();
    for (old, new) in before.iter().zip(warm) {
        assert_eq!((old.requests, old.messages), (new.requests, new.messages));
    }
    assert_eq!(before[0], warm[0]);
    for _ in 0..8 {
        reject();
        assert_eq!(usage(), warm);
    }
    drop(guards);
    submit().unwrap();
}

impl Shared {
    /// Queues an asynchronous host capability job on the driver pool and arms
    /// a real hub request so the owner actor receives a standard completion
    /// `(req, status, value)` through its `on reply` bridge handler. The
    /// shared request table provides timeout expiry and `req.cancel()`
    /// cancellation: both retire the slot, signal the per-request cancellation
    /// token so queued jobs skip execution and running cooperative jobs exit
    /// early, and discard any late driver completion without re-running the
    /// handler. Actor exit and deadlines remain enforced alongside per-request
    /// cancellation.
    pub(super) fn submit_async_io(
        self: &Arc<Self>,
        pid: SchedulerPid,
        submission: AsyncIoSubmission<'_>,
    ) -> Result<i64, crate::HostcallError> {
        let AsyncIoSubmission {
            callback_handler,
            capability,
            payload,
            timeout,
            max_steps,
            completion_ctx,
        } = submission;
        let (module, account, grant, cancellation) = {
            let state = self.lock();
            if state.closed {
                return Err(crate::HostcallError::Cancelled);
            }
            let Ok(actor) = state.actor(self.identity, pid) else {
                return Err(crate::HostcallError::ExecutionFailed(
                    "stale actor pid".into(),
                ));
            };
            if actor.mailbox.is_stopping() {
                return Err(crate::HostcallError::Cancelled);
            }
            (
                actor.module().clone(),
                actor.account().clone(),
                state.capability_grant(pid.slot).cloned(),
                actor.mailbox.inner.cancellation_token(),
            )
        };

        let handler_id = module.handler_by_index(callback_handler).map_err(|_| {
            crate::HostcallError::ExecutionFailed("invalid callback handler".into())
        })?;
        let valid_ctx = match (&handler_id.schema().context[..], completion_ctx.as_deref()) {
            ([], None) => true,
            (ctx_types, Some(ctx)) => crate::message_values::validate_context_payload(
                ctx_types,
                ctx.arguments.as_slice(),
                &ctx.bytes,
            )
            .is_ok(),
            _ => false,
        };
        if !handler_id.fast_meta().is_completion()
            || handler_id.schema().completion_reply() != Some(wings_abi::ValueType::BytesRef)
            || !valid_ctx
        {
            return Err(crate::HostcallError::ExecutionFailed(
                "async I/O callback must be a bytes completion handler with matching context"
                    .into(),
            ));
        }
        let event_handler = if capability == crate::TCP_LISTEN_CAPABILITY
            && payload.first() == Some(&crate::host::tcp_listen::OP_SUBSCRIBE)
        {
            let raw_name = payload.get(9..).filter(|s| !s.is_empty()).ok_or_else(|| {
                crate::HostcallError::ExecutionFailed(
                    "missing inbound TCP subscribe handler name".into(),
                )
            })?;
            let name = std::str::from_utf8(raw_name).map_err(|_| {
                crate::HostcallError::ExecutionFailed(
                    "invalid UTF-8 in inbound TCP subscribe handler name".into(),
                )
            })?;
            let target = module.handler(name).map_err(|_| {
                crate::HostcallError::ExecutionFailed(format!(
                    "unknown inbound TCP subscribe handler '{name}'"
                ))
            })?;
            let schema = target.schema();
            if schema.is_system()
                || schema.reply.is_some()
                || !matches!(
                    schema.parameters.as_slice(),
                    [(_, wings_abi::ValueType::BytesRef)]
                )
            {
                return Err(crate::HostcallError::ExecutionFailed(
                    "inbound TCP subscribe handler must be a one-way handler accepting a single bytes parameter".into(),
                ));
            }
            Some(target)
        } else {
            None
        };

        let io_denied = |error: crate::HostcallError| error;
        if payload.len() > crate::MAX_HOSTCALL_PAYLOAD_BYTES {
            return Err(io_denied(crate::HostcallError::PayloadTooLarge));
        }
        let Some(grant) = grant.filter(|grant| grant.allows(capability)) else {
            return Err(io_denied(crate::HostcallError::Unauthorized(
                capability.to_string(),
            )));
        };
        let Some(deadline) = self.clock.now().checked_add(timeout) else {
            return Err(io_denied(crate::HostcallError::Timeout));
        };
        let io_cancel = if capability == crate::TCP_IO_CAPABILITY {
            let sessions = grant
                .tcp
                .as_ref()
                .ok_or_else(|| crate::HostcallError::Unauthorized(capability.to_owned()))?;
            Some(requests::RequestCancel::Tcp(
                sessions.clone().prepare(&account, payload)?,
            ))
        } else if capability == crate::TCP_LISTEN_CAPABILITY {
            let sessions = grant
                .tcp_listen
                .as_ref()
                .ok_or_else(|| crate::HostcallError::Unauthorized(capability.to_owned()))?;
            let sink = event_handler.map(|target| -> crate::host::async_driver::EventSink {
                let shared = Arc::downgrade(self);
                Arc::new(move |frame: &[u8]| {
                    let shared = shared
                        .upgrade()
                        .ok_or(crate::RuntimeError::SchedulerClosed)?;
                    SchedulerHandle::new(shared).send_values(
                        pid,
                        &target,
                        &[MessageValue::Bytes(frame)],
                        max_steps,
                    )
                })
            });
            Some(requests::RequestCancel::Tcp(
                sessions
                    .clone()
                    .prepare_with_sink(&account, payload, sink)?,
            ))
        } else {
            match grant.ports.get(capability) {
                Some(port) => Some(
                    port.session
                        .request(&account)
                        .map(requests::RequestCancel::Port)
                        .map_err(crate::HostcallError::ResourceExhausted)?,
                ),
                None => Some(requests::RequestCancel::Async(
                    crate::CancellationToken::new_accounted(&account)
                        .map_err(crate::HostcallError::ResourceExhausted)?,
                )),
            }
        };
        let Some((req_index, req_gen)) = self.requests.claim_slot(thread_request_hint()) else {
            return Err(io_denied(crate::HostcallError::ResourceExhausted(
                "request table is full".into(),
            )));
        };
        let Some(request_capability) =
            wings_abi::encode_request_capability(self.identity, req_index as u32, req_gen)
        else {
            self.requests.abort_claim(req_index);
            return Err(io_denied(crate::HostcallError::ResourceExhausted(
                "request capability overflow".into(),
            )));
        };
        let Ok(request_charge) = account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        }) else {
            self.requests.abort_claim(req_index);
            return Err(io_denied(crate::HostcallError::ResourceExhausted(
                "request quota exhausted".into(),
            )));
        };
        let Ok(completion_charge) = account.reserve(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Envelope>() as u64
                + MessageArguments::overflow_bytes(handler_id.schema().parameters.len()),
            ..Resources::default()
        }) else {
            drop(request_charge);
            self.requests.abort_claim(req_index);
            return Err(io_denied(crate::HostcallError::ResourceExhausted(
                "completion quota exhausted".into(),
            )));
        };

        let pending = envelope::Pending {
            owner: pid,
            target: pid,
            capability: request_capability,
            deadline,
            created_ns: crate::latency::monotonic_ns(),
            outcome: None,
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: Some(envelope::Completion {
                io_cancel: io_cancel.clone(),
                owner_account: account.clone(),
                handler: handler_id.clone(),
                max_steps,
                charge: completion_charge,
                context: completion_ctx,
            }),
            _charge: request_charge,
        };
        self.requests.stage_claim(req_index, pending);

        let shared = Arc::clone(self);
        let completion_account = account.clone();
        let callback: crate::host::async_driver::AsyncCompletion =
            Box::new(move |_job_id, status, response| {
                let outcome = match wings_abi::StatusCode::try_from(status) {
                    Ok(wings_abi::StatusCode::Ok) => match response {
                        Some(response) => {
                            let (data, charge) = response.into_parts();
                            match crate::BytesReply::from_owned(&completion_account, data, charge) {
                                Ok(reply) => crate::RequestOutcome::ReplyBytes(reply),
                                Err(_) => crate::RequestOutcome::Failed,
                            }
                        }
                        None => crate::RequestOutcome::Failed,
                    },
                    Ok(wings_abi::StatusCode::Timeout) => crate::RequestOutcome::TimedOut,
                    Ok(wings_abi::StatusCode::Cancelled) => crate::RequestOutcome::Cancelled,
                    _ => crate::RequestOutcome::Failed,
                };
                shared.complete_async_io(req_index, req_gen, outcome);
            });
        let submitted = match io_cancel {
            Some(requests::RequestCancel::Tcp(request)) => request.submit(
                &self.async_driver,
                &account,
                deadline,
                grant.max_response_bytes(),
                payload,
                callback,
            ),
            other => self.async_driver.submit(
                crate::host::async_driver::AsyncJobRequest {
                    grant: &grant,
                    account: &account,
                    cancellation: match &other {
                        Some(requests::RequestCancel::Port(request)) => &request.token,
                        Some(requests::RequestCancel::Async(token)) => token,
                        _ => &cancellation,
                    },
                    timeout,
                    capability,
                    payload,
                },
                callback,
            ),
        };
        match submitted {
            Ok(_job_id) => {
                let (item, deadline_changed) = self.requests.finish_stage(req_index);
                let had_item = item.is_some();
                if let Some(item) = item {
                    self.deliver_ready_completion(None, item);
                }
                if deadline_changed || !had_item {
                    self.publish_next_deadline();
                }
                Ok(request_capability)
            }
            Err(error) => {
                // Never queued on the driver: no completion will ever arrive,
                // so retire the claim and refund both reservations.
                if let Some(pending) = self.requests.disarm_and_abort(req_index) {
                    drop(pending);
                }
                self.publish_next_deadline();
                Err(error)
            }
        }
    }

    /// Hands a finished driver job to the armed hub request. Slots retired by
    /// cancellation, timeout expiry, or owner exit — and slots already reused
    /// by a newer request — simply drop the outcome because the recorded
    /// generation no longer matches.
    pub(super) fn complete_async_io(
        self: &Arc<Self>,
        req_index: usize,
        req_gen: u64,
        outcome: crate::RequestOutcome,
    ) {
        let key = RequestKey {
            slot: req_index as u32,
            generation: req_gen,
        };
        let (item, deadline_changed) = self.requests.take_for_fast_delivery(key, outcome);
        if let Some(item) = item {
            self.deliver_ready_completion(None, item);
        }
        if deadline_changed {
            self.publish_next_deadline();
        }
    }

    pub(super) fn execute_async_hostcall(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
        max_steps: u64,
    ) -> (u32, i64) {
        let args = effect.arguments.as_slice();
        if args.len() != 2
            || effect.timeout_ms < 0
            || effect.timeout_ms > MAX_ASYNC_HOSTCALL_TIMEOUT_MS
            || !effect.bytes.valid(args, 0b11)
            || effect.bytes.string_mask != 0b01
        {
            return (wings_abi::STATUS_INVALID_CONTROL, 0);
        }
        let cap_raw = effect.bytes.segment_slice(0, args[0]);
        let payload = effect.bytes.segment_slice(1, args[1]);
        let Ok(capability) = std::str::from_utf8(cap_raw) else {
            return (wings_abi::STATUS_INVALID_STRING, 0);
        };
        let is_try = effect.operation.is_try;
        let timeout = Duration::from_millis(effect.timeout_ms as u64);
        match self.submit_async_io(
            pid,
            AsyncIoSubmission {
                callback_handler: effect.callback,
                capability,
                payload,
                timeout,
                max_steps,
                completion_ctx: effect.context,
            },
        ) {
            Ok(req_id) => (wings_abi::STATUS_OK, req_id),
            Err(crate::HostcallError::Cancelled) => (wings_abi::STATUS_CANCELLED, 0),
            Err(crate::HostcallError::ResourceExhausted(_)) => {
                if is_try {
                    (wings_abi::STATUS_OK, wings_abi::SUBMIT_REJECT_LOCAL_QUOTA)
                } else {
                    (wings_abi::STATUS_HEAP_EXHAUSTED, 0)
                }
            }
            Err(_) => {
                if is_try {
                    (wings_abi::STATUS_OK, wings_abi::SUBMIT_REJECT_OTHER)
                } else {
                    (wings_abi::STATUS_HOSTCALL_REJECTED, 0)
                }
            }
        }
    }
}

const MAX_ASYNC_HOSTCALL_TIMEOUT_MS: i64 = 86_400_000;

pub(super) struct AsyncIoSubmission<'a> {
    pub callback_handler: usize,
    pub capability: &'a str,
    pub payload: &'a [u8],
    pub timeout: Duration,
    pub max_steps: u64,
    pub completion_ctx: Option<Box<crate::message_values::CompletionContext>>,
}
