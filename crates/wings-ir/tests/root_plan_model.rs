use std::collections::{BTreeMap, BTreeSet};

use wings_abi::{HandlerKind, MAX_SHADOW_ROOTS, RecordSchema, ValueType};
use wings_ir::{Function, Handler, Instruction, Operation, Operator, Program, Register, RootPlan};

#[path = "root_plan_model/generator.rs"]
mod generator;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReferencePlan {
    at: Vec<BTreeSet<Register>>,
    capacity: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanDivergence {
    Length {
        expected: usize,
        actual: usize,
    },
    Checkpoint {
        point: usize,
        missing: Vec<Register>,
        extra: Vec<Register>,
        duplicates: Vec<Register>,
    },
    Capacity {
        expected: usize,
        actual: usize,
    },
}

#[derive(Default)]
struct RefNode {
    successors: Vec<(usize, BTreeSet<Register>)>,
    uses: BTreeSet<Register>,
    defs: BTreeSet<Register>,
    defined_before_poll: bool,
    live_in: BTreeSet<Register>,
}

enum RefRegion {
    Branch {
        if_node: usize,
        else_arm: Option<(usize, Vec<Register>)>,
    },
    Loop {
        header: usize,
        while_arm: Option<(usize, Vec<Register>)>,
        breaks: Vec<(usize, Vec<Register>)>,
    },
}

/// Independent operand extractor that does not reuse `wings_ir::operands`.
fn direct_uses(op: &Operation) -> Vec<Register> {
    match op {
        Operation::Constant(_)
        | Operation::StringLiteral(_)
        | Operation::BytesLiteral(_)
        | Operation::State
        | Operation::Argument(_)
        | Operation::Collect
        | Operation::EmptyInts
        | Operation::MapEmpty(_)
        | Operation::JsonNull
        | Operation::JsonObject
        | Operation::NullPid
        | Operation::NullRequestId
        | Operation::SelfPid
        | Operation::StopSelf
        | Operation::SuperviseChildPid { .. }
        | Operation::SuperviseDynamicCount
        | Operation::DeferReply
        | Operation::PhiValue(_) => Vec::new(),
        Operation::Negate(a)
        | Operation::If(a)
        | Operation::HeadInt(a)
        | Operation::TailInts(a)
        | Operation::HeadRef(a)
        | Operation::TailRefs(a)
        | Operation::IsEmptyInts(a)
        | Operation::BytesLen(a)
        | Operation::MapLen(a)
        | Operation::StringFromBytes(a)
        | Operation::StringBytes(a)
        | Operation::StringLen(a)
        | Operation::IntToString(a)
        | Operation::FloatToString(a)
        | Operation::BoolToString(a)
        | Operation::IntToFloat(a)
        | Operation::FloatToInt(a)
        | Operation::JsonParse { text: a, .. }
        | Operation::JsonBool(a)
        | Operation::JsonInt(a)
        | Operation::JsonFloat(a)
        | Operation::JsonStr(a)
        | Operation::JsonArray(a)
        | Operation::JsonRender(a)
        | Operation::JsonAsStr { value: a, .. }
        | Operation::JsonAsInt { value: a, .. }
        | Operation::JsonAsFloat { value: a, .. }
        | Operation::JsonAsBool { value: a, .. }
        | Operation::JsonLen(a)
        | Operation::JsonKind(a)
        | Operation::JsonKeys(a)
        | Operation::RecordField { value: a, .. }
        | Operation::Monitor { target: a, .. }
        | Operation::CancelRequest(a)
        | Operation::CancelTimer(a)
        | Operation::Demonitor(a)
        | Operation::IntToRequestId(a)
        | Operation::SuperviseStopDynamic { child: a } => vec![*a],
        Operation::CompleteReply {
            handle: a,
            value: b,
        } => vec![*a, *b],
        Operation::Fail(opt) => opt.iter().copied().collect(),
        Operation::Binary(_, a, b)
        | Operation::Compare(_, a, b)
        | Operation::ListCursor(_, a, b)
        | Operation::PrependInt(a, b)
        | Operation::PrependRef(a, b)
        | Operation::FillBytes(a, b)
        | Operation::ConcatBytes(a, b)
        | Operation::ByteAt(a, b)
        | Operation::ReadI64Be(a, b)
        | Operation::MapContains(a, b)
        | Operation::MapGet(a, b)
        | Operation::MapRemove(a, b)
        | Operation::MapKeyAt(a, b)
        | Operation::MapValAt(a, b)
        | Operation::StringAt(a, b)
        | Operation::ConcatStrings(a, b)
        | Operation::EqualStrings(a, b)
        | Operation::JsonAt {
            value: a, index: b, ..
        }
        | Operation::JsonItem(a, b)
        | Operation::JsonPush(a, b)
        | Operation::JsonGet {
            value: a, key: b, ..
        }
        | Operation::Return { state: a, reply: b } => vec![*a, *b],
        Operation::ReplaceByte(args)
        | Operation::ReplaceI64Be(args)
        | Operation::BytesSlice(args)
        | Operation::MapSet(args)
        | Operation::StringSlice(args)
        | Operation::JsonSet(args) => args.to_vec(),
        Operation::FormatString { arguments, .. }
        | Operation::PackBytes { arguments, .. }
        | Operation::PackObject(arguments)
        | Operation::JsonExtend(arguments)
        | Operation::RecordNew { arguments, .. }
        | Operation::Stdlib { arguments, .. }
        | Operation::SendSelf { arguments, .. }
        | Operation::SpawnSelf { arguments }
        | Operation::SpawnActor { arguments, .. }
        | Operation::SuperviseStartDynamic { arguments, .. }
        | Operation::SuperviseSpawn { arguments, .. }
        | Operation::Call { arguments, .. }
        | Operation::Else(arguments)
        | Operation::EndIf(arguments)
        | Operation::Loop(arguments)
        | Operation::EndLoop(arguments) => arguments.clone(),
        Operation::Break { values, .. } | Operation::Continue { values, .. } => values.clone(),
        Operation::While(cond, exits) => {
            let mut out = Vec::with_capacity(1 + exits.len());
            out.push(*cond);
            out.extend_from_slice(exits);
            out
        }
        Operation::SendAfterSelf {
            delay, arguments, ..
        }
        | Operation::Hostcall {
            timeout: delay,
            arguments,
        }
        | Operation::Send {
            target: delay,
            arguments,
            ..
        }
        | Operation::SendActor {
            target: delay,
            arguments,
            ..
        } => {
            let mut out = Vec::with_capacity(1 + arguments.len());
            out.push(*delay);
            out.extend_from_slice(arguments);
            out
        }
        Operation::SendAfter {
            target,
            delay,
            arguments,
            ..
        }
        | Operation::SendAfterActor {
            target,
            delay,
            arguments,
            ..
        } => {
            let mut out = Vec::with_capacity(2 + arguments.len());
            out.push(*target);
            out.push(*delay);
            out.extend_from_slice(arguments);
            out
        }
        Operation::AsyncHostcall {
            timeout,
            arguments,
            context,
            ..
        } => {
            let mut out = Vec::with_capacity(1 + arguments.len() + context.len());
            out.push(*timeout);
            out.extend_from_slice(arguments);
            out.extend_from_slice(context);
            out
        }
        Operation::Request {
            target,
            timeout,
            arguments,
            context,
            ..
        }
        | Operation::RequestActor {
            target,
            timeout,
            arguments,
            context,
            ..
        } => {
            let mut out = Vec::with_capacity(2 + arguments.len() + context.len());
            out.push(*target);
            out.push(*timeout);
            out.extend_from_slice(arguments);
            out.extend_from_slice(context);
            out
        }
    }
}

fn ref_set(function: &Function, regs: impl IntoIterator<Item = Register>) -> BTreeSet<Register> {
    regs.into_iter()
        .filter(|&r| {
            function
                .instructions
                .get(r)
                .is_some_and(|inst| inst.ty.is_reference())
        })
        .collect()
}

/// Independent set-based reference solver for GC root liveness.
fn reference_root_plan(function: &Function) -> ReferencePlan {
    let n = function.instructions.len();
    let mut nodes: Vec<RefNode> = (0..=n).map(|_| RefNode::default()).collect();
    let mut regions: Vec<RefRegion> = Vec::new();
    let mut current: Option<usize> = None;

    let connect = |nodes: &mut [RefNode], from: usize, to: usize, phi_vals: &[Register]| {
        let phi_refs = ref_set(function, phi_vals.iter().copied());
        nodes[from].successors.push((to, phi_refs));
    };

    for idx in 0..n {
        let op = &function.instructions[idx].operation;
        match op {
            Operation::PhiValue(_) => {}
            Operation::Loop(initials) => {
                nodes[idx].defs = ref_set(function, idx..idx + initials.len());
                nodes[idx].defined_before_poll = true;
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, initials);
                }
                current = Some(idx);
                regions.push(RefRegion::Loop {
                    header: idx,
                    while_arm: None,
                    breaks: Vec::new(),
                });
            }
            Operation::While(_, exits) => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                current = Some(idx);
                if let Some(RefRegion::Loop { while_arm, .. }) = regions.last_mut() {
                    *while_arm = Some((idx, exits.clone()));
                }
            }
            Operation::EndLoop(backedge_vals) => {
                nodes[idx].uses = ref_set(function, direct_uses(op));
                let fallthrough_live = current.is_some();
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                let Some(RefRegion::Loop {
                    header,
                    while_arm,
                    breaks,
                }) = regions.pop()
                else {
                    current = Some(idx);
                    continue;
                };
                if fallthrough_live {
                    connect(&mut nodes, idx, header, backedge_vals);
                }
                let after = nodes.len();
                nodes.push(RefNode {
                    defs: ref_set(function, idx..idx + backedge_vals.len()),
                    ..RefNode::default()
                });
                if let Some((w, exits)) = while_arm {
                    connect(&mut nodes, w, after, &exits);
                }
                for (b, bvals) in breaks {
                    connect(&mut nodes, b, after, &bvals);
                }
                current = Some(after);
            }
            Operation::Break { depth, values } => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                if let Some(RefRegion::Loop { breaks, .. }) = regions
                    .iter_mut()
                    .rev()
                    .filter(|r| matches!(r, RefRegion::Loop { .. }))
                    .nth(*depth)
                {
                    breaks.push((idx, values.clone()));
                }
                current = None;
            }
            Operation::Continue { depth, values } => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                if let Some(RefRegion::Loop { header, .. }) = regions
                    .iter()
                    .rev()
                    .filter(|r| matches!(r, RefRegion::Loop { .. }))
                    .nth(*depth)
                {
                    let header = *header;
                    connect(&mut nodes, idx, header, values);
                }
                current = None;
            }
            Operation::Return { .. } => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                current = None;
            }
            Operation::If(_) => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                current = Some(idx);
                regions.push(RefRegion::Branch {
                    if_node: idx,
                    else_arm: None,
                });
            }
            Operation::Else(then_vals) => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                let after_else = nodes.len();
                nodes.push(RefNode::default());
                if let Some(RefRegion::Branch { if_node, else_arm }) = regions.last_mut() {
                    let if_node = *if_node;
                    connect(&mut nodes, if_node, after_else, &[]);
                    *else_arm = Some((idx, then_vals.clone()));
                }
                current = Some(after_else);
            }
            Operation::EndIf(else_vals) => {
                nodes[idx].defs = ref_set(function, idx..idx + else_vals.len());
                nodes[idx].defined_before_poll = true;
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, else_vals);
                }
                if let Some(RefRegion::Branch {
                    else_arm: Some((else_node, then_vals)),
                    ..
                }) = regions.pop()
                {
                    connect(&mut nodes, else_node, idx, &then_vals);
                }
                current = Some(idx);
            }
            _ => {
                nodes[idx].defs = ref_set(function, [idx]);
                nodes[idx].uses = ref_set(function, direct_uses(op));
                if let Some(prev) = current {
                    connect(&mut nodes, prev, idx, &[]);
                }
                current = Some(idx);
            }
        }
    }

    nodes[n].uses = ref_set(function, [function.state, function.reply]);
    if let Some(prev) = current {
        connect(&mut nodes, prev, n, &[]);
    }

    loop {
        let mut changed = false;
        for idx in (0..nodes.len()).rev() {
            let mut out = BTreeSet::new();
            for (succ, phi_refs) in &nodes[idx].successors {
                out.extend(nodes[*succ].live_in.iter().copied());
                out.extend(phi_refs.iter().copied());
            }
            let mut new_in = out;
            new_in.extend(nodes[idx].uses.iter().copied());
            for def in &nodes[idx].defs {
                new_in.remove(def);
            }
            if new_in != nodes[idx].live_in {
                nodes[idx].live_in = new_in;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let at: Vec<BTreeSet<Register>> = (0..=n)
        .map(|idx| {
            if nodes[idx].defined_before_poll {
                let mut out = BTreeSet::new();
                for (succ, phi_refs) in &nodes[idx].successors {
                    out.extend(nodes[*succ].live_in.iter().copied());
                    out.extend(phi_refs.iter().copied());
                }
                out
            } else {
                nodes[idx].live_in.clone()
            }
        })
        .collect();
    let capacity = at.iter().map(BTreeSet::len).max().unwrap_or(0);
    ReferencePlan { at, capacity }
}

fn check_root_plan(expected: &ReferencePlan, actual: &RootPlan) -> Result<(), PlanDivergence> {
    if expected.at.len() != actual.at.len() {
        return Err(PlanDivergence::Length {
            expected: expected.at.len(),
            actual: actual.at.len(),
        });
    }
    for (point, (exp_set, act_vec)) in expected.at.iter().zip(&actual.at).enumerate() {
        let mut counts: BTreeMap<Register, usize> = BTreeMap::new();
        for &reg in act_vec {
            *counts.entry(reg).or_default() += 1;
        }
        let duplicates: Vec<Register> = counts
            .iter()
            .filter_map(|(&reg, &c)| (c > 1).then_some(reg))
            .collect();
        let act_set: BTreeSet<Register> = counts.keys().copied().collect();
        let missing: Vec<Register> = exp_set.difference(&act_set).copied().collect();
        let extra: Vec<Register> = act_set.difference(exp_set).copied().collect();
        if !missing.is_empty() || !extra.is_empty() || !duplicates.is_empty() {
            return Err(PlanDivergence::Checkpoint {
                point,
                missing,
                extra,
                duplicates,
            });
        }
    }
    if expected.capacity != actual.capacity {
        return Err(PlanDivergence::Capacity {
            expected: expected.capacity,
            actual: actual.capacity,
        });
    }
    Ok(())
}

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}

fn record_int(value: Register) -> Operation {
    Operation::RecordNew {
        schema: 0,
        arguments: vec![value],
    }
}

fn read_int(value: Register) -> Operation {
    Operation::RecordField { value, field: 0 }
}

fn wrap_handler(function: Function, state_ty: ValueType, reply_ty: ValueType) -> Program {
    let init_instructions = if state_ty == ValueType::Int {
        vec![
            inst(ValueType::Int, Operation::Constant(0)),
            inst(ValueType::Unit, Operation::Constant(0)),
        ]
    } else {
        vec![
            inst(ValueType::Int, Operation::Constant(0)),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::Unit, Operation::Constant(0)),
        ]
    };
    let (init_state, init_reply) = if state_ty == ValueType::Int {
        (0, 1)
    } else {
        (1, 2)
    };
    Program {
        source_files: Vec::new(),
        schemas: wings_abi::TypeSchemas {
            records: vec![RecordSchema {
                name: "Boxed".into(),
                fields: vec![("value".into(), ValueType::Int)],
            }],
            ..Default::default()
        },
        init_parameters: Vec::new(),
        init_source_parameters: None,
        native: Vec::new(),
        capabilities: Vec::new(),
        supervisor: None,
        external_actors: Vec::new(),
        name: "RootModel".into(),
        state: state_ty,
        functions: Vec::new(),
        initializer: Function {
            instructions: init_instructions,
            state: init_state,
            reply: init_reply,
        },
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Run".into(),
            kind: HandlerKind::Request,
            parameters: vec![("arg".into(), ValueType::Int)],
            reply: Some(reply_ty),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
            function,
        }],
    }
}

