use wings_abi::ValueType;
use wings_ir::{
    ActorTarget, Comparison, Function, Instruction, Operation, Operator, PidTarget, SendTarget,
};

use super::{DirectSummary, summarize_direct_function};
use crate::sra::RecordAnalysis;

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

fn summarize(
    function: &Function,
    own_frame_bytes: u32,
    callees: &[DirectSummary],
) -> DirectSummary {
    let analysis = RecordAnalysis::analyze(function);
    summarize_direct_function(function, own_frame_bytes, callees, &analysis)
}

fn scalar_function() -> Function {
    Function {
        instructions: vec![
            int(Operation::State),
            int(Operation::Constant(3)),
            int(Operation::Binary(Operator::Add, 0, 1)),
            inst(ValueType::Bool, Operation::Compare(Comparison::Less, 0, 1)),
            int(Operation::Negate(2)),
        ],
        state: 2,
        reply: 2,
    }
}

#[test]
fn pure_scalar_instructions_are_eligible_and_charge_one_step_each() {
    let summary = summarize(&scalar_function(), 128, &[]);
    assert!(summary.eligible);
    assert!(!summary.uses_heap);
    assert!(!summary.uses_inline_effects);
    // One implicit entry step plus one per instruction.
    assert_eq!(summary.base_steps, 6);
    assert_eq!(summary.state_byte_copies, 0);
    assert_eq!(summary.record_allocs, 0);
    assert_eq!(summary.max_stack_bytes, 128);
}

#[test]
fn dynamic_numeric_stdlib_operations_are_pure_scalar_direct_eligible() {
    let function = Function {
        instructions: vec![
            int(Operation::Argument(0)),
            int(Operation::Argument(1)),
            int(Operation::Argument(2)),
            int(Operation::Stdlib {
                function: wings_stdlib::Runtime::IntMin,
                arguments: vec![0, 1],
            }),
            int(Operation::Stdlib {
                function: wings_stdlib::Runtime::IntMax,
                arguments: vec![3, 2],
            }),
            int(Operation::Stdlib {
                function: wings_stdlib::Runtime::IntAbs,
                arguments: vec![4],
            }),
            int(Operation::Stdlib {
                function: wings_stdlib::Runtime::IntClamp,
                arguments: vec![5, 1, 2],
            }),
            inst(ValueType::Float, Operation::IntToFloat(6)),
            inst(
                ValueType::Float,
                Operation::Stdlib {
                    function: wings_stdlib::Runtime::FloatAbs,
                    arguments: vec![7],
                },
            ),
            inst(
                ValueType::Float,
                Operation::Stdlib {
                    function: wings_stdlib::Runtime::FloatMin,
                    arguments: vec![7, 8],
                },
            ),
            inst(
                ValueType::Float,
                Operation::Stdlib {
                    function: wings_stdlib::Runtime::FloatMax,
                    arguments: vec![8, 9],
                },
            ),
            inst(
                ValueType::Float,
                Operation::Stdlib {
                    function: wings_stdlib::Runtime::FloatClamp,
                    arguments: vec![10, 7, 8],
                },
            ),
            inst(
                ValueType::Bool,
                Operation::Stdlib {
                    function: wings_stdlib::Runtime::FloatIsFinite,
                    arguments: vec![11],
                },
            ),
        ],
        state: 6,
        reply: 12,
    };
    let summary = summarize(&function, 64, &[]);
    assert!(summary.eligible);
    assert!(!summary.uses_heap);
    assert!(!summary.uses_inline_effects);
    assert_eq!(summary.base_steps, 14);
}

#[test]
fn empty_function_is_eligible_with_only_the_entry_step() {
    let function = Function {
        instructions: Vec::new(),
        state: 0,
        reply: 0,
    };
    let summary = summarize(&function, 64, &[]);
    assert!(summary.eligible);
    assert_eq!(summary.base_steps, 1);
}

#[test]
fn branch_instructions_take_worst_case_arm() {
    let function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Constant(1)),
            inst(ValueType::Unit, Operation::If(0)),
            int(Operation::Constant(1)),
            inst(ValueType::Unit, Operation::Else(vec![2])),
            int(Operation::Constant(2)),
            int(Operation::EndIf(vec![4])),
            int(Operation::PhiValue(0)),
        ],
        state: 5,
        reply: 5,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(summary.eligible);
    // 1 entry + 1 const + 1 if + max(then=2, else=1) + 1 endif + 1 phi = 7.
    assert_eq!(summary.base_steps, 7);
}

