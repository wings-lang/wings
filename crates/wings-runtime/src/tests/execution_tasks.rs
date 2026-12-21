use super::*;

#[test]
fn cancellation_is_shared_between_clones_and_thread_safe() {
    let token = CancellationToken::default();
    let clone = token.clone();
    std::thread::spawn(move || clone.cancel()).join().unwrap();
    let mut process = module().instantiate().unwrap();
    let error = process
        .invoke_controlled("Bump", &[2], 0, &token)
        .unwrap_err();
    assert!(error.contains("cancelled"));
    assert!(process.failed);
    assert_eq!(process.state, 0);
}

#[test]
fn total_budget_is_exact_and_resets_on_each_successful_invocation() {
    for budget in 0..4 {
        let mut process = module().instantiate().unwrap();
        assert!(
            process
                .invoke_controlled("Bump", &[2], budget, &CancellationToken::default())
                .unwrap_err()
                .contains("budget")
        );
        assert_eq!(process.state, 0);
    }
    let mut process = module().instantiate().unwrap();
    for expected in [2, 4, 6] {
        assert_eq!(
            process
                .invoke_controlled("Bump", &[2], 4, &CancellationToken::default())
                .unwrap(),
            Some(expected)
        );
    }
}

#[test]
fn status_mapping_and_unknown_status_fail_closed() {
    for (status, expected) in [
        (STATUS_OVERFLOW, "overflow"),
        (STATUS_DIVISION_BY_ZERO, "division by zero"),
        (STATUS_CANCELLED, "cancelled"),
        (STATUS_BUDGET_EXHAUSTED, "budget"),
        (STATUS_INVALID_CONTROL, "callback"),
        (STATUS_STACK_EXHAUSTED, "stack exhausted"),
        (STATUS_HEAP_EXHAUSTED, "heap exhausted"),
        (STATUS_INVALID_ROOT, "shadow roots"),
        (u32::MAX, "unknown"),
    ] {
        assert!(check_status(status).unwrap_err().contains(expected));
    }
    assert!(check_status(STATUS_OK).is_ok());
}

#[test]
fn invalid_initializer_state_and_managed_initializer_failure_are_rejected() {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.state = ValueType::Bool;
    data.initializer = invalid_output;
    assert!(
        module
            .instantiate()
            .err()
            .unwrap()
            .contains("invalid scalar state")
    );
    Arc::get_mut(&mut module.inner).unwrap().initializer = fail;
    assert!(
        module
            .instantiate()
            .err()
            .unwrap()
            .contains("division by zero")
    );
}

#[test]
fn invalid_success_output_never_commits_state_and_terminates_process() {
    for (state_type, reply_type) in [
        (ValueType::Bool, Some(ValueType::Int)),
        (ValueType::Int, Some(ValueType::Bool)),
        (ValueType::Int, Some(ValueType::Unit)),
        (ValueType::Int, None),
    ] {
        let mut module = module();
        let data = Arc::get_mut(&mut module.inner).unwrap();
        data.manifest.state = state_type;
        data.manifest.handlers[2].reply = reply_type;
        data.entries[2] = invalid_output;
        let mut process = module.instantiate().unwrap();
        assert!(
            process
                .invoke("Get", &[])
                .unwrap_err()
                .contains("invalid scalar")
        );
        assert_eq!(process.state, 0);
        assert!(process.failed);
    }
}

#[test]
fn task_zero_slice_and_busy_rejection_preserve_the_active_invocation() {
    let module = module();
    let handler = module.handler("Bump").unwrap();
    let pool = StackPool::new(1, 1).unwrap();
    let mut task = ScalarTask::new(module.instantiate().unwrap());
    assert!(task.resume(1).is_err());
    task.start(
        &handler,
        &[7],
        4,
        &CancellationToken::default(),
        &PreemptionToken::default(),
        &pool,
    )
    .unwrap();
    assert!(task.resume(0).is_err());
    assert!(
        task.start(
            &handler,
            &[9],
            4,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool
        )
        .is_err()
    );
    assert!(task.is_active());
    for _ in 0..3 {
        assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
        assert_eq!(task.committed_state(), 0);
        assert_eq!(pool.stats().active, 1);
    }
    assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Complete(Some(7)));
    assert!(!task.is_active());
    assert_eq!(task.committed_state(), 7);
    assert_eq!(pool.stats().active, 0);
    assert!(task.resume(1).is_err());
}

