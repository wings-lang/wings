use super::*;

#[test]
fn list_operations_root_graph_handles_and_reject_record_type_confusion() {
    let mut program = valid_program();
    program.schemas.lists = vec![ValueType::Int];
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::ListRef(0), Operation::EmptyInts),
        instruction(ValueType::ListRef(0), Operation::PrependInt(0, 1)),
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::ListRef(0), Operation::TailInts(2)),
        instruction(ValueType::Bool, Operation::IsEmptyInts(4)),
        instruction(ValueType::Int, Operation::HeadInt(2)),
    ];
    function.state = 0;
    function.reply = 6;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[2], vec![1]);
    assert_eq!(plan.at[3], vec![2]);
    assert_eq!(plan.at[5], vec![2, 4]);
    for (index, replacement) in [
        (
            1,
            instruction(ValueType::ListRef(0), Operation::Constant(0)),
        ),
        (
            1,
            instruction(ValueType::RecordRef(0), Operation::EmptyInts),
        ),
        (
            2,
            instruction(ValueType::ListRef(0), Operation::PrependInt(1, 0)),
        ),
        (
            4,
            instruction(ValueType::ListRef(0), Operation::TailInts(0)),
        ),
        (5, instruction(ValueType::Int, Operation::IsEmptyInts(2))),
        (6, instruction(ValueType::Int, Operation::HeadInt(0))),
    ] {
        let mut wrong = program.clone();
        wrong.handlers[0].function.instructions[index] = replacement;
        rejects(&wrong, "operand, type");
    }
    let mut wrong = program;
    wrong.handlers[0].reply = Some(ValueType::BytesRef);
    assert!(wrong.validate().is_err());
}

#[test]
fn record_merges_publish_only_outer_and_selected_values_before_the_merge_poll() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::Unit, Operation::If(2)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Else(vec![4])),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![6])),
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::Int, read_int(7)),
        instruction(ValueType::Int, read_int(1)),
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 9, 10)),
    ];
    function.reply = 11;
    function.state = 0;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.capacity, 2);
    assert_eq!(plan.at[5], vec![1, 4]);
    assert_eq!(plan.at[6], vec![1]);
    assert_eq!(plan.at[7], vec![1, 7]);
    assert_eq!(plan.at[8], vec![1, 7]);
    assert_eq!(plan.at[10], vec![1]);
    for branch_local in [4, 6] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[9].operation = read_int(branch_local);
        assert!(invalid.validate().is_err());
    }
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[7].ty = ValueType::Int;
    rejects(&invalid, "record field requires named record");
    invalid.handlers[0].function.instructions[9].operation = Operation::Constant(0);
    rejects(&invalid, "operand, type");
    let mut dead = program;
    dead.handlers[0].function.instructions[9].operation = read_int(1);
    dead.validate().unwrap();
    assert_eq!(dead.handlers[0].function.root_plan().at[7], vec![1]);
}

#[test]
fn nested_record_merges_restore_path_roots_within_loops() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Int, Operation::Loop(vec![0])),
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::Unit, Operation::While(3, vec![2])),
        instruction(ValueType::Unit, Operation::If(3)),
        instruction(ValueType::RecordRef(0), record_int(2)),
        instruction(ValueType::Unit, Operation::If(3)),
        instruction(ValueType::RecordRef(0), record_int(2)),
        instruction(ValueType::Unit, Operation::Else(vec![8])),
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![6])),
        instruction(ValueType::Unit, Operation::Else(vec![10])),
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![1])),
        instruction(ValueType::Int, read_int(12)),
        instruction(ValueType::Int, Operation::EndLoop(vec![13])),
    ];
    function.state = 14;
    function.reply = 14;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[9], vec![1, 8]);
    // The inner else input is consumed before the merge checkpoint. On the
    // then path only the merged value, not the unselected else input, is live.
    assert_eq!(plan.at[10], vec![1, 10]);
    assert_eq!(plan.at[12], vec![1, 12]);
    assert_eq!(plan.at[14], vec![1]);
    assert!(plan.at[15].is_empty());
    assert_eq!(plan.capacity, 2);
}