#[test]
fn bounded_literals_and_scalar_maps_are_eligible_with_tight_branch_max() {
    let function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)),
            inst(ValueType::Unit, Operation::If(0)),
            inst(ValueType::StringRef, Operation::StringLiteral("ok".into())),
            inst(ValueType::Unit, Operation::Else(vec![2])),
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("failed".into()),
            ),
            inst(ValueType::StringRef, Operation::EndIf(vec![4])),
            inst(ValueType::MapRef(0), Operation::MapEmpty(0)),
            int(Operation::Constant(1)),
            int(Operation::MapLen(6)),
            inst(ValueType::Bool, Operation::MapContains(6, 7)),
            int(Operation::MapGet(6, 7)),
        ],
        state: 10,
        reply: 10,
    };
    let summary = summarize(&function, 64, &[]);
    assert!(summary.eligible);
    assert!(summary.uses_heap);
    // max(2, 2) from the two literal arms + 1 from MapEmpty = 3 (not 5).
    assert_eq!(summary.record_allocs, 3);

    let oversized = Function {
        instructions: vec![inst(
            ValueType::StringRef,
            Operation::StringLiteral("x".repeat(4097)),
        )],
        state: 0,
        reply: 0,
    };
    assert!(!summarize(&oversized, 32, &[]).eligible);

    let str_key_map = Function {
        instructions: vec![
            inst(ValueType::MapRef(0), Operation::MapEmpty(1)),
            inst(ValueType::StringRef, Operation::StringLiteral("k".into())),
            int(Operation::MapGet(0, 1)),
        ],
        state: 2,
        reply: 2,
    };
    assert!(!summarize(&str_key_map, 32, &[]).eligible);
}

#[test]
fn heap_reads_mark_heap_usage_and_charge_two_steps() {
    let function = Function {
        instructions: vec![
            inst(ValueType::ListRef(0), Operation::Argument(0)),
            inst(ValueType::Bool, Operation::IsEmptyInts(0)),
            int(Operation::HeadInt(0)),
            inst(ValueType::ListRef(0), Operation::TailInts(0)),
        ],
        state: 2,
        reply: 2,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(summary.eligible);
    assert!(summary.uses_heap);
    // 1 entry + 1 for the argument + 2 each for the three heap reads.
    assert_eq!(summary.base_steps, 8);
    assert_eq!(summary.record_allocs, 0);
}

#[test]
fn heap_allocations_count_record_allocs() {
    let function = Function {
        instructions: vec![
            int(Operation::Constant(1)),
            inst(ValueType::ListRef(0), Operation::EmptyInts),
            inst(ValueType::ListRef(0), Operation::PrependInt(0, 1)),
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![0],
                },
            ),
        ],
        state: 3,
        reply: 3,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(summary.eligible);
    assert!(summary.uses_heap);
    assert_eq!(summary.record_allocs, 3);
}

#[test]
fn elided_record_allocation_skips_heap_accounting() {
    // The record never escapes: SRA elides it, so the direct summary
    // charges a single no-op step and counts no allocation.
    let function = Function {
        instructions: vec![
            int(Operation::Constant(10)),
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![0],
                },
            ),
            int(Operation::RecordField { value: 1, field: 0 }),
        ],
        state: 2,
        reply: 2,
    };
    let analysis = RecordAnalysis::analyze(&function);
    assert!(analysis.elided[1]);
    let summary = summarize_direct_function(&function, 32, &[], &analysis);
    assert!(summary.eligible);
    assert!(!summary.uses_heap);
    assert_eq!(summary.record_allocs, 0);
    assert_eq!(summary.base_steps, 4);
}

