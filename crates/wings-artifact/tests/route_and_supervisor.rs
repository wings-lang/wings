use wings_abi::{
    ChildRestart, DynamicChildSpec, HandlerKind, MAX_NAME_BYTES, MAX_SUPERVISOR_DEPTH,
    SCALAR_ABI_VERSION, SupervisorChildSpec, SupervisorSpec, SupervisorStrategy, TypeSchemas,
    ValueType, host_target,
};
use wings_artifact::{
    ArtifactManifest, FORMAT_VERSION, FunctionInfo, Handler, HttpTable, Manifest,
    direct_handler_symbol, direct_meta_symbol, handler_symbol, initializer_symbol, library_name,
    resolve_bundle_entry, resolve_bundle_exports,
};

fn target_triple() -> String {
    host_target().unwrap().into()
}

fn base_handler(name: &str, kind: HandlerKind, reply: Option<ValueType>) -> Handler {
    Handler {
        name: name.into(),
        public: true,
        kind,
        parameters: vec![],
        reply,
        completion: None,
        context: vec![],
        source_parameters: None,
        source_line: Some(10),
    }
}

fn base_actor(name: &str, handlers: Vec<Handler>) -> Manifest {
    Manifest {
        capabilities: vec![],
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: target_triple(),
        process: name.into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers,
        functions: vec![],
        schemas: TypeSchemas::default(),
        uses_heap: false,
        supervisor: None,
    }
}

#[test]
fn symbol_helpers_and_frame_resolution() {
    assert_eq!(initializer_symbol(2), "wings_actor_2_init");
    assert_eq!(handler_symbol(2, 5), "wings_actor_2_handler_5");
    assert_eq!(direct_handler_symbol(1, 3), "wings_actor_1_direct_3");
    assert_eq!(direct_meta_symbol(4), "wings_actor_4_direct_meta");
    assert_eq!(library_name(), "program.o");

    assert_eq!(resolve_bundle_entry(["A", "Main", "B"], None), Some("Main"));
    assert_eq!(resolve_bundle_entry(["A", "B"], None), Some("B"));
    assert_eq!(resolve_bundle_entry(["A", "B"], Some("A")), Some("A"));
    assert_eq!(resolve_bundle_entry(["A", "B"], Some("Missing")), None);
    assert_eq!(resolve_bundle_entry(std::iter::empty::<&str>(), None), None);

    let exports = resolve_bundle_exports(
        &[
            ("Z".into(), "Z".into()),
            ("A".into(), "A".into()),
            ("A".into(), "A".into()),
        ],
        Some("Main"),
    );
    assert_eq!(
        exports,
        vec![
            ("A".into(), "A".into()),
            ("Main".into(), "Main".into()),
            ("Z".into(), "Z".into()),
        ]
    );

    let mut actor = base_actor(
        "Main",
        vec![
            base_handler("ping", HandlerKind::Request, Some(ValueType::Int)),
            base_handler("pong", HandlerKind::Message, None),
        ],
    );
    actor.handlers[0].source_line = Some(12);
    actor.handlers[1].source_line = None;
    actor.functions = vec![
        FunctionInfo {
            name: "helper_a".into(),
            source_line: Some(30),
        },
        FunctionInfo {
            name: "helper_b".into(),
            source_line: None,
        },
    ];
    assert_eq!(actor.frame(0), Some(("ping", Some(12))));
    assert_eq!(actor.frame(1), Some(("pong", None)));
    assert_eq!(actor.frame(2), Some(("$init", None)));
    assert_eq!(actor.frame(3), Some(("helper_a", Some(30))));
    assert_eq!(actor.frame(4), Some(("helper_b", None)));
    assert_eq!(actor.frame(5), None);
}

#[test]
fn preflight_rejects_oversized_strings_control_chars_and_trailing_json() {
    let valid = ArtifactManifest::single(base_actor(
        "Main",
        vec![base_handler(
            "ping",
            HandlerKind::Request,
            Some(ValueType::Int),
        )],
    ));
    let mut json_bytes = valid.encode().unwrap();
    assert!(ArtifactManifest::decode(&json_bytes).is_ok());

    // Trailing garbage after valid JSON object.
    json_bytes.extend_from_slice(b" {}");
    assert!(ArtifactManifest::decode(&json_bytes).is_err());

    // String longer than MAX_NAME_BYTES rejected in preflight.
    let mut long_bundle = valid.clone();
    long_bundle.actors[0].process = "x".repeat(MAX_NAME_BYTES + 1);
    let raw = serde_json::to_vec(&long_bundle).unwrap();
    assert!(
        ArtifactManifest::decode(&raw)
            .unwrap_err()
            .contains("256 bytes")
    );

    // Control character in JSON string rejected in preflight.
    let mut ctrl_bundle = valid;
    ctrl_bundle.actors[0].process = "bad\x07name".into();
    let raw = serde_json::to_vec(&ctrl_bundle).unwrap();
    assert!(
        ArtifactManifest::decode(&raw)
            .unwrap_err()
            .contains("control characters")
    );
}