#[test]
fn zero_exit_loop_defines_the_after_value_without_rooting_it_at_the_backedge() {
    let mut program = valid_program();
    program.state = ValueType::RecordRef(0);
    program.initializer.instructions = vec![
        instruction(ValueType::Int, Operation::Constant(0)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    program.initializer.state = 1;
    program.initializer.reply = 2;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::RecordRef(0), Operation::State),
        instruction(ValueType::Int, Operation::Argument(0)),
        instruction(ValueType::RecordRef(0), Operation::Loop(vec![0])),
        instruction(ValueType::Bool, Operation::Constant(0)),
        instruction(ValueType::Unit, Operation::While(3, vec![2])),
        instruction(ValueType::RecordRef(0), Operation::EndLoop(vec![2])),
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::Int, read_int(5)),
    ];
    function.state = 5;
    function.reply = 7;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[1], vec![0]);
    assert_eq!(plan.at[2], vec![2]);
    assert_eq!(plan.at[4], vec![2]);
    assert_eq!(plan.at[5], vec![2]);
    assert_eq!(plan.at[6], vec![5]);
    assert_eq!(plan.at[7], vec![5]);
    assert_eq!(plan.capacity, 1);
}

#[test]
fn identical_reference_state_and_reply_share_one_final_root_slot() {
    let function = Function {
        instructions: vec![
            instruction(ValueType::Int, Operation::Constant(7)),
            instruction(ValueType::RecordRef(0), record_int(0)),
        ],
        state: 1,
        reply: 1,
    };
    let plan = function.root_plan();
    assert_eq!(plan.at[2], vec![1]);
    assert_eq!(plan.capacity, 1);
}

#[test]
fn empty_reference_branches_keep_only_their_own_edge_input_before_the_merge() {
    let mut program = valid_program();
    program.state = ValueType::RecordRef(0);
    program.initializer.instructions = vec![
        instruction(ValueType::Int, Operation::Constant(0)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    program.initializer.state = 1;
    program.initializer.reply = 2;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::RecordRef(0), Operation::State),
        instruction(ValueType::Int, Operation::Argument(0)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::Unit, Operation::If(3)),
        instruction(ValueType::Unit, Operation::Else(vec![2])),
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![0])),
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::Int, read_int(6)),
    ];
    function.state = 6;
    function.reply = 8;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[4], vec![0, 2]);
    assert_eq!(plan.at[5], vec![2]);
    assert_eq!(plan.at[6], vec![6]);
    assert_eq!(plan.at[7], vec![6]);
    assert_eq!(plan.at[8], vec![6]);
    assert_eq!(plan.at[9], vec![6]);
    assert_eq!(plan.capacity, 2);
}

#[test]
fn consecutive_reference_merges_use_edge_phi_inputs_and_exact_checkpoint_roots() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(10)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::Unit, Operation::If(4)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::Unit, Operation::Else(vec![6])),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![8])),
        instruction(ValueType::Bool, Operation::Constant(0)),
        instruction(ValueType::Unit, Operation::If(10)),
        instruction(ValueType::Unit, Operation::Else(vec![9])),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![13])),
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::Int, read_int(9)),
        instruction(ValueType::Int, read_int(14)),
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 16, 17)),
    ];
    function.state = 0;
    function.reply = 18;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[7], vec![6]);
    assert_eq!(plan.at[9], vec![9]);
    assert_eq!(plan.at[12], vec![9]);
    assert_eq!(plan.at[14], vec![9, 14]);
    assert_eq!(plan.at[15], vec![9, 14]);
    assert_eq!(plan.at[16], vec![9, 14]);
    assert_eq!(plan.at[17], vec![14]);
    assert_eq!(plan.capacity, 2);
}

#[test]
fn record_merge_itself_counts_toward_root_admission_before_its_poll() {
    for outer_count in [63, 64] {
        let mut program = valid_program();
        let function = &mut program.handlers[0].function;
        function.instructions.truncate(1);
        for _ in 0..outer_count {
            function
                .instructions
                .push(instruction(ValueType::RecordRef(0), record_int(0)));
        }
        let condition = function.instructions.len();
        function
            .instructions
            .push(instruction(ValueType::Bool, Operation::Constant(1)));
        function
            .instructions
            .push(instruction(ValueType::Unit, Operation::If(condition)));
        let then_value = function.instructions.len();
        function
            .instructions
            .push(instruction(ValueType::RecordRef(0), record_int(0)));
        function.instructions.push(instruction(
            ValueType::Unit,
            Operation::Else(vec![then_value]),
        ));
        let else_value = function.instructions.len();
        function
            .instructions
            .push(instruction(ValueType::RecordRef(0), record_int(0)));
        let merged = function.instructions.len();
        function.instructions.push(instruction(
            ValueType::RecordRef(0),
            Operation::EndIf(vec![else_value]),
        ));
        function
            .instructions
            .push(instruction(ValueType::Int, read_int(merged)));
        for reference in 1..=outer_count {
            function
                .instructions
                .push(instruction(ValueType::Int, read_int(reference)));
        }
        function.state = 0;
        function.reply = function.instructions.len() - 1;
        assert_eq!(function.root_plan().capacity, outer_count + 1);
        if outer_count == 63 {
            program.validate().unwrap();
        } else {
            rejects(&program, "64 simultaneously live");
        }
    }
}

