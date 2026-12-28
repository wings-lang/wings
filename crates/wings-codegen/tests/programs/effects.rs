use super::*;

#[test]
fn builds_self_send_and_monitor_effect_handlers() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Ping",
        vec![("value", ValueType::Int)],
        None,
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 2,
            reply: 3,
        },
    ));
    program.handlers.push(handler(
        "Trigger",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                instruction(
                    ValueType::Unit,
                    Operation::Send {
                        target: SendTarget::SelfActor,
                        handler: 0,
                        arguments: vec![1],
                    },
                ),
                int(Operation::Binary(Operator::Add, 0, 1)),
            ],
            state: 3,
            reply: 3,
        },
    ));
    program.handlers.push(handler(
        "Watch",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::Pid, Operation::SelfPid),
                instruction(
                    ValueType::Unit,
                    Operation::Monitor {
                        target: 1,
                        handler: 3,
                    },
                ),
                int(Operation::Constant(0)),
            ],
            state: 3,
            reply: 3,
        },
    ));
    let mut down = handler(
        "Down",
        vec![("pid", ValueType::Pid), ("reason", ValueType::Int)],
        None,
        unit_function(),
    );
    down.kind = wings_abi::HandlerKind::Down;
    down.public = false;
    program.handlers.push(down);
    program.validate().unwrap();
    let manifest = build_and_read(&program, &directory);
    assert_eq!(manifest.handlers.len(), 4);
    assert!(!library_contains(&directory, &direct_handler_symbol(0, 1)));
}

#[test]
fn builds_send_after_self_effect_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Ping",
        vec![("value", ValueType::Int)],
        None,
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 2,
            reply: 3,
        },
    ));
    program.handlers.push(handler(
        "Schedule",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Constant(50)),
                instruction(
                    ValueType::Unit,
                    Operation::SendAfter {
                        target: SendTarget::SelfActor,
                        delay: 2,
                        handler: 0,
                        arguments: vec![1],
                    },
                ),
            ],
            state: 0,
            reply: 1,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_pid_capability_operations_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Pids",
        vec![],
        Some(ValueType::Bool),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::Pid, Operation::SelfPid),
                instruction(ValueType::Pid, Operation::NullPid),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, 1, 2),
                ),
            ],
            state: 0,
            reply: 3,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_spawn_self_and_collect_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Spawn",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(
                    ValueType::Pid,
                    Operation::Spawn {
                        target: ActorTarget::Local,
                        arguments: vec![],
                    },
                ),
                instruction(ValueType::Unit, Operation::Collect),
                int(Operation::Constant(0)),
            ],
            state: 0,
            reply: 3,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}