#[test]
fn calibration_branch_merge_drops_branch_inputs_and_keeps_phi() {
    // Calibration example from RELIABILITY-TODO.md & flow_roots.rs:
    // then produces a (reg 4), else produces b (reg 6), EndIf produces c (reg 7),
    // and after EndIf only c is read.
    let function = Function {
        instructions: vec![
            inst(ValueType::Int, Operation::State),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::Bool, Operation::Constant(1)),
            inst(ValueType::Unit, Operation::If(2)),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::Unit, Operation::Else(vec![4])),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::RecordRef(0), Operation::EndIf(vec![6])),
            inst(ValueType::Unit, Operation::Collect),
            inst(ValueType::Int, read_int(7)),
            inst(ValueType::Int, read_int(1)),
            inst(ValueType::Int, Operation::Binary(Operator::Add, 9, 10)),
        ],
        state: 0,
        reply: 11,
    };
    let expected = reference_root_plan(&function);
    let actual = function.root_plan();
    assert_eq!(check_root_plan(&expected, &actual), Ok(()));
    assert_eq!(expected.at[5], BTreeSet::from([1, 4]));
    assert_eq!(expected.at[6], BTreeSet::from([1]));
    assert_eq!(expected.at[7], BTreeSet::from([1, 7]));
    assert!(!expected.at[7].contains(&4) && !expected.at[7].contains(&6));
    let program = wrap_handler(function, ValueType::Int, ValueType::Int);
    assert!(program.validate().is_ok());
}