#[test]
fn loop_structure_types_scope_and_extended_reference_lifetimes_are_validated() {
    fn loop_program() -> Program {
        let mut program = valid_program();
        let function = &mut program.handlers[0].function;
        function.instructions = vec![
            instruction(ValueType::Int, Operation::State),
            instruction(ValueType::RecordRef(0), record_int(0)),
            instruction(ValueType::Int, Operation::Loop(vec![0])),
            instruction(ValueType::Bool, Operation::Constant(1)),
            instruction(ValueType::Unit, Operation::While(3, vec![2])),
            instruction(ValueType::Int, read_int(1)),
            instruction(ValueType::Int, Operation::EndLoop(vec![5])),
        ];
        function.state = 6;
        function.reply = 6;
        program
    }
    let program = loop_program();
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.capacity, 1);
    for (index, replacement, message) in [
        (
            2,
            instruction(ValueType::RecordRef(0), Operation::Loop(vec![1])),
            "operand, type",
        ),
        (
            2,
            instruction(ValueType::Unit, Operation::While(3, vec![2])),
            "operand, type",
        ),
        (
            3,
            instruction(ValueType::Int, Operation::Constant(1)),
            "operand, type",
        ),
        (
            4,
            instruction(ValueType::Unit, Operation::If(3)),
            "end-loop without",
        ),
        (
            4,
            instruction(ValueType::Unit, Operation::Collect),
            "end-loop without",
        ),
        (
            5,
            instruction(ValueType::Unit, Operation::While(3, vec![2])),
            "duplicate while",
        ),
        (
            5,
            instruction(ValueType::Unit, Operation::Else(vec![0])),
            "else without",
        ),
        (
            6,
            instruction(ValueType::Bool, Operation::EndLoop(vec![3])),
            "operand, type",
        ),
        (
            6,
            instruction(ValueType::Int, Operation::Constant(0)),
            "unterminated",
        ),
    ] {
        let mut program = loop_program();
        program.handlers[0].function.instructions[index] = replacement;
        rejects(&program, message);
    }
    for register in [2, 3, 5] {
        let mut program = loop_program();
        program.handlers[0]
            .function
            .instructions
            .push(instruction(ValueType::Int, Operation::Negate(register)));
        rejects(&program, "branch scope");
    }
    let mut program = loop_program();
    program.initializer = program.handlers[0].function.clone();
    rejects(&program, "operand, type");
    let mut program = loop_program();
    let function = &mut program.handlers[0].function;
    function
        .instructions
        .insert(5, instruction(ValueType::Int, Operation::Loop(vec![2])));
    function.instructions.insert(
        6,
        instruction(ValueType::Unit, Operation::While(3, vec![5])),
    );
    function
        .instructions
        .insert(8, instruction(ValueType::Int, Operation::EndLoop(vec![7])));
    function.instructions[9].operation = Operation::EndLoop(vec![8]);
    function.state = 9;
    function.reply = 9;
    program.validate().unwrap();
    assert_eq!(program.handlers[0].function.root_plan().at[8], vec![1]);

    for depth in [64, 65] {
        let mut program = valid_program();
        let function = &mut program.handlers[0].function;
        function.instructions = vec![
            instruction(ValueType::Int, Operation::State),
            instruction(ValueType::Bool, Operation::Constant(0)),
        ];
        let mut value = 0;
        for _ in 0..depth {
            function
                .instructions
                .push(instruction(ValueType::Int, Operation::Loop(vec![value])));
            value = function.instructions.len() - 1;
            function.instructions.push(instruction(
                ValueType::Unit,
                Operation::While(1, vec![value]),
            ));
        }
        for _ in 0..depth {
            function
                .instructions
                .push(instruction(ValueType::Int, Operation::EndLoop(vec![value])));
            value = function.instructions.len() - 1;
        }
        function.state = value;
        function.reply = value;
        if depth == 64 {
            program.validate().unwrap();
        } else {
            rejects(&program, "control nesting exceeds 64");
        }
    }
}

