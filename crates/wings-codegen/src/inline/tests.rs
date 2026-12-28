use wings_abi::ValueType;
use wings_ir::{Function, Instruction, Operation, Operator, Procedure};

use super::inline_small_leaf_calls;
use crate::sra::RecordAnalysis;

#[test]
fn inlining_record_constructor_helper_enables_full_sra() {
    let make_pair = Procedure {
        name: "make_pair".into(),
        parameters: vec![("a".into(), ValueType::Int), ("b".into(), ValueType::Int)],
        result: ValueType::RecordRef(0),
        function: Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    source: None,
                    operation: Operation::Argument(0),
                },
                Instruction {
                    ty: ValueType::Int,
                    source: None,
                    operation: Operation::Argument(1),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    source: None,
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 1],
                    },
                },
            ],
            state: 2,
            reply: 2,
        },
        source_line: None,
    };
    let caller = Function {
        instructions: vec![
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Constant(10),
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Constant(32),
            },
            Instruction {
                ty: ValueType::RecordRef(0),
                source: None,
                operation: Operation::Call {
                    function: 0,
                    arguments: vec![0, 1],
                },
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::RecordField { value: 2, field: 0 },
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::RecordField { value: 2, field: 1 },
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Binary(Operator::Add, 3, 4),
            },
        ],
        state: 5,
        reply: 5,
    };

    let inlined = inline_small_leaf_calls(&caller, &[make_pair]);
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    );
    let mut analysis = RecordAnalysis::analyze(&inlined);
    assert!(analysis.elided.iter().any(|&flag| flag));
    let mut plan = inlined.root_plan();
    analysis.rewrite_root_plan(&inlined, &mut plan);
    assert_eq!(plan.capacity, 0);
}

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}

fn int(operation: Operation) -> Instruction {
    inst(ValueType::Int, operation)
}

/// A two-instruction leaf procedure returning `arg0 + arg1`.
fn adder_procedure() -> Procedure {
    Procedure {
        name: "add".into(),
        parameters: vec![("a".into(), ValueType::Int), ("b".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Argument(0)),
                int(Operation::Argument(1)),
                int(Operation::Binary(Operator::Add, 0, 1)),
            ],
            state: 2,
            reply: 2,
        },
        source_line: None,
    }
}

fn scalar_caller_with_call() -> Function {
    Function {
        instructions: vec![
            int(Operation::Constant(10)),
            int(Operation::Constant(32)),
            int(Operation::Call {
                function: 0,
                arguments: vec![0, 1],
            }),
        ],
        state: 2,
        reply: 2,
    }
}

#[test]
fn caller_without_calls_is_returned_unchanged() {
    let caller = Function {
        instructions: vec![
            int(Operation::Constant(1)),
            int(Operation::Binary(Operator::Add, 0, 0)),
        ],
        state: 1,
        reply: 1,
    };
    let inlined = inline_small_leaf_calls(&caller, &[adder_procedure()]);
    assert_eq!(inlined.instructions.len(), caller.instructions.len());
    assert!(matches!(
        inlined.instructions[1].operation,
        Operation::Binary(Operator::Add, 0, 0)
    ));
}

#[test]
fn callee_using_state_is_never_inlined() {
    let mut stateful = adder_procedure();
    stateful.function.instructions[0] = int(Operation::State);
    stateful.function.instructions[2].operation = Operation::Binary(Operator::Add, 1, 1);
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[stateful]);
    assert!(matches!(
        inlined.instructions[2].operation,
        Operation::Call { .. }
    ));
    assert_eq!(inlined.instructions.len(), caller.instructions.len());
}

#[test]
fn callee_containing_a_call_is_never_inlined() {
    let mut non_leaf = adder_procedure();
    non_leaf.function.instructions.push(int(Operation::Call {
        function: 0,
        arguments: vec![0, 1],
    }));
    non_leaf.function.reply = 3;
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[non_leaf]);
    assert_eq!(inlined.instructions.len(), caller.instructions.len());
    assert!(matches!(
        inlined.instructions[2].operation,
        Operation::Call { .. }
    ));
}

#[test]
fn callee_containing_a_loop_is_never_inlined() {
    let mut loopy = adder_procedure();
    loopy
        .function
        .instructions
        .push(int(Operation::Loop(vec![0])));
    loopy.function.reply = 2;
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[loopy]);
    assert_eq!(inlined.instructions.len(), caller.instructions.len());
    assert!(matches!(
        inlined.instructions[2].operation,
        Operation::Call { .. }
    ));
}

