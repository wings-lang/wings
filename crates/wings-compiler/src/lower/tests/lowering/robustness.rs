use super::*;

// ---------------------------------------------------------------- robustness

#[test]
fn lowering_refuses_dirty_analyses_instead_of_rechecking() {
    for source in [
        "actor P { state count: int = false }",
        "actor P { state n = 0 on t -> int { unknown_variable } }",
        "actor P { state n = 0 on t -> int { 1 + true } }",
        "actor P { state n = 0 on t { let x: str = 1 } }",
        "actor P { state n = 0 on t -> int { \"a\" - \"b\" } }",
        "actor P { state n = 0 on t { n = \"wrong\" } }",
        "actor P {",
        "not valid wings source at all",
    ] {
        let result = lower(&check(source));
        let error = result.unwrap_err();
        assert!(
            error.contains("diagnostic-free"),
            "expected the analysis contract error for {source:?}, got: {error}"
        );
    }
}

#[test]
fn lowering_rejects_cross_actor_spawn_in_single_file_mode() {
    // A single actor file referencing itself by name is fine, but `lower` has
    // no external actor table, so unknown spawn targets cannot resolve. The
    // frontend rejects unknown actors first, so exercise the public error path
    // through `build`-level lowering instead: multi-actor sources are refused.
    let error = lower(&check(
        "actor A { state n = 0 on x {} } actor B { state n = 0 on x {} }",
    ))
    .unwrap_err();
    assert!(error.contains("exactly one actor"), "{error}");
}

#[test]
fn deeply_nested_control_flow_within_parser_limits_lowers_cleanly() {
    let mut inner = "1".to_string();
    for _ in 0..30 {
        inner = format!("if true {{ {inner} }} else {{ 0 }}");
    }
    let source = format!("actor P {{ state n = 0\n on t -> int {{ {inner} }} }}\n");
    let program = lower_ok(&source);
    program.validate().unwrap();
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 30);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 30);
}

#[test]
fn long_flat_binary_chain_lowers_left_associatively() {
    let terms: Vec<&str> = std::iter::repeat_n("1", 64).collect();
    let source = format!(
        "actor P {{ state n = 0\n on t -> int {{ {} }} }}\n",
        terms.join(" + ")
    );
    let program = lower_ok(&source);
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Binary(Operator::Add, _, _)
        )),
        63
    );
}

#[test]
fn mixed_type_state_and_handler_matrix_validates() {
    let program = lower_ok(
        r#"
        actor P {
            struct Meta { tag: str }
            state count = 0
            state flag = true
            state text = "hello"
            state raw = b"\x01\x02"
            state items: [int] = []
            state meta = Meta { tag: "m" }
            state target: pid? = null
            on touch(v: int) {
                count += v
                flag = !flag
                text += "!"
                raw = raw.set(0, 9)
                items = [v, ..items]
                meta = Meta { tag: "x" }
            }
        }
        "#,
    );
    program.validate().unwrap();
}

#[test]
fn block_local_binding_does_not_leak_and_preserves_outer_mutation() {
    let program = lower_ok(
        r#"
        actor P {
            on f(cond: bool) -> int {
                var x = 1
                if cond {
                    x = 2
                    let tmp = x + 10
                    let _ = tmp
                }
                x
            }
        }
        "#,
    );
    program.validate().unwrap();
}

#[test]
fn while_condition_mutation_flows_into_loop_exit_phis() {
    let program = lower_ok(
        r#"
        actor P {
            on f() -> int {
                var x = 0
                while if x < 3 { x = x + 1; true } else { x = 99; false } {
                    let _ = x
                }
                x
            }
        }
        "#,
    );
    program.validate().unwrap();
    let func = &program.handlers[0].function;
    let loop_idx = positions(func, |op| matches!(op, Operation::Loop(_)))[0];
    let while_idx = positions(func, |op| matches!(op, Operation::While(_, _)))[0];
    let Operation::While(_, ref exit_vals) = func.instructions[while_idx].operation else {
        panic!("expected Operation::While");
    };
    assert_eq!(exit_vals.len(), 1);
    assert_ne!(
        exit_vals[0], loop_idx,
        "exit phi must capture post-condition value, not loop header phi"
    );
}
