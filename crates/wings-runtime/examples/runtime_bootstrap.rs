use std::path::Path;
use std::time::Duration;

use wings_runtime::{
    CancellationToken, ExecutionStatus, PreemptionToken, RequestOutcome, ResourceAccount,
    Resources, ScalarModule, ScalarTask, Scheduler, SchedulerConfig, StackPool,
};

const CONTROL_BYTES: u64 = 4352;

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
    }
}

fn tool_execution(directory: &Path) {
    // SAFETY: `directory` is a trusted Wings artifact passed via `--trusted`.
    let module = unsafe { ScalarModule::load_trusted(directory) }.unwrap();
    let runtime = ResourceAccount::runtime_accounted(limits()).unwrap();
    let bootstrap = runtime.used();
    let tenant = runtime.tenant(limits()).unwrap();
    let account = tenant.process(limits()).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = runtime.used();
    let slots = bound.stats();
    assert!(module.instantiate_in_pool(&bound).is_err());
    assert!(module.instantiate_with_heap(&bound, &account, 4).is_err());
    assert_eq!(runtime.used(), baseline);
    assert_eq!(bound.stats(), slots);
    let tools = StackPool::new(1, 0).unwrap();
    let mut process = module.instantiate_in_pool(&tools).unwrap();
    assert_eq!(process.invoke("inc", &[7]).unwrap(), Some(7));
    let cancellation = CancellationToken::default();
    let preemption = PreemptionToken::default();
    assert!(
        process
            .start_in_pool("inc", &[99], 128, &cancellation, &preemption, &bound)
            .is_err()
    );
    let mut task = ScalarTask::new(process);
    assert!(
        task.start(
            &module.handler("inc").unwrap(),
            &[99],
            128,
            &cancellation,
            &preemption,
            &bound
        )
        .is_err()
    );
    assert!(!task.is_active());
    let mut image = task.into_process().detach();
    assert!(image.attach(&bound).is_err());
    assert_eq!(runtime.used(), baseline);
    assert_eq!(bound.stats(), slots);
    let mut process = image.attach(&tools).unwrap();
    assert!(image.attach(&tools).is_err());
    assert_eq!(process.invoke("inc", &[2]).unwrap(), Some(9));
    drop((process, image, module, tools, bound, pool, account, tenant));
    assert_eq!(runtime.used(), bootstrap);
}

fn direct_entries(directory: &Path) {
    for level in [
        wings_runtime::ResourceLevel::Process,
        wings_runtime::ResourceLevel::Tenant,
        wings_runtime::ResourceLevel::Runtime,
    ] {
        let runtime = ResourceAccount::runtime_accounted(limits()).unwrap();
        let bootstrap = runtime.used();
        let tenant = runtime
            .tenant(Resources {
                bytes: 3 << 20,
                ..limits()
            })
            .unwrap();
        let account = tenant
            .process(Resources {
                bytes: 1 << 20,
                ..limits()
            })
            .unwrap();
        // SAFETY: `directory` is a trusted Wings artifact passed via `--trusted`
        // and remains unchanged while loaded into `runtime`.
        let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
        let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
        let bound = pool.for_process(&account).unwrap();
        let mut process = module.instantiate_in_pool(&bound).unwrap();
        let owner = match level {
            wings_runtime::ResourceLevel::Process => &account,
            wings_runtime::ResourceLevel::Tenant => &tenant,
            wings_runtime::ResourceLevel::Runtime => &runtime,
        };
        let fill = owner
            .reserve(Resources {
                bytes: owner.limit().bytes - owner.used().bytes - CONTROL_BYTES + 1,
                ..Resources::default()
            })
            .unwrap();
        let before = runtime.used();
        let slots = pool.stats();
        let error = module.instantiate_in_pool(&bound).err().unwrap();
        assert!(error.contains(&format!("resource_exhausted at {level:?} account")));
        assert_eq!(runtime.used(), before);
        assert_eq!(pool.stats(), slots);
        let error = process.invoke("inc", &[7]).unwrap_err();
        assert!(error.contains(&format!("resource_exhausted at {level:?} account")));
        assert_eq!(runtime.used(), before);
        assert_eq!(pool.stats(), slots);
        drop(fill);
        assert_eq!(process.invoke("get", &[]).unwrap(), Some(0));
        assert_eq!(process.invoke("inc", &[7]).unwrap(), Some(7));
        let baseline = runtime.used();
        let stack_bytes =
            (pool.stats().usable_bytes_per_stack + pool.stats().guard_bytes_per_stack) as u64;
        let mut execution = process
            .start_controlled(
                "inc",
                &[2],
                128,
                &CancellationToken::default(),
                &PreemptionToken::default(),
            )
            .unwrap();
        assert_eq!(account.used().bytes, stack_bytes + CONTROL_BYTES);
        assert_eq!(runtime.used().bytes, baseline.bytes + CONTROL_BYTES);
        assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        assert_eq!(account.used().bytes, stack_bytes + CONTROL_BYTES);
        assert_eq!(
            execution.resume(128).unwrap(),
            ExecutionStatus::Complete(Some(9))
        );
        drop(execution);
        assert_eq!(runtime.used(), baseline);
        drop((process, module, bound, pool, account, tenant));
        assert_eq!(runtime.used(), bootstrap);
    }
}