#[test]
fn compile_rpc_and_http_route_validation() {
    let mut lookup = base_handler("lookup", HandlerKind::Request, Some(ValueType::Pid));
    lookup.parameters = vec![("id".into(), ValueType::Int)];
    let mut private_h = base_handler("secret", HandlerKind::Request, Some(ValueType::Int));
    private_h.public = false;
    let entry_actor = base_actor("Router", vec![lookup, private_h]);

    let worker = base_actor(
        "Worker",
        vec![
            base_handler("get", HandlerKind::Request, Some(ValueType::Int)),
            base_handler("set", HandlerKind::Request, Some(ValueType::StringRef)),
            base_handler("notify", HandlerKind::Message, None),
            base_handler("pid_out", HandlerKind::Request, Some(ValueType::Pid)),
        ],
    );

    let mut bundle = ArtifactManifest {
        http_route: None,
        rpc: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: target_triple(),
        entry: "Router".into(),
        exports: vec![
            ("Router".into(), "Router".into()),
            ("Worker".into(), "Worker".into()),
        ],
        pid_targets: Some(vec![("lookup".into(), "Worker".into())]),
        actors: vec![entry_actor, worker],
    };

    // compile_rpc checks.
    assert_eq!(bundle.compile_rpc(&["lookup".into()]).unwrap(), vec![0]);
    assert!(bundle.compile_rpc(&["missing".into()]).is_err());
    assert!(bundle.compile_rpc(&["secret".into()]).is_err());
    assert!(
        bundle
            .compile_rpc(&["lookup".into(), "lookup".into()])
            .is_err()
    );

    // compile_route + validate happy path.
    let table = bundle.compile_route("lookup:Worker:get,set").unwrap();
    assert_eq!(table.lookup, 0);
    assert_eq!(table.target, 1);
    assert_eq!(table.actions, vec![0, 1]);
    bundle.http_route = Some(table);
    assert!(bundle.validate().is_ok());

    // compile_route errors.
    assert!(bundle.compile_route("bad_spec").is_err());
    assert!(bundle.compile_route("unknown:Worker:get").is_err());
    assert!(bundle.compile_route("secret:Worker:get").is_err());
    assert!(bundle.compile_route("lookup:NoExport:get").is_err());
    assert!(bundle.compile_route("lookup:Worker:missing").is_err());

    // HttpTable validation rejects duplicate actions, void/Pid replies, and mismatched pid_targets.
    let mut bad_dup = bundle.clone();
    bad_dup.http_route = Some(HttpTable {
        lookup: 0,
        target: 1,
        actions: vec![0, 0],
    });
    assert!(bad_dup.validate().is_err());

    let mut bad_msg = bundle.clone();
    bad_msg.http_route = Some(HttpTable {
        lookup: 0,
        target: 1,
        actions: vec![2],
    });
    assert!(bad_msg.validate().is_err());

    let mut bad_pid_reply = bundle.clone();
    bad_pid_reply.http_route = Some(HttpTable {
        lookup: 0,
        target: 1,
        actions: vec![3],
    });
    assert!(bad_pid_reply.validate().is_err());

    let mut bad_target = bundle.clone();
    bad_target.pid_targets = Some(vec![("lookup".into(), "Router".into())]);
    assert!(bad_target.validate().is_err());
}

