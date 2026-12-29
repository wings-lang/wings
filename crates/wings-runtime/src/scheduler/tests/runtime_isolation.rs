use super::*;
use wings_abi::{HEAP_COLLECT, ScalarOutput};

unsafe extern "C" fn trigger_gc(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime invokes `ScalarEntry` with an initialized `ScalarContext` and `heap_call`.
    let status = unsafe {
        let Some(heap_fn) = (*context).heap_call else {
            return wings_abi::STATUS_INVALID_CONTROL;
        };
        let mut out = 0u64;
        heap_fn(context, HEAP_COLLECT, 0, &mut out)
    };
    if status != wings_abi::STATUS_OK {
        return status;
    }
    // SAFETY: Exclusive access to `context.output`.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + 1,
            reply: state + 1,
        }
    };
    wings_abi::STATUS_OK
}

#[test]
fn scheduler_gc_pause_metrics_are_isolated_across_concurrent_runtimes() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 64,
        requests: 16,
    };
    let root_a = ResourceAccount::runtime(limits);
    let tenant_a = root_a.tenant_accounted(limits).unwrap();
    let sched_a = Scheduler::new(
        &tenant_a,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();

    let root_b = ResourceAccount::runtime(limits);
    let tenant_b = root_b.tenant_accounted(limits).unwrap();
    let sched_b = Scheduler::new(
        &tenant_b,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();

    let mut gc_mod = super::module();
    let read_idx = gc_mod.handler("Read").unwrap().index;
    Arc::get_mut(&mut gc_mod.inner).unwrap().entries[read_idx] = trigger_gc;
    let read_gc = gc_mod.handler("Read").unwrap();

    let scalar_mod = crate::tests::module();
    let get_scalar = scalar_mod.handler("Get").unwrap();

    let handle_a = sched_a.handle();
    let handle_b = sched_b.handle();
    let pid_a = handle_a.spawn_with_heap(&gc_mod, limits, 16).unwrap();
    let pid_b = handle_b.spawn(&scalar_mod, limits).unwrap();

    for expected in 1..=3i64 {
        let mut req = handle_a
            .request(pid_a, &read_gc, &[], 64, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            req.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(expected))
        );
    }
    let mut req_b = handle_b
        .request(pid_b, &get_scalar, &[], 64, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req_b.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(0))
    );

    assert_eq!(handle_a.metrics().latencies.gc_pause.count, 3);
    assert_eq!(handle_b.metrics().latencies.gc_pause.count, 0);

    // Nested scopes restore cleanly and outside-scope fallback still hits global GC_PAUSE.
    let hist_outer = crate::latency::Histogram::default();
    let hist_inner = crate::latency::Histogram::default();
    {
        // SAFETY: `hist_outer` outlives `_outer`.
        let _outer = unsafe { crate::latency::GcPauseScope::enter(&hist_outer) };
        crate::latency::record_gc_pause(Duration::from_micros(10));
        {
            // SAFETY: `hist_inner` outlives `_inner`.
            let _inner = unsafe { crate::latency::GcPauseScope::enter(&hist_inner) };
            crate::latency::record_gc_pause(Duration::from_micros(20));
        }
        crate::latency::record_gc_pause(Duration::from_micros(30));
    }
    assert_eq!(hist_outer.snapshot().count, 2);
    assert_eq!(hist_inner.snapshot().count, 1);

    let global_before = crate::latency::GC_PAUSE.snapshot().count;
    crate::latency::record_gc_pause(Duration::from_micros(5));
    assert!(crate::latency::GC_PAUSE.snapshot().count > global_before);

    drop((
        req_b, handle_a, handle_b, sched_a, sched_b, gc_mod, scalar_mod, tenant_a, tenant_b,
    ));
    assert_eq!(root_a.used(), Resources::default());
    assert_eq!(root_b.used(), Resources::default());
}