#[test]
fn boundary_63_64_65_live_roots_and_cross_word_bitset() {
    for live_count in [63usize, 64, 65] {
        let mut instructions = vec![inst(ValueType::Int, Operation::State)];
        for _ in 0..live_count {
            instructions.push(inst(ValueType::RecordRef(0), record_int(0)));
        }
        instructions.push(inst(ValueType::Unit, Operation::Collect));
        let mut acc = 0;
        for r in 1..=live_count {
            let read = instructions.len();
            instructions.push(inst(ValueType::Int, read_int(r)));
            let add = instructions.len();
            instructions.push(inst(
                ValueType::Int,
                Operation::Binary(Operator::Add, acc, read),
            ));
            acc = add;
        }
        let function = Function {
            instructions,
            state: 0,
            reply: acc,
        };
        let expected = reference_root_plan(&function);
        let actual = function.root_plan();
        assert_eq!(expected.capacity, live_count);
        assert_eq!(check_root_plan(&expected, &actual), Ok(()));

        let program = wrap_handler(function, ValueType::Int, ValueType::Int);
        let should_admit = expected.capacity <= MAX_SHADOW_ROOTS;
        assert_eq!(program.validate().is_ok(), should_admit);
        if !should_admit {
            let err = program.validate().unwrap_err();
            assert!(
                err.contains("64 simultaneously live"),
                "unexpected error: {err}"
            );
        }
    }

    // >64 total reference registers across 3 bitset words, with <=3 simultaneously live.
    let mut instructions = vec![inst(ValueType::Int, Operation::State)];
    let mut keep = Vec::new();
    for i in 0..150usize {
        let reg = instructions.len();
        instructions.push(inst(ValueType::RecordRef(0), record_int(0)));
        if i == 1 || i == 70 || i == 140 {
            keep.push(reg);
        }
    }
    instructions.push(inst(ValueType::Unit, Operation::Collect));
    let mut acc = 0;
    for &r in &keep {
        let read = instructions.len();
        instructions.push(inst(ValueType::Int, read_int(r)));
        let add = instructions.len();
        instructions.push(inst(
            ValueType::Int,
            Operation::Binary(Operator::Add, acc, read),
        ));
        acc = add;
    }
    let function = Function {
        instructions,
        state: 0,
        reply: acc,
    };
    let expected = reference_root_plan(&function);
    let actual = function.root_plan();
    assert_eq!(expected.capacity, 3);
    assert_eq!(check_root_plan(&expected, &actual), Ok(()));
    let program = wrap_handler(function, ValueType::Int, ValueType::Int);
    assert!(program.validate().is_ok());
}

