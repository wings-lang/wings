use super::*;
use wings_abi::{HEAP_MAP_EMPTY, HEAP_MAP_SET, HandlerKind};

unsafe extern "C" fn return_map(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`; `map` is disjoint from `next`,
    // `args` is a stack `[i64; 3]`, and `roots` is restored before `frame` leaves scope.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut map = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut map);
        if status != STATUS_OK {
            return status;
        }
        for (key, value) in [(1i64, 10i64), (2, 20)] {
            let frame = wings_abi::ShadowFrame {
                previous: (*context).roots,
                slots: &map,
                count: 1,
            };
            (*context).roots = &frame;
            let args = [map as i64, key, value];
            let mut next = 0u64;
            let status = heap_call(
                context,
                HEAP_MAP_SET,
                args.as_ptr() as usize as u64,
                &mut next,
            );
            (*context).roots = frame.previous;
            if status != STATUS_OK {
                return status;
            }
            map = next;
        }
        (*context).output = ScalarOutput {
            state: 0,
            reply: map as i64,
        };
    }
    STATUS_OK
}

fn map_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "MapReply".into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "GetMap".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::MapRef(0)),
            source_parameters: None,
            context: vec![],
            completion: None,
        }],
        schemas: wings_abi::TypeSchemas {
            maps: vec![wings_abi::MapSchema {
                key: ValueType::Int,
                value: ValueType::Int,
            }],
            ..wings_abi::TypeSchemas::default()
        },
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
            entries: vec![return_map as ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

#[test]
fn scalar_process_invoke_value_exports_map_reply() {
    let limits = limits(32 << 20);
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0)
        .unwrap()
        .for_process(&account)
        .unwrap();
    let module = map_module();
    let mut process = module.instantiate_with_heap(&pool, &account, 8).unwrap();
    let handler = module.handler("GetMap").unwrap();
    let value = process
        .invoke_value(&handler, &[], 4096, &CancellationToken::default())
        .unwrap()
        .unwrap();
    match value {
        ReplyValue::TypedList(reply) => {
            assert_eq!(reply.len(), 2);
            assert!(!reply.is_empty());
            let text = format!("{reply:?}");
            assert!(text.contains("Map"), "{text}");
        }
        other => panic!("expected typed map reply, got {other:?}"),
    }
    drop((process, pool, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_request_returns_cross_actor_map_reply() {
    let quota = Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(quota);
    let tenant = runtime.tenant_accounted(quota).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = map_module();
    handle
        .register_modules(std::slice::from_ref(&module))
        .unwrap();
    let pid = handle.spawn(&module, quota).unwrap();
    let handler = module.handler("GetMap").unwrap();
    let mut ticket = handle
        .request(pid, &handler, &[], 4096, Duration::from_secs(2))
        .unwrap();
    let outcome = ticket.wait(Duration::from_secs(2)).unwrap().unwrap();
    drop(ticket);
    handle.stop(pid).unwrap();
    let outcome = match outcome {
        RequestOutcome::ReplyTypedList(reply) => {
            assert_eq!(reply.len(), 2);
            RequestOutcome::ReplyTypedList(reply)
        }
        other => panic!("expected typed map outcome, got {other:?}"),
    };
    match outcome
        .into_reply_value(Some(ValueType::MapRef(0)))
        .unwrap()
    {
        ReplyValue::TypedList(reply) => assert_eq!(reply.len(), 2),
        other => panic!("expected typed map reply, got {other:?}"),
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
