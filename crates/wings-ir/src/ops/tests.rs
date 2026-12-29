use wings_abi::ValueType;

use crate::{
    ActorTarget, Comparison, FormatPiece, Function, Handler, Instruction, Operation, Operator,
    PidTarget, Procedure, Program, Register, ScalarListCursor, SendTarget, operands,
    retain_called_procedures,
};

fn all_operation_samples() -> Vec<Operation> {
    vec![
        Operation::Constant(7),
        Operation::StringLiteral("hi".into()),
        Operation::FormatString {
            blob: "x".into(),
            pieces: vec![FormatPiece::Int(0)],
            arguments: vec![1, 2],
        },
        Operation::BytesLiteral(vec![1, 2]),
        Operation::PackBytes {
            widths: vec![8, 16],
            arguments: vec![1, 2],
        },
        Operation::PackObject(vec![1, 2, 3]),
        Operation::JsonExtend(vec![1, 2]),
        Operation::IntToString(1),
        Operation::FloatToString(2),
        Operation::BoolToString(3),
        Operation::IntToFloat(4),
        Operation::FloatToInt(5),
        Operation::RecordNew {
            schema: 0,
            arguments: vec![1, 2],
        },
        Operation::RecordField { value: 1, field: 2 },
        Operation::State,
        Operation::Argument(0),
        Operation::Negate(1),
        Operation::Binary(Operator::Add, 1, 2),
        Operation::Compare(Comparison::Equal, 1, 2),
        Operation::Collect,
        Operation::Fail(None),
        Operation::Fail(Some(3)),
        Operation::EmptyInts,
        Operation::PrependInt(1, 2),
        Operation::HeadInt(1),
        Operation::TailInts(1),
        Operation::ListCursor(ScalarListCursor::Item, 1, 2),
        Operation::PrependRef(1, 2),
        Operation::HeadRef(1),
        Operation::TailRefs(1),
        Operation::IsEmptyInts(1),
        Operation::FillBytes(1, 2),
        Operation::BytesLen(1),
        Operation::ByteAt(1, 2),
        Operation::ReplaceByte([1, 2, 3]),
        Operation::ReadI64Be(1, 2),
        Operation::ReplaceI64Be([1, 2, 3]),
        Operation::BytesSlice([1, 2, 3]),
        Operation::ConcatBytes(1, 2),
        Operation::MapEmpty(0),
        Operation::MapLen(1),
        Operation::MapContains(1, 2),
        Operation::MapGet(1, 2),
        Operation::MapSet([1, 2, 3]),
        Operation::MapRemove(1, 2),
        Operation::MapKeyAt(1, 2),
        Operation::MapValAt(1, 2),
        Operation::StringFromBytes(1),
        Operation::StringBytes(1),
        Operation::StringLen(1),
        Operation::Stdlib {
            function: wings_stdlib::Runtime::Trim,
            arguments: vec![1, 2],
        },
        Operation::StringAt(1, 2),
        Operation::StringSlice([1, 2, 3]),
        Operation::ConcatStrings(1, 2),
        Operation::EqualStrings(1, 2),
        Operation::JsonParse { schema: 0, text: 1 },
        Operation::JsonNull,
        Operation::JsonBool(1),
        Operation::JsonInt(1),
        Operation::JsonFloat(1),
        Operation::JsonStr(1),
        Operation::JsonArray(1),
        Operation::JsonObject,
        Operation::JsonRender(1),
        Operation::JsonGet {
            schema: 0,
            value: 1,
            key: 2,
        },
        Operation::JsonAt {
            schema: 0,
            value: 1,
            index: 2,
        },
        Operation::JsonAsStr {
            schema: 0,
            value: 1,
        },
        Operation::JsonAsInt {
            schema: 0,
            value: 1,
        },
        Operation::JsonAsFloat {
            schema: 0,
            value: 1,
        },
        Operation::JsonAsBool {
            schema: 0,
            value: 1,
        },
        Operation::JsonLen(1),
        Operation::JsonKind(1),
        Operation::JsonSet([1, 2, 3]),
        Operation::JsonPush(1, 2),
        Operation::JsonItem(1, 2),
        Operation::JsonKeys(1),
        Operation::NullPid,
        Operation::NullRequestId,
        Operation::IntToRequestId(1),
        Operation::SelfPid,
        Operation::StopSelf,
        Operation::Spawn {
            target: ActorTarget::Local,
            arguments: vec![1, 2],
        },
        Operation::Send {
            target: SendTarget::SelfActor,
            handler: 0,
            arguments: vec![1, 2],
        },
        Operation::Send {
            target: SendTarget::Pid(PidTarget::Local(9)),
            handler: 0,
            arguments: vec![1, 2],
        },
        Operation::SendAfter {
            target: SendTarget::SelfActor,
            handler: 0,
            delay: 4,
            arguments: vec![1, 2],
        },
        Operation::SendAfter {
            target: SendTarget::Pid(PidTarget::External { actor: 1, pid: 9 }),
            handler: 0,
            delay: 4,
            arguments: vec![1, 2],
        },
        Operation::Monitor {
            target: 1,
            handler: 0,
        },
        Operation::Hostcall {
            timeout: 4,
            arguments: vec![1, 2],
        },
        Operation::AsyncHostcall {
            callback: 0,
            timeout: 4,
            arguments: vec![1, 2],
            context: vec![5, 6],
        },
        Operation::Request {
            target: PidTarget::External { actor: 1, pid: 9 },
            handler: 0,
            callback: 1,
            timeout: 4,
            arguments: vec![1, 2],
            context: vec![5, 6],
        },
        Operation::CancelRequest(1),
        Operation::CancelTimer(2),
        Operation::Demonitor(3),
        Operation::DeferReply,
        Operation::CompleteReply {
            handle: 1,
            value: 2,
        },
        Operation::SuperviseSpawn {
            child: 0,
            actor: 1,
            arguments: vec![1, 2],
        },
        Operation::SuperviseChildPid { child: 0 },
        Operation::SuperviseStartDynamic {
            actor: 1,
            arguments: vec![1, 2],
        },
        Operation::SuperviseStopDynamic { child: 3 },
        Operation::SuperviseDynamicCount,
        Operation::Call {
            function: 0,
            arguments: vec![1, 2],
        },
        Operation::If(1),
        Operation::Else(vec![1, 2]),
        Operation::EndIf(vec![1, 2]),
        Operation::Loop(vec![1, 2]),
        Operation::While(1, vec![2, 3]),
        Operation::EndLoop(vec![1, 2]),
        Operation::Break {
            depth: 0,
            values: vec![1, 2],
        },
        Operation::Continue {
            depth: 1,
            values: vec![1, 2],
        },
        Operation::Return { state: 1, reply: 2 },
        Operation::PhiValue(0),
    ]
}

