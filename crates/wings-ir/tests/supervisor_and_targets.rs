use wings_abi::{
    ChildRestart, DynamicChildSpec, HandlerKind, RecordSchema, SupervisorChildSpec, SupervisorSpec,
    SupervisorStrategy, TypeSchemas, ValueType,
};
use wings_ir::{
    ActorTarget, ExternalActor, ExternalHandler, Function, Handler, Instruction, Operation,
    PidTarget, Procedure, Program, SendTarget,
};

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}

fn unit_init() -> Function {
    Function {
        instructions: vec![
            inst(ValueType::Int, Operation::Constant(0)),
            inst(ValueType::Unit, Operation::Constant(0)),
        ],
        state: 0,
        reply: 1,
    }
}

fn worker_external(init_parameters: Vec<(String, ValueType)>) -> ExternalActor {
    ExternalActor {
        name: "Worker".into(),
        init_parameters,
        handlers: vec![ExternalHandler {
            name: "ping".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::Int),
        }],
        schemas: TypeSchemas::default(),
    }
}

fn supervisor_program(static_children: bool, dynamic_spec: bool) -> Program {
    let mut handlers = Vec::new();
    let mut children = Vec::new();
    if static_children {
        handlers.push(Handler {
            public: false,
            source_line: None,
            name: "$sup_start_w".into(),
            kind: HandlerKind::Supervisor,
            parameters: vec![],
            reply: None,
            source_parameters: None,
            context: vec![],
            completion: None,
            function: Function {
                instructions: vec![
                    inst(ValueType::Int, Operation::State),
                    inst(ValueType::Int, Operation::Constant(7)),
                    inst(
                        ValueType::Unit,
                        Operation::SuperviseSpawn {
                            child: 0,
                            actor: 0,
                            arguments: vec![1],
                        },
                    ),
                    inst(ValueType::Unit, Operation::Constant(0)),
                ],
                state: 0,
                reply: 3,
            },
        });
        children.push(SupervisorChildSpec {
            name: "w".into(),
            actor: "Worker".into(),
            restart: ChildRestart::Permanent,
            start_handler: 0,
        });
    }
    let dynamic = dynamic_spec.then(|| DynamicChildSpec {
        actor: "Worker".into(),
        restart: ChildRestart::Transient,
        max_children: 8,
    });
    Program {
        source_files: vec![],
        schemas: TypeSchemas::default(),
        init_parameters: vec![],
        init_source_parameters: None,
        native: vec![],
        capabilities: vec![],
        supervisor: Some(SupervisorSpec {
            strategy: SupervisorStrategy::OneForOne,
            max_restarts: 3,
            within_ms: 5000,
            children,
            dynamic,
        }),
        external_actors: vec![worker_external(vec![("seed".into(), ValueType::Int)])],
        name: "Sup".into(),
        state: ValueType::Int,
        functions: vec![],
        initializer: unit_init(),
        handlers,
    }
}

#[test]
fn pid_and_send_targets_expose_actors_pids_and_remap() {
    let local = PidTarget::Local(3);
    assert_eq!(local.pid(), 3);
    assert_eq!(local.actor(), ActorTarget::Local);
    assert_eq!(local.remap(|r| r + 10), PidTarget::Local(13));

    let external = PidTarget::External { actor: 2, pid: 5 };
    assert_eq!(external.pid(), 5);
    assert_eq!(external.actor(), ActorTarget::External(2));
    assert_eq!(
        external.remap(|r| r * 2),
        PidTarget::External { actor: 2, pid: 10 }
    );

    let self_send = SendTarget::SelfActor;
    assert_eq!(self_send.pid(), None);
    assert_eq!(self_send.actor(), ActorTarget::Local);
    assert_eq!(self_send.remap(|r| r + 1), SendTarget::SelfActor);

    let pid_send = SendTarget::Pid(external);
    assert_eq!(pid_send.pid(), Some(5));
    assert_eq!(pid_send.actor(), ActorTarget::External(2));
    assert_eq!(
        pid_send.remap(|r| r + 1),
        SendTarget::Pid(PidTarget::External { actor: 2, pid: 6 })
    );
}