#[test]
fn arithmetic_heavy_leaf_exceeding_the_cost_cap_is_not_inlined() {
    let mut large = adder_procedure();
    large.function.instructions = (0..34)
        .map(|index| {
            if index == 0 {
                int(Operation::Argument(0))
            } else {
                int(Operation::Binary(Operator::Add, index - 1, 0))
            }
        })
        .collect();
    large.function.reply = 33;
    large.function.state = 33;
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[large]);
    assert_eq!(inlined.instructions.len(), caller.instructions.len());
    assert!(matches!(
        inlined.instructions[2].operation,
        Operation::Call { .. }
    ));
}

#[test]
fn scalar_leaf_with_cheap_immediates_can_cross_the_raw_length_cap() {
    let mut helper = adder_procedure();
    for _ in 0..16 {
        let index = helper.function.instructions.len();
        helper
            .function
            .instructions
            .push(int(Operation::Constant(1)));
        helper
            .function
            .instructions
            .push(int(Operation::Binary(Operator::Add, index - 1, index)));
        helper.function.reply = index + 1;
    }
    let mut inlined = inline_small_leaf_calls(&scalar_caller_with_call(), &[helper]);
    crate::constfold::optimize_function(&mut inlined);
    assert!(matches!(
        inlined.instructions[inlined.reply].operation,
        Operation::Constant(58)
    ));
}

#[test]
fn empty_callee_is_never_inlined() {
    let mut empty = adder_procedure();
    empty.function.instructions = Vec::new();
    empty.function.state = 0;
    empty.function.reply = 0;
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[empty]);
    assert_eq!(inlined.instructions.len(), caller.instructions.len());
}

#[test]
fn call_to_unknown_function_index_is_copied_through() {
    let caller = Function {
        instructions: vec![
            int(Operation::Constant(10)),
            int(Operation::Constant(32)),
            int(Operation::Call {
                function: 7,
                arguments: vec![0, 1],
            }),
        ],
        state: 2,
        reply: 2,
    };
    let inlined = inline_small_leaf_calls(&caller, &[adder_procedure()]);
    assert_eq!(inlined.instructions.len(), 3);
    assert!(matches!(
        inlined.instructions[2].operation,
        Operation::Call { function: 7, .. }
    ));
}

#[test]
fn callee_returning_an_argument_substitutes_the_caller_operand() {
    let identity = Procedure {
        name: "identity".into(),
        parameters: vec![("a".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![int(Operation::Argument(0))],
            state: 0,
            reply: 0,
        },
        source_line: None,
    };
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[identity]);
    // The call disappears entirely and contributes no instructions.
    assert_eq!(inlined.instructions.len(), 2);
    assert_eq!(inlined.reply, 0);
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    );
}

#[test]
fn branchy_callee_inlines_with_remapped_control_flow() {
    // pick(a, b, cond) = if cond { a + b } else { a - b }
    let pick = Procedure {
        name: "pick".into(),
        parameters: vec![
            ("a".into(), ValueType::Int),
            ("b".into(), ValueType::Int),
            ("cond".into(), ValueType::Bool),
        ],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Argument(0)),
                int(Operation::Argument(1)),
                inst(ValueType::Bool, Operation::Argument(2)),
                inst(ValueType::Unit, Operation::If(2)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                inst(ValueType::Unit, Operation::Else(vec![4])),
                int(Operation::Binary(Operator::Subtract, 0, 1)),
                int(Operation::EndIf(vec![6])),
            ],
            state: 7,
            reply: 7,
        },
        source_line: None,
    };
    let caller = Function {
        instructions: vec![
            int(Operation::Constant(10)),
            int(Operation::Constant(3)),
            inst(ValueType::Bool, Operation::Constant(1)),
            int(Operation::Call {
                function: 0,
                arguments: vec![0, 1, 2],
            }),
        ],
        state: 3,
        reply: 3,
    };
    let inlined = inline_small_leaf_calls(&caller, &[pick]);
    assert!(!inlined.instructions.iter().any(|inst| matches!(
        inst.operation,
        Operation::Call { .. } | Operation::Argument(_)
    )));
    // 3 caller constants + 5 non-argument callee instructions = 8 total.
    assert_eq!(inlined.instructions.len(), 8);
    assert!(matches!(
        inlined.instructions[3].operation,
        Operation::If(2)
    ));
    // The callee reply was its EndIf at callee index 7, now at index 7.
    assert_eq!(inlined.reply, 7);
    assert_eq!(inlined.state, 7);
}

