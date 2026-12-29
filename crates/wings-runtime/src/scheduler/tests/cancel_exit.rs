//! P1.2 tests: cancelling or stopping a suspended task releases task, envelope,
//! and request reservations exactly once, while messages already sent to another
//! actor remain charged to the receiver until processed.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

#[test]
fn suspended_task_cancel_or_actor_exit_releases_own_tickets_while_receiver_keeps_sent_message() {
    static RECEIVER_BLOCKED: AtomicBool = AtomicBool::new(false);
    static RECEIVER_RELEASE: AtomicBool = AtomicBool::new(false);
    static RECEIVER_DELIVERED: AtomicUsize = AtomicUsize::new(0);
    static SENDER_SENT_AND_YIELDING: AtomicBool = AtomicBool::new(false);

    struct ResetOnDrop;
    impl Drop for ResetOnDrop {
        fn drop(&mut self) {
            RECEIVER_RELEASE.store(true, Ordering::Release);
        }
    }

    unsafe extern "C" fn hold_receiver(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        RECEIVER_BLOCKED.store(true, Ordering::Release);
        while !RECEIVER_RELEASE.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput { state, reply: 1 };
        }
        wings_abi::STATUS_OK
    }

    unsafe extern "C" fn count_delivered(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        RECEIVER_DELIVERED.fetch_add(1, Ordering::AcqRel);
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state: state + 1,
                reply: 0,
            };
        }
        wings_abi::STATUS_OK
    }

    unsafe extern "C" fn send_then_suspend(
        _state: i64,
        a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return wings_abi::STATUS_INVALID_CONTROL;
        };
        let req = wings_abi::EffectRequest {
            operation: wings_abi::EFFECT_SEND,
            handler: 1, // CountDelivered
            target: a0,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut out = 0i64;
        // SAFETY: `effect_call` came from `context`; `req` (count 0) and `out` are valid on stack.
        let status = unsafe { effect_call(context, &req, &mut out) };
        if status != wings_abi::STATUS_OK {
            return status;
        }
        SENDER_SENT_AND_YIELDING.store(true, Ordering::Release);
        // SAFETY: `context` remains valid and exclusively owned by this active handler.
        let Some(slow_path) = (unsafe { (*context).slow_path }) else {
            return wings_abi::STATUS_INVALID_CONTROL;
        };
        // Repeatedly exhaust slice and suspend via slow_path until cancelled or budget exhausted.
        loop {
            // SAFETY: Scheduler populates `context.control` with a live `AtomicU32` control word.
            let flags = unsafe { &*(*context).control }.load(Ordering::Acquire);
            if (flags & wings_abi::CONTROL_CANCELLED) != 0 {
                return wings_abi::STATUS_CANCELLED;
            }
            // SAFETY: `context` remains valid and exclusively owned by this active handler.
            if unsafe { (*context).remaining_steps } == 0 {
                return wings_abi::STATUS_BUDGET_EXHAUSTED;
            }
            // SAFETY: `context` remains valid and exclusively owned by this active handler.
            unsafe {
                (*context).remaining_steps -= 1;
                (*context).slice_remaining = 0;
            }
            // SAFETY: `slow_path` came from `context` and accepts the same valid `ScalarContext`.
            let s = unsafe { slow_path(context) };
            if s != wings_abi::STATUS_OK {
                return s;
            }
            std::thread::yield_now();
        }
    }

    let h = |name: &str, kind, params: &[(&str, ValueType)], reply| Handler {
        public: true,
        source_line: None,
        name: name.into(),
        kind,
        parameters: params.iter().map(|(n, t)| ((*n).into(), *t)).collect(),
        reply,
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    };
    let manifest = Manifest {
        schemas: wings_abi::TypeSchemas::default(),
        init_parameters: Vec::new(),
        init_source_parameters: None,
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "CancelExitActor".into(),
        state: ValueType::Int,
        handlers: vec![
            h(
                "Hold",
                wings_abi::HandlerKind::Request,
                &[],
                Some(ValueType::Int),
            ),
            h("CountDelivered", wings_abi::HandlerKind::Message, &[], None),
            h(
                "SendAndSuspend",
                wings_abi::HandlerKind::Request,
                &[("target", ValueType::Int)],
                Some(ValueType::Int),
            ),
        ],
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    let custom_module = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: entry,
            entries: vec![
                hold_receiver as wings_abi::ScalarEntry,
                count_delivered as wings_abi::ScalarEntry,
                send_then_suspend as wings_abi::ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };
    let hold_h = custom_module.handler("Hold").unwrap();
    let send_suspend_h = custom_module.handler("SendAndSuspend").unwrap();

    for stop_sender in [false, true] {
        RECEIVER_BLOCKED.store(false, Ordering::Release);
        RECEIVER_RELEASE.store(false, Ordering::Release);
        RECEIVER_DELIVERED.store(0, Ordering::Release);
        SENDER_SENT_AND_YIELDING.store(false, Ordering::Release);

        let limits = Resources {
            bytes: 32 << 20,
            processes: 8,
            messages: 16,
            requests: 8,
        };
        let root = ResourceAccount::runtime(limits);
        let tenant = root.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 4,
                requests: 4,
                slice_steps: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let _guard = ResetOnDrop;
        let sender = handle.spawn(&custom_module, limits).unwrap();
        let receiver = handle.spawn(&custom_module, limits).unwrap();
        let (sender_account, receiver_account, receiver_cap) = {
            let state = handle.shared.lock();
            let s_acc = state
                .actor(handle.shared.identity, sender)
                .unwrap()
                .account()
                .clone();
            let r_actor = state.actor(handle.shared.identity, receiver).unwrap();
            (s_acc, r_actor.account().clone(), r_actor.capability())
        };

        // 1. Block receiver on Hold so the subsequent sent message stays queued in receiver.
        let mut hold_req = handle
            .request(receiver, &hold_h, &[], 64, Duration::from_secs(5))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !RECEIVER_BLOCKED.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "receiver did not enter Hold");
            std::thread::yield_now();
        }

        // 2. Ask sender to send a message to receiver and then suspend repeatedly.
        let mut sender_req = handle
            .request(
                sender,
                &send_suspend_h,
                &[receiver_cap],
                u64::MAX,
                Duration::from_secs(5),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !SENDER_SENT_AND_YIELDING.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "sender did not send and reach suspension point"
            );
            std::thread::yield_now();
        }
        // Wait until the message sent by sender is queued in receiver's mailbox.
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.snapshot(receiver).unwrap().queued < 1 {
            assert!(
                Instant::now() < deadline,
                "sent message not queued on receiver"
            );
            std::thread::yield_now();
        }

        // 3. Trigger either request cancellation or actor exit while sender is suspended.
        if stop_sender {
            handle.stop(sender).unwrap();
            let outcome = sender_req.wait(Duration::from_secs(5)).unwrap();
            assert_eq!(outcome, Some(RequestOutcome::Failed));
            drop(sender_req);
            wait_for_actor_retirement(&handle, sender);
            let deadline = Instant::now() + Duration::from_secs(5);
            while sender_account.used() != Resources::default() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                sender_account.used(),
                Resources::default(),
                "stopped sender must release process, task, envelope, and request charges"
            );
        } else {
            let token = {
                let state = handle.shared.lock();
                state
                    .actor(handle.shared.identity, sender)
                    .unwrap()
                    .mailbox
                    .inner
                    .cancellation_token()
            };
            sender_req.cancel().unwrap();
            token.cancel();
            let outcome = sender_req.wait(Duration::from_secs(5)).unwrap();
            assert_eq!(outcome, Some(RequestOutcome::Cancelled));
            drop(sender_req);
            drop(token);
            // Wait until sender finishes unwinding its cancelled task.
            let deadline = Instant::now() + Duration::from_secs(5);
            while (sender_account.used().messages != 0 || sender_account.used().requests != 0)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(sender_account.used().messages, 0);
            assert_eq!(sender_account.used().requests, 0);
        }

        // 4. Verify the sent message is still charged to receiver while receiver is blocked.
        let recv_used = receiver_account.used();
        assert!(
            recv_used.messages >= 1,
            "receiver must still account for queued message sent by sender: {recv_used:?}"
        );
        assert_eq!(recv_used.requests, 1, "receiver still holds Hold request");
        assert_eq!(RECEIVER_DELIVERED.load(Ordering::Acquire), 0);

        // 5. Release receiver and verify the sent message executes and all charges drain.
        RECEIVER_RELEASE.store(true, Ordering::Release);
        assert_eq!(
            hold_req.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(1))
        );
        drop(hold_req);
        let deadline = Instant::now() + Duration::from_secs(5);
        while RECEIVER_DELIVERED.load(Ordering::Acquire) < 1 {
            assert!(
                Instant::now() < deadline,
                "queued message never ran on receiver"
            );
            std::thread::yield_now();
        }
        assert!(handle.drain(Duration::from_secs(5)).drained);
        drop((sender_account, receiver_account, handle, scheduler, tenant));
        assert_eq!(root.used(), Resources::default());
    }
}

