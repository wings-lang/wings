use super::*;
use wings_abi::EFFECT_MONITOR;

#[test]
fn supervisor_intensity_escalation_notifies_monitor_and_parent_supervisor() {
    unsafe extern "C" fn watcher_watch(
        state: i64,
        target_cap: i64,
        _a1: i64,
        _a2: i64,
        _args: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime passes a valid `ScalarContext`; read `effect_call` without holding `&mut`.
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        let request = EffectRequest {
            operation: EFFECT_MONITOR,
            handler: 1,
            target: target_cap,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut out = 0i64;
        // SAFETY: `context` is valid and unaliased; `request` and `out` live for the call.
        let status = unsafe { effect_call(context, &request, &mut out) };
        if status != STATUS_OK {
            return status;
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
        STATUS_OK
    }

    unsafe extern "C" fn watcher_down(
        _state: i64,
        _dead: i64,
        reason: i64,
        _a2: i64,
        _args: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state: reason,
                reply: 0,
            };
        }
        STATUS_OK
    }

    let watcher_manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "Watcher".into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![
            Handler {
                public: false,
                source_line: None,
                name: "watch".into(),
                kind: HandlerKind::Message,
                parameters: vec![("target".into(), ValueType::Pid)],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: false,
                source_line: None,
                name: "down".into(),
                kind: HandlerKind::Down,
                parameters: vec![
                    ("dead".into(), ValueType::Pid),
                    ("reason".into(), ValueType::Int),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "read".into(),
                kind: HandlerKind::Request,
                parameters: vec![],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: vec![],
                completion: None,
            },
        ],
        records: vec![],
        list_schemas: vec![],
        map_schemas: Vec::new(),
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    watcher_manifest.validate().unwrap();
    let watcher_mod = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest: watcher_manifest,
            initializer: initialize,
            entries: vec![
                watcher_watch as ScalarEntry,
                watcher_down as ScalarEntry,
                worker_read as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };

    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 24,
            requests: 24,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let worker = worker_module("Worker");
    // LeafSup allows max_restarts = 1; second crash within 5s escalates.
    let leaf_sup = make_supervisor(
        "LeafSup",
        SupervisorStrategy::OneForOne,
        1,
        5_000,
        vec![(
            "w",
            "Worker",
            ChildRestart::Permanent,
            sup_query_0,
            start_w0_c0,
        )],
    );
    // RootSup supervises LeafSup (actor index 1) and restarts it on escalation.
    let root_sup = make_supervisor(
        "RootSup",
        SupervisorStrategy::OneForOne,
        2,
        5_000,
        vec![(
            "leaf",
            "LeafSup",
            ChildRestart::Permanent,
            sup_query_0,
            start_leaf_a1_c0,
        )],
    );
    handle
        .register_modules(&[
            worker.clone(),
            leaf_sup.clone(),
            root_sup.clone(),
            watcher_mod.clone(),
        ])
        .unwrap();

    let crash = worker.handler("crash").unwrap();
    let q_w = leaf_sup.handler("w").unwrap();
    let q_leaf = root_sup.handler("leaf").unwrap();

    let watcher = handle.spawn(&watcher_mod, quota()).unwrap();
    // Spawn RootSup -> LeafSup -> Worker, watch LeafSup from Watcher.
    let root = handle.spawn(&root_sup, quota()).unwrap();
    let leaf1_cap = req_reply(
        handle
            .request(root, &q_leaf, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let leaf1_pid = root.decode_peer(leaf1_cap).unwrap();
    let watch_h = watcher_mod.handler("watch").unwrap();
    let read_w = watcher_mod.handler("read").unwrap();
    handle
        .send_values(watcher, &watch_h, &[MessageValue::Pid(leaf1_cap)], 64)
        .unwrap();
    wait_until(
        || handle.snapshot(watcher).unwrap().queued == 0,
        "watcher processes monitor registration",
    );

    let w1_cap = req_reply(
        handle
            .request(leaf1_pid, &q_w, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    // Crash #1: admitted by LeafSup (max_restarts = 1)
    handle
        .send(root.decode_peer(w1_cap).unwrap(), &crash, &[], 64)
        .unwrap();
    wait_until(
        || {
            let c = req_reply(
                handle
                    .request(leaf1_pid, &q_w, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            c > 0 && c != w1_cap
        },
        "leaf should restart worker on first crash",
    );
    let w2_cap = req_reply(
        handle
            .request(leaf1_pid, &q_w, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    // Crash #2: exceeds LeafSup intensity -> LeafSup escalates with STATUS_FAILED ->
    // Watcher receives Down(STATUS_FAILED) AND RootSup restarts LeafSup with a fresh Worker!
    handle
        .send(root.decode_peer(w2_cap).unwrap(), &crash, &[], 64)
        .unwrap();
    wait_until(
        || {
            req_reply(
                handle
                    .request(watcher, &read_w, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            ) == i64::from(STATUS_FAILED)
        },
        "watcher should receive STATUS_FAILED when LeafSup escalates",
    );
    wait_until(
        || {
            let c = req_reply(
                handle
                    .request(root, &q_leaf, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            c > 0 && c != leaf1_cap
        },
        "RootSup should restart LeafSup after escalation",
    );
    let leaf2_cap = req_reply(
        handle
            .request(root, &q_leaf, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let leaf2_pid = root.decode_peer(leaf2_cap).unwrap();
    let w3_cap = req_reply(
        handle
            .request(leaf2_pid, &q_w, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    assert!(w3_cap > 0 && w3_cap != w2_cap);

    handle.stop(root).unwrap();
    handle.stop(watcher).unwrap();
    wait_until(
        || {
            let u = tenant.used();
            u.processes == 0 && u.messages == 0 && u.requests == 0
        },
        "all nested supervisor quotas must refund",
    );
    drop((handle, scheduler));
    assert_eq!(tenant.used(), Resources::default());
}