#[test]
fn inlining_at_multiple_call_sites_offsets_registers_independently() {
    let caller = Function {
        instructions: vec![
            int(Operation::Constant(1)),
            int(Operation::Constant(2)),
            int(Operation::Call {
                function: 0,
                arguments: vec![0, 1],
            }),
            int(Operation::Call {
                function: 0,
                arguments: vec![2, 1],
            }),
            int(Operation::Binary(Operator::Add, 2, 3)),
        ],
        state: 4,
        reply: 4,
    };
    let inlined = inline_small_leaf_calls(&caller, &[adder_procedure()]);
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    );
    // Each 3-instruction callee contributes one real instruction (the two
    // Argument loads collapse into caller registers): 3 + 1 + 1 = 5.
    assert_eq!(inlined.instructions.len(), 5);
    // The first inline yields reg 2 = add(0, 1); the second yields
    // reg 3 = add(2, 1) referencing the first inlined result.
    assert!(matches!(
        inlined.instructions[2].operation,
        Operation::Binary(Operator::Add, 0, 1)
    ));
    assert!(matches!(
        inlined.instructions[3].operation,
        Operation::Binary(Operator::Add, 2, 1)
    ));
}

#[test]
fn caller_cap_counts_the_suffix_but_not_substituted_arguments() {
    let mut caller = scalar_caller_with_call();
    caller
        .instructions
        .resize(1024, int(Operation::Constant(1)));
    let mut helper = adder_procedure();
    let exact = inline_small_leaf_calls(&caller, std::slice::from_ref(&helper));
    assert_eq!(exact.instructions.len(), 1024);
    assert!(matches!(
        exact.instructions[2].operation,
        Operation::Binary(..)
    ));
    helper.function.instructions.push(int(Operation::Negate(2)));
    helper.function.reply = 3;
    let over = inline_small_leaf_calls(&caller, &[helper]);
    assert!(matches!(
        over.instructions[2].operation,
        Operation::Call { .. }
    ));
}

#[test]
fn callee_at_exactly_the_size_cap_is_inlined() {
    // Exactly 32 straight-line instructions: at the cap, not over it.
    let mut large = adder_procedure();
    large.function.instructions = (0..32)
        .map(|index| {
            if index == 0 {
                int(Operation::Argument(0))
            } else {
                int(Operation::Binary(Operator::Add, index - 1, 0))
            }
        })
        .collect();
    large.function.reply = 31;
    large.function.state = 31;
    let caller = scalar_caller_with_call();
    let inlined = inline_small_leaf_calls(&caller, &[large]);
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    );
    // 2 caller constants + 31 non-argument callee instructions.
    assert_eq!(inlined.instructions.len(), 33);
}

#[test]
fn callee_containing_while_or_endloop_is_never_inlined() {
    for operation in [Operation::While(0, vec![0]), Operation::EndLoop(vec![0])] {
        let mut loopy = adder_procedure();
        loopy.function.instructions.push(int(operation));
        loopy.function.reply = 2;
        let caller = scalar_caller_with_call();
        let inlined = inline_small_leaf_calls(&caller, &[loopy]);
        assert_eq!(inlined.instructions.len(), caller.instructions.len());
        assert!(matches!(
            inlined.instructions[2].operation,
            Operation::Call { .. }
        ));
    }
}

