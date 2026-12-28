use std::path::Path;
use std::time::Duration;

use wings_runtime::{
    CancellationToken, ExecutionStatus, PreemptionToken, ResourceAccount, Resources, ScalarModule,
    ScalarTask, Scheduler, SchedulerConfig, StackPool,
};

fn limits(bytes: u64) -> Resources {
    Resources {
        bytes,
        processes: 4,
        messages: 4,
        requests: 4,
    }
}

fn verify_execution_binding(directory: &Path) {
    let runtime = ResourceAccount::runtime_accounted(limits(16 << 20)).unwrap();
    let bootstrap = runtime.used();
    let tenant = runtime.tenant(limits(12 << 20)).unwrap();
    let account = tenant.process(limits(8 << 20)).unwrap();
    // SAFETY: `directory` is a trusted Wings artifact passed via `--trusted`
    // and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
    let tools = StackPool::new(1, 0).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let other = tenant.process(limits(8 << 20)).unwrap();
    let foreign = pool.for_process(&other).unwrap();
    let baseline = runtime.used();
    assert!(module.instantiate().is_err());
    for invalid in [&tools, &pool] {
        let slots = invalid.stats();
        assert!(module.instantiate_in_pool(invalid).is_err());
        assert_eq!(runtime.used(), baseline);
        assert_eq!(invalid.stats(), slots);
    }
    let mut process = module.instantiate_in_pool(&bound).unwrap();
    assert_eq!(process.invoke("inc", &[7]).unwrap(), Some(7));
    let cancellation = CancellationToken::default();
    let preemption = PreemptionToken::default();
    for owner in [&account, &tenant, &runtime] {
        let fill = owner
            .reserve(Resources {
                bytes: owner.limit().bytes - owner.used().bytes,
                ..Resources::default()
            })
            .unwrap();
        let full = runtime.used();
        assert!(process.invoke("inc", &[99]).is_err());
        for invalid in [&tools, &pool] {
            let slots = invalid.stats();
            assert!(module.instantiate_in_pool(invalid).is_err());
            assert!(
                process
                    .start_in_pool("inc", &[99], 128, &cancellation, &preemption, invalid)
                    .is_err()
            );
            assert_eq!(runtime.used(), full);
            assert_eq!(invalid.stats(), slots);
        }
        let slots = foreign.stats();
        assert!(
            process
                .start_in_pool("inc", &[99], 128, &cancellation, &preemption, &foreign)
                .is_err()
        );
        assert_eq!(runtime.used(), full);
        assert_eq!(foreign.stats(), slots);
        drop(fill);
        assert_eq!(process.invoke("get", &[]).unwrap(), Some(7));
    }
    let mut task = ScalarTask::new(process);
    assert!(
        task.start(
            &module.handler("inc").unwrap(),
            &[99],
            128,
            &cancellation,
            &preemption,
            &tools
        )
        .is_err()
    );
    assert!(!task.is_active());
    let mut image = task.into_process().detach();
    for invalid in [&tools, &pool, &foreign] {
        assert!(image.attach(invalid).is_err());
        assert_eq!(runtime.used(), baseline);
    }
    let mut process = image.attach(&bound).unwrap();
    assert!(image.attach(&bound).is_err());
    assert_eq!(process.invoke("inc", &[2]).unwrap(), Some(9));
    drop((
        process, image, module, bound, pool, tools, foreign, other, account, tenant,
    ));
    assert_eq!(runtime.used(), bootstrap);
}