#[test]
fn checker_detects_dropped_swapped_stale_and_duplicate_roots() {
    let function = Function {
        instructions: vec![
            inst(ValueType::Int, Operation::State),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::Bool, Operation::Constant(1)),
            inst(ValueType::Unit, Operation::If(2)),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::Unit, Operation::Else(vec![4])),
            inst(ValueType::RecordRef(0), record_int(0)),
            inst(ValueType::RecordRef(0), Operation::EndIf(vec![6])),
            inst(ValueType::Unit, Operation::Collect),
            inst(ValueType::Int, read_int(7)),
            inst(ValueType::Int, read_int(1)),
            inst(ValueType::Int, Operation::Binary(Operator::Add, 9, 10)),
        ],
        state: 0,
        reply: 11,
    };
    let expected = reference_root_plan(&function);
    let baseline = function.root_plan();
    assert_eq!(check_root_plan(&expected, &baseline), Ok(()));

    let clone_plan = |p: &RootPlan| RootPlan {
        at: p.at.clone(),
        capacity: p.capacity,
    };

    // 1. Dropped root at Collect (point 8).
    let mut dropped = clone_plan(&baseline);
    dropped.at[8].retain(|&r| r != 7);
    assert_eq!(
        check_root_plan(&expected, &dropped),
        Err(PlanDivergence::Checkpoint {
            point: 8,
            missing: vec![7],
            extra: vec![],
            duplicates: vec![],
        })
    );

    // 2. Swapped incoming edge root at Else (point 5): replace 4 with 6.
    let mut swapped = clone_plan(&baseline);
    swapped.at[5] = vec![1, 6];
    assert_eq!(
        check_root_plan(&expected, &swapped),
        Err(PlanDivergence::Checkpoint {
            point: 5,
            missing: vec![4],
            extra: vec![6],
            duplicates: vec![],
        })
    );

    // 3. Stale branch value retained at EndIf (point 7).
    let mut stale = clone_plan(&baseline);
    stale.at[7].push(4);
    assert_eq!(
        check_root_plan(&expected, &stale),
        Err(PlanDivergence::Checkpoint {
            point: 7,
            missing: vec![],
            extra: vec![4],
            duplicates: vec![],
        })
    );

    // 4. Duplicate root at Collect (point 8).
    let mut dup = clone_plan(&baseline);
    dup.at[8].push(1);
    assert_eq!(
        check_root_plan(&expected, &dup),
        Err(PlanDivergence::Checkpoint {
            point: 8,
            missing: vec![],
            extra: vec![],
            duplicates: vec![1],
        })
    );

    // 5. Capacity mismatch.
    let mut bad_cap = baseline;
    bad_cap.capacity += 1;
    assert_eq!(
        check_root_plan(&expected, &bad_cap),
        Err(PlanDivergence::Capacity {
            expected: 2,
            actual: 3,
        })
    );
}

