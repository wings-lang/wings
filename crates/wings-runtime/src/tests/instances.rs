use super::*;

#[test]
fn module_instances_share_schema_but_have_independent_state_and_failure() {
    let module = module();
    let mut first = module.instantiate().unwrap();
    let mut second = module.clone().instantiate().unwrap();
    let bump = module.handler("Bump").unwrap();
    assert_eq!(
        first
            .invoke_handler(&bump, &[5], 4, &CancellationToken::default())
            .unwrap(),
        Some(5)
    );
    assert_eq!(second.invoke("Get", &[]).unwrap(), Some(0));
    assert!(first.invoke("Fail", &[]).is_err());
    assert_eq!(first.state, 5);
    assert!(first.invoke("Get", &[]).is_err());
    assert_eq!(second.invoke("Bump", &[3]).unwrap(), Some(3));
    assert_eq!(module.manifest().process, "RuntimeFixture");
}

#[test]
fn handler_identity_is_module_bound_not_just_schema_bound() {
    let first = module();
    let other = module();
    let mut process = first.instantiate().unwrap();
    let foreign = other.handler("Get").unwrap();
    assert!(
        process
            .invoke_handler(&foreign, &[], 10, &CancellationToken::default())
            .unwrap_err()
            .contains("different module")
    );
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(0));
    assert!(first.handler("Missing").is_err());
    assert_eq!(
        first.handler("Ack").unwrap().schema().reply,
        Some(ValueType::Unit)
    );
}

#[test]
fn invalid_arguments_and_names_do_not_poison_a_process() {
    let mut process = module().instantiate().unwrap();
    for (name, arguments) in [
        ("Missing", vec![]),
        ("Bump", vec![]),
        ("Bump", vec![1, 2]),
        ("Bool", vec![-1]),
        ("Bool", vec![2]),
        ("Unit", vec![1]),
    ] {
        assert!(process.invoke(name, &arguments).is_err());
        assert!(!process.failed);
        assert_eq!(process.state, 0);
    }
    for value in [0, 1] {
        assert_eq!(process.invoke("Bool", &[value]).unwrap(), None);
    }
    assert_eq!(process.invoke("Unit", &[0]).unwrap(), None);
    assert_eq!(process.invoke("Ack", &[]).unwrap(), Some(0));
}

#[test]
fn immutable_modules_and_handler_ids_are_send_sync_without_unsafe_impls() {
    fn assert_send_sync<Value: Send + Sync>() {}
    assert_send_sync::<ScalarModule>();
    assert_send_sync::<HandlerId>();
    assert_send_sync::<crate::module::ModuleData>();
    assert_send_sync::<crate::module::ModuleLease>();
    let module = module();
    let handler = module.handler("Add").unwrap();
    let other = handler.clone();
    let module = std::thread::spawn(move || {
        assert!(Arc::ptr_eq(&module.inner, &handler.module.inner));
        module
    })
    .join()
    .unwrap();
    assert!(Arc::ptr_eq(&module.inner, &other.module.inner));
}

#[test]
fn stack_pools_and_suspended_tasks_are_send_for_cross_core_migration() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<StackPool>();
    assert_sync::<StackPool>();
    assert_send::<ScalarProcess>();
    assert_send::<ScalarTask>();

    // Suspend a task on the current thread and migrate it to another OS thread
    // to verify cross-thread fiber resumption and stack pool return.
    let module = module();
    let pool = StackPool::new(2, 1).unwrap();
    let process = module.instantiate_in_pool(&pool).unwrap();
    let mut task = ScalarTask::new(process);
    let handler = module.handler("Bump").unwrap();
    let cancel = CancellationToken::default();
    let preempt = PreemptionToken::default();
    task.start(&handler, &[19], 64, &cancel, &preempt, &pool)
        .unwrap();
    let status = std::thread::spawn(move || task.resume(64))
        .join()
        .unwrap()
        .unwrap();
    assert_eq!(status, ExecutionStatus::Complete(Some(19)));
}