fn scheduler(directory: &Path, heap: bool) {
    // SAFETY: `directory` is a trusted Wings artifact passed via `--trusted`.
    let tool_module = unsafe { ScalarModule::load_trusted(directory) }.unwrap();
    for workers in [1, 2] {
        let runtime = ResourceAccount::runtime_accounted(limits()).unwrap();
        let bootstrap = runtime.used();
        let tenant = runtime.tenant(limits()).unwrap();
        // SAFETY: `directory` is a trusted Wings artifact passed via `--trusted`
        // and remains unchanged while loaded into `runtime`.
        let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers,
                capacity: 1,
                requests: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let before = runtime.used();
        let rejected = if heap {
            handle.spawn_with_heap(&tool_module, limits(), 4)
        } else {
            handle.spawn(&tool_module, limits())
        };
        assert!(rejected.unwrap_err().contains("accounted module"));
        assert_eq!(runtime.used(), before);
        let pid = if heap {
            handle.spawn_with_heap(&module, limits(), 4)
        } else {
            handle.spawn(&module, limits())
        }
        .unwrap();
        let (handler, arguments, steps, expected) = if heap {
            ("fill", &[4096, 7][..], 8192, 4096)
        } else {
            ("inc", &[3][..], 128, 3)
        };
        let mut request = handle
            .request(
                pid,
                &module.handler(handler).unwrap(),
                arguments,
                steps,
                Duration::from_secs(3),
            )
            .unwrap();
        drop((scheduler, handle, module, tenant));
        assert_eq!(runtime.used().requests, 1);
        assert_eq!(runtime.used().messages, 0);
        assert_eq!(runtime.used().processes, 0);
        assert!(runtime.used().bytes > bootstrap.bytes);
        assert!(match request.try_take().unwrap() {
            Some(RequestOutcome::Reply(reply)) => reply == expected,
            Some(RequestOutcome::Failed) => true,
            _ => false,
        });
        assert_eq!(runtime.used().requests, 0);
        assert!(runtime.used().bytes > bootstrap.bytes);
        drop(request);
        assert_eq!(runtime.used(), bootstrap);
    }
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 3 && arguments[0] == "--trusted");
    tool_execution(Path::new(&arguments[1]));
    direct_entries(Path::new(&arguments[1]));
    scheduler(Path::new(&arguments[1]), false);
    scheduler(Path::new(&arguments[2]), true);
    println!(
        "Accounted runtime bootstrap verified: bounded root admission, enforced child metadata and module leases, AOT scalar/Bytes cleanup and one/two worker result leases; not complete MVP"
    );
}
