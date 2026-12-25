use super::*;
use std::time::Instant;
use wings_abi::{
    ChildRestart, EFFECT_MONITOR, EFFECT_SUPERVISE_CHILD_PID, EFFECT_SUPERVISE_SPAWN,
    EffectRequest, HandlerKind, STATUS_FAILED, SupervisorChildSpec, SupervisorSpec,
    SupervisorStrategy,
};

fn quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 128,
        requests: 64,
    }
}

fn req_reply(mut ticket: IngressRequest) -> i64 {
    match ticket.wait(Duration::from_secs(3)).unwrap().unwrap() {
        RequestOutcome::Reply(val) => val,
        other => panic!("expected scalar reply, got {other:?}"),
    }
}

fn wait_until(mut cond: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !cond() {
        assert!(Instant::now() < deadline, "{msg}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

unsafe extern "C" fn worker_init(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    if a0 < 0 {
        return STATUS_FAILED;
    }
    unsafe {
        (*context).output = ScalarOutput {
            state: a0,
            reply: 0,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn worker_read(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn worker_crash(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    _context: *mut ScalarContext,
) -> u32 {
    STATUS_FAILED
}

fn worker_module(name: &str) -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: name.into(),
        state: ValueType::Int,
        init_parameters: vec![("seed".into(), ValueType::Int)],
        init_source_parameters: None,
        handlers: vec![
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
            Handler {
                public: true,
                source_line: None,
                name: "crash".into(),
                kind: HandlerKind::Message,
                parameters: vec![],
                reply: None,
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
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: worker_init,
            entries: vec![worker_read as ScalarEntry, worker_crash as ScalarEntry]
                .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

fn emit_child_pid(child: u32, state: i64, context: *mut ScalarContext) -> u32 {
    let ctx = unsafe { &mut *context };
    let Some(effect_call) = ctx.effect_call else {
        return STATUS_INVALID_CONTROL;
    };
    let request = EffectRequest {
        operation: EFFECT_SUPERVISE_CHILD_PID,
        handler: child,
        target: 0,
        arguments: std::ptr::null(),
        count: 0,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut cap = 0i64;
    let status = unsafe { effect_call(context, &request, &mut cap) };
    if status != STATUS_OK {
        return status;
    }
    ctx.output = ScalarOutput { state, reply: cap };
    STATUS_OK
}

fn emit_sup_spawn(
    actor_idx: usize,
    child_idx: usize,
    arg: Option<i64>,
    state: i64,
    context: *mut ScalarContext,
) -> u32 {
    let ctx = unsafe { &mut *context };
    let Some(effect_call) = ctx.effect_call else {
        return STATUS_INVALID_CONTROL;
    };
    let encoded = wings_abi::encode_actor_handler(actor_idx, child_idx).unwrap();
    let args = [arg.unwrap_or(0)];
    let request = EffectRequest {
        operation: EFFECT_SUPERVISE_SPAWN,
        handler: encoded,
        target: 0,
        arguments: if arg.is_some() {
            args.as_ptr()
        } else {
            std::ptr::null()
        },
        count: usize::from(arg.is_some()),
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    let status = unsafe { effect_call(context, &request, &mut out) };
    if status != STATUS_OK {
        return status;
    }
    ctx.output = ScalarOutput { state, reply: 0 };
    STATUS_OK
}

macro_rules! sup_query_fn {
    ($name:ident, $idx:expr) => {
        unsafe extern "C" fn $name(
            s: i64,
            _a0: i64,
            _a1: i64,
            _a2: i64,
            _args: *const i64,
            ctx: *mut ScalarContext,
        ) -> u32 {
            emit_child_pid($idx, s, ctx)
        }
    };
}
macro_rules! sup_start_fn {
    ($name:ident, $actor:expr, $child:expr, $arg:expr) => {
        unsafe extern "C" fn $name(
            s: i64,
            _a0: i64,
            _a1: i64,
            _a2: i64,
            _args: *const i64,
            ctx: *mut ScalarContext,
        ) -> u32 {
            emit_sup_spawn($actor, $child, $arg, s, ctx)
        }
    };
}
sup_query_fn!(sup_query_0, 0);
sup_query_fn!(sup_query_1, 1);
sup_query_fn!(sup_query_2, 2);
sup_start_fn!(start_w0_c0, 0, 0, Some(10));
sup_start_fn!(start_w0_c1, 0, 1, Some(20));
sup_start_fn!(start_w0_c2, 0, 2, Some(30));
sup_start_fn!(start_w0_c1_bad, 0, 1, Some(-1));
sup_start_fn!(start_leaf_a1_c0, 1, 0, None);

fn make_supervisor(
    name: &str,
    strategy: SupervisorStrategy,
    max_restarts: u32,
    within_ms: u64,
    children: Vec<(&str, &str, ChildRestart, ScalarEntry, ScalarEntry)>,
) -> ScalarModule {
    let n = children.len();
    let mut handlers = Vec::with_capacity(n * 2);
    let mut entries = Vec::with_capacity(n * 2);
    let mut specs = Vec::with_capacity(n);
    for (cname, _, _, query_entry, _) in &children {
        handlers.push(Handler {
            public: true,
            source_line: None,
            name: (*cname).into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::Pid),
            source_parameters: None,
            context: vec![],
            completion: None,
        });
        entries.push(*query_entry);
    }
    for (i, (cname, actor, restart, _, start_entry)) in children.into_iter().enumerate() {
        let start_handler = handlers.len() as u16;
        handlers.push(Handler {
            public: false,
            source_line: None,
            name: format!("$sup_start_{i}"),
            kind: HandlerKind::Supervisor,
            parameters: vec![],
            reply: None,
            source_parameters: None,
            context: vec![],
            completion: None,
        });
        entries.push(start_entry);
        specs.push(SupervisorChildSpec {
            name: cname.into(),
            actor: actor.into(),
            restart,
            start_handler,
        });
    }
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: name.into(),
        state: ValueType::Unit,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers,
        records: vec![],
        list_schemas: vec![],
        map_schemas: Vec::new(),
        uses_heap: false,
        capabilities: vec![],
        supervisor: Some(SupervisorSpec {
            strategy,
            max_restarts,
            within_ms,
            children: specs,
            dynamic: None,
        }),
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
            entries: entries.into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

#[test]
fn supervisor_boot_rollback_teardown_and_system_handler_isolation() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let worker = worker_module("Worker");
    let bad_sup = make_supervisor(
        "BadSup",
        SupervisorStrategy::OneForOne,
        2,
        5_000,
        vec![
            (
                "a",
                "Worker",
                ChildRestart::Permanent,
                sup_query_0,
                start_w0_c0,
            ),
            (
                "b",
                "Worker",
                ChildRestart::Permanent,
                sup_query_1,
                start_w0_c1_bad,
            ),
        ],
    );
    let good_sup = make_supervisor(
        "GoodSup",
        SupervisorStrategy::OneForOne,
        2,
        5_000,
        vec![
            (
                "a",
                "Worker",
                ChildRestart::Permanent,
                sup_query_0,
                start_w0_c0,
            ),
            (
                "b",
                "Worker",
                ChildRestart::Permanent,
                sup_query_1,
                start_w0_c1,
            ),
        ],
    );
    handle
        .register_modules(&[worker.clone(), bad_sup.clone(), good_sup.clone()])
        .unwrap();

    let baseline = tenant.used();
    assert!(handle.spawn(&bad_sup, quota()).is_err());
    assert_eq!(tenant.used().processes, baseline.processes);
    assert_eq!(tenant.used().messages, baseline.messages);
    assert_eq!(tenant.used().requests, baseline.requests);

    let sup_pid = handle.spawn(&good_sup, quota()).unwrap();
    let start_h = good_sup.handler("$sup_start_0").unwrap();
    assert!(handle.send(sup_pid, &start_h, &[], 64).is_err());
    assert!(
        handle
            .request(sup_pid, &start_h, &[], 64, Duration::from_secs(1))
            .is_err()
    );

    let qa = good_sup.handler("a").unwrap();
    let qb = good_sup.handler("b").unwrap();
    let cap_a = req_reply(
        handle
            .request(sup_pid, &qa, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let cap_b = req_reply(
        handle
            .request(sup_pid, &qb, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let pid_a = sup_pid.decode_peer(cap_a).unwrap();
    let pid_b = sup_pid.decode_peer(cap_b).unwrap();
    let read = worker.handler("read").unwrap();
    assert_eq!(
        req_reply(
            handle
                .request(pid_a, &read, &[], 64, Duration::from_secs(2))
                .unwrap()
        ),
        10
    );
    assert_eq!(
        req_reply(
            handle
                .request(pid_b, &read, &[], 64, Duration::from_secs(2))
                .unwrap()
        ),
        20
    );

    // Stopping supervisor tears down all owned children and refunds quotas.
    handle.stop(sup_pid).unwrap();
    wait_until(
        || {
            handle.snapshot(sup_pid).is_err()
                && handle.snapshot(pid_a).is_err()
                && handle.snapshot(pid_b).is_err()
        },
        "supervisor stop must tear down children",
    );
    assert_eq!(tenant.used().processes, 0);
    assert_eq!(tenant.used().messages, 0);
    assert_eq!(tenant.used().requests, 0);
    drop((handle, scheduler));
    assert_eq!(
        tenant.used(),
        Resources::default(),
        "dropping scheduler must refund all bytes"
    );
}

#[test]
fn supervisor_one_for_one_and_one_for_all_and_restart_policies() {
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
    let sup_1 = make_supervisor(
        "SupOneForOne",
        SupervisorStrategy::OneForOne,
        4,
        5_000,
        vec![
            (
                "perm",
                "Worker",
                ChildRestart::Permanent,
                sup_query_0,
                start_w0_c0,
            ),
            (
                "trans",
                "Worker",
                ChildRestart::Transient,
                sup_query_1,
                start_w0_c1,
            ),
            (
                "temp",
                "Worker",
                ChildRestart::Temporary,
                sup_query_2,
                start_w0_c2,
            ),
        ],
    );
    let sup_all = make_supervisor(
        "SupOneForAll",
        SupervisorStrategy::OneForAll,
        4,
        5_000,
        vec![
            (
                "a",
                "Worker",
                ChildRestart::Permanent,
                sup_query_0,
                start_w0_c0,
            ),
            (
                "b",
                "Worker",
                ChildRestart::Permanent,
                sup_query_1,
                start_w0_c1,
            ),
        ],
    );
    handle
        .register_modules(&[worker.clone(), sup_1.clone(), sup_all.clone()])
        .unwrap();

    let crash = worker.handler("crash").unwrap();
    let read = worker.handler("read").unwrap();

    // --- OneForOne + Permanent / Transient / Temporary ---
    let s1 = handle.spawn(&sup_1, quota()).unwrap();
    let q_perm = sup_1.handler("perm").unwrap();
    let q_trans = sup_1.handler("trans").unwrap();
    let q_temp = sup_1.handler("temp").unwrap();
    let cap_p1 = req_reply(
        handle
            .request(s1, &q_perm, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let cap_tr1 = req_reply(
        handle
            .request(s1, &q_trans, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let cap_tm1 = req_reply(
        handle
            .request(s1, &q_temp, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );

    // Crash Permanent: only perm restarts, trans stays identical.
    handle
        .send(s1.decode_peer(cap_p1).unwrap(), &crash, &[], 64)
        .unwrap();
    wait_until(
        || {
            let c = req_reply(
                handle
                    .request(s1, &q_perm, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            c > 0 && c != cap_p1
        },
        "permanent child should restart with a new PID",
    );
    let cap_p2 = req_reply(
        handle
            .request(s1, &q_perm, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    assert_eq!(
        req_reply(
            handle
                .request(s1, &q_trans, &[], 64, Duration::from_secs(2))
                .unwrap()
        ),
        cap_tr1
    );
    // Old PID is stale and rejected.
    assert!(
        handle
            .request(
                s1.decode_peer(cap_p1).unwrap(),
                &read,
                &[],
                64,
                Duration::from_secs(1)
            )
            .is_err()
    );
    assert_eq!(
        req_reply(
            handle
                .request(
                    s1.decode_peer(cap_p2).unwrap(),
                    &read,
                    &[],
                    64,
                    Duration::from_secs(2)
                )
                .unwrap()
        ),
        10
    );

    // Normal stop on Permanent still restarts it.
    handle.stop(s1.decode_peer(cap_p2).unwrap()).unwrap();
    wait_until(
        || {
            let c = req_reply(
                handle
                    .request(s1, &q_perm, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            c > 0 && c != cap_p2
        },
        "permanent child should restart on normal stop",
    );

    // Fault on Transient restarts it; normal stop does NOT restart it.
    handle
        .send(s1.decode_peer(cap_tr1).unwrap(), &crash, &[], 64)
        .unwrap();
    wait_until(
        || {
            let c = req_reply(
                handle
                    .request(s1, &q_trans, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            c > 0 && c != cap_tr1
        },
        "transient child should restart on crash",
    );
    let cap_tr2 = req_reply(
        handle
            .request(s1, &q_trans, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    handle.stop(s1.decode_peer(cap_tr2).unwrap()).unwrap();
    wait_until(
        || {
            req_reply(
                handle
                    .request(s1, &q_trans, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            ) == 0
        },
        "transient child should stay null after normal stop",
    );

    // Fault on Temporary does NOT restart it.
    handle
        .send(s1.decode_peer(cap_tm1).unwrap(), &crash, &[], 64)
        .unwrap();
    wait_until(
        || {
            req_reply(
                handle
                    .request(s1, &q_temp, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            ) == 0
        },
        "temporary child should stay null after crash",
    );
    handle.stop(s1).unwrap();

    // --- OneForAll restarts both siblings ---
    let sa = handle.spawn(&sup_all, quota()).unwrap();
    let qa = sup_all.handler("a").unwrap();
    let qb = sup_all.handler("b").unwrap();
    let a1 = req_reply(
        handle
            .request(sa, &qa, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    let b1 = req_reply(
        handle
            .request(sa, &qb, &[], 64, Duration::from_secs(2))
            .unwrap(),
    );
    handle
        .send(sa.decode_peer(a1).unwrap(), &crash, &[], 64)
        .unwrap();
    wait_until(
        || {
            let a2 = req_reply(
                handle
                    .request(sa, &qa, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            let b2 = req_reply(
                handle
                    .request(sa, &qb, &[], 64, Duration::from_secs(2))
                    .unwrap(),
            );
            a2 > 0 && a2 != a1 && b2 > 0 && b2 != b1
        },
        "one_for_all should restart both children",
    );
    assert!(handle.snapshot(sa.decode_peer(a1).unwrap()).is_err());
    assert!(handle.snapshot(sa.decode_peer(b1).unwrap()).is_err());
    handle.stop(sa).unwrap();

    wait_until(
        || {
            let u = tenant.used();
            u.processes == 0 && u.messages == 0 && u.requests == 0
        },
        "all process/message/request quotas should refund after stopping supervisors",
    );
    drop((handle, scheduler));
    assert_eq!(tenant.used(), Resources::default());
}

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
        let ctx = unsafe { &mut *context };
        let Some(effect_call) = ctx.effect_call else {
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
        let status = unsafe { effect_call(context, &request, &mut out) };
        if status != STATUS_OK {
            return status;
        }
        ctx.output = ScalarOutput { state, reply: 0 };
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
