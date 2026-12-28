mod float;
mod hostcall;
mod lowering;
mod signatures;

use super::*;
use crate::check;

#[test]
fn actor_keeps_only_transitive_initializer_and_handler_calls() {
    let mut source = String::new();
    for index in 0..65 {
        source.push_str(&format!("fn unused_{index}() -> int => {index}\n"));
    }
    source.push_str(
        r#"
        fn initial() -> int => 7
        fn recurse(value: int) -> int => if value == 0 { 0 } else { recurse(value - 1) }
        fn nested(value: int) -> int => recurse(value)
        actor First {
            state value = initial()
            pub on get -> int => nested(value)
        }
        actor Second { pub on get -> int => unused_64() }
        "#,
    );
    let programs = lower_app(&check(&source)).unwrap();
    assert_eq!(programs[0].functions.len(), 3);
    assert_eq!(programs[1].functions.len(), 1);
    for program in programs {
        program.validate().unwrap();
    }
}

#[test]
fn named_message_parameters_expand_to_typed_leaves_and_rebuild_independent_records() {
    let program = lower(&check(
        r#"
        actor P {
            struct Empty {}
            struct Saved { value: int }
            struct A { text: str, values: [int] }
            struct B { a: A, empty: Empty, saved: Saved, data: bytes, flag: bool, unit: () }
            state n = 0
            fn make() -> B => B {
                a: A { text: "中", values: [] },
                empty: Empty {},
                saved: Saved { value: 7 },
                data: b"",
                flag: true,
                unit: (),
            }
            on store(value: B) { gc(); n = value.a.text.len() }
            on start { self.tell(store(make())) }
            on query(value: B) -> int { value.saved.value; 1 }
            on reply done(id: req, result: Reply<int>) {}
            on ask_it { let _ = self.ask(query(make()), timeout: 1s, then: done) }
        }
        "#,
    ))
    .unwrap();
    assert_eq!(program.schemas.lists, vec![ValueType::Int]);
    for index in [0, 2] {
        assert_eq!(
            program.handlers[index]
                .parameters
                .iter()
                .map(|(_, ty)| *ty)
                .collect::<Vec<_>>(),
            vec![
                ValueType::StringRef,
                ValueType::ListRef(0),
                ValueType::Int,
                ValueType::BytesRef,
                ValueType::Bool,
                ValueType::Unit
            ]
        );
        assert_eq!(
            program.handlers[index]
                .function
                .instructions
                .iter()
                .filter(|instruction| matches!(instruction.operation, Operation::RecordNew { .. }))
                .count(),
            4
        );
    }
    let start = &program.handlers[1].function;
    assert!(start.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::Send {
            target: SendTarget::SelfActor,
            arguments,
            ..
        } if arguments.len() == 6
    )));
}

#[test]
fn multi_state_and_loops_and_deep_assign_validate_cleanly() {
    let program = lower(&check(
        r#"
        actor Demo {
            struct Inner { count: int, label: str }
            struct Outer { inner: Inner, ok: bool }
            state count = 0
            state tag = "init"
            state data = Outer { inner: Inner { count: 1, label: "a" }, ok: true }

            fn sum_range(limit: int) -> int {
                var total = 0
                for i in 1..=limit {
                    if i % 2 == 0 {
                        total += i
                    }
                }
                total
            }

            on step(n: int) -> str {
                count += sum_range(n)
                data.inner.count += 1
                data.inner.label += "!"
                tag = f"{data.inner.label}:{count}"
                tag
            }

            on read_only -> int => count
        }
        "#,
    ))
    .unwrap();
    program.validate().unwrap();
    assert_eq!(program.schemas.records.len(), 3); // Inner, Outer, $State
    // read_only handler does not allocate a new $State record!
    assert!(
        !program.handlers[1]
            .function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::RecordNew { .. }))
    );
}

#[test]
fn rejects_empty_and_multiple_actors_after_static_check() {
    for source in [
        "",
        "actor A { state count = 0 } actor B { state count = 0 }",
    ] {
        assert!(check(source).diagnostics.is_empty());
        assert!(
            lower(&check(source))
                .unwrap_err()
                .contains("exactly one actor")
        );
    }
}

#[test]
fn lowering_operation_limit_is_inclusive() {
    let source = format!(
        "actor P {{ state count = 0; on work {{ {} }} }}",
        "0;".repeat(MAX_OPERATIONS - 2)
    );
    assert!(check(&source).diagnostics.is_empty());
    let program = lower(&check(&source)).unwrap();
    assert_eq!(
        program.handlers[0].function.instructions.len(),
        MAX_OPERATIONS
    );
    let source = format!(
        "actor P {{ state count = 0; on work {{ {} }} }}",
        "0;".repeat(MAX_OPERATIONS - 1)
    );
    assert!(check(&source).diagnostics.is_empty());
    assert!(
        lower(&check(&source))
            .unwrap_err()
            .contains("exceeds 4096 operations")
    );
}

#[test]
fn non_capturing_closures_lower_as_first_class_function_values() {
    let program = lower(&check(
        r#"
        actor Adder {
            state total = 0
            fn apply(f: fn(int) -> int, x: int) -> int {
                f(x)
            }
            on run {
                let inc = |x: int| -> int { x + 1 };
                let double = |x: int| -> int { x * 2 };
                let alias = inc;
                let a = apply(inc, 5);
                let b = apply(double, 5);
                let c = alias(5);
                total = a + b + c
            }
        }
        "#,
    ))
    .unwrap();
    let dispatch: Vec<_> = program
        .functions
        .iter()
        .filter(|procedure| procedure.name.starts_with("$dispatch$"))
        .collect();
    assert_eq!(dispatch.len(), 1);
    assert_eq!(dispatch[0].parameters.len(), 2);
    let calls = program
        .functions
        .iter()
        .filter(|procedure| procedure.name == "apply")
        .flat_map(|procedure| &procedure.function.instructions)
        .filter(|instruction| matches!(instruction.operation, Operation::Call { .. }))
        .count();
    assert_eq!(calls, 1);
}

#[test]
fn capturing_closures_lower_as_records_with_payload_slots() {
    let program = lower(&check(
        r#"
        actor Capture {
            fn apply(f: fn(int) -> int, x: int) -> int { f(x) }
            on run(delta: int, value: int) -> int {
                let add = |x: int| capture(delta: int) -> int { x + delta };
                apply(add, value)
            }
        }
        "#,
    ))
    .unwrap();
    let schema = program
        .schemas
        .records
        .iter()
        .find(|record| record.name == "$Closure$fn(int)->int")
        .expect("closure schema");
    assert_eq!(
        schema.fields,
        vec![
            ("$tag".to_owned(), ValueType::Int),
            ("$p0".to_owned(), ValueType::Int)
        ]
    );
    let dispatcher = program
        .functions
        .iter()
        .find(|procedure| procedure.name.starts_with("$dispatch$"))
        .expect("dispatcher");
    assert!(matches!(
        dispatcher.parameters[0],
        (_, ValueType::RecordRef(_))
    ));
}

#[test]
fn same_signature_function_capture_is_rejected() {
    let error = lower(&check(
        r#"
        actor Capture {
            fn apply(f: fn(int) -> int, x: int) -> int { f(x) }
            on run(value: int) -> int {
                let inc = |x: int| -> int { x + 1 };
                let wrap = |x: int| capture(inc: fn(int) -> int) -> int { inc(x) };
                apply(wrap, value)
            }
        }
        "#,
    ))
    .unwrap_err();
    assert!(error.contains("same signature"), "{error}");
}