#[test]
fn detached_scalar_state_moves_once_and_preserves_committed_state() {
    let module = module();
    let mut process = module.instantiate().unwrap();
    assert_eq!(process.invoke("Bump", &[7]).unwrap(), Some(7));
    let mut image = process.detach();
    let pool = StackPool::new(1, 0).unwrap();
    let mut restored = image.attach(&pool).unwrap();
    assert!(image.attach(&pool).is_err());
    assert_eq!(restored.invoke("Get", &[]).unwrap(), Some(7));
    let mut image = restored.detach();
    let value = std::thread::spawn(move || {
        let pool = StackPool::new(1, 0).unwrap();
        let mut process = image.attach(&pool).unwrap();
        process.invoke("Bump", &[5]).unwrap()
    })
    .join()
    .unwrap();
    assert_eq!(value, Some(12));
}

#[test]
fn detached_heap_rejects_other_accounts_without_losing_ownership_or_budget() {
    let runtime = ResourceAccount::runtime(limits(16 << 20));
    let tenant = runtime.tenant_accounted(limits(8 << 20)).unwrap();
    let account = tenant.process_accounted(limits(4 << 20)).unwrap();
    let other = tenant.process_accounted(limits(4 << 20)).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let module = module();
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    assert_eq!(process.invoke("Bump", &[7]).unwrap(), Some(7));
    let mut image = process.detach();
    let baseline = runtime.used();
    let wrong = pool.for_process(&other).unwrap();
    let unaccounted = StackPool::new(1, 0).unwrap();
    assert!(image.attach(&wrong).is_err());
    assert!(image.attach(&pool).is_err());
    assert!(image.attach(&unaccounted).is_err());
    assert_eq!(runtime.used(), baseline);
    let stack = bound.acquire().unwrap();
    let busy_baseline = runtime.used();
    let mut process = image.attach(&bound).unwrap();
    assert!(image.attach(&bound).is_err());
    assert!(
        process
            .invoke("Get", &[])
            .unwrap_err()
            .contains("exhausted")
    );
    assert_eq!(runtime.used(), busy_baseline);
    assert!(!process.failed);
    drop(stack);
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(7));
    let mut image = process.detach();
    drop((bound, wrong, unaccounted, pool));
    let process = std::thread::spawn(move || {
        let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
        let bound = pool.for_process(&account).unwrap();
        let mut process = image.attach(&bound).unwrap();
        assert_eq!(process.invoke("Bump", &[11]).unwrap(), Some(18));
        process.detach()
    })
    .join()
    .unwrap();
    drop((process, other));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn list_message_schema_and_canonical_segments_are_checked_before_execution() {
    use crate::message_values::ListPayload;
    let mut module = module();
    let manifest = &mut Arc::get_mut(&mut module.inner).unwrap().manifest;
    manifest.schemas.lists = vec![ValueType::Int];
    manifest.handlers[0].parameters = vec![
        ("list".into(), ValueType::ListRef(0)),
        ("scalar".into(), ValueType::Int),
        ("flag".into(), ValueType::Bool),
    ];
    module.manifest().validate().unwrap();
    let process = module.instantiate().unwrap();
    let handler = module.handler("Add").unwrap();
    let mut payload = ListPayload {
        mask: 1,
        ..ListPayload::default()
    };
    payload.values.len = 2;
    let arguments = [ListPayload::encode(0, 2), 9, 1];
    assert!(
        process
            .validate_handler_payload_internal(
                &handler,
                &arguments,
                false,
                false,
                &payload,
                &crate::message_values::BytePayload::default()
            )
            .is_ok()
    );
    for mask in [0, 2, 3, 4, u64::MAX] {
        let invalid = ListPayload {
            mask,
            ..payload.clone()
        };
        assert!(
            process
                .validate_handler_payload_internal(
                    &handler,
                    &arguments,
                    false,
                    false,
                    &invalid,
                    &crate::message_values::BytePayload::default()
                )
                .is_err()
        );
    }
    for encoded in [
        -1,
        ListPayload::encode(1, 2),
        ListPayload::encode(0, 1),
        ListPayload::encode(0, 3),
    ] {
        assert!(
            process
                .validate_handler_payload_internal(
                    &handler,
                    &[encoded, 9, 1],
                    false,
                    false,
                    &payload,
                    &crate::message_values::BytePayload::default()
                )
                .is_err()
        );
    }
    assert!(
        process
            .validate_handler_payload_internal(
                &handler,
                &arguments,
                false,
                false,
                &ListPayload::default(),
                &crate::message_values::BytePayload::default()
            )
            .is_err()
    );
    assert!(!process.failed);
}
