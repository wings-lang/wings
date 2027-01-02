use super::*;
use wings_ir::{ActorTarget, PidTarget, SendTarget};

#[test]
fn managed_calls_validate_signatures_scope_recursion_and_acyclic_depth_bounds() {
    let mut program = valid_program();
    program.functions.push(identity_procedure(ValueType::Int));
    program.handlers[0].function.instructions.push(instruction(
        ValueType::Int,
        Operation::Call {
            function: 0,
            arguments: vec![2],
        },
    ));
    program.handlers[0].function.reply = 3;
    program.validate().unwrap();
    for (target, arguments, ty, message) in [
        (1, vec![2], ValueType::Int, "unknown"),
        (0, vec![], ValueType::Int, "signature"),
        (0, vec![usize::MAX], ValueType::Int, "operand"),
        (0, vec![2], ValueType::Bool, "signature"),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].reply = Some(ty);
        invalid.handlers[0].function.instructions[3] = instruction(
            ty,
            Operation::Call {
                function: target,
                arguments,
            },
        );
        rejects(&invalid, message);
    }
    let mut recursive = program.clone();
    recursive.functions[0]
        .function
        .instructions
        .push(instruction(
            ValueType::Int,
            Operation::Call {
                function: 0,
                arguments: vec![1],
            },
        ));
    recursive.functions[0].function.reply = 2;
    recursive.validate().unwrap();
    let mut invalid = program.clone();
    invalid.functions[0]
        .function
        .instructions
        .push(instruction(ValueType::Pid, Operation::SelfPid));
    rejects(&invalid, "effects");
    let mut invalid = program.clone();
    invalid.functions[0].function.instructions[0].operation = Operation::State;
    rejects(&invalid, "invalid scalar IR");
    for index in 1..33 {
        let mut procedure = identity_procedure(ValueType::Int);
        procedure.function.instructions.push(instruction(
            ValueType::Int,
            Operation::Call {
                function: index - 1,
                arguments: vec![1],
            },
        ));
        procedure.function.reply = 2;
        program.functions.push(procedure);
        if index == 31 {
            program.validate().unwrap();
        }
    }
    rejects(&program, "chain exceeds 32");
}

#[test]
fn recursion_does_not_contaminate_acyclic_chain_bounds() {
    // f0 is self-recursive and f1..f32 form an acyclic chain into it: the
    // cycle must not excuse the 33-deep static prefix from the depth bound.
    let mut program = valid_program();
    let mut leaf = identity_procedure(ValueType::Int);
    leaf.function.instructions.push(instruction(
        ValueType::Int,
        Operation::Call {
            function: 0,
            arguments: vec![1],
        },
    ));
    leaf.function.reply = 2;
    program.functions.push(leaf);
    for index in 1..32 {
        let mut procedure = identity_procedure(ValueType::Int);
        procedure.function.instructions.push(instruction(
            ValueType::Int,
            Operation::Call {
                function: index - 1,
                arguments: vec![1],
            },
        ));
        procedure.function.reply = 2;
        program.functions.push(procedure);
    }
    // 32 nodes in total (the recursive leaf plus 31 acyclic callers) pass.
    program.validate().unwrap();
    // One more acyclic caller makes the deepest chain 33 and must be rejected
    // even though the chain ends in recursion.
    let mut procedure = identity_procedure(ValueType::Int);
    procedure.function.instructions.push(instruction(
        ValueType::Int,
        Operation::Call {
            function: 31,
            arguments: vec![1],
        },
    ));
    procedure.function.reply = 2;
    program.functions.push(procedure);
    rejects(&program, "chain exceeds 32");
}

