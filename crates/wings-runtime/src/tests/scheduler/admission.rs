use super::*;

#[test]
fn scheduler_yield_capacity_and_startup_failures_preserve_accounting() {
    for capacity in [0, 1, 65536] {
        let runtime = ResourceAccount::runtime(quota());
        let tenant = runtime.tenant_accounted(quota()).unwrap();
        let baseline = runtime.used();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 1,
                requests: 1,
                yield_samples: capacity,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        assert!(handle.take_yield_sample(0).unwrap().is_none());
        assert_eq!(handle.yield_statistics(0).unwrap().is_some(), capacity != 0);
        assert!(handle.take_yield_sample(1).is_err());
        assert!(handle.yield_statistics(1).is_err());
        drop(scheduler);
        assert!(runtime.used().bytes > baseline.bytes);
        assert!(handle.take_yield_sample(0).unwrap().is_none());
        drop(handle);
        assert_eq!(runtime.used(), baseline);
        for invalid in [65537, usize::MAX] {
            assert!(
                Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        yield_samples: invalid,
                        ..SchedulerConfig::default()
                    }
                )
                .is_err()
            );
            assert_eq!(runtime.used(), baseline);
        }
        drop(tenant);
        assert_eq!(runtime.used(), Resources::default());
    }
    for level in [ResourceLevel::Tenant, ResourceLevel::Runtime] {
        let runtime = ResourceAccount::runtime(quota());
        let tenant = runtime.tenant_accounted(quota()).unwrap();
        let baseline = runtime.used();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 1,
                requests: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let default_bytes = runtime.used().bytes - baseline.bytes;
        drop(scheduler);
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 1,
                requests: 1,
                yield_samples: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let observed_extra = runtime.used().bytes - baseline.bytes - default_bytes;
        drop(scheduler);
        let limited = if level == ResourceLevel::Runtime {
            &runtime
        } else {
            &tenant
        };
        for available in [65536, observed_extra - 1] {
            let fill = limited
                .reserve(Resources {
                    bytes: limited.limit().bytes - limited.used().bytes - default_bytes - available,
                    ..Resources::default()
                })
                .unwrap();
            let before = [runtime.used(), tenant.used()];
            assert!(
                Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers: 2,
                        capacity: 1,
                        requests: 1,
                        yield_samples: if available == 65536 { 65536 } else { 1 },
                        ..SchedulerConfig::default()
                    }
                )
                .is_err()
            );
            assert_eq!([runtime.used(), tenant.used()], before);
            drop(fill);
        }
        drop(tenant);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn scheduler_explicit_initializer_pool_preserves_states_and_rejects_foreign_or_busy_pools() {
    let (runtime, tenant, scheduler) = fixture(1, 4);
    let handle = scheduler.handle();
    let module = module();
    let pool = StackPool::new_accounted(&tenant, 1, 1).unwrap();
    let baseline = runtime.used();
    for _ in 0..2 {
        let pid = handle
            .spawn_with_heap_in_pool(&module, quota(), 4, &pool)
            .unwrap();
        assert_eq!(pool.stats().cached, 1);
        assert_eq!(pool.stats().active, 0);
        assert_eq!(handle.snapshot(pid).unwrap().committed_state, Some(0));
        let request = handle
            .request(
                pid,
                &module.handler("Bump").unwrap(),
                &[7],
                32,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(reply(request), RequestOutcome::Reply(7));
        handle.stop(pid).unwrap();
        wait_until(|| handle.snapshot(pid).is_err());
    }
    let other = runtime.tenant_accounted(quota()).unwrap();
    let foreign = StackPool::new_accounted(&other, 1, 1).unwrap();
    let unaccounted = StackPool::new(1, 1).unwrap();
    for invalid in [&foreign, &unaccounted] {
        let before = runtime.used();
        assert!(
            handle
                .spawn_with_heap_in_pool(&module, quota(), 4, invalid)
                .is_err()
        );
        assert_eq!(runtime.used(), before);
    }
    let occupied = tenant.process_accounted(quota()).unwrap();
    let bound = pool.for_process(&occupied).unwrap();
    let stack = bound.acquire().unwrap();
    let before = runtime.used();
    assert!(
        handle
            .spawn_with_heap_in_pool(&module, quota(), 4, &pool)
            .is_err()
    );
    assert_eq!(runtime.used(), before);
    drop((stack, bound, occupied));
    let pid = handle
        .spawn_with_heap_in_pool(&module, quota(), 4, &pool)
        .unwrap();
    handle.stop(pid).unwrap();
    drop((handle, scheduler, module, foreign, unaccounted, other));
    assert_eq!(pool.stats().active, 0);
    assert_eq!(pool.stats().cached, 1);
    assert!(runtime.used().bytes <= baseline.bytes);
    drop((pool, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_explicit_initializer_pool_rolls_back_quota_and_initializer_failure() {
    let (runtime, tenant, scheduler) = fixture(1, 2);
    let handle = scheduler.handle();
    let mut failed = module();
    Arc::get_mut(&mut failed.inner).unwrap().initializer = fail;
    let module = module();
    let pool = StackPool::new_accounted(&tenant, 1, 1).unwrap();
    let pid = handle
        .spawn_with_heap_in_pool(&module, quota(), 4, &pool)
        .unwrap();
    handle.stop(pid).unwrap();
    wait_until(|| handle.snapshot(pid).is_err());
    let baseline = runtime.used();
    assert!(
        handle
            .spawn_with_heap_in_pool(&failed, quota(), 4, &pool)
            .is_err()
    );
    assert_eq!(runtime.used(), baseline);
    assert!(
        handle
            .spawn_with_heap_in_pool(&module, limits(128 << 10), 4, &pool)
            .is_err()
    );
    assert_eq!(runtime.used(), baseline);
    for limited in [&tenant, &runtime] {
        let fill = limited
            .reserve(Resources {
                bytes: limited.limit().bytes - limited.used().bytes - 4095,
                ..Resources::default()
            })
            .unwrap();
        let before = runtime.used();
        assert!(
            handle
                .spawn_with_heap_in_pool(&module, quota(), 4, &pool)
                .is_err()
        );
        assert_eq!(runtime.used(), before);
        drop(fill);
    }
    let pid = handle
        .spawn_with_heap_in_pool(&module, quota(), 4, &pool)
        .unwrap();
    assert_eq!(handle.snapshot(pid).unwrap().committed_state, Some(0));
    drop((scheduler, handle, pool, module, failed, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn supervisor_does_not_retain_explicit_initializer_pool_across_restart() {
    fn assert_send_sync<Value: Send + Sync>() {}
    assert_send_sync::<SchedulerSupervisor>();
    let (runtime, tenant, mut supervisor) = supervisor_fixture(2);
    let handle = supervisor.handle();
    let module = module();
    let pool = StackPool::new_accounted(&tenant, 1, 1).unwrap();
    let child = supervisor
        .spawn_with_heap_in_pool(
            &module,
            quota(),
            4,
            RestartPolicy::OnFailure {
                max_restarts: 1,
                within: Duration::from_secs(60),
            },
            &pool,
        )
        .unwrap();
    drop(pool);
    let pid = supervisor.current_pid(child).unwrap();
    assert_eq!(
        reply(
            handle
                .request(
                    pid,
                    &module.handler("FailRequest").unwrap(),
                    &[],
                    32,
                    Duration::from_secs(5)
                )
                .unwrap()
        ),
        RequestOutcome::Failed
    );
    let mut replacement = None;
    wait_until(|| {
        if let Some(event) = supervisor.poll() {
            let SchedulerRestartStatus::Restarted(pid) = event.restart else {
                panic!("unexpected restart")
            };
            replacement = Some(pid);
        }
        replacement.is_some()
    });
    let pid = replacement.unwrap();
    assert_eq!(
        reply(
            handle
                .request(
                    pid,
                    &module.handler("Bump").unwrap(),
                    &[9],
                    32,
                    Duration::from_secs(5)
                )
                .unwrap()
        ),
        RequestOutcome::Reply(9)
    );
    supervisor.stop(child).unwrap();
    drop((handle, supervisor, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_timer_yields_have_worker_and_pid_identity_without_losing_cleanup() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 2,
            requests: 2,
            yield_samples: 1,
            max_spin: Duration::ZERO,
            slice_steps: u64::MAX,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = spinning_module();
    let actors: Vec<_> = (0..2)
        .map(|_| handle.spawn(&module, quota()).unwrap())
        .collect();
    for pid in &actors {
        handle
            .send(*pid, &module.handler("Spin").unwrap(), &[], u64::MAX)
            .unwrap();
    }
    for worker in 0..2 {
        wait_until_deadline_or_report(
            Duration::from_secs(30),
            || handle.yield_statistics(worker).unwrap().unwrap().dropped > 0,
            || {
                let per_worker: Vec<_> = (0..2)
                    .map(|w| handle.yield_statistics(w).unwrap().unwrap())
                    .collect();
                format!(
                    "waiting for worker {worker} to drop a yield sample; per-worker yield statistics: {per_worker:#?}; contention: {:#?}",
                    handle.contention_statistics()
                )
            },
        );
    }
    for pid in &actors {
        handle.stop(*pid).unwrap();
    }
    drop(scheduler);
    let mut observed_pids = Vec::new();
    for worker in 0..2 {
        let sample = handle.take_yield_sample(worker).unwrap().unwrap();
        assert_eq!(sample.worker, worker);
        assert!(actors.contains(&sample.pid));
        observed_pids.push(sample.pid);
        assert_eq!(sample.sequence, 1);
        assert!(sample.observation.yielded_at >= sample.observation.requested_at);
        assert!(handle.take_yield_sample(worker).unwrap().is_none());
        let statistics = handle.yield_statistics(worker).unwrap().unwrap();
        let counters = statistics.preemption.counters;
        assert!(statistics.dropped >= 1);
        assert_eq!(statistics.retained, 0);
        assert_eq!(statistics.taken, 1);
        assert_eq!(statistics.published, statistics.taken + statistics.dropped);
        assert_eq!(counters.confirmed, statistics.published);
        assert_eq!(counters.consumed, counters.confirmed);
        assert_eq!(
            counters.requests,
            counters.coalesced + counters.consumed + counters.cleared
        );
        assert!(!counters.overflowed && !statistics.overflowed);
        assert!(statistics.preemption.pending_since.is_none());
    }
    assert_ne!(observed_pids[0], observed_pids[1]);
    drop((handle, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_start_admission_failure_restores_front_message_and_other_actors_progress() {
    let (runtime, tenant, scheduler) = fixture(2, 3);
    let handle = scheduler.handle();
    let module = module();
    // The one queued `Bump` fills the quota: nothing else may be accepted. The
    // baseline probe uses the same quota so it pre-pays the same actor metadata.
    let mut limited = quota();
    limited.messages = 1;
    let original = handle.spawn(&module, limited).unwrap();
    let baseline = handle.snapshot(original).unwrap().resources.bytes;
    handle.stop(original).unwrap();
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a stateless POSIX query with no pointer preconditions.
    let page_bytes = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    limited.bytes = baseline
        + crate::stack_pool::EXECUTION_STACK_BYTES as u64
        + page_bytes
        + crate::execution::INVOCATION_OVERHEAD;
    let constrained = handle.spawn(&module, limited).unwrap();
    let queued = handle
        .request(
            constrained,
            &module.handler("Bump").unwrap(),
            &[7],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    let healthy = handle.spawn(&module, quota()).unwrap();
    for expected in 1..=8 {
        let result = handle
            .request(
                healthy,
                &module.handler("Bump").unwrap(),
                &[1],
                32,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(reply(result), RequestOutcome::Reply(expected));
        let snapshot = handle.snapshot(constrained).unwrap();
        assert_eq!(snapshot.committed_state, Some(0));
        assert_eq!(snapshot.resources.messages, 1);
        assert!(
            handle
                .send(constrained, &module.handler("Add").unwrap(), &[1], 32)
                .is_err()
        );
    }
    handle.stop(constrained).unwrap();
    assert_eq!(reply(queued), RequestOutcome::Failed);
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_configuration_and_startup_admission_roll_back() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let baseline = runtime.used();
    for config in [
        SchedulerConfig {
            workers: 0,
            ..SchedulerConfig::default()
        },
        SchedulerConfig {
            workers: 17,
            ..SchedulerConfig::default()
        },
        SchedulerConfig {
            capacity: 0,
            ..SchedulerConfig::default()
        },
        SchedulerConfig {
            capacity: wings_abi::MAX_ACTOR_SLOTS as usize + 1,
            ..SchedulerConfig::default()
        },
        SchedulerConfig {
            requests: wings_abi::MAX_REQUEST_SLOTS as usize + 1,
            ..SchedulerConfig::default()
        },
        SchedulerConfig {
            slice_steps: 0,
            ..SchedulerConfig::default()
        },
        SchedulerConfig {
            quantum: Duration::ZERO,
            ..SchedulerConfig::default()
        },
    ] {
        assert!(Scheduler::new(&tenant, config).is_err());
        assert_eq!(runtime.used(), baseline);
    }
    for bytes in [4 << 20, 17 << 18] {
        let small = runtime.tenant_accounted(limits(bytes)).unwrap();
        let baseline = runtime.used();
        assert!(
            Scheduler::new(
                &small,
                SchedulerConfig {
                    workers: 2,
                    capacity: 16,
                    requests: 4,
                    ..SchedulerConfig::default()
                }
            )
            .is_err()
        );
        assert_eq!(runtime.used(), baseline);
    }
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_idle_capacity_does_not_premap_all_execution_stacks() {
    let runtime = ResourceAccount::runtime(limits(16 << 20));
    let tenant = runtime.tenant_accounted(limits(16 << 20)).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 256,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    assert!(runtime.used().bytes < 12 << 20);
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, quota()).unwrap();
    assert_eq!(
        reply(
            handle
                .request(
                    pid,
                    &module.handler("Bump").unwrap(),
                    &[7],
                    32,
                    Duration::from_secs(5)
                )
                .unwrap()
        ),
        RequestOutcome::Reply(7)
    );
    assert!(runtime.used().bytes < 12 << 20);
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_bool_replies_and_initializer_failure_preserve_budget() {
    let (runtime, tenant, scheduler) = fixture(2, 2);
    let handle = scheduler.handle();
    let mut failed = module();
    Arc::get_mut(&mut failed.inner).unwrap().initializer = fail;
    let baseline = runtime.used();
    assert!(handle.spawn(&failed, quota()).is_err());
    assert_eq!(runtime.used(), baseline);
    let mut module = module();
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].reply = Some(ValueType::Bool);
    let pid = handle.spawn(&module, quota()).unwrap();
    let result = handle
        .request(
            pid,
            &module.handler("Bump").unwrap(),
            &[1],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(result), RequestOutcome::Reply(1));
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
