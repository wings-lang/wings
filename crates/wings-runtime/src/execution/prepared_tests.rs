use super::fibers::{ActiveReusableFiber, PreparedFiber};
use super::*;

struct ExecFixture {
    runtime: ResourceAccount,
    tenant: ResourceAccount,
    account: ResourceAccount,
    pool: StackPool,
    preemption: PreemptionToken,
    fibers: WorkerFibers,
    module: ScalarModule,
}

impl ExecFixture {
    fn new(max_cached: usize) -> Self {
        let limits = Resources {
            bytes: 16 << 20,
            processes: 16,
            messages: 64,
            requests: 16,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let pool = StackPool::new_on_demand(&tenant, 2, max_cached)
            .unwrap()
            .for_process(&account)
            .unwrap();
        let preemption = PreemptionToken::default();
        let fibers = WorkerFibers::new(&pool, &preemption, 1 << 20);
        let module = crate::tests::module();
        Self {
            runtime,
            tenant,
            account,
            pool,
            preemption,
            fibers,
            module,
        }
    }
}

fn missing_coroutine_prepared(pool: &StackPool) -> PreparedFiber {
    PreparedFiber {
        active: ActiveReusableFiber {
            coroutine: None,
            stack_charge: None,
            pool: pool.clone(),
            _cancellation: None,
        },
        control_charge: None,
    }
}

#[test]
fn prepared_fiber_into_ready_task_runs_and_recycles() {
    let fx = ExecFixture::new(0);
    let ExecFixture {
        runtime,
        tenant,
        account,
        pool,
        preemption: _,
        mut fibers,
        module,
    } = fx;
    let process = module.instantiate_in_pool(&pool).unwrap();
    let prepared = fibers.prepare(&process, &account).unwrap();
    let handler = module.handler("Get").unwrap().index;
    let cancellation = CancellationToken::default();
    let task = match prepared.into_ready_task(
        &fibers,
        process,
        FiberCall {
            handler,
            arguments: &[],
            payload: None,
            max_steps: 64,
            inline: None,
        },
        &cancellation,
    ) {
        Ok(task) => task,
        Err(_) => panic!("into_ready_task failed"),
    };
    assert!(task.is_active());
    let mut task = task;
    let status = task.resume_with_fibers(64, &mut fibers).unwrap();
    assert!(matches!(status, ExecutionStatus::Complete(Some(0))));
    assert!(!task.is_active());
    let process = task.into_process();
    assert_eq!(process.state, 0);
    drop((process, fibers, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn prepared_fiber_run_first_slice_completes_and_suspends() {
    let fx = ExecFixture::new(0);
    let ExecFixture {
        runtime,
        tenant,
        account,
        pool,
        preemption: _,
        mut fibers,
        module,
    } = fx;
    let cancellation = CancellationToken::default();

    let process = module.instantiate_in_pool(&pool).unwrap();
    let prepared = fibers.prepare(&process, &account).unwrap();
    let handler = module.handler("Get").unwrap().index;
    let (process, snapshot, result) = match prepared.run_first_slice(
        &mut fibers,
        process,
        FiberCall {
            handler,
            arguments: &[],
            payload: None,
            max_steps: 64,
            inline: None,
        },
        FirstSliceControl {
            slice_steps: 64,
            cancellation: cancellation.flag.word(),
        },
        || cancellation.clone(),
    ) {
        Ok(value) => value,
        Err(_) => panic!("run_first_slice should complete"),
    };
    assert_eq!(snapshot.phase, ExecutionPhase::Complete);
    assert!(matches!(result, Ok(ExecutionStatus::Complete(Some(0)))));
    drop(process);

    let process = module.instantiate_in_pool(&pool).unwrap();
    let prepared = fibers.prepare(&process, &account).unwrap();
    let handler = module.handler("Bump").unwrap().index;
    let task = match prepared.run_first_slice(
        &mut fibers,
        process,
        FiberCall {
            handler,
            arguments: &[1],
            payload: None,
            max_steps: 64,
            inline: None,
        },
        FirstSliceControl {
            slice_steps: 1,
            cancellation: cancellation.flag.word(),
        },
        || cancellation.clone(),
    ) {
        Err(task) => task,
        Ok(_) => panic!("run_first_slice should suspend"),
    };
    let mut task = task;
    let status = task.resume_with_fibers(64, &mut fibers).unwrap();
    assert!(matches!(status, ExecutionStatus::Complete(Some(1))));

    drop((task, fibers, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn prepared_fiber_missing_coroutine_reports_errors() {
    let fx = ExecFixture::new(0);
    let ExecFixture {
        runtime,
        tenant,
        account,
        pool,
        preemption: _,
        mut fibers,
        module,
    } = fx;
    let cancellation = CancellationToken::default();

    let process = module.instantiate_in_pool(&pool).unwrap();
    let prepared = missing_coroutine_prepared(&pool);
    let result = prepared.into_ready_task(
        &fibers,
        process,
        FiberCall {
            handler: 0,
            arguments: &[],
            payload: None,
            max_steps: 64,
            inline: None,
        },
        &cancellation,
    );
    assert!(result.is_err());
    drop(result);

    let process = module.instantiate_in_pool(&pool).unwrap();
    let prepared = missing_coroutine_prepared(&pool);
    match prepared.run_first_slice(
        &mut fibers,
        process,
        FiberCall {
            handler: 0,
            arguments: &[],
            payload: None,
            max_steps: 64,
            inline: None,
        },
        FirstSliceControl {
            slice_steps: 64,
            cancellation: cancellation.flag.word(),
        },
        || cancellation.clone(),
    ) {
        Ok((_, snapshot, result)) => {
            assert_eq!(snapshot.phase, ExecutionPhase::Failed);
            assert!(result.is_err());
        }
        Err(_) => panic!("missing coroutine should not suspend"),
    }

    drop((fibers, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn prepared_direct_release_covers_cold_else_fast_and_borrowed_leases() {
    let fx = ExecFixture::new(1);
    let ExecFixture {
        runtime,
        tenant,
        account,
        pool,
        preemption,
        mut fibers,
        ..
    } = fx;

    let prepared = fibers.prepare_direct_parts(false, &account).unwrap();
    prepared.release(&mut fibers, &account);
    assert!(fibers.direct_parked.is_some());

    let prepared = fibers.prepare_direct_parts(false, &account).unwrap();
    prepared.release(&mut fibers, &account);
    assert!(fibers.direct_parked.is_some());

    let parked = fibers.direct_parked.take().unwrap();
    let prepared = fibers.prepare_direct_parts(false, &account).unwrap();
    fibers.direct_parked = Some(parked);
    prepared.release(&mut fibers, &account);

    let mut fibers2 = WorkerFibers::new(&pool, &preemption, 1 << 20);
    let prepared = fibers2.prepare_direct_parts(false, &account).unwrap();
    prepared.release(&mut fibers2, &account);
    assert!(fibers2.direct_parked.is_some());

    drop((fibers2, fibers, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn prepared_direct_prepare_errors_and_unreleased_lease_drop() {
    let mut fx = ExecFixture::new(0);
    assert!(fx.fibers.prepare_direct_parts(true, &fx.account).is_err());
    assert!(fx.fibers.prepare_direct_parts(false, &fx.tenant).is_err());
    let prepared = fx.fibers.prepare_direct_parts(false, &fx.account).unwrap();
    drop(prepared);

    let ExecFixture {
        runtime,
        tenant,
        account,
        pool,
        fibers,
        ..
    } = fx;
    drop((fibers, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn prepared_direct_run_parts_covers_success_and_failure_snapshots() {
    let fx = ExecFixture::new(0);
    let ExecFixture {
        runtime,
        tenant,
        account,
        pool,
        mut fibers,
        module,
        ..
    } = fx;
    let prepared = fibers.prepare_direct_parts(false, &account).unwrap();
    let cancellation = CancellationToken::default();
    let flag = cancellation.flag.word();
    let mut batch = DirectBatchContext::new();
    let mut state = 0i64;
    let mut failed = false;
    let mut heap: Option<Box<AotHeap>> = None;

    let get = module.handler("Get").unwrap().index;
    let (snapshot, result) = prepared.run_parts(
        ProcessStateMut {
            module: &module,
            state: &mut state,
            failed: &mut failed,
            heap: &mut heap,
        },
        DirectCall {
            handler: get,
            arguments: &[],
            max_steps: 64,
            slice_steps: 64,
            cancellation: flag,
            inline: None,
        },
        &mut batch,
    );
    assert_eq!(snapshot.phase, ExecutionPhase::Complete);
    assert!(result.is_ok());
    assert_eq!(state, 0);

    let fail = module.handler("Fail").unwrap().index;
    let (snapshot, result) = prepared.run_parts(
        ProcessStateMut {
            module: &module,
            state: &mut state,
            failed: &mut failed,
            heap: &mut heap,
        },
        DirectCall {
            handler: fail,
            arguments: &[],
            max_steps: 64,
            slice_steps: 64,
            cancellation: flag,
            inline: None,
        },
        &mut batch,
    );
    assert_eq!(snapshot.phase, ExecutionPhase::Failed);
    assert!(result.is_err());
    assert!(snapshot.fault.is_some());

    drop(prepared);
    drop((fibers, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
