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
