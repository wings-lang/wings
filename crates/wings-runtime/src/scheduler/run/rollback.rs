use super::*;

pub(super) fn rollback_failed_start(shared: &Shared, index: usize, claim: Claim) {
    let pid = claim.mailbox.inner.pid();
    let mut state = shared.worker_lock(index, LockPhase::Start);
    shared.run_queues.dec_active(index);
    let closed = state.closed;
    let Ok(actor) = state.actor_mut(shared.identity, pid) else {
        claim
            .message
            .discard(&claim.mailbox.inner.account, &shared.replies);
        drop(claim.mailbox);
        let wake = state.maintain(shared.identity);
        drop(state);
        wake.fire(&shared.run_queues.changed);
        return;
    };
    // A permanently failed process image can never start again — every fiber
    // preparation path rejects it — so retrying the claim would loop forever.
    // Retire the actor like any other failed execution instead of re-enqueue.
    let image_failed = claim.image.is_failed();
    actor.mailbox.restore(claim.message);
    {
        let mut exec = actor.mailbox.exec_lock();
        exec.set_owner(None);
        exec.put_claimed_image(claim.image);
    }
    let mut closed_termination = if closed {
        state.take_termination(pid.slot)
    } else {
        None
    };
    let failed = state
        .actor(shared.identity, pid)
        .map_or(true, |actor| actor.mailbox.is_stopping())
        || closed
        || image_failed;
    let detached = failed
        .then(|| shared.fast_slots[pid.slot as usize].detach())
        .flatten();
    let exit_reason = if closed {
        i64::from(wings_abi::STATUS_CANCELLED)
    } else if state.sup_tree.take_escalating(pid) {
        i64::from(wings_abi::STATUS_FAILED)
    } else {
        0
    };
    let retired = if failed {
        state.retire_with_reason(shared.identity, pid, exit_reason)
    } else {
        None
    };
    let wake = state
        .finish_enqueue(pid, failed)
        .combine(state.maintain(shared.identity));
    drop(state);
    if let Some(detached) = detached {
        detached.reclaim(shared.fast_slot_contention());
    }
    if let Some(retired) = retired {
        let sup_cleanup = shared.cleanup_retired_actor(pid, retired);
        shared.process_supervisor_cleanup(sup_cleanup);
    }
    drop(claim.mailbox);
    if let Some(mut publisher) = closed_termination.take() {
        publisher.set(SchedulerTermination::Closed);
    }
    wake.fire(&shared.run_queues.changed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::envelope::{Completion, Pending, RequestKey};
    use std::time::{Duration, Instant};
    use wings_abi::{HandlerKind, ScalarContext, ScalarOutput, ValueType};
    use wings_artifact::Handler;

    unsafe extern "C" fn record_completion(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        // SAFETY: Reply completion handlers receive `(id, status, value)`.
        let (status, value) = unsafe { (*arguments.add(1), *arguments.add(2)) };
        // SAFETY: Runtime invokes entry with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state: status * 1000 + value,
                reply: 0,
            };
        }
        wings_abi::STATUS_OK
    }

    fn module_with_completion() -> ScalarModule {
        let mut module = crate::tests::module();
        let data = Arc::get_mut(&mut module.inner).unwrap();
        data.manifest.handlers.push(Handler {
            public: false,
            source_line: None,
            name: "Done".into(),
            kind: HandlerKind::Reply,
            parameters: vec![
                ("id".into(), ValueType::RequestId),
                ("status".into(), ValueType::Int),
                ("value".into(), ValueType::Int),
            ],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: Some(ValueType::Int),
        });
        let mut entries = data.entries.to_vec();
        entries.push(record_completion);
        data.entries = entries.into_boxed_slice();
        data.manifest.validate().unwrap();
        module
    }

    fn activate_and_wait_idle(handle: &SchedulerHandle, pid: SchedulerPid, get: &HandlerId) {
        let mut warmup = handle
            .request(pid, get, &[], 64, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            warmup.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(0))
        );
        drop(warmup);
        let idle_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = handle.snapshot(pid).unwrap();
            if snap.owner.is_none() && snap.queued == 0 {
                break;
            }
            assert!(Instant::now() < idle_deadline, "actor did not become idle");
            std::thread::yield_now();
        }
    }

    fn register_language_deferred(
        handle: &SchedulerHandle,
        caller: SchedulerPid,
        caller_account: &ResourceAccount,
        owner: SchedulerPid,
        owner_account: &ResourceAccount,
        done: &HandlerId,
    ) -> i64 {
        let (slot_idx, generation) = handle.shared.requests.claim_slot(0).unwrap();
        let key = RequestKey {
            slot: slot_idx as u32,
            generation,
        };
        let capability =
            wings_abi::encode_request_capability(handle.shared.identity, key.slot, generation)
                .unwrap();
        let pending = Pending {
            owner: caller,
            target: owner,
            capability,
            deadline: Instant::now() + Duration::from_secs(30),
            created_ns: 0,
            outcome: None,
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: Some(Completion {
                io_cancel: None,
                owner_account: caller_account.clone(),
                handler: done.clone(),
                max_steps: 64,
                charge: caller_account
                    .reserve(Resources {
                        messages: 1,
                        bytes: std::mem::size_of::<Envelope>() as u64,
                        ..Resources::default()
                    })
                    .unwrap(),
                context: None,
            }),
            _charge: caller_account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap(),
        };
        handle.shared.requests.stage_claim(slot_idx, pending);
        let (cap, cancel) = handle
            .shared
            .deferred_replies
            .insert(owner, owner_account, Reply::language(key), ValueType::Int)
            .unwrap();
        assert!(handle.shared.requests.attach_deferred(key, cancel));
        assert!(handle.shared.requests.finish_stage(slot_idx).0.is_none());
        cap
    }

    #[test]
    fn rollback_failed_start_retire_fails_pending_deferred_replies() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 8,
            messages: 16,
            requests: 16,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 4,
                requests: 8,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = module_with_completion();
        let get = module.handler("Get").unwrap();
        let done = module.handler("Done").unwrap();
        let caller = handle.spawn(&module, limits).unwrap();
        let owner = handle.spawn(&module, limits).unwrap();
        activate_and_wait_idle(&handle, caller, &get);
        activate_and_wait_idle(&handle, owner, &get);

        let (caller_account, owner_mailbox) = {
            let state = handle.shared.lock();
            let caller_acc = state
                .actor(handle.shared.identity, caller)
                .unwrap()
                .account()
                .clone();
            let owner_mb = (*state.actor(handle.shared.identity, owner).unwrap().mailbox).clone();
            (caller_acc, owner_mb)
        };
        let owner_account = owner_mailbox.inner.account.clone();

        // Register both an external ingress request and a language `ask`
        // deferred reply owned by `owner`, each with a long 30s deadline.
        let (mut ext_req, publisher) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &owner_account,
                ValueType::Int,
            )
            .unwrap();
        let ext_reply = Reply::external(publisher);
        let (slot, generation) = ext_reply.external_parts().unwrap();
        let (ext_cap, ext_cancel) = handle
            .shared
            .deferred_replies
            .insert(owner, &owner_account, ext_reply, ValueType::Int)
            .unwrap();
        assert!(
            handle
                .shared
                .replies
                .attach_deferred(slot, generation, ext_cancel)
        );
        let lang_cap = register_language_deferred(
            &handle,
            caller,
            &caller_account,
            owner,
            &owner_account,
            &done,
        );
        assert_eq!(handle.shared.deferred_replies.pending_count(), 2);

        // Simulate a worker claim whose process image permanently failed during start.
        let mut image = {
            let mut exec = owner_mailbox.exec_lock();
            exec.set_owner(Some(0));
            exec.take_claimed_image(
                &owner_account,
                &module,
                owner_mailbox.inner.heap_records(),
                owner_mailbox.inner.shared.transfer_budget,
            )
            .expect("idle actor has image")
        };
        image.failed = true;
        handle.shared.run_queues.inc_active(0);
        owner_account
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
            .unwrap();
        owner_mailbox
            .push(Envelope::inline_send(&get, &[], 64))
            .unwrap();
        let message = owner_mailbox.pop_for_claim();
        let claim = Claim {
            image,
            message,
            mailbox: owner_mailbox.clone(),
        };

        rollback_failed_start(&handle.shared, 0, claim);

        // Both callers observe failure immediately without waiting for the 30s deadline.
        assert_eq!(ext_req.try_take().unwrap(), Some(RequestOutcome::Failed));
        let mut caller_check = handle
            .request(caller, &get, &[], 64, Duration::from_secs(5))
            .unwrap();
        // Wait until `caller` has processed the `Done(id, status=3, 0)` completion.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if caller_check.wait(Duration::from_secs(5)).unwrap()
                == Some(RequestOutcome::Reply(3000))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "language ask completion not delivered"
            );
            std::thread::yield_now();
            caller_check = handle
                .request(caller, &get, &[], 64, Duration::from_secs(5))
                .unwrap();
        }
        assert_eq!(handle.shared.deferred_replies.pending_count(), 0);
        assert!(handle.snapshot(owner).is_err());

        // Late `reply()` calls must be no-ops and never double-refund or re-deliver.
        for cap in [ext_cap, lang_cap] {
            assert_eq!(
                handle.shared.complete_deferred_reply(
                    owner,
                    &owner_mailbox,
                    None,
                    cap,
                    crate::scheduler::deferred_replies::DeferredReplyPayload {
                        arguments: &[42],
                        lists: crate::message_values::ListPayload::default(),
                        bytes: crate::message_values::BytePayload::default(),
                        record: None,
                    },
                ),
                (wings_abi::STATUS_OK, 0)
            );
        }

        // `drain()` must not block on the retired owner's deferred replies.
        let report = handle.drain(Duration::from_secs(2));
        assert!(report.drained, "expected drained report, got {report:?}");
        assert_eq!(report.remaining_deferred_replies, 0);
        assert_eq!(report.remaining_requests, 0);

        drop((
            caller_check,
            ext_req,
            caller_account,
            owner_mailbox,
            owner_account,
            handle,
            scheduler,
            module,
            tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn rollback_failed_start_requeue_keeps_deferred_replies_usable() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 8,
            messages: 16,
            requests: 16,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 4,
                requests: 8,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = module_with_completion();
        let get = module.handler("Get").unwrap();
        let done = module.handler("Done").unwrap();
        let caller = handle.spawn(&module, limits).unwrap();
        let owner = handle.spawn(&module, limits).unwrap();
        activate_and_wait_idle(&handle, caller, &get);
        activate_and_wait_idle(&handle, owner, &get);

        let (caller_account, owner_mailbox) = {
            let state = handle.shared.lock();
            let caller_acc = state
                .actor(handle.shared.identity, caller)
                .unwrap()
                .account()
                .clone();
            let owner_mb = (*state.actor(handle.shared.identity, owner).unwrap().mailbox).clone();
            (caller_acc, owner_mb)
        };
        let owner_account = owner_mailbox.inner.account.clone();

        let (mut ext_req, publisher) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(30),
                &owner_account,
                ValueType::Int,
            )
            .unwrap();
        let ext_reply = Reply::external(publisher);
        let (slot, generation) = ext_reply.external_parts().unwrap();
        let (ext_cap, ext_cancel) = handle
            .shared
            .deferred_replies
            .insert(owner, &owner_account, ext_reply, ValueType::Int)
            .unwrap();
        assert!(
            handle
                .shared
                .replies
                .attach_deferred(slot, generation, ext_cancel)
        );
        let lang_cap = register_language_deferred(
            &handle,
            caller,
            &caller_account,
            owner,
            &owner_account,
            &done,
        );

        // Simulate a transient start failure (`image.failed == false`) that
        // re-enqueues the actor without retiring it.
        let image = {
            let mut exec = owner_mailbox.exec_lock();
            exec.set_owner(Some(0));
            exec.take_claimed_image(
                &owner_account,
                &module,
                owner_mailbox.inner.heap_records(),
                owner_mailbox.inner.shared.transfer_budget,
            )
            .expect("idle actor has image")
        };
        handle.shared.run_queues.inc_active(0);
        owner_account
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
            .unwrap();
        owner_mailbox
            .push(Envelope::inline_send(&get, &[], 64))
            .unwrap();
        let message = owner_mailbox.pop_for_claim();
        let claim = Claim {
            image,
            message,
            mailbox: owner_mailbox.clone(),
        };

        rollback_failed_start(&handle.shared, 0, claim);

        // Owner stays alive and both deferred handles remain pending and usable.
        assert!(handle.snapshot(owner).is_ok());
        assert_eq!(handle.shared.deferred_replies.pending_count(), 2);
        assert_eq!(ext_req.try_take().unwrap(), None);

        assert_eq!(
            handle.shared.complete_deferred_reply(
                owner,
                &owner_mailbox,
                None,
                ext_cap,
                crate::scheduler::deferred_replies::DeferredReplyPayload {
                    arguments: &[77],
                    lists: crate::message_values::ListPayload::default(),
                    bytes: crate::message_values::BytePayload::default(),
                    record: None,
                },
            ),
            (wings_abi::STATUS_OK, 1)
        );
        assert_eq!(ext_req.try_take().unwrap(), Some(RequestOutcome::Reply(77)));
        assert_eq!(
            handle.shared.complete_deferred_reply(
                owner,
                &owner_mailbox,
                None,
                lang_cap,
                crate::scheduler::deferred_replies::DeferredReplyPayload {
                    arguments: &[55],
                    lists: crate::message_values::ListPayload::default(),
                    bytes: crate::message_values::BytePayload::default(),
                    record: None,
                },
            ),
            (wings_abi::STATUS_OK, 1)
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut check = handle
                .request(caller, &get, &[], 64, Duration::from_secs(5))
                .unwrap();
            if check.wait(Duration::from_secs(5)).unwrap() == Some(RequestOutcome::Reply(55)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "requeued deferred reply not delivered"
            );
            std::thread::yield_now();
        }
        assert_eq!(handle.shared.deferred_replies.pending_count(), 0);

        let report = handle.drain(Duration::from_secs(2));
        assert!(report.drained, "expected drained report, got {report:?}");

        drop((
            ext_req,
            caller_account,
            owner_mailbox,
            owner_account,
            handle,
            scheduler,
            module,
            tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }
}
