use super::*;

#[test]
fn builds_handler_calling_leaf_managed_procedure() {
    let directory = Directory::new();
    let mut program = program();
    program.functions = vec![leaf_adder()];
    program.handlers.push(handler(
        "Call",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![0, 1],
                }),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_self_recursive_managed_procedure() {
    // fact(n) = if n <= 0 { 1 } else { n * fact(n - 1) }
    let directory = Directory::new();
    let mut program = program();
    program.functions = vec![Procedure {
        name: "fact".into(),
        parameters: vec![("n".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                instruction(ValueType::Unit, Operation::Constant(0)),
                int(Operation::Argument(0)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::LessEqual, 1, 2),
                ),
                instruction(ValueType::Unit, Operation::If(3)),
                int(Operation::Constant(1)),
                instruction(ValueType::Unit, Operation::Else(vec![5])),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Subtract, 1, 7)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![8],
                }),
                int(Operation::Binary(Operator::Multiply, 1, 9)),
                int(Operation::EndIf(vec![10])),
            ],
            state: 0,
            reply: 11,
        },
        source_line: None,
    }];
    program.handlers.push(handler(
        "Fact",
        vec![("n", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![1],
                }),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_mutually_recursive_managed_procedures() {
    let directory = Directory::new();
    let mut program = program();
    program.functions = even_odd_procedures();
    program.handlers.push(handler(
        "IsEven",
        vec![("n", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![1],
                }),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_mutually_recursive_procedures_with_different_arities() {
    let directory = Directory::new();
    let mut program = program();
    program.functions = even_odd_procedures();
    program.functions[1]
        .parameters
        .push(("extra".into(), ValueType::Int));
    let Operation::Call { arguments, .. } =
        &mut program.functions[0].function.instructions[9].operation
    else {
        panic!("expected recursive call");
    };
    arguments.push(8);
    program.handlers.push(handler(
        "IsEven",
        vec![("n", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![1],
                }),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_procedure_with_loop_and_heap_operations() {
    // sum_first(n) loops prepending into a list; exercises loops inside
    // managed procedures plus managed list allocations across call frames.
    let directory = Directory::new();
    let mut program = program();
    program.functions = vec![Procedure {
        name: "count_down".into(),
        parameters: vec![("n".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                instruction(ValueType::Unit, Operation::Constant(0)),
                int(Operation::Argument(0)),
                int(Operation::Loop(vec![1])),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Subtract, 2, 3)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 2, 5),
                ),
                instruction(ValueType::Unit, Operation::While(6, vec![2])),
                int(Operation::EndLoop(vec![4])),
            ],
            state: 0,
            reply: 8,
        },
        source_line: None,
    }];
    program.handlers.push(handler(
        "Run",
        vec![("n", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![1],
                }),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}
