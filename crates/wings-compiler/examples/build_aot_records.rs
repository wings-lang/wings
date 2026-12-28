use std::path::Path;

use wings_abi::{RecordSchema, ValueType};
use wings_ir::{Function, Handler, Instruction, Operation, Operator, Procedure, Program};

fn push(instructions: &mut Vec<Instruction>, ty: ValueType, operation: Operation) -> usize {
    let register = instructions.len();
    instructions.push(Instruction {
        ty,
        operation,
        source: None,
    });
    register
}

fn new_box(instructions: &mut Vec<Instruction>, value: usize) -> usize {
    push(
        instructions,
        ValueType::RecordRef(0),
        Operation::RecordNew {
            schema: 0,
            arguments: vec![value],
        },
    )
}

fn read_box(instructions: &mut Vec<Instruction>, value: usize) -> usize {
    push(
        instructions,
        ValueType::Int,
        Operation::RecordField { value, field: 0 },
    )
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert_eq!(arguments.len(), 1);
    let mut initializer = Vec::new();
    push(&mut initializer, ValueType::Int, Operation::Constant(0));
    push(&mut initializer, ValueType::Unit, Operation::Constant(0));
    let mut program = Program {
        source_files: Vec::new(),
        schemas: wings_abi::TypeSchemas {
            records: vec![
                RecordSchema {
                    name: "Boxed".into(),
                    fields: vec![("value".into(), ValueType::Int)],
                },
                RecordSchema {
                    name: "RefTriple".into(),
                    fields: vec![
                        ("first".into(), ValueType::StringRef),
                        ("second".into(), ValueType::StringRef),
                        ("third".into(), ValueType::StringRef),
                    ],
                },
            ],
            lists: Vec::new(),
            maps: Vec::new(),
        },
        external_actors: Vec::new(),
        name: "Records".into(),
        state: ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        native: vec![],
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
        initializer: Function {
            instructions: initializer,
            state: 0,
            reply: 1,
        },
        handlers: Vec::new(),
    };
    let mut consume_instructions = Vec::new();
    push(
        &mut consume_instructions,
        ValueType::Unit,
        Operation::Constant(0),
    );
    let mut consume_reply = push(
        &mut consume_instructions,
        ValueType::Int,
        Operation::Constant(0),
    );
    for parameter in 0..3 {
        let reference = push(
            &mut consume_instructions,
            ValueType::RecordRef(0),
            Operation::Argument(parameter),
        );
        let value = read_box(&mut consume_instructions, reference);
        consume_reply = push(
            &mut consume_instructions,
            ValueType::Int,
            Operation::Binary(Operator::Add, consume_reply, value),
        );
    }
    push(
        &mut consume_instructions,
        ValueType::Unit,
        Operation::Return {
            state: 0,
            reply: consume_reply,
        },
    );
    program.functions.push(Procedure {
        name: "consume_boxes".into(),
        parameters: vec![
            ("first".into(), ValueType::RecordRef(0)),
            ("second".into(), ValueType::RecordRef(0)),
            ("third".into(), ValueType::RecordRef(0)),
        ],
        result: ValueType::Int,
        function: Function {
            instructions: consume_instructions,
            state: 0,
            reply: consume_reply,
        },
        source_line: None,
    });
    let mut factory = Vec::new();
    push(&mut factory, ValueType::Unit, Operation::Constant(0));
    let value = push(&mut factory, ValueType::Int, Operation::Argument(0));
    let boxed = new_box(&mut factory, value);
    push(
        &mut factory,
        ValueType::Unit,
        Operation::Return {
            state: 0,
            reply: boxed,
        },
    );
    program.functions.push(Procedure {
        name: "make_box".into(),
        parameters: vec![("value".into(), ValueType::Int)],
        result: ValueType::RecordRef(0),
        function: Function {
            instructions: factory,
            state: 0,
            reply: boxed,
        },
        source_line: None,
    });
    for name in [
        "Live", "Full", "Fail", "Reuse", "Many", "Integer", "Get", "SraRefGc",
    ] {
        let mut instructions = Vec::new();
        let seed = push(&mut instructions, ValueType::Int, Operation::Constant(11));
        let mut reply = seed;
        if name == "Get" {
            reply = push(&mut instructions, ValueType::Int, Operation::State);
        } else if name == "Integer" {
            let reference = new_box(&mut instructions, seed);
            read_box(&mut instructions, reference);
            reply = push(
                &mut instructions,
                ValueType::Int,
                Operation::Constant(1_i64 << 32),
            );
            push(&mut instructions, ValueType::Unit, Operation::Collect);
        } else if matches!(name, "Live" | "Full" | "Many") {
            let mut references = Vec::new();
            if name == "Full" {
                for number in 11..=13 {
                    let value = push(
                        &mut instructions,
                        ValueType::Int,
                        Operation::Constant(number),
                    );
                    references.push(push(
                        &mut instructions,
                        ValueType::RecordRef(0),
                        Operation::Call {
                            function: 1,
                            arguments: vec![value],
                        },
                    ));
                }
            } else if name == "Live" {
                references.push(new_box(&mut instructions, seed));
                for _ in 0..6 {
                    new_box(&mut instructions, seed);
                }
            } else {
                for _ in 0..64 {
                    references.push(new_box(&mut instructions, seed));
                }
            }
            push(&mut instructions, ValueType::Unit, Operation::Collect);
            for &reference in &references {
                let value = read_box(&mut instructions, reference);
                reply = push(
                    &mut instructions,
                    ValueType::Int,
                    Operation::Binary(Operator::Add, reply, value),
                );
            }
            if name == "Full" {
                let consumed = push(
                    &mut instructions,
                    ValueType::Int,
                    Operation::Call {
                        function: 0,
                        arguments: references,
                    },
                );
                reply = push(
                    &mut instructions,
                    ValueType::Int,
                    Operation::Binary(Operator::Add, reply, consumed),
                );
            }
        } else if name == "Fail" {
            let reference = new_box(&mut instructions, seed);
            let zero = push(&mut instructions, ValueType::Int, Operation::Constant(0));
            push(
                &mut instructions,
                ValueType::Int,
                Operation::Binary(Operator::Divide, seed, zero),
            );
            reply = read_box(&mut instructions, reference);
        } else if name == "SraRefGc" {
            let p1 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::StringLiteral("hel".into()),
            );
            let p2 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::StringLiteral("lo".into()),
            );
            let p3 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::StringLiteral("wo".into()),
            );
            let p4 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::StringLiteral("rld!".into()),
            );
            let shared = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::ConcatStrings(p1, p2),
            );
            let distinct = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::ConcatStrings(p3, p4),
            );
            let triple = push(
                &mut instructions,
                ValueType::RecordRef(1),
                Operation::RecordNew {
                    schema: 1,
                    arguments: vec![shared, shared, distinct],
                },
            );
            // Trigger GC between record construction and field reads.
            push(&mut instructions, ValueType::Unit, Operation::Collect);
            let f0 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::RecordField {
                    value: triple,
                    field: 0,
                },
            );
            let f1 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::RecordField {
                    value: triple,
                    field: 1,
                },
            );
            let f2 = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::RecordField {
                    value: triple,
                    field: 2,
                },
            );
            let combined = push(
                &mut instructions,
                ValueType::StringRef,
                Operation::ConcatStrings(f0, f2),
            );
            let same = push(
                &mut instructions,
                ValueType::Bool,
                Operation::EqualStrings(f0, f1),
            );
            let combined_len = push(
                &mut instructions,
                ValueType::Int,
                Operation::StringLen(combined),
            );
            let f1_len = push(&mut instructions, ValueType::Int, Operation::StringLen(f1));
            let hundred = push(&mut instructions, ValueType::Int, Operation::Constant(100));
            let scaled = push(
                &mut instructions,
                ValueType::Int,
                Operation::Binary(Operator::Multiply, combined_len, hundred),
            );
            let ok_val = push(
                &mut instructions,
                ValueType::Int,
                Operation::Binary(Operator::Add, scaled, f1_len),
            );
            let bad_val = push(&mut instructions, ValueType::Int, Operation::Constant(-1));
            push(&mut instructions, ValueType::Unit, Operation::If(same));
            push(
                &mut instructions,
                ValueType::Unit,
                Operation::Else(vec![ok_val]),
            );
            reply = push(
                &mut instructions,
                ValueType::Int,
                Operation::EndIf(vec![bad_val]),
            );
        } else {
            for _ in 0..128 {
                let reference = new_box(&mut instructions, seed);
                reply = read_box(&mut instructions, reference);
            }
        }
        push(&mut instructions, ValueType::Unit, Operation::Collect);
        program.handlers.push(Handler {
            public: true,
            source_line: None,
            name: name.into(),
            kind: wings_abi::HandlerKind::Request,
            parameters: Vec::new(),
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
            function: Function {
                instructions,
                state: reply,
                reply,
            },
        });
    }
    let directory = Path::new(&arguments[0]);
    wings_codegen::build(&program, &directory.join("records")).expect("record IR compilation");
    let mut initializer = Vec::new();
    let seed = push(&mut initializer, ValueType::Int, Operation::Constant(7));
    let reference = new_box(&mut initializer, seed);
    push(&mut initializer, ValueType::Unit, Operation::Collect);
    let state = read_box(&mut initializer, reference);
    let reply = push(&mut initializer, ValueType::Unit, Operation::Collect);
    program.initializer = Function {
        instructions: initializer,
        state,
        reply,
    };
    wings_codegen::build(&program, &directory.join("initializer"))
        .expect("record initializer compilation");
    println!("Built internal AOT record/root fixtures (no language syntax extension)");
}
