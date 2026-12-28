use wings_abi::ValueType;
use wings_ir::{
    Comparison, Function, Handler, Instruction, MAX_HANDLERS, MAX_OPERATIONS, MAX_PARAMETERS,
    Operation, Operator, Procedure, Program,
};

fn unit_fn() -> Function {
    let instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    Function {
        instructions,
        state: 0,
        reply: 1,
    }
}

fn instruction(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}
fn record_int(value: usize) -> Operation {
    Operation::RecordNew {
        schema: 0,
        arguments: vec![value],
    }
}
fn read_int(value: usize) -> Operation {
    Operation::RecordField { value, field: 0 }
}

fn valid_program() -> Program {
    Program {
        source_files: Vec::new(),
        schemas: wings_abi::TypeSchemas {
            records: vec![wings_abi::RecordSchema {
                name: "Boxed".into(),
                fields: vec![("value".into(), ValueType::Int)],
            }],
            ..Default::default()
        },
        init_parameters: Vec::new(),
        init_source_parameters: None,
        native: vec![],
        capabilities: vec![],
        supervisor: None,
        external_actors: Vec::new(),
        name: "Counter".into(),
        state: ValueType::Int,
        functions: Vec::new(),
        initializer: Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::Constant(0)),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        },
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Add".into(),
            kind: wings_abi::HandlerKind::Request,
            parameters: vec![("delta".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
            function: Function {
                instructions: vec![
                    instruction(ValueType::Int, Operation::State),
                    instruction(ValueType::Int, Operation::Argument(0)),
                    instruction(ValueType::Int, Operation::Binary(Operator::Add, 0, 1)),
                ],
                state: 2,
                reply: 2,
            },
        }],
    }
}

fn rejects(program: &Program, message: &str) {
    let error = program.validate().unwrap_err();
    assert!(error.contains(message), "unexpected error: {error}");
}

fn identity_procedure(ty: ValueType) -> Procedure {
    Procedure {
        name: "identity".into(),
        parameters: vec![("value".into(), ty)],
        result: ty,
        function: Function {
            instructions: vec![
                instruction(ValueType::Unit, Operation::Constant(0)),
                instruction(ty, Operation::Argument(0)),
            ],
            state: 0,
            reply: 1,
        },
        source_line: None,
    }
}

fn pick_fn(p: &mut Program, init: bool) -> &mut Function {
    if init {
        &mut p.initializer
    } else {
        &mut p.handlers[0].function
    }
}

#[path = "validation/calls_and_messages.rs"]
mod calls_and_messages;
#[path = "validation/flow_roots.rs"]
mod flow_roots;
#[path = "validation/heap_types.rs"]
mod heap_types;
#[path = "validation/scalar.rs"]
mod scalar;