#[test]
fn managed_call_paths_bound_aggregate_roots_and_total_ir_before_codegen() {
    let mut program = valid_program();
    let mut procedure = identity_procedure(ValueType::RecordRef(0));
    for _ in 0..32 {
        let index = procedure.function.instructions.len();
        procedure
            .function
            .instructions
            .push(instruction(ValueType::RecordRef(0), Operation::Argument(0)));
        procedure
            .function
            .instructions
            .push(instruction(ValueType::Int, read_int(index)));
    }
    procedure.function.instructions.push(instruction(
        ValueType::RecordRef(0),
        Operation::Call {
            function: 0,
            arguments: vec![1],
        },
    ));
    procedure.function.reply = procedure.function.instructions.len() - 1;
    program
        .functions
        .push(identity_procedure(ValueType::RecordRef(0)));
    program.functions.push(procedure);
    program.validate().unwrap();
    let mut roots = identity_procedure(ValueType::RecordRef(0));
    for _ in 0..33 {
        roots
            .function
            .instructions
            .push(instruction(ValueType::RecordRef(0), Operation::Argument(0)));
    }
    roots.function.instructions.push(instruction(
        ValueType::RecordRef(0),
        Operation::Call {
            function: 1,
            arguments: vec![1],
        },
    ));
    for register in 1..35 {
        roots
            .function
            .instructions
            .push(instruction(ValueType::Int, read_int(register)));
    }
    program.functions.push(roots);
    program.validate().unwrap();
    let mut invalid = program.clone();
    invalid.functions[1].function.instructions =
        vec![instruction(ValueType::Unit, Operation::Constant(0))];
    for _ in 0..33 {
        invalid.functions[1]
            .function
            .instructions
            .push(instruction(ValueType::RecordRef(0), Operation::Argument(0)));
    }
    for register in 1..34 {
        invalid.functions[1]
            .function
            .instructions
            .push(instruction(ValueType::Int, read_int(register)));
    }
    invalid.functions[1].function.reply = 1;
    rejects(&invalid, "call path exceeds 64");
    let mut program = valid_program();
    let mut procedure = identity_procedure(ValueType::Int);
    procedure
        .function
        .instructions
        .resize_with(MAX_OPERATIONS, || {
            instruction(ValueType::Int, Operation::Constant(0))
        });
    program.functions = vec![procedure.clone(); 15];
    let mut remainder = procedure.clone();
    remainder.function.instructions.truncate(MAX_OPERATIONS - 5);
    program.functions.push(remainder);
    program.validate().unwrap();
    program.functions[15]
        .function
        .instructions
        .push(instruction(ValueType::Int, Operation::Constant(0)));
    rejects(&program, "65536 total");
    program.functions = vec![procedure; 16];
    rejects(&program, "65536 total");
    program.functions = vec![identity_procedure(ValueType::Int); 257];
    rejects(&program, "too many managed functions");
}

#[test]
fn self_send_validates_target_kind_arguments_and_initializer_boundary() {
    let mut program = valid_program();
    program.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "Notify".into(),
        kind: wings_abi::HandlerKind::Message,
        parameters: vec![("value".into(), ValueType::Int)],
        reply: None,
        source_parameters: None,
        context: vec![],
        completion: None,
        function: unit_fn(),
    });
    program.handlers[0].function.instructions.push(instruction(
        ValueType::Unit,
        Operation::Send {
            target: SendTarget::SelfActor,
            handler: 1,
            arguments: vec![2],
        },
    ));
    program.validate().unwrap();
    for (target, arguments, error) in [
        (usize::MAX, vec![2], "invalid self-send handler"),
        (0, vec![2], "one-way handler"),
        (1, vec![], "one-way handler"),
        (1, vec![usize::MAX], "operand"),
        (1, vec![2; 65], "invalid scalar IR"),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[3].operation = Operation::Send {
            target: SendTarget::SelfActor,
            handler: target,
            arguments,
        };
        rejects(&invalid, error);
    }
    program.initializer.instructions.push(instruction(
        ValueType::Unit,
        Operation::Send {
            target: SendTarget::SelfActor,
            handler: 1,
            arguments: vec![0],
        },
    ));
    rejects(&program, "initializer");
}

#[test]
fn pid_capabilities_support_state_messages_equality_and_null_while_forging_and_req_state_reject() {
    let mut program = valid_program();
    program.handlers[0]
        .function
        .instructions
        .push(instruction(ValueType::Pid, Operation::SelfPid));
    program.handlers[0].function.instructions.push(instruction(
        ValueType::Pid,
        Operation::Spawn {
            target: ActorTarget::Local,
            arguments: vec![],
        },
    ));
    program.handlers[0]
        .function
        .instructions
        .push(instruction(ValueType::Pid, Operation::NullPid));
    program.handlers[0].function.instructions.push(instruction(
        ValueType::Bool,
        Operation::Compare(Comparison::Equal, 3, 5),
    ));
    program.validate().unwrap();

    let mut pid_state = valid_program();
    pid_state.state = ValueType::Pid;
    pid_state.initializer.instructions = vec![instruction(ValueType::Pid, Operation::NullPid)];
    pid_state.initializer.state = 0;
    pid_state.initializer.reply = 0;
    let unit_reg = pid_state.initializer.instructions.len();
    pid_state
        .initializer
        .instructions
        .push(instruction(ValueType::Unit, Operation::Constant(0)));
    pid_state.initializer.reply = unit_reg;
    pid_state.handlers[0].parameters = vec![("peer".into(), ValueType::Pid)];
    pid_state.handlers[0].reply = Some(ValueType::Pid);
    pid_state.handlers[0].function.instructions = vec![
        instruction(ValueType::Pid, Operation::State),
        instruction(ValueType::Pid, Operation::Argument(0)),
    ];
    pid_state.handlers[0].function.state = 1;
    pid_state.handlers[0].function.reply = 0;
    pid_state.validate().unwrap();

    let mut invalid = program.clone();
    invalid.handlers[0].reply = Some(ValueType::RequestId);
    rejects(&invalid, "RequestId is only supported");
    let mut invalid = program.clone();
    invalid.handlers[0].parameters[0].1 = ValueType::RequestId;
    rejects(&invalid, "RequestId is only supported");
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[3].operation = Operation::Constant(1);
    rejects(&invalid, "invalid scalar IR");
    let mut invalid = program;
    invalid.handlers[0].function.instructions.push(instruction(
        ValueType::Bool,
        Operation::Compare(Comparison::Less, 3, 4),
    ));
    rejects(&invalid, "invalid scalar IR");
}

