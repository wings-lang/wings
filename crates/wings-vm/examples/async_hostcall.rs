use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wings_vm::{
    AsyncHostCapability, HostcallContext, HostcallError, HostcallResponse, RequestOutcome,
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
};

/// Delayed echo capability: payload byte 0 is a millisecond delay (exercised
/// cooperatively in chunks so cancellation and deadlines are observed), the
/// remaining bytes are echoed back verbatim.
struct DelayedEcho;

impl AsyncHostCapability for DelayedEcho {
    fn name(&self) -> &str {
        "io.echo"
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let delay = payload.first().copied().unwrap_or(0) as u64;
        let mut waited = 0;
        while waited < delay {
            let step = (delay - waited).min(5);
            std::thread::sleep(Duration::from_millis(step));
            waited += step;
            context.check_control()?;
        }
        context.respond(&payload[1.min(payload.len())..])
    }
}

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 64,
        requests: 64,
    }
}

fn remaining(deadline: Instant) -> Duration {
    let left = deadline.saturating_duration_since(Instant::now());
    assert!(!left.is_zero(), "async hostcall stage deadline");
    left
}

fn stats(
    handle: &wings_vm::SchedulerHandle,
    actor: wings_vm::SchedulerPid,
    module: &ScalarModule,
    deadline: Instant,
) -> Vec<i64> {
    let mut request = handle
        .request(
            actor,
            &module.handler("stats").unwrap(),
            &[],
            4096,
            remaining(deadline),
        )
        .unwrap();
    match request.wait(remaining(deadline)).unwrap() {
        Some(RequestOutcome::ReplyList(list)) => list.as_slice().to_vec(),
        other => panic!("stats reply failed: {other:?}"),
    }
}

fn wait_stats(
    handle: &wings_vm::SchedulerHandle,
    actor: wings_vm::SchedulerPid,
    module: &ScalarModule,
    deadline: Instant,
    expected: &[i64],
) -> Vec<i64> {
    loop {
        remaining(deadline);
        let current = stats(handle, actor, module, deadline);
        if current == expected {
            return current;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn send(
    handle: &wings_vm::SchedulerHandle,
    actor: wings_vm::SchedulerPid,
    module: &ScalarModule,
    name: &str,
) {
    handle
        .send(actor, &module.handler(name).unwrap(), &[], 8192)
        .unwrap();
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert!(args.len() == 2 && args[0] == "--trusted");
    let vm = ResourceAccount::vm_accounted(limits()).unwrap();
    let baseline = vm.used();
    let module = unsafe { ScalarModule::load_accounted(Path::new(&args[1]), &vm) }.unwrap();
    let tenant = vm.tenant_accounted(limits()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);

    for workers in [1, 2] {
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers,
                capacity: 4,
                requests: 16,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        handle.register_async_capability(Arc::new(DelayedEcho));
        let actor = handle.spawn_with_heap(&module, limits(), 32).unwrap();
        handle.grant_actor_capability(actor, "io.echo").unwrap();

        // 1. Two overlapping requests complete out of order and correlate by id:
        //    the longer first job (50ms) finishes after the shorter second (5ms).
        send(&handle, actor, &module, "pair");
        wait_stats(&handle, actor, &module, deadline, &[2, 0, 0, 0]);
        let mut request = handle
            .request(
                actor,
                &module.handler("trace").unwrap(),
                &[],
                4096,
                remaining(deadline),
            )
            .unwrap();
        match request.wait(remaining(deadline)).unwrap() {
            Some(RequestOutcome::ReplyString(text)) => {
                assert_eq!(
                    text.as_str(),
                    "10",
                    "short job must complete before long job"
                );
            }
            other => panic!("trace reply failed: {other:?}"),
        }

        // 2. A job outliving its hub request deadline completes as Timeout even
        //    though the driver job itself keeps running; the late driver
        //    completion is discarded.
        send(&handle, actor, &module, "timeout_case");
        wait_stats(&handle, actor, &module, deadline, &[2, 1, 0, 0]);

        // 3. Cancelling the request inside the same handler chain completes it
        //    as Cancelled; the in-flight driver job completes but is dropped.
        send(&handle, actor, &module, "cancel_case");
        wait_stats(&handle, actor, &module, deadline, &[2, 1, 1, 0]);

        // 4. A capability outside the actor's grant is rejected at the effect
        //    boundary: the calling handler faults (killing its actor) and no
        //    completion ever arrives. Verified on a dedicated actor so the
        //    main actor's correlation state stays observable.
        let ungranted = handle.spawn_with_heap(&module, limits(), 32).unwrap();
        handle.grant_actor_capability(ungranted, "io.echo").unwrap();
        send(&handle, ungranted, &module, "ungranted_case");
        loop {
            remaining(deadline);
            if let Some(exit) = handle.last_exit() {
                if exit.pid == ungranted {
                    assert_eq!(exit.handler(), "ungranted_case");
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let faults = handle.recent_faults();
        assert!(
            faults
                .iter()
                .any(|f| f.fault.as_deref() == Some("HostcallRejected")),
            "ungranted capability must be recorded as HostcallRejected: {faults:?}"
        );
        wait_stats(&handle, actor, &module, deadline, &[2, 1, 1, 0]);

        // Every request slot, completion charge, and payload reservation is
        // refunded once the dropped driver completions have landed.
        loop {
            remaining(deadline);
            if tenant.used().requests == 0 && tenant.used().messages == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        drop((handle, scheduler));
    }

    drop((module, tenant));
    assert_eq!(vm.used(), baseline);
    println!(
        "Asynchronous hostcall verified: out-of-order correlation, timeout, cancellation, grants"
    );
}