#[test]
fn operands_visit_and_remap_agree_across_all_operation_variants() {
    for op in all_operation_samples() {
        let iter_regs: Vec<Register> = operands(&op).collect();
        let mut visited_regs = Vec::new();
        op.visit_operands(|r| visited_regs.push(r));
        assert_eq!(
            iter_regs, visited_regs,
            "operands() and visit_operands() disagreed on {op:?}"
        );

        let mut remap_seen = Vec::new();
        let remapped = op.remap_operands(|r| {
            remap_seen.push(r);
            r + 100
        });
        assert_eq!(
            iter_regs, remap_seen,
            "remap_operands() visited different registers than operands() on {op:?}"
        );
        let expected_after: Vec<Register> = iter_regs.iter().map(|&r| r + 100).collect();
        let actual_after: Vec<Register> = operands(&remapped).collect();
        assert_eq!(
            expected_after, actual_after,
            "remapped operands did not shift every register on {op:?}"
        );
    }
}

#[test]
fn retain_called_procedures_matches_between_program_and_slice_apis() {
    let call = |function| Function {
        instructions: vec![Instruction {
            ty: ValueType::Int,
            source: None,
            operation: Operation::Call {
                function,
                arguments: Vec::new(),
            },
        }],
        state: 0,
        reply: 0,
    };
    let make_procs = || {
        // 0: unreachable self-loop, 1: reachable from init (self-loop),
        // 2: reachable via 4 -> 2 -> 4 cycle, 3: unreachable, 4: reachable from handler.
        [0, 1, 4, 3, 2]
            .into_iter()
            .enumerate()
            .map(|(index, target)| Procedure {
                name: format!("p{index}"),
                parameters: Vec::new(),
                result: ValueType::Int,
                function: call(target),
                source_line: None,
            })
            .collect::<Vec<_>>()
    };

    let mut slice_procs = make_procs();
    let mut slice_init = call(1);
    let mut slice_handlers = [call(4)];
    retain_called_procedures(&mut slice_procs, &mut slice_init, &mut slice_handlers).unwrap();

    let mut program = Program {
        source_files: Vec::new(),
        native: Vec::new(),
        capabilities: Vec::new(),
        name: "Test".into(),
        schemas: wings_abi::TypeSchemas::default(),
        external_actors: Vec::new(),
        state: ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        initializer: call(1),
        functions: make_procs(),
        handlers: vec![Handler {
            name: "h".into(),
            public: true,
            source_line: None,
            kind: wings_abi::HandlerKind::Message,
            parameters: Vec::new(),
            source_parameters: None,
            reply: Some(ValueType::Int),
            completion: None,
            context: Vec::new(),
            function: call(4),
        }],
        supervisor: None,
    };
    program.retain_called_procedures().unwrap();

    fn names(ps: &[Procedure]) -> Vec<&str> {
        ps.iter().map(|p| p.name.as_str()).collect()
    }
    assert_eq!(names(&slice_procs), vec!["p1", "p2", "p4"]);
    assert_eq!(names(&program.functions), names(&slice_procs));

    let target = |f: &Function| match f.instructions[0].operation {
        Operation::Call { function, .. } => function,
        _ => unreachable!(),
    };
    assert_eq!(target(&slice_init), 0);
    assert_eq!(target(&program.initializer), 0);
    assert_eq!(target(&slice_handlers[0]), 2);
    assert_eq!(target(&program.handlers[0].function), 2);
    assert_eq!(target(&slice_procs[1].function), 2);
    assert_eq!(target(&slice_procs[2].function), 1);
    assert_eq!(target(&program.functions[1].function), 2);
    assert_eq!(target(&program.functions[2].function), 1);

    // Out-of-bounds call returns Err rather than panicking.
    let mut bad_init = call(99);
    let mut empty_procs = Vec::new();
    assert!(retain_called_procedures(&mut empty_procs, &mut bad_init, []).is_err());
}