#[test]
fn reference_loop_headers_replace_initial_roots_and_keep_zero_exit_values() {
    let mut program = valid_program();
    program.state = ValueType::RecordRef(0);
    program
        .initializer
        .instructions
        .insert(1, instruction(ValueType::RecordRef(0), record_int(0)));
    program.initializer.state = 1;
    program.initializer.reply = 2;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::RecordRef(0), Operation::State),
        instruction(ValueType::Int, Operation::Constant(7)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::RecordRef(0), Operation::Loop(vec![2])),
        instruction(ValueType::Bool, Operation::Constant(0)),
        instruction(ValueType::Unit, Operation::While(4, vec![3])),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::RecordRef(0), Operation::EndLoop(vec![6])),
        instruction(ValueType::Int, read_int(7)),
    ];
    function.state = 7;
    function.reply = 8;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[3], vec![3]);
    assert_eq!(plan.at[5], vec![3]);
    assert_eq!(plan.at[7], vec![6]);
    assert_eq!(plan.at[8], vec![7]);
    assert_eq!(plan.at[9], vec![7]);
    let mut wrong = program.clone();
    wrong.handlers[0].function.instructions[7].operation = Operation::EndLoop(vec![1]);
    rejects(&wrong, "operand, type");
    for local in [3, 6] {
        let mut wrong = program.clone();
        wrong.handlers[0].function.instructions[8].operation = read_int(local);
        rejects(&wrong, "branch scope");
    }
    let mut alias = program;
    alias.handlers[0]
        .function
        .instructions
        .push(instruction(ValueType::Int, read_int(2)));
    alias.handlers[0].function.reply = 9;
    alias.validate().unwrap();
    let plan = alias.handlers[0].function.root_plan();
    assert_eq!(plan.at[3], vec![2, 3]);
    assert_eq!(plan.at[8], vec![2, 7]);
}

#[test]
fn temporary_records_are_well_typed_and_have_exact_live_roots() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::Constant(7)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::Int, read_int(1)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Collect),
    ];
    function.state = 0;
    function.reply = 3;
    let plan = function.root_plan();
    assert_eq!(plan.capacity, 1);
    assert_eq!(plan.at[2], vec![1]);
    assert!(plan.at[5].is_empty());
    program.validate().unwrap();
}

#[test]
fn rejects_record_forging_type_confusion_and_boundary_references() {
    for (ty, operation) in [
        (ValueType::RecordRef(0), Operation::Constant(1)),
        (ValueType::RecordRef(0), record_int(usize::MAX)),
        (ValueType::Int, record_int(0)),
        (ValueType::Int, read_int(0)),
        (ValueType::Int, Operation::Collect),
    ] {
        let mut program = valid_program();
        program.handlers[0]
            .function
            .instructions
            .push(instruction(ty, operation));
        assert!(program.validate().is_err());
    }
    let mut program = valid_program();
    program.handlers[0].reply = Some(ValueType::BytesRef);
    assert!(program.validate().is_err());
}

#[test]
fn persistent_state_and_initializer_outputs_stay_live_through_final_checkpoint() {
    let mut program = valid_program();
    program.state = ValueType::RecordRef(0);
    program.initializer.instructions = vec![
        instruction(ValueType::Int, Operation::Constant(7)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Collect),
    ];
    program.initializer.state = 1;
    program.initializer.reply = 2;
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::RecordRef(0), Operation::State),
        instruction(ValueType::Int, Operation::Argument(0)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        instruction(ValueType::Unit, Operation::Collect),
    ];
    program.handlers[0].function.state = 2;
    program.handlers[0].function.reply = 1;
    program.validate().unwrap();
    let plan = program.initializer.root_plan();
    assert_eq!(plan.at[3], vec![1]);
    assert_eq!(plan.capacity, 1);
    let plan = program.handlers[0].function.root_plan();
    assert!(plan.at[0].is_empty());
    assert_eq!(plan.at[4], vec![2]);
    assert_eq!(plan.capacity, 1);
}