#[test]
fn task_owns_arguments_and_can_move_between_slices_without_replay() {
    let module = module();
    let pool = StackPool::new(1, 0).unwrap();
    let mut task = ScalarTask::new(module.instantiate().unwrap());
    let mut arguments = [11];
    task.start(
        &module.handler("Bump").unwrap(),
        &arguments,
        4,
        &CancellationToken::default(),
        &PreemptionToken::default(),
        &pool,
    )
    .unwrap();
    arguments[0] = 99;
    assert_eq!(arguments[0], 99);
    assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
    let mut moved = vec![task].pop().unwrap();
    assert_eq!(
        moved.resume(3).unwrap(),
        ExecutionStatus::Complete(Some(11))
    );
    let mut process = moved.into_process();
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(11));
}

#[test]
fn cancellation_between_slices_preserves_state_and_releases_stack() {
    let module = module();
    let pool = StackPool::new(1, 1).unwrap();
    let token = CancellationToken::default();
    let mut process = module.instantiate().unwrap();
    {
        let mut execution = process
            .start_in_pool("Bump", &[5], 4, &token, &PreemptionToken::default(), &pool)
            .unwrap();
        assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        token.cancel();
        assert!(execution.resume(3).unwrap_err().contains("cancelled"));
        assert!(execution.resume(1).is_err());
    }
    assert_eq!(process.state, 0);
    assert!(process.failed);
    assert_eq!(pool.stats().active, 0);
}

#[test]
fn preemption_request_suspends_without_cancelling_or_replenishing_budget() {
    let module = module();
    let pool = StackPool::new(1, 1).unwrap();
    let token = PreemptionToken::default();
    token.request();
    let mut task = ScalarTask::new(module.instantiate().unwrap());
    task.start(
        &module.handler("Bump").unwrap(),
        &[5],
        3,
        &CancellationToken::default(),
        &token,
        &pool,
    )
    .unwrap();
    assert_eq!(task.resume(100).unwrap(), ExecutionStatus::Suspended);
    assert_eq!(task.committed_state(), 0);
    assert!(task.resume(100).unwrap_err().contains("budget"));
    assert_eq!(task.committed_state(), 0);
    assert_eq!(pool.stats().active, 0);
}

#[test]
fn dropping_started_and_unstarted_execution_terminates_without_committing() {
    for start in [false, true] {
        let pool = StackPool::new(1, 1).unwrap();
        let mut process = module().instantiate().unwrap();
        let mut execution = process
            .start_in_pool(
                "Bump",
                &[5],
                4,
                &CancellationToken::default(),
                &PreemptionToken::default(),
                &pool,
            )
            .unwrap();
        if start {
            assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        drop(execution);
        assert_eq!(pool.stats().active, 0);
        assert_eq!(process.state, 0);
        assert!(process.invoke("Get", &[]).is_err());
    }
}

#[test]
fn into_process_cancels_an_active_task_but_preserves_an_idle_one() {
    let module = module();
    let mut idle = ScalarTask::new(module.instantiate().unwrap()).into_process();
    assert_eq!(idle.invoke("Get", &[]).unwrap(), Some(0));
    for start in [false, true] {
        let pool = StackPool::new(1, 0).unwrap();
        let mut task = ScalarTask::new(module.instantiate().unwrap());
        task.start(
            &module.handler("Bump").unwrap(),
            &[5],
            4,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool,
        )
        .unwrap();
        if start {
            assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        let mut process = task.into_process();
        assert_eq!(pool.stats().active, 0);
        assert_eq!(process.state, 0);
        assert!(process.invoke("Get", &[]).is_err());
    }
}

#[test]
fn exhausted_stack_pool_rejection_does_not_poison_process() {
    let pool = StackPool::new(1, 0).unwrap();
    let held = pool.acquire().unwrap();
    let mut process = module().instantiate().unwrap();
    assert!(
        process
            .start_in_pool(
                "Bump",
                &[5],
                4,
                &CancellationToken::default(),
                &PreemptionToken::default(),
                &pool
            )
            .err()
            .unwrap()
            .contains("exhausted")
    );
    assert!(!process.failed);
    drop(held);
    let mut execution = process
        .start_in_pool(
            "Bump",
            &[5],
            4,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool,
        )
        .unwrap();
    assert_eq!(
        execution.resume(4).unwrap(),
        ExecutionStatus::Complete(Some(5))
    );
}