#[test]
fn inlining_rejected_when_combined_reference_roots_exceed_budget() {
    // The callee allocates 30 independent references; the caller keeps
    // its own references live across the call. Inlining combines both
    // sets of simultaneous live roots; past the 64-root shadow budget
    // the call must remain a call.
    let mut callee_instructions: Vec<Instruction> = Vec::new();
    for _ in 0..30 {
        callee_instructions.push(inst(ValueType::ListRef, Operation::EmptyInts));
    }
    let all_callee: Vec<usize> = (0..30).collect();
    callee_instructions.push(inst(
        ValueType::RecordRef(0),
        Operation::RecordNew {
            schema: 0,
            arguments: all_callee,
        },
    ));
    let callee = Procedure {
        name: "wide".into(),
        parameters: Vec::new(),
        result: ValueType::RecordRef(0),
        function: Function {
            instructions: callee_instructions,
            state: 30,
            reply: 30,
        },
        source_line: None,
    };

    let caller_with_refs = |reference_count: usize| {
        let mut instructions: Vec<Instruction> = Vec::new();
        for _ in 0..reference_count {
            instructions.push(inst(ValueType::ListRef, Operation::EmptyInts));
        }
        instructions.push(inst(
            ValueType::RecordRef(0),
            Operation::Call {
                function: 0,
                arguments: vec![],
            },
        ));
        let all_caller: Vec<usize> = (0..reference_count).collect();
        instructions.push(inst(
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 0,
                arguments: all_caller,
            },
        ));
        let last = instructions.len() - 1;
        Function {
            instructions,
            state: last,
            reply: last,
        }
    };

    // Control: 10 + 30 simultaneous roots fit the budget, so inlining
    // proceeds and the call disappears.
    let fits = caller_with_refs(10);
    let inlined = inline_small_leaf_calls(&fits, std::slice::from_ref(&callee));
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. })),
        "inlining within the shadow-root budget must succeed"
    );

    // 40 + 30 simultaneous roots exceed the budget, so the call survives.
    let overflows = caller_with_refs(40);
    let inlined = inline_small_leaf_calls(&overflows, &[callee]);
    assert!(
        inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. })),
        "inlining past the shadow-root budget must be rejected"
    );
    assert_eq!(inlined.instructions.len(), overflows.instructions.len());
}

#[test]
fn optimize_procedures_collapses_multi_level_helper_chains() {
    // handler -> mid -> leaf: the leaf inlines into mid in round one,
    // then the now-leaf mid inlines into the outer caller in round two.
    let leaf = Procedure {
        name: "leaf".into(),
        parameters: vec![("a".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Argument(0)),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Add, 0, 1)),
            ],
            state: 2,
            reply: 2,
        },
        source_line: None,
    };
    let mid = Procedure {
        name: "mid".into(),
        parameters: vec![("a".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Argument(0)),
                int(Operation::Constant(2)),
                int(Operation::Binary(Operator::Multiply, 0, 1)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![2],
                }),
            ],
            state: 3,
            reply: 3,
        },
        source_line: None,
    };
    let procedures = super::optimize_procedures(&[leaf, mid]);
    assert!(
        !procedures[1]
            .function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. })),
        "the middle helper should absorb the leaf call"
    );
    // Constant folding then collapses the mid body with a fixed input.
    let outer = Function {
        instructions: vec![
            int(Operation::Constant(3)),
            int(Operation::Call {
                function: 1,
                arguments: vec![0],
            }),
        ],
        state: 1,
        reply: 1,
    };
    let inlined = super::inline_small_leaf_calls(&outer, &procedures);
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. })),
        "the flattened mid body should inline into its caller"
    );
}

#[test]
fn optimize_procedures_leaves_self_recursive_procedures_alone() {
    // A self-recursive procedure contains a Call, so it is never a leaf
    // and never inlines into itself even across rounds.
    let recursive = Procedure {
        name: "rec".into(),
        parameters: vec![("a".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![0],
                }),
            ],
            state: 1,
            reply: 1,
        },
        source_line: None,
    };
    let procedures = super::optimize_procedures(&[recursive]);
    assert!(matches!(
        procedures[0].function.instructions[1].operation,
        Operation::Call { function: 0, .. }
    ));
}

#[test]
fn optimize_procedures_with_zero_or_one_procedure_skips_inlining() {
    let leaf = Procedure {
        name: "leaf".into(),
        parameters: Vec::new(),
        result: ValueType::Int,
        function: Function {
            instructions: vec![int(Operation::Constant(1))],
            state: 0,
            reply: 0,
        },
        source_line: None,
    };
    let single = super::optimize_procedures(std::slice::from_ref(&leaf));
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].function.instructions.len(), 1);
    let empty = super::optimize_procedures(&[]);
    assert!(empty.is_empty());
}