#[test]
fn returned_reference_counts_toward_root_limit_even_without_later_operand_use() {
    for temporary in [63, 64] {
        let mut program = valid_program();
        let function = &mut program.initializer;
        function.instructions = vec![instruction(ValueType::Int, Operation::Constant(7))];
        for _ in 0..=temporary {
            function
                .instructions
                .push(instruction(ValueType::RecordRef(0), record_int(0)));
        }
        function.state = 1;
        for reference in 2..=temporary + 1 {
            function
                .instructions
                .push(instruction(ValueType::Int, read_int(reference)));
        }
        function.reply = function.instructions.len();
        function
            .instructions
            .push(instruction(ValueType::Unit, Operation::Constant(0)));
        assert_eq!(function.root_plan().capacity, temporary + 1);
        program.state = ValueType::RecordRef(0);
        program.handlers.clear();
        if temporary == 63 {
            program.validate().unwrap();
        } else {
            rejects(&program, "64 simultaneously live");
        }
    }
}

#[test]
fn reference_limit_counts_simultaneously_live_values_not_total_allocations() {
    for count in [64, 65] {
        let mut program = valid_program();
        let function = &mut program.handlers[0].function;
        function.instructions = vec![instruction(ValueType::Int, Operation::Constant(1))];
        for _ in 0..count {
            function
                .instructions
                .push(instruction(ValueType::RecordRef(0), record_int(0)));
        }
        for reference in 1..=count {
            function
                .instructions
                .push(instruction(ValueType::Int, read_int(reference)));
        }
        function.state = 0;
        function.reply = 0;
        assert_eq!(function.root_plan().capacity, count);
        if count == 64 {
            program.validate().unwrap();
        } else {
            rejects(&program, "64 simultaneously live");
        }
    }
    let mut program = valid_program();
    for _ in 0..128 {
        program.handlers[0]
            .function
            .instructions
            .push(instruction(ValueType::RecordRef(0), record_int(0)));
    }
    assert_eq!(program.handlers[0].function.root_plan().capacity, 0);
    program.validate().unwrap();
}

#[test]
fn branch_merge_inside_loop_keeps_outer_and_carried_references_across_every_checkpoint() {
    let mut program = valid_program();
    program.state = ValueType::RecordRef(0);
    program.initializer.instructions = vec![
        instruction(ValueType::Int, Operation::Constant(0)),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    program.initializer.state = 1;
    program.initializer.reply = 2;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        // 0: outer reference preserved across the whole loop (0 or N iterations)
        instruction(ValueType::RecordRef(0), Operation::State),
        // 1: initial carried reference
        instruction(ValueType::Int, Operation::Argument(0)),
        instruction(ValueType::RecordRef(0), record_int(1)),
        // 3: loop-carried reference (initialized from 2)
        instruction(ValueType::RecordRef(0), Operation::Loop(vec![2])),
        // 4: condition
        instruction(ValueType::Bool, Operation::Constant(1)),
        // 5: while header (exit yields 3)
        instruction(ValueType::Unit, Operation::While(4, vec![3])),
        // 6: branch inside loop
        instruction(ValueType::Unit, Operation::If(4)),
        // 7: then-branch allocates replacement record
        instruction(ValueType::Int, read_int(3)),
        instruction(ValueType::RecordRef(0), record_int(7)),
        // 9: else-branch keeps carried reference 3
        instruction(ValueType::Unit, Operation::Else(vec![8])),
        // 10: merge
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![3])),
        // 11: collect inside loop body must root outer 0 and merged 10
        instruction(ValueType::Unit, Operation::Collect),
        // 12: backedge feeds merged 10 into loop-carried 3
        instruction(ValueType::RecordRef(0), Operation::EndLoop(vec![10])),
        // 13: post-loop collect must root outer 0 and loop result 12
        instruction(ValueType::Unit, Operation::Collect),
        instruction(ValueType::Int, read_int(0)),
        instruction(ValueType::Int, read_int(12)),
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 14, 15)),
    ];
    function.state = 12;
    function.reply = 16;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    // Before loop entry: outer 0 and initial 2 are live.
    assert_eq!(plan.at[2], vec![0]);
    // At loop header and while check: outer 0 and loop-carried 3 are live.
    assert_eq!(plan.at[3], vec![0, 3]);
    assert_eq!(plan.at[5], vec![0, 3]);
    // At allocation inside then-branch: outer 0 is still needed after the loop.
    assert_eq!(plan.at[8], vec![0]);
    // At branch merge and in-loop Collect: outer 0 and merged 10 are live.
    assert_eq!(plan.at[10], vec![0, 10]);
    assert_eq!(plan.at[11], vec![0, 10]);
    // At post-loop Collect: outer 0 and loop exit value 12 are live.
    assert_eq!(plan.at[13], vec![0, 12]);
    assert_eq!(plan.at[17], vec![12]);
    assert_eq!(plan.capacity, 2);
}