fn sample_count(default: u64) -> u64 {
    std::env::var("WINGS_RELIABILITY_SAMPLES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

#[test]
fn differential_generated_control_flow_functions_match_reference_model() {
    let samples = sample_count(200);
    for seed in 1u64..=samples {
        let case = generator::generate_function(seed);
        let expected = reference_root_plan(&case.function);
        let actual = case.function.root_plan();
        if let Err(diff) = check_root_plan(&expected, &actual) {
            let shrunk = generator::shrink_without_validate(&case.function, |candidate| {
                let exp = reference_root_plan(candidate);
                let act = candidate.root_plan();
                check_root_plan(&exp, &act).is_err()
            });
            panic!(
                "seed={seed} diverged: {diff:?}\nshrunk ({} -> {} insts): {shrunk:#?}",
                case.function.instructions.len(),
                shrunk.instructions.len()
            );
        }
        let program = wrap_handler(case.function, case.state_ty, case.reply_ty);
        let should_admit = expected.capacity <= MAX_SHADOW_ROOTS;
        assert_eq!(
            program.validate().is_ok(),
            should_admit,
            "seed={seed}: validation admission disagreed with reference capacity {}",
            expected.capacity
        );
    }
}

#[test]
fn shrinker_reduces_counterexample_without_filtering_by_validate() {
    // Construct a 66-root function (which fails `validate()`), and inject a synthetic
    // predicate that fails whenever capacity >= 2 to verify the shrinker reduces it
    // without ever discarding cases rejected by `validate()`.
    let mut instructions = vec![inst(ValueType::Int, Operation::State)];
    for _ in 0..66 {
        instructions.push(inst(ValueType::RecordRef(0), record_int(0)));
    }
    instructions.push(inst(ValueType::Unit, Operation::Collect));
    let mut acc = 0;
    for r in 1..=66 {
        let read = instructions.len();
        instructions.push(inst(ValueType::Int, read_int(r)));
        let add = instructions.len();
        instructions.push(inst(
            ValueType::Int,
            Operation::Binary(Operator::Add, acc, read),
        ));
        acc = add;
    }
    let big = Function {
        instructions,
        state: 0,
        reply: acc,
    };
    assert!(
        wrap_handler(big.clone(), ValueType::Int, ValueType::Int)
            .validate()
            .is_err()
    );
    let shrunk = generator::shrink_without_validate(&big, |candidate| {
        reference_root_plan(candidate).capacity >= 65
    });
    assert!(shrunk.instructions.len() <= big.instructions.len());
    assert!(reference_root_plan(&shrunk).capacity >= 65);
}