#[test]
fn replace_byte_on_state_counts_a_state_copy() {
    let function = Function {
        instructions: vec![
            inst(ValueType::BytesRef, Operation::State),
            int(Operation::Constant(0)),
            int(Operation::Constant(65)),
            inst(ValueType::BytesRef, Operation::ReplaceByte([0, 1, 2])),
        ],
        state: 3,
        reply: 3,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(summary.eligible);
    assert!(summary.uses_heap);
    assert_eq!(summary.state_byte_copies, 1);
}

#[test]
fn replace_byte_on_non_state_origin_is_ineligible() {
    let function = Function {
        instructions: vec![
            inst(ValueType::BytesRef, Operation::BytesLiteral(vec![1, 2, 3])),
            int(Operation::Constant(0)),
            int(Operation::Constant(65)),
            inst(ValueType::BytesRef, Operation::ReplaceByte([0, 1, 2])),
        ],
        state: 3,
        reply: 3,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(!summary.eligible);
}

#[test]
fn self_pid_uses_inline_effects() {
    let function = Function {
        instructions: vec![inst(ValueType::Pid, Operation::SelfPid)],
        state: 0,
        reply: 0,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(summary.eligible);
    assert!(summary.uses_inline_effects);
    assert_eq!(summary.base_steps, 3);
}

#[test]
fn send_with_scalar_arguments_is_eligible_but_uses_inline_effects() {
    let function = Function {
        instructions: vec![
            int(Operation::Constant(7)),
            inst(
                ValueType::Unit,
                Operation::Send {
                    target: SendTarget::SelfActor,
                    handler: 0,
                    arguments: vec![0],
                },
            ),
        ],
        state: 0,
        reply: 0,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(summary.eligible);
    assert!(summary.uses_inline_effects);
}

#[test]
fn send_carrying_a_reference_argument_is_ineligible() {
    let function = Function {
        instructions: vec![
            inst(ValueType::ListRef(0), Operation::EmptyInts),
            inst(
                ValueType::Unit,
                Operation::Send {
                    target: SendTarget::SelfActor,
                    handler: 0,
                    arguments: vec![0],
                },
            ),
        ],
        state: 0,
        reply: 0,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(!summary.eligible);
}

#[test]
fn unsupported_operations_are_ineligible() {
    for operation in [
        Operation::Loop(vec![0]),
        Operation::Spawn {
            target: ActorTarget::Local,
            arguments: vec![],
        },
        Operation::Send {
            target: SendTarget::Pid(PidTarget::External { actor: 0, pid: 0 }),
            handler: 0,
            arguments: vec![],
        },
        Operation::Collect,
        Operation::Hostcall {
            timeout: 0,
            arguments: vec![],
        },
        Operation::Monitor {
            target: 0,
            handler: 0,
        },
        Operation::ConcatStrings(0, 0),
        Operation::Fail(None),
    ] {
        let label = format!("{operation:?}");
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),
                inst(ValueType::Unit, operation),
            ],
            state: 0,
            reply: 0,
        };
        let summary = summarize(&function, 32, &[]);
        assert!(!summary.eligible, "{label} must be ineligible");
    }
}

#[test]
fn call_to_unknown_callee_index_is_ineligible() {
    let function = Function {
        instructions: vec![int(Operation::Call {
            function: 9,
            arguments: vec![],
        })],
        state: 0,
        reply: 0,
    };
    let summary = summarize(&function, 32, &[]);
    assert!(!summary.eligible);
}

#[test]
fn call_to_ineligible_callee_is_ineligible() {
    let function = Function {
        instructions: vec![int(Operation::Call {
            function: 0,
            arguments: vec![],
        })],
        state: 0,
        reply: 0,
    };
    let summary = summarize(&function, 32, &[DirectSummary::default()]);
    assert!(!summary.eligible);
}

#[test]
fn call_to_eligible_callee_accumulates_steps_and_stack() {
    let callee = DirectSummary {
        eligible: true,
        uses_heap: true,
        uses_inline_effects: true,
        base_steps: 10,
        state_byte_copies: 2,
        record_allocs: 3,
        max_stack_bytes: 256,
    };
    let function = Function {
        instructions: vec![
            int(Operation::Constant(1)),
            int(Operation::Call {
                function: 0,
                arguments: vec![],
            }),
        ],
        state: 1,
        reply: 1,
    };
    let summary = summarize(&function, 128, &[callee]);
    assert!(summary.eligible);
    // 1 entry + 1 constant + 1 call step + 10 callee steps.
    assert_eq!(summary.base_steps, 13);
    assert!(summary.uses_heap);
    assert!(summary.uses_inline_effects);
    assert_eq!(summary.state_byte_copies, 2);
    assert_eq!(summary.record_allocs, 3);
    assert_eq!(summary.max_stack_bytes, 128 + 256);
}

#[test]
fn encode_round_trips_flags_within_limits() {
    let summary = DirectSummary {
        eligible: true,
        uses_heap: true,
        uses_inline_effects: true,
        base_steps: 42,
        state_byte_copies: 5,
        record_allocs: 7,
        max_stack_bytes: 32 * 1024,
    };
    let (word0, word1) = summary.encode();
    assert_eq!(word0, 42);
    assert_eq!(word1 & 1, 1);
    assert_eq!((word1 >> 1) & 0xFFFF, 5);
    assert_eq!((word1 >> 17) & 0xFFFF, 7);
    assert_eq!((word1 >> 33) & 1, 1);
}

#[test]
fn encode_zeroes_ineligible_or_overlimit_summaries() {
    let base = DirectSummary {
        eligible: true,
        uses_heap: false,
        uses_inline_effects: false,
        base_steps: 10,
        state_byte_copies: 0,
        record_allocs: 0,
        max_stack_bytes: 128,
    };
    assert_ne!(base.encode(), (0, 0));

    let mut ineligible = base;
    ineligible.eligible = false;
    assert_eq!(ineligible.encode(), (0, 0));

    let mut zero_steps = base;
    zero_steps.base_steps = 0;
    assert_eq!(zero_steps.encode(), (0, 0));

    let mut too_deep = base;
    too_deep.max_stack_bytes = 32 * 1024 + 1;
    assert_eq!(too_deep.encode(), (0, 0));

    let mut too_many_copies = base;
    too_many_copies.state_byte_copies = u64::from(u16::MAX) + 1;
    assert_eq!(too_many_copies.encode(), (0, 0));

    let mut too_many_allocs = base;
    too_many_allocs.record_allocs = u64::from(u16::MAX) + 1;
    assert_eq!(too_many_allocs.encode(), (0, 0));

    // Exact u16::MAX values still encode.
    let mut at_limit = base;
    at_limit.state_byte_copies = u64::from(u16::MAX);
    at_limit.record_allocs = u64::from(u16::MAX);
    assert_ne!(at_limit.encode(), (0, 0));
}