#[test]
fn try_ask_rejection_leaves_no_request_slot_or_quota_reservation() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 16,
        requests: 4,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let process_limit = Resources {
        bytes: 8 << 20,
        ..limits
    };
    let owner = handle.spawn(&module, process_limit).unwrap();
    let target = handle.spawn(&module, process_limit).unwrap();
    let dead_target = handle.spawn(&module, process_limit).unwrap();

    let (owner_account, target_account, target_cap, dead_cap) = {
        let state = handle.shared.lock();
        let owner_acc = state
            .actor(handle.shared.identity, owner)
            .unwrap()
            .account()
            .clone();
        let target_actor = state.actor(handle.shared.identity, target).unwrap();
        let dead_cap = state
            .actor(handle.shared.identity, dead_target)
            .unwrap()
            .capability();
        (
            owner_acc,
            target_actor.account().clone(),
            target_actor.capability(),
            dead_cap,
        )
    };
    handle.stop(dead_target).unwrap();
    wait_for_actor_retirement(&handle, dead_target);

    let make_try_ask = |cap: i64, timeout_ms: i64| crate::execution::ProcessEffect {
        operation: wings_abi::DecodedEffectOp::decode(
            wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_TRY_FLAG,
        )
        .unwrap(),
        target: cap,
        handler: 3,
        arguments: MessageArguments::default(),
        context: None,
        callback: 0,
        timeout_ms,
        lists: ListPayload::default(),
        bytes: BytePayload::default(),
        record: None,
    };

    let usage = || {
        (
            owner_account.used(),
            target_account.used(),
            tenant.used(),
            root.used(),
        )
    };
    let baseline = usage();

    // 1. TargetDead rejection leaves no request slot or quota reservation.
    let (status, code) = handle
        .shared
        .effect(owner, make_try_ask(dead_cap, 1_000), 32, &pool);
    assert_eq!(status, wings_abi::STATUS_OK);
    assert_eq!(code, wings_abi::SUBMIT_REJECT_TARGET_DEAD);
    assert!(handle.shared.requests.test_all_empty());
    assert_eq!(usage(), baseline);
    assert_eq!(handle.snapshot(owner).unwrap().queued, 0);

    // 2. Invalid timeout (SUBMIT_REJECT_OTHER) leaves no reservation.
    let (status, code) = handle
        .shared
        .effect(owner, make_try_ask(target_cap, -1), 32, &pool);
    assert_eq!(status, wings_abi::STATUS_OK);
    assert_eq!(code, wings_abi::SUBMIT_REJECT_OTHER);
    assert!(handle.shared.requests.test_all_empty());
    assert_eq!(usage(), baseline);

    // 3. LocalQuota rejection when owner request quota is exhausted.
    let req_guard = owner_account
        .reserve(Resources {
            requests: owner_account.limit().requests - owner_account.used().requests,
            ..Resources::default()
        })
        .unwrap();
    let quota_baseline = usage();
    let (status, code) = handle
        .shared
        .effect(owner, make_try_ask(target_cap, 1_000), 32, &pool);
    assert_eq!(status, wings_abi::STATUS_OK);
    assert_eq!(code, wings_abi::SUBMIT_REJECT_LOCAL_QUOTA);
    assert!(handle.shared.requests.test_all_empty());
    assert_eq!(usage(), quota_baseline);
    drop(req_guard);
    assert_eq!(usage(), baseline);

    // 4. TargetFull rejection when target bytes cannot admit the request envelope.
    let target_bytes_guard = target_account
        .reserve(Resources {
            bytes: target_account.limit().bytes - target_account.used().bytes,
            ..Resources::default()
        })
        .unwrap();
    let full_baseline = usage();
    let (status, code) = handle
        .shared
        .effect(owner, make_try_ask(target_cap, 1_000), 32, &pool);
    assert_eq!(status, wings_abi::STATUS_OK);
    assert_eq!(code, wings_abi::SUBMIT_REJECT_TARGET_FULL);
    assert!(handle.shared.requests.test_all_empty());
    assert_eq!(usage(), full_baseline);
    assert_eq!(handle.snapshot(owner).unwrap().queued, 0);
    drop(target_bytes_guard);
    assert_eq!(usage(), baseline);

    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((
        owner_account,
        target_account,
        pool,
        handle,
        scheduler,
        tenant,
    ));
    assert_eq!(root.used(), Resources::default());
}