#[test]
fn supervisor_operations_validate_valid_and_reject_invalid_ir() {
    // Valid static + dynamic supervisor with all 5 supervisor ops.
    let mut program = supervisor_program(true, true);
    program.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "manage".into(),
        kind: HandlerKind::Request,
        parameters: vec![("seed".into(), ValueType::Int)],
        reply: Some(ValueType::Int),
        source_parameters: None,
        context: vec![],
        completion: None,
        function: Function {
            instructions: vec![
                inst(ValueType::Int, Operation::State),
                inst(ValueType::Int, Operation::Argument(0)),
                inst(ValueType::Pid, Operation::SuperviseChildPid { child: 0 }),
                inst(
                    ValueType::Pid,
                    Operation::SuperviseStartDynamic {
                        actor: 0,
                        arguments: vec![1],
                    },
                ),
                inst(
                    ValueType::Bool,
                    Operation::SuperviseStopDynamic { child: 3 },
                ),
                inst(ValueType::Int, Operation::SuperviseDynamicCount),
            ],
            state: 0,
            reply: 5,
        },
    });
    assert!(program.validate().is_ok(), "{:?}", program.validate());

    // Duplicate start_handler index.
    let mut dup = supervisor_program(true, false);
    dup.supervisor
        .as_mut()
        .unwrap()
        .children
        .push(SupervisorChildSpec {
            name: "w2".into(),
            actor: "Worker".into(),
            restart: ChildRestart::Permanent,
            start_handler: 0,
        });
    assert!(
        dup.validate()
            .unwrap_err()
            .contains("duplicate supervisor start_handler")
    );

    // Out-of-range start_handler index.
    let mut oob = supervisor_program(true, false);
    oob.supervisor.as_mut().unwrap().children[0].start_handler = 9;
    assert!(
        oob.validate()
            .unwrap_err()
            .contains("start_handler index is out of range")
    );

    // Start handler with wrong kind (Message instead of Supervisor) and clean body.
    let mut wrong_kind = supervisor_program(true, false);
    wrong_kind.handlers[0].kind = HandlerKind::Message;
    wrong_kind.handlers[0].function = unit_init();
    assert!(
        wrong_kind
            .validate()
            .unwrap_err()
            .contains("invalid supervisor child start handler signature")
    );

    // Non-Supervisor handler attempting SuperviseSpawn is rejected.
    let mut non_sup_spawn = supervisor_program(true, false);
    non_sup_spawn.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "bad_spawn".into(),
        kind: HandlerKind::Message,
        parameters: vec![],
        reply: None,
        source_parameters: None,
        context: vec![],
        completion: None,
        function: non_sup_spawn.handlers[0].function.clone(),
    });
    assert!(
        non_sup_spawn
            .validate()
            .unwrap_err()
            .contains("invalid SuperviseSpawn handler or child index")
    );

    // SuperviseSpawn with non-supervisor program rejected.
    let mut no_sup = supervisor_program(true, false);
    no_sup.supervisor = None;
    no_sup.handlers[0].kind = HandlerKind::Message;
    assert!(
        no_sup
            .validate()
            .unwrap_err()
            .contains("SuperviseSpawn requires a supervisor program")
    );

    // SuperviseSpawn external actor name mismatch.
    let mut mismatch_actor = supervisor_program(true, false);
    mismatch_actor.external_actors[0].name = "Other".into();
    assert!(
        mismatch_actor
            .validate()
            .unwrap_err()
            .contains("SuperviseSpawn actor does not match")
    );

    // SuperviseSpawn argument type mismatch (passes Bool instead of Int).
    let mut bad_args = supervisor_program(true, false);
    bad_args.handlers[0].function.instructions[1] = inst(ValueType::Bool, Operation::Constant(1));
    assert!(
        bad_args
            .validate()
            .unwrap_err()
            .contains("matching child initializer parameters")
    );

    // SuperviseChildPid out-of-range child index.
    let mut bad_child_pid = supervisor_program(true, false);
    bad_child_pid.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "pid_of".into(),
        kind: HandlerKind::Request,
        parameters: vec![],
        reply: Some(ValueType::Pid),
        source_parameters: None,
        context: vec![],
        completion: None,
        function: Function {
            instructions: vec![
                inst(ValueType::Int, Operation::State),
                inst(ValueType::Pid, Operation::SuperviseChildPid { child: 5 }),
            ],
            state: 0,
            reply: 1,
        },
    });
    assert!(
        bad_child_pid
            .validate()
            .unwrap_err()
            .contains("SuperviseChildPid child index out of range")
    );

    // Dynamic ops rejected when dynamic spec is None.
    let mut no_dyn = supervisor_program(true, false);
    no_dyn.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "count".into(),
        kind: HandlerKind::Request,
        parameters: vec![],
        reply: Some(ValueType::Int),
        source_parameters: None,
        context: vec![],
        completion: None,
        function: Function {
            instructions: vec![
                inst(ValueType::Int, Operation::State),
                inst(ValueType::Int, Operation::SuperviseDynamicCount),
            ],
            state: 0,
            reply: 1,
        },
    });
    assert!(
        no_dyn
            .validate()
            .unwrap_err()
            .contains("requires a dynamic child spec")
    );

    // SuperviseStartDynamic with mismatched actor name rejected.
    let mut bad_dyn_actor = supervisor_program(false, true);
    bad_dyn_actor.external_actors[0].name = "Different".into();
    bad_dyn_actor.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "start".into(),
        kind: HandlerKind::Request,
        parameters: vec![("seed".into(), ValueType::Int)],
        reply: Some(ValueType::Pid),
        source_parameters: None,
        context: vec![],
        completion: None,
        function: Function {
            instructions: vec![
                inst(ValueType::Int, Operation::State),
                inst(ValueType::Int, Operation::Argument(0)),
                inst(
                    ValueType::Pid,
                    Operation::SuperviseStartDynamic {
                        actor: 0,
                        arguments: vec![1],
                    },
                ),
            ],
            state: 0,
            reply: 2,
        },
    });
    assert!(
        bad_dyn_actor
            .validate()
            .unwrap_err()
            .contains("SuperviseStartDynamic actor does not match")
    );
}