#[test]
fn bundle_supervisor_validation_detects_bad_handlers_cycles_and_depth() {
    let sup_start = |name: &str| {
        let mut h = base_handler(name, HandlerKind::Supervisor, None);
        h.public = false;
        h
    };

    // Invalid start_handler kind / duplicate / out-of-range.
    let mut bad_kind = base_actor(
        "Sup",
        vec![base_handler("start_w", HandlerKind::Message, None)],
    );
    bad_kind.supervisor = Some(SupervisorSpec {
        strategy: SupervisorStrategy::OneForOne,
        max_restarts: 3,
        within_ms: 5000,
        children: vec![SupervisorChildSpec {
            name: "w".into(),
            actor: "Worker".into(),
            restart: ChildRestart::Permanent,
            start_handler: 0,
        }],
        dynamic: None,
    });
    assert!(bad_kind.validate().is_err());

    let mut bad_oob = base_actor("Sup", vec![sup_start("start_w")]);
    bad_oob.supervisor = Some(SupervisorSpec {
        strategy: SupervisorStrategy::OneForOne,
        max_restarts: 3,
        within_ms: 5000,
        children: vec![SupervisorChildSpec {
            name: "w".into(),
            actor: "Worker".into(),
            restart: ChildRestart::Permanent,
            start_handler: 5,
        }],
        dynamic: None,
    });
    assert!(bad_oob.validate().is_err());

    let mut bad_dup_start = base_actor("Sup", vec![sup_start("start_w")]);
    bad_dup_start.supervisor = Some(SupervisorSpec {
        strategy: SupervisorStrategy::OneForOne,
        max_restarts: 3,
        within_ms: 5000,
        children: vec![
            SupervisorChildSpec {
                name: "w1".into(),
                actor: "Worker".into(),
                restart: ChildRestart::Permanent,
                start_handler: 0,
            },
            SupervisorChildSpec {
                name: "w2".into(),
                actor: "Worker".into(),
                restart: ChildRestart::Permanent,
                start_handler: 0,
            },
        ],
        dynamic: None,
    });
    assert!(bad_dup_start.validate().is_err());

    // Bundle cycle between SupA -> SupB -> SupA.
    let make_sup = |name: &str, child_actor: &str| {
        let mut a = base_actor(name, vec![sup_start("start_child")]);
        a.supervisor = Some(SupervisorSpec {
            strategy: SupervisorStrategy::OneForAll,
            max_restarts: 3,
            within_ms: 5000,
            children: vec![SupervisorChildSpec {
                name: "c".into(),
                actor: child_actor.into(),
                restart: ChildRestart::Permanent,
                start_handler: 0,
            }],
            dynamic: None,
        });
        a
    };

    let cyclic_bundle = ArtifactManifest {
        http_route: None,
        rpc: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: target_triple(),
        entry: "SupA".into(),
        exports: vec![("SupA".into(), "SupA".into())],
        pid_targets: Some(vec![]),
        actors: vec![make_sup("SupA", "SupB"), make_sup("SupB", "SupA")],
    };
    assert!(
        cyclic_bundle
            .validate()
            .unwrap_err()
            .contains("cyclic supervision tree")
    );

    // Unknown dynamic child actor rejected.
    let mut bad_dyn = base_actor("Sup", vec![]);
    bad_dyn.supervisor = Some(SupervisorSpec {
        strategy: SupervisorStrategy::OneForOne,
        max_restarts: 1,
        within_ms: 1000,
        children: vec![],
        dynamic: Some(DynamicChildSpec {
            actor: "Ghost".into(),
            restart: ChildRestart::Temporary,
            max_children: 4,
        }),
    });
    let unknown_dyn_bundle = ArtifactManifest {
        http_route: None,
        rpc: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: target_triple(),
        entry: "Sup".into(),
        exports: vec![("Sup".into(), "Sup".into())],
        pid_targets: None,
        actors: vec![bad_dyn],
    };
    assert!(
        unknown_dyn_bundle
            .validate()
            .unwrap_err()
            .contains("unknown dynamic child actor")
    );

    // Supervision nesting depth exceeding MAX_SUPERVISOR_DEPTH rejected.
    let mut chain = Vec::new();
    for i in 0..=(MAX_SUPERVISOR_DEPTH + 1) {
        let name = format!("Sup{i}");
        let next = format!("Sup{}", i + 1);
        chain.push(make_sup(&name, &next));
    }
    chain.push(base_actor(
        &format!("Sup{}", MAX_SUPERVISOR_DEPTH + 2),
        vec![],
    ));

    let deep_bundle = ArtifactManifest {
        http_route: None,
        rpc: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: target_triple(),
        entry: "Sup0".into(),
        exports: vec![("Sup0".into(), "Sup0".into())],
        pid_targets: Some(vec![]),
        actors: chain,
    };
    assert!(
        deep_bundle
            .validate()
            .unwrap_err()
            .contains("nesting depth exceeds")
    );
}