#[test]
fn cross_process_send_requires_local_pid_and_matching_static_one_way_protocol() {
    let mut program = valid_program();
    program.handlers[0].kind = wings_abi::HandlerKind::Message;
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function
        .instructions
        .push(instruction(ValueType::Pid, Operation::SelfPid));
    function.instructions.push(instruction(
        ValueType::Unit,
        Operation::Send {
            target: SendTarget::Pid(PidTarget::Local(3)),
            handler: 0,
            arguments: vec![2],
        },
    ));
    function.reply = 4;
    program.validate().unwrap();
    for (target, handler, arguments, error) in [
        (2, 0, vec![2], "invalid scalar IR"),
        (usize::MAX, 0, vec![2], "operand"),
        (3, usize::MAX, vec![2], "invalid self-send handler"),
        (3, 0, vec![3], "one-way handler"),
        (3, 0, vec![], "one-way handler"),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[4].operation = Operation::Send {
            target: SendTarget::Pid(PidTarget::Local(target)),
            handler,
            arguments,
        };
        rejects(&invalid, error);
    }
}

#[test]
fn requests_require_copyable_reply_local_id_and_exact_completion_protocol() {
    let mut program = valid_program();
    program.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Done".into(),
        kind: wings_abi::HandlerKind::Reply,
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        context: vec![],
        completion: Some(ValueType::Int),
        function: unit_fn(),
    });
    let function = &mut program.handlers[0].function;
    function
        .instructions
        .push(instruction(ValueType::Pid, Operation::SelfPid));
    function.instructions.push(instruction(
        ValueType::RequestId,
        Operation::Request {
            target: PidTarget::Local(3),
            handler: 0,
            callback: 1,
            timeout: 2,
            arguments: vec![1],
            context: vec![],
        },
    ));
    function
        .instructions
        .push(instruction(ValueType::Unit, Operation::CancelRequest(4)));
    program.schemas.lists = vec![ValueType::Int];
    program.validate().unwrap();
    for reply in [
        ValueType::Int,
        ValueType::Bool,
        ValueType::Unit,
        ValueType::StringRef,
        ValueType::ListRef(0),
        ValueType::BytesRef,
    ] {
        let mut typed = program.clone();
        let register = typed.handlers[0].function.instructions.len();
        typed.handlers[0].function.instructions.push(instruction(
            reply,
            if reply == ValueType::ListRef(0) {
                Operation::EmptyInts
            } else if reply == ValueType::StringRef {
                Operation::StringLiteral("ok".into())
            } else if reply == ValueType::BytesRef {
                Operation::FillBytes(1, 1)
            } else {
                Operation::Constant(0)
            },
        ));
        typed.handlers[0].function.reply = register;
        typed.handlers[0].reply = Some(reply);
        typed.handlers[1].parameters[2].1 = reply;
        typed.handlers[1].completion = Some(reply);
        assert_eq!(typed.handlers[1].completion_reply(), Some(reply));
        typed.validate().unwrap();
        for other in [
            ValueType::Int,
            ValueType::Bool,
            ValueType::Unit,
            ValueType::StringRef,
            ValueType::ListRef(0),
            ValueType::BytesRef,
        ] {
            if other != reply {
                typed.handlers[1].parameters[2].1 = other;
                typed.handlers[1].completion = Some(other);
                rejects(&typed, "matching completion event");
            }
        }
    }
    for (target, handler, callback, timeout, arguments, error) in [
        (2, 0, 1, 2, vec![1], "invalid scalar IR"),
        (3, usize::MAX, 1, 2, vec![1], "invalid request handler"),
        (3, 0, 0, 2, vec![1], "completion event"),
        (3, 0, usize::MAX, 2, vec![1], "invalid request completion"),
        (3, 0, 1, 3, vec![1], "invalid scalar IR"),
        (3, 0, 1, 2, vec![], "matching parameters"),
        (3, 0, 1, 2, vec![4], "operand"),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[4].operation = Operation::Request {
            target: PidTarget::Local(target),
            handler,
            callback,
            timeout,
            arguments,
            context: vec![],
        };
        rejects(&invalid, error);
    }
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[5].operation = Operation::CancelRequest(3);
    rejects(&invalid, "invalid scalar IR");
    let mut invalid = program.clone();
    invalid.handlers[1].reply = Some(ValueType::Unit);
    rejects(&invalid, "invalid Reply handler metadata");
    program.handlers[0].function.instructions.push(instruction(
        ValueType::Unit,
        Operation::Send {
            target: SendTarget::SelfActor,
            handler: 1,
            arguments: vec![4, 0, 0],
        },
    ));
    rejects(&program, "invalid scalar IR");
}