#[test]
fn request_id_boundaries_and_call_signature_checks() {
    let base_prog = || Program {
        source_files: vec![],
        schemas: TypeSchemas {
            records: vec![RecordSchema {
                name: "$State".into(),
                fields: vec![("pending".into(), ValueType::RequestId)],
            }],
            lists: vec![ValueType::RequestId],
            maps: vec![],
        },
        init_parameters: vec![],
        init_source_parameters: None,
        native: vec![],
        capabilities: vec![],
        supervisor: None,
        external_actors: vec![],
        name: "Actor".into(),
        state: ValueType::Int,
        functions: vec![Procedure {
            name: "double".into(),
            parameters: vec![("x".into(), ValueType::Int)],
            result: ValueType::Int,
            function: Function {
                instructions: vec![
                    inst(ValueType::Unit, Operation::Constant(0)),
                    inst(ValueType::Int, Operation::Argument(0)),
                ],
                state: 0,
                reply: 1,
            },
            source_line: None,
        }],
        initializer: unit_init(),
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "run".into(),
            kind: HandlerKind::Request,
            parameters: vec![("x".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
            function: Function {
                instructions: vec![
                    inst(ValueType::Int, Operation::State),
                    inst(ValueType::Int, Operation::Argument(0)),
                    inst(
                        ValueType::Int,
                        Operation::Call {
                            function: 0,
                            arguments: vec![1],
                        },
                    ),
                ],
                state: 0,
                reply: 2,
            },
        }],
    };

    assert!(base_prog().validate().is_ok());

    // RequestId in init_parameters (transitively via list) rejected.
    let mut bad_init = base_prog();
    bad_init.init_parameters = vec![("reqs".into(), ValueType::ListRef(0))];
    assert!(bad_init.validate().is_err());

    // RequestId in handler parameter rejected.
    let mut bad_param = base_prog();
    bad_param.handlers[0].parameters = vec![("req".into(), ValueType::ListRef(0))];
    assert!(bad_param.validate().is_err());

    // RequestId in external actor handler reply rejected.
    let mut bad_ext = base_prog();
    let mut ext = worker_external(vec![]);
    ext.handlers[0].reply = Some(ValueType::RequestId);
    bad_ext.external_actors.push(ext);
    assert!(bad_ext.validate().is_err());

    // Call to unknown function index rejected.
    let mut bad_call_idx = base_prog();
    bad_call_idx.handlers[0].function.instructions[2] = inst(
        ValueType::Int,
        Operation::Call {
            function: 9,
            arguments: vec![1],
        },
    );
    assert!(
        bad_call_idx
            .validate()
            .unwrap_err()
            .contains("unknown managed function call")
    );

    // Call with wrong argument count rejected.
    let mut bad_call_arity = base_prog();
    bad_call_arity.handlers[0].function.instructions[2] = inst(
        ValueType::Int,
        Operation::Call {
            function: 0,
            arguments: vec![],
        },
    );
    assert!(
        bad_call_arity
            .validate()
            .unwrap_err()
            .contains("managed function call signature mismatch")
    );

    // Call with wrong return type rejected.
    let mut bad_call_ret = base_prog();
    bad_call_ret.handlers[0].function.instructions[2] = inst(
        ValueType::Bool,
        Operation::Call {
            function: 0,
            arguments: vec![1],
        },
    );
    bad_call_ret.handlers[0].function.reply = 1;
    assert!(
        bad_call_ret
            .validate()
            .unwrap_err()
            .contains("managed function call signature mismatch")
    );
}