#[test]
fn optimize_procedures_constant_folds_even_without_inlining() {
    // A lone recursive procedure cannot inline, but its body still gets
    // constant folding from the optimization driver.
    let procedure = Procedure {
        name: "fold".into(),
        parameters: vec![("a".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Constant(2)),
                int(Operation::Constant(3)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![2],
                }),
            ],
            state: 2,
            reply: 2,
        },
        source_line: None,
    };
    let procedures = super::optimize_procedures(&[procedure]);
    assert!(matches!(
        procedures[0].function.instructions[2].operation,
        Operation::Constant(5)
    ));
}

#[test]
fn early_return_guard_clause_inlines_as_branch() {
    // fn clamped(x: int) -> int { if x < 0 { return 0 } else { () }; x + 1 }
    let callee = Procedure {
        name: "clamped".into(),
        parameters: vec![("x".into(), ValueType::Int)],
        result: ValueType::Int,
        function: Function {
            instructions: vec![
                int(Operation::Argument(0)),                                  // 0: x
                int(Operation::Constant(0)),                                  // 1: 0
                inst(ValueType::Bool, Operation::Compare(wings_ir::Comparison::Less, 0, 1)), // 2: x < 0
                inst(ValueType::Unit, Operation::If(2)),                      // 3
                inst(ValueType::Unit, Operation::Return { state: 1, reply: 1 }), // 4: return 0
                inst(ValueType::Unit, Operation::Else(vec![1])),              // 5
                inst(ValueType::Unit, Operation::Constant(0)),                // 6
                inst(ValueType::Unit, Operation::EndIf(vec![6])),             // 7
                int(Operation::Constant(1)),                                  // 8: 1
                int(Operation::Binary(Operator::Add, 0, 8)),                  // 9: x + 1
            ],
            state: 9,
            reply: 9,
        },
        source_line: None,
    };
    let caller = Function {
        instructions: vec![
            int(Operation::Constant(5)),
            int(Operation::Call {
                function: 0,
                arguments: vec![0],
            }),
        ],
        state: 1,
        reply: 1,
    };
    let mut inlined = inline_small_leaf_calls(&caller, &[callee]);
    assert!(
        !inlined
            .instructions
            .iter()
            .any(|i| matches!(i.operation, Operation::Call { .. } | Operation::Return { .. }))
    );
    crate::constfold::optimize_function(&mut inlined);
    assert!(matches!(
        inlined.instructions[inlined.reply].operation,
        Operation::Constant(6)
    ));
}

#[test]
fn per_call_site_root_budget_inlines_light_site_even_when_heavy_site_overflows() {
    let mut heavy_insts = Vec::new();
    for _ in 0..30 {
        heavy_insts.push(inst(ValueType::ListRef, Operation::EmptyInts));
    }
    heavy_insts.push(inst(
        ValueType::RecordRef(0),
        Operation::RecordNew {
            schema: 0,
            arguments: (0..30).collect(),
        },
    ));
    let heavy = Procedure {
        name: "heavy".into(),
        parameters: vec![],
        result: ValueType::RecordRef(0),
        function: Function {
            instructions: heavy_insts,
            state: 30,
            reply: 30,
        },
        source_line: None,
    };
    let light = adder_procedure();
    let mut caller_insts = Vec::new();
    for _ in 0..40 {
        caller_insts.push(inst(ValueType::ListRef, Operation::EmptyInts));
    }
    let a = caller_insts.len();
    caller_insts.push(int(Operation::Constant(1)));
    let b = caller_insts.len();
    caller_insts.push(int(Operation::Constant(2)));
    // Light call should inline even though 40 caller roots are live!
    caller_insts.push(int(Operation::Call {
        function: 1,
        arguments: vec![a, b],
    }));
    // Heavy call (40 + 30 > 64) must remain a call.
    caller_insts.push(inst(
        ValueType::RecordRef(0),
        Operation::Call {
            function: 0,
            arguments: vec![],
        },
    ));
    caller_insts.push(inst(
        ValueType::RecordRef(0),
        Operation::RecordNew {
            schema: 0,
            arguments: (0..40).collect(),
        },
    ));
    let last = caller_insts.len() - 1;
    let caller = Function {
        instructions: caller_insts,
        state: last,
        reply: last,
    };
    let inlined = inline_small_leaf_calls(&caller, &[heavy, light]);
    let remaining_calls: Vec<usize> = inlined
        .instructions
        .iter()
        .filter_map(|i| match i.operation {
            Operation::Call { function, .. } => Some(function),
            _ => None,
        })
        .collect();
    assert_eq!(remaining_calls, vec![0]);
}