fn verify_loading_order(directory: &Path) {
    let control = 2 << 20;
    for accounted in [false, true] {
        let bootstrap = if accounted {
            ResourceAccount::runtime_accounted(limits(control))
                .unwrap()
                .used()
                .bytes
        } else {
            0
        };
        for remaining in [0, control - 1, control] {
            let limit = limits(bootstrap + remaining);
            let runtime = if accounted {
                ResourceAccount::runtime_accounted(limit).unwrap()
            } else {
                ResourceAccount::runtime(limit)
            };
            let baseline = runtime.used();
            for _ in 0..2 {
                for path in [Path::new(""), directory] {
                    // SAFETY: `path` is either an empty path (rejected before loading)
                    // or the trusted `--trusted` CLI artifact under an exhausted account.
                    let error = unsafe { ScalarModule::load_accounted(path, &runtime) }
                        .err()
                        .unwrap();
                    assert_eq!(
                        error.contains("resource_exhausted at Runtime account"),
                        remaining < control || path == directory
                    );
                    assert_eq!(runtime.used(), baseline);
                }
            }
        }
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() >= 6 && arguments[0] == "--trusted");
    let directory = Path::new(&arguments[1]);
    verify_loading_order(directory);
    verify_execution_binding(directory);
    let file_bytes = std::fs::metadata(directory.join(wings_artifact::library_name()))
        .unwrap()
        .len()
        .div_ceil(4096)
        * 4096
        + (2 << 20);
    let minimum_bytes: u64 = arguments.last().unwrap().parse().unwrap();
    assert!(minimum_bytes >= file_bytes);
    let runtime = ResourceAccount::runtime(limits(32 << 20));
    let tenant = runtime.tenant(limits(16 << 20)).unwrap();
    let account = tenant.process(limits(8 << 20)).unwrap();
    for invalid in [&tenant, &account] {
        // SAFETY: `directory` is the trusted `--trusted` CLI artifact; loading
        // into a non-runtime account is rejected before opening native code.
        let result = unsafe { ScalarModule::load_accounted(directory, invalid) };
        assert!(result.is_err());
        assert_eq!(runtime.used(), Resources::default());
    }
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
    // The loader retains both the rounded source-object admission charge and
    // the final section-layout image charge. The script supplies the portable
    // source-file minimum; derive the exact image total from this real load,
    // then prove that one byte less is rejected below.
    let bytes = runtime.used().bytes;
    assert!(bytes >= minimum_bytes);
    assert!(bytes >= file_bytes + 4096);
    let small = ResourceAccount::runtime(limits(bytes - 1));
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unchanged while admission-checked against `small`.
    let error = unsafe { ScalarModule::load_accounted(directory, &small) }
        .err()
        .unwrap();
    assert!(error.contains("resource_exhausted at Runtime account"));
    assert_eq!(small.used(), Resources::default());
    assert_eq!(
        runtime.used(),
        Resources {
            bytes,
            ..Resources::default()
        }
    );
    assert_eq!(tenant.used(), Resources::default());
    let duplicate = module.clone();
    let handler = module.handler("inc").unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0)
        .unwrap()
        .for_process(&account)
        .unwrap();
    let mut process = module.instantiate_in_pool(&pool).unwrap();
    let baseline = runtime.used();
    drop((module, duplicate));
    assert_eq!(runtime.used(), baseline);
    assert_eq!(process.invoke("inc", &[7]).unwrap(), Some(7));
    drop((process, pool));
    assert_eq!(runtime.used().bytes, bytes);
    drop(handler);
    assert_eq!(runtime.used(), Resources::default());
    let exact = ResourceAccount::runtime(limits(bytes));
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unchanged while loaded into `exact`.
    let first = unsafe { ScalarModule::load_accounted(directory, &exact) }.unwrap();
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact; `exact` is
    // full so this second load is rejected before mapping native code.
    let second = unsafe { ScalarModule::load_accounted(directory, &exact) };
    assert!(second.is_err());
    assert_eq!(exact.used().bytes, bytes);
    drop(first);
    assert_eq!(exact.used(), Resources::default());
    for _ in 0..32 {
        let pool = StackPool::new_accounted(&tenant, 1, 0)
            .unwrap()
            .for_process(&account)
            .unwrap();
        let pool_baseline = runtime.used();
        // SAFETY: `directory` is the trusted `--trusted` CLI artifact and
        // remains unchanged while reloaded into `runtime`.
        let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
        let mut task = ScalarTask::new(module.instantiate_in_pool(&pool).unwrap());
        task.start(
            &module.handler("inc").unwrap(),
            &[1],
            128,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool,
        )
        .unwrap();
        assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
        drop(module);
        assert!(runtime.used().bytes > bytes);
        drop(task);
        assert_eq!(runtime.used(), pool_baseline);
        drop(pool);
        assert_eq!(runtime.used(), Resources::default());
    }
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
    let foreign_runtime = ResourceAccount::runtime(limits(16 << 20));
    let foreign_tenant = foreign_runtime.tenant(limits(16 << 20)).unwrap();
    let foreign_account = foreign_tenant.process(limits(8 << 20)).unwrap();
    let foreign_scheduler = Scheduler::new(
        &foreign_tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let foreign_handle = foreign_scheduler.handle();
    let baseline = foreign_runtime.used();
    assert!(
        foreign_handle
            .spawn(&module, limits(8 << 20))
            .unwrap_err()
            .contains("different runtime")
    );
    assert_eq!(foreign_runtime.used(), baseline);
    let foreign_pool = StackPool::new_accounted(&foreign_tenant, 1, 0)
        .unwrap()
        .for_process(&foreign_account)
        .unwrap();
    let baseline = foreign_runtime.used();
    assert!(module.instantiate_in_pool(&foreign_pool).is_err());
    assert!(
        module
            .instantiate_with_heap(&foreign_pool, &foreign_account, 2)
            .is_err()
    );
    assert_eq!(foreign_runtime.used(), baseline);
    let pool = StackPool::new_accounted(&tenant, 1, 0)
        .unwrap()
        .for_process(&account)
        .unwrap();
    let mut process = module.instantiate_in_pool(&pool).unwrap();
    assert!(
        process
            .start_in_pool(
                "inc",
                &[1],
                128,
                &CancellationToken::default(),
                &PreemptionToken::default(),
                &foreign_pool
            )
            .is_err()
    );
    assert_eq!(process.invoke("get", &[]).unwrap(), Some(0));
    drop((foreign_handle, foreign_pool, foreign_scheduler));
    assert_eq!(foreign_runtime.used(), Resources::default());
    drop((process, pool));
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 2,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&module, limits(8 << 20)).unwrap();
    let mut request = handle
        .request(
            pid,
            &module.handler("inc").unwrap(),
            &[1],
            128,
            Duration::from_secs(60),
        )
        .unwrap();
    drop(module);
    assert!(runtime.used().bytes > bytes);
    let _ = request.wait(Duration::from_secs(60)).unwrap();
    drop((request, handle, scheduler));
    assert_eq!(runtime.used(), Resources::default());
    // SAFETY: `directory` is the trusted `--trusted` CLI artifact and remains
    // unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }.unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0)
        .unwrap()
        .for_process(&account)
        .unwrap();
    let mut process = module.instantiate_in_pool(&pool).unwrap();
    let baseline = runtime.used();
    drop(module);
    let cancellation = CancellationToken::default();
    let mut execution = process
        .start_controlled("inc", &[7], 128, &cancellation, &PreemptionToken::default())
        .unwrap();
    assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
    assert_eq!(runtime.used().bytes, baseline.bytes + 4352);
    cancellation.cancel();
    assert!(execution.resume(1).is_err());
    drop(execution);
    assert_eq!(runtime.used(), baseline);
    drop((process, pool));
    assert_eq!(runtime.used(), Resources::default());
    for artifact in &arguments[2..arguments.len() - 1] {
        // SAFETY: `artifact` is a test-harness artifact from `--trusted` args
        // constructed to fail manifest/image validation before execution.
        let result = unsafe { ScalarModule::load_accounted(Path::new(artifact), &runtime) };
        assert!(result.is_err());
        assert_eq!(runtime.used(), Resources::default());
    }
    if arguments.len() > 6 {
        // SAFETY: `arguments[5]` is an oversized-span test artifact from the
        // harness, rejected during ELF/Mach-O image-span validation before mapping.
        let error = unsafe { ScalarModule::load_accounted(Path::new(&arguments[5]), &runtime) }
            .err()
            .unwrap();
        assert!(
            error.contains("module image span exceeds 64 MiB"),
            "{error}"
        );
        assert_eq!(runtime.used(), Resources::default());
    }
    if arguments.len() > 7 {
        let dependency = Path::new(&arguments[6]);
        let baseline = runtime.used();
        // SAFETY: `dependency` is a trusted test artifact with an extra native
        // library dependency, rejected by accounted loading before mapping.
        let error = unsafe { ScalarModule::load_accounted(dependency, &runtime) }
            .err()
            .unwrap();
        assert!(error.contains("unsupported native dependency"), "{error}");
        assert_eq!(runtime.used(), baseline);
        // SAFETY: `dependency` is a trusted test artifact built by the test
        // harness and loaded here only to verify explicit tool-mode acceptance.
        let tools = unsafe { ScalarModule::load_trusted(dependency) }.unwrap();
        assert_eq!(runtime.used(), baseline);
        drop(tools);
        assert_eq!(runtime.used(), baseline);
        println!(
            "Native module dependency boundary verified: additional library rejected before loading; trusted tools remain explicit"
        );
    }
    println!(
        "Module accounting verified: path/control/file/image admission order, exact capacity, failure rollback, shared leases, suspended cleanup, runtime ownership and no unaccounted execution fallback"
    );
}
