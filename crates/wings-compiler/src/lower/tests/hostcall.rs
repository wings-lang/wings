//! Hostcall lowering tests: synchronous and asynchronous host capability
//! calls lower to their dedicated effect operations.

use crate::check;
use crate::lower::*;

#[test]
fn native_bindings_are_declared_by_the_actor_and_lowered_as_async_calls() {
    let source = r#"actor Client {
        native trig(m, math) { fn power(float, float) -> float = pow }
        on submit { native_async(trig::power(2.0, 3.0), 1s, then: done); }
        on reply done(id: req, res: Reply<bytes>) {}
    }"#;
    let program = lower_ok(source);
    assert_eq!(program.capabilities, [("native.trig".to_string(), true)]);
    assert_eq!(program.native[0].functions[0].symbol, "pow");
    let calls = positions(&handler(&program, "submit").function, |op| {
        matches!(op, Operation::AsyncHostcall { .. })
    });
    assert_eq!(calls.len(), 1);
    for invalid in [
        source.replace("trig::power", "trig::missing"),
        source.replace("2.0, 3.0", "2.0"),
        source.replace("3.0", "false"),
        source.replace("float, float", "out<Missing>, float, float"),
        source.replace("float, float", "len, float, float"),
        source.replace(
            "native_async(trig::power(2.0, 3.0)",
            "hostcall_async(\"native.trig\", b\"\"",
        ),
    ] {
        assert!(
            !check(&invalid).diagnostics.is_empty(),
            "accepted: {invalid}"
        );
    }
}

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
                hostcall("clock.now_ms", b"", 1s)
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
                let id = hostcall_async("io.echo", b"data", 500ms, then: io_done)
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
        context,
    } = op_at(function, calls[0])
    else {
        unreachable!()
    };
    assert!(context.is_empty());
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
