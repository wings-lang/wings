use super::*;
use crate::RequestOutcome;
use wings_abi::{ScalarContext, ScalarOutput, ValueType};

unsafe extern "C" fn lookup_peer(
    state: i64,
    key: i64,
    _second: i64,
    _third: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
    unsafe { (*context).output = ScalarOutput { state, reply: key } };
    wings_abi::STATUS_OK
}

#[test]
fn lookup_reuses_one_admission_and_checks_peer_identity_before_forwarding() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 2,
        requests: 1,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 2,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut registry = super::super::tests::module();
    let data = Arc::get_mut(&mut registry.inner).unwrap();
    data.manifest.handlers[3].parameters = vec![("key".into(), ValueType::Int)];
    data.manifest.handlers[3].reply = Some(ValueType::Pid);
    data.entries[3] = lookup_peer;
    let source = handle.spawn(&registry, limits).unwrap();
    let lookup = registry.handler("Read").unwrap();
    let module = super::super::tests::module();
    let target = module.handler("Read").unwrap();
    let peer = handle.spawn(&module, limits).unwrap();
    let cap = wings_abi::encode_capability(peer.scheduler, peer.slot, peer.generation).unwrap();
    let wait = Duration::from_secs(5);
    let check = |key, handler: &HandlerId, expected_type, expected_raw| {
        let mut request = handle
            .request_lookup(source, &lookup, key, handler, 64, Instant::now() + wait)
            .unwrap();
        assert_eq!(
            request.wait(wait).unwrap(),
            Some(RequestOutcome::Reply(expected_raw))
        );
        assert_eq!(request.reply_type(), expected_type);
        assert!(request.try_take().is_err());
        assert_eq!(runtime.used().requests, 0);
        assert_eq!(runtime.used().messages, 0);
    };
    check(0, &target, ValueType::Pid, 0);
    check(cap, &target, ValueType::Int, 0);
    let wrong = super::super::tests::module().handler("Read").unwrap();
    check(cap, &wrong, ValueType::Pid, cap);
    handle.stop(peer).unwrap();
    let replacement = handle.spawn(&module, limits).unwrap();
    assert_eq!(peer.slot, replacement.slot);
    assert_ne!(peer.generation, replacement.generation);
    check(cap, &target, ValueType::Pid, cap);
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn lookup_forward_fast_slow_and_traced_paths_execute_target_once_with_original_deadline() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TARGET_RUNS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn count_target(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        let n = TARGET_RUNS.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state: state + 1,
                reply: n as i64,
            };
        }
        wings_abi::STATUS_OK
    }

    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
    };
    let wait = Duration::from_secs(5);

    // Helper that simulates the reactor fallback: if `request_lookup` returns `Pid`,
    // forward once to the decoded peer using the exact original `deadline`.
    let run_lookup_with_fallback = |handle: &SchedulerHandle,
                                    source: SchedulerPid,
                                    lookup: &HandlerId,
                                    key: i64,
                                    target: &HandlerId,
                                    deadline: Instant| {
        let mut req = handle
            .request_lookup(source, lookup, key, target, 64, deadline)
            .unwrap();
        let outcome = req.wait(wait).unwrap().unwrap();
        if req.reply_type() == ValueType::Pid {
            let RequestOutcome::Reply(cap) = outcome else {
                return (ValueType::Pid, outcome);
            };
            let peer = source.decode_peer(cap).expect("valid peer capability");
            let mut forwarded = handle
                .request_scalar(peer, target, &[], 64, deadline, None)
                .unwrap();
            let fwd_outcome = forwarded.wait(wait).unwrap().unwrap();
            (forwarded.reply_type(), fwd_outcome)
        } else {
            (req.reply_type(), outcome)
        }
    };

    // 1. Fast path (direct forward) + 2. Slow path (detached fast slot -> fallback forward).
    {
        TARGET_RUNS.store(0, Ordering::Release);
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 4,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let mut registry = super::super::tests::module();
        {
            let data = Arc::get_mut(&mut registry.inner).unwrap();
            data.manifest.handlers[3].parameters = vec![("key".into(), ValueType::Int)];
            data.manifest.handlers[3].reply = Some(ValueType::Pid);
            data.entries[3] = lookup_peer;
        }
        let mut target_mod = super::super::tests::module();
        Arc::get_mut(&mut target_mod.inner).unwrap().entries[3] = count_target;

        let source = handle.spawn(&registry, limits).unwrap();
        let peer = handle.spawn(&target_mod, limits).unwrap();
        let lookup = registry.handler("Read").unwrap();
        let target = target_mod.handler("Read").unwrap();
        let cap = wings_abi::encode_capability(peer.scheduler, peer.slot, peer.generation).unwrap();

        // 1a. Fast path forwards directly in a single admission.
        let deadline = Instant::now() + wait;
        let mut fast_req = handle
            .request_lookup(source, &lookup, cap, &target, 64, deadline)
            .unwrap();
        assert_eq!(fast_req.wait(wait).unwrap(), Some(RequestOutcome::Reply(1)));
        assert_eq!(fast_req.reply_type(), ValueType::Int);
        assert_eq!(TARGET_RUNS.load(Ordering::Acquire), 1);

        // 2. Force slow path on `source` by detaching its fast slot: `request_lookup`
        //    returns `Pid` and the caller fallback forwards once with the same deadline.
        let detached = handle.shared.fast_slots[source.slot as usize].detach();
        if let Some(d) = detached {
            d.reclaim(handle.shared.fast_slot_contention());
        }
        let slow_deadline = Instant::now() + wait;
        let (ty, outcome) =
            run_lookup_with_fallback(&handle, source, &lookup, cap, &target, slow_deadline);
        assert_eq!(ty, ValueType::Int);
        assert_eq!(outcome, RequestOutcome::Reply(2));
        assert_eq!(TARGET_RUNS.load(Ordering::Acquire), 2);

        // Expired original deadline on fallback must time out rather than extend.
        let expired = Instant::now();
        let mut expired_req = handle
            .request_lookup(source, &lookup, cap, &target, 64, expired)
            .unwrap();
        assert_eq!(
            expired_req.wait(wait).unwrap(),
            Some(RequestOutcome::TimedOut)
        );

        drop((fast_req, expired_req, scheduler, handle, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    // 3. Request-trace enabled path disables direct forward and relies on fallback.
    {
        TARGET_RUNS.store(0, Ordering::Release);
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 4,
                requests: 4,
                request_trace: Some(crate::RequestTraceConfig::default()),
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let mut registry = super::super::tests::module();
        {
            let data = Arc::get_mut(&mut registry.inner).unwrap();
            data.manifest.handlers[3].parameters = vec![("key".into(), ValueType::Int)];
            data.manifest.handlers[3].reply = Some(ValueType::Pid);
            data.entries[3] = lookup_peer;
        }
        let mut target_mod = super::super::tests::module();
        Arc::get_mut(&mut target_mod.inner).unwrap().entries[3] = count_target;

        let source = handle.spawn(&registry, limits).unwrap();
        let peer = handle.spawn(&target_mod, limits).unwrap();
        let lookup = registry.handler("Read").unwrap();
        let target = target_mod.handler("Read").unwrap();
        let cap = wings_abi::encode_capability(peer.scheduler, peer.slot, peer.generation).unwrap();

        // Direct call returns Pid because request_trace disables direct forward.
        let deadline = Instant::now() + wait;
        let mut raw_req = handle
            .request_lookup(source, &lookup, cap, &target, 64, deadline)
            .unwrap();
        assert_eq!(
            raw_req.wait(wait).unwrap(),
            Some(RequestOutcome::Reply(cap))
        );
        assert_eq!(raw_req.reply_type(), ValueType::Pid);
        assert_eq!(TARGET_RUNS.load(Ordering::Acquire), 0);

        // With fallback, target executes exactly once.
        let (ty, outcome) = run_lookup_with_fallback(
            &handle,
            source,
            &lookup,
            cap,
            &target,
            Instant::now() + wait,
        );
        assert_eq!(ty, ValueType::Int);
        assert_eq!(outcome, RequestOutcome::Reply(1));
        assert_eq!(TARGET_RUNS.load(Ordering::Acquire), 1);

        drop((raw_req, scheduler, handle, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
