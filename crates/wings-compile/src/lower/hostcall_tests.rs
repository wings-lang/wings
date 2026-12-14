//! Hostcall lowering tests: synchronous and asynchronous host capability
//! calls lower to their dedicated effect operations.

use super::*;
use crate::check;

fn handler<'a>(program: &'a Program, name: &str) -> &'a Handler {
    program
        .handlers
        .iter()
        .find(|handler| handler.name == name)
        .unwrap_or_else(|| panic!("missing handler '{name}'"))
}

fn positions(function: &Function, predicate: impl Fn(&Operation) -> bool) -> Vec<usize> {
    function
        .instructions
        .iter()
        .enumerate()
        .filter(|(_, instruction)| predicate(&instruction.operation))
        .map(|(index, _)| index)
        .collect()
}

fn op_at(function: &Function, index: usize) -> &Operation {
    &function.instructions[index].operation
}

fn lower_ok(source: &str) -> Program {
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}\nsource:\n{source}",
        analysis.diagnostics
    );
    lower(&analysis).expect("lowering failed")
}

#[test]
fn hostcall_lowers_to_hostcall_operation_with_timeout() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> bytes {
                hostcall("clock.now_ms", b"", 1000)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let calls = positions(function, |op| matches!(op, Operation::Hostcall { .. }));
    assert_eq!(calls.len(), 1);
    let Operation::Hostcall { timeout, arguments } = op_at(function, calls[0]) else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *timeout),
        Operation::Constant(1000)
    ));
    assert_eq!(arguments.len(), 2);
    assert!(matches!(
        op_at(function, arguments[0]),
        Operation::StringLiteral(_)
    ));
    assert!(matches!(
        op_at(function, arguments[1]),
        Operation::BytesLiteral(_)
    ));
}

#[test]
fn hostcall_async_lowers_to_async_hostcall_operation_with_callback() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on fire {
                let id = hostcall_async("io.echo", b"data", 500, then: io_done)
            }
            on reply io_done(id: req, res: Reply<bytes>) {}
        }
        "#,
    );
    let function = &handler(&program, "fire").function;
    let calls = positions(function, |op| matches!(op, Operation::AsyncHostcall { .. }));
    assert_eq!(calls.len(), 1);
    let Operation::AsyncHostcall {
        callback,
        timeout,
        arguments,
    } = op_at(function, calls[0])
    else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *timeout),
        Operation::Constant(500)
    ));
    assert_eq!(arguments.len(), 2);
    assert!(matches!(
        op_at(function, arguments[0]),
        Operation::StringLiteral(_)
    ));
    assert!(matches!(
        op_at(function, arguments[1]),
        Operation::BytesLiteral(_)
    ));
    let io_done_index = program
        .handlers
        .iter()
        .position(|h| h.name == "io_done")
        .expect("io_done handler");
    assert_eq!(*callback, io_done_index);
    assert_eq!(function.instructions[calls[0]].ty, ValueType::RequestId);
}
