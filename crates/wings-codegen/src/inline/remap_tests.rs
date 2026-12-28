use super::remap_operation;
use wings_ir::{ActorTarget, Operation, PidTarget, SendTarget};

const MAP: [usize; 8] = [11, 12, 13, 14, 15, 16, 17, 18];

fn assert_remap(input: Operation, expected: Operation) {
    assert_eq!(
        format!("{:?}", remap_operation(&input, &MAP)),
        format!("{expected:?}")
    );
}

#[test]
fn remap_operation_covers_json_and_conversion_arms() {
    assert_remap(
        Operation::JsonParse { schema: 2, text: 0 },
        Operation::JsonParse {
            schema: 2,
            text: MAP[0],
        },
    );
    assert_remap(Operation::JsonNull, Operation::JsonNull);
    assert_remap(Operation::JsonBool(0), Operation::JsonBool(MAP[0]));
    assert_remap(Operation::JsonInt(1), Operation::JsonInt(MAP[1]));
    assert_remap(Operation::JsonFloat(2), Operation::JsonFloat(MAP[2]));
    assert_remap(Operation::JsonStr(3), Operation::JsonStr(MAP[3]));
    assert_remap(Operation::JsonArray(4), Operation::JsonArray(MAP[4]));
    assert_remap(Operation::JsonObject, Operation::JsonObject);
    assert_remap(Operation::JsonRender(5), Operation::JsonRender(MAP[5]));
    assert_remap(
        Operation::JsonGet {
            schema: 7,
            value: 0,
            key: 1,
        },
        Operation::JsonGet {
            schema: 7,
            value: MAP[0],
            key: MAP[1],
        },
    );
    assert_remap(
        Operation::JsonAt {
            schema: 7,
            value: 2,
            index: 3,
        },
        Operation::JsonAt {
            schema: 7,
            value: MAP[2],
            index: MAP[3],
        },
    );
    assert_remap(
        Operation::JsonAsStr {
            schema: 5,
            value: 4,
        },
        Operation::JsonAsStr {
            schema: 5,
            value: MAP[4],
        },
    );
    assert_remap(
        Operation::JsonAsInt {
            schema: 5,
            value: 5,
        },
        Operation::JsonAsInt {
            schema: 5,
            value: MAP[5],
        },
    );
    assert_remap(
        Operation::JsonAsFloat {
            schema: 5,
            value: 6,
        },
        Operation::JsonAsFloat {
            schema: 5,
            value: MAP[6],
        },
    );
    assert_remap(
        Operation::JsonAsBool {
            schema: 5,
            value: 7,
        },
        Operation::JsonAsBool {
            schema: 5,
            value: MAP[7],
        },
    );
    assert_remap(Operation::JsonLen(0), Operation::JsonLen(MAP[0]));
    assert_remap(Operation::JsonKind(1), Operation::JsonKind(MAP[1]));
    assert_remap(
        Operation::JsonSet([0, 1, 2]),
        Operation::JsonSet([MAP[0], MAP[1], MAP[2]]),
    );
    assert_remap(
        Operation::JsonPush(3, 4),
        Operation::JsonPush(MAP[3], MAP[4]),
    );
    assert_remap(
        Operation::JsonItem(5, 6),
        Operation::JsonItem(MAP[5], MAP[6]),
    );
    assert_remap(Operation::JsonKeys(7), Operation::JsonKeys(MAP[7]));
    assert_remap(
        Operation::JsonExtend(vec![0, 1]),
        Operation::JsonExtend(vec![MAP[0], MAP[1]]),
    );

    assert_remap(
        Operation::FloatToString(0),
        Operation::FloatToString(MAP[0]),
    );
    assert_remap(Operation::BoolToString(1), Operation::BoolToString(MAP[1]));
    assert_remap(Operation::IntToFloat(2), Operation::IntToFloat(MAP[2]));
    assert_remap(Operation::FloatToInt(3), Operation::FloatToInt(MAP[3]));
}

#[test]
fn remap_operation_covers_bytes_collection_and_pack_arms() {
    assert_remap(
        Operation::BytesSlice([0, 1, 2]),
        Operation::BytesSlice([MAP[0], MAP[1], MAP[2]]),
    );
    assert_remap(
        Operation::ConcatBytes(3, 4),
        Operation::ConcatBytes(MAP[3], MAP[4]),
    );
    assert_remap(
        Operation::StringAt(5, 6),
        Operation::StringAt(MAP[5], MAP[6]),
    );
    assert_remap(
        Operation::MapRemove(7, 0),
        Operation::MapRemove(MAP[7], MAP[0]),
    );
    assert_remap(Operation::Negate(1), Operation::Negate(MAP[1]));
    assert_remap(
        Operation::Continue {
            depth: 0,
            values: vec![0, 1],
        },
        Operation::Continue {
            depth: 0,
            values: vec![MAP[0], MAP[1]],
        },
    );
    assert_remap(Operation::NullRequestId, Operation::NullRequestId);
    assert_remap(
        Operation::PackBytes {
            widths: vec![8, 16],
            arguments: vec![0, 1],
        },
        Operation::PackBytes {
            widths: vec![8, 16],
            arguments: vec![MAP[0], MAP[1]],
        },
    );
    assert_remap(
        Operation::PackObject(vec![2, 3]),
        Operation::PackObject(vec![MAP[2], MAP[3]]),
    );
}

#[test]
fn remap_operation_covers_send_monitor_and_hostcall_arms() {
    assert_remap(
        Operation::Send {
            target: SendTarget::SelfActor,
            handler: 3,
            arguments: vec![0, 1],
        },
        Operation::Send {
            target: SendTarget::SelfActor,
            handler: 3,
            arguments: vec![MAP[0], MAP[1]],
        },
    );
    assert_remap(
        Operation::SendAfter {
            target: SendTarget::SelfActor,
            handler: 2,
            delay: 4,
            arguments: vec![5],
        },
        Operation::SendAfter {
            target: SendTarget::SelfActor,
            handler: 2,
            delay: MAP[4],
            arguments: vec![MAP[5]],
        },
    );
    assert_remap(
        Operation::Send {
            target: SendTarget::Pid(PidTarget::Local(0)),
            handler: 5,
            arguments: vec![1, 2],
        },
        Operation::Send {
            target: SendTarget::Pid(PidTarget::Local(MAP[0])),
            handler: 5,
            arguments: vec![MAP[1], MAP[2]],
        },
    );
    assert_remap(
        Operation::Send {
            target: SendTarget::Pid(PidTarget::External { actor: 9, pid: 0 }),
            handler: 5,
            arguments: vec![1],
        },
        Operation::Send {
            target: SendTarget::Pid(PidTarget::External {
                actor: 9,
                pid: MAP[0],
            }),
            handler: 5,
            arguments: vec![MAP[1]],
        },
    );
    assert_remap(
        Operation::SendAfter {
            target: SendTarget::Pid(PidTarget::Local(0)),
            handler: 5,
            delay: 2,
            arguments: vec![1],
        },
        Operation::SendAfter {
            target: SendTarget::Pid(PidTarget::Local(MAP[0])),
            handler: 5,
            delay: MAP[2],
            arguments: vec![MAP[1]],
        },
    );
    assert_remap(
        Operation::SendAfter {
            target: SendTarget::Pid(PidTarget::External { actor: 9, pid: 0 }),
            handler: 5,
            delay: 2,
            arguments: vec![1],
        },
        Operation::SendAfter {
            target: SendTarget::Pid(PidTarget::External {
                actor: 9,
                pid: MAP[0],
            }),
            handler: 5,
            delay: MAP[2],
            arguments: vec![MAP[1]],
        },
    );
    assert_remap(
        Operation::Monitor {
            target: 3,
            handler: 7,
        },
        Operation::Monitor {
            target: MAP[3],
            handler: 7,
        },
    );
    assert_remap(
        Operation::Hostcall {
            timeout: 0,
            arguments: vec![1, 2],
        },
        Operation::Hostcall {
            timeout: MAP[0],
            arguments: vec![MAP[1], MAP[2]],
        },
    );
    assert_remap(
        Operation::AsyncHostcall {
            callback: 4,
            timeout: 0,
            arguments: vec![1],
            context: vec![2, 3],
        },
        Operation::AsyncHostcall {
            callback: 4,
            timeout: MAP[0],
            arguments: vec![MAP[1]],
            context: vec![MAP[2], MAP[3]],
        },
    );
    assert_remap(Operation::SelfPid, Operation::SelfPid);
    assert_remap(Operation::StopSelf, Operation::StopSelf);
}

#[test]
fn remap_operation_covers_spawn_request_and_supervision_arms() {
    assert_remap(
        Operation::Spawn {
            target: ActorTarget::Local,
            arguments: vec![0, 1],
        },
        Operation::Spawn {
            target: ActorTarget::Local,
            arguments: vec![MAP[0], MAP[1]],
        },
    );
    assert_remap(
        Operation::Spawn {
            target: ActorTarget::External(2),
            arguments: vec![0],
        },
        Operation::Spawn {
            target: ActorTarget::External(2),
            arguments: vec![MAP[0]],
        },
    );
    assert_remap(
        Operation::Request {
            target: PidTarget::Local(0),
            handler: 4,
            callback: 5,
            timeout: 1,
            arguments: vec![2],
            context: vec![3],
        },
        Operation::Request {
            target: PidTarget::Local(MAP[0]),
            handler: 4,
            callback: 5,
            timeout: MAP[1],
            arguments: vec![MAP[2]],
            context: vec![MAP[3]],
        },
    );
    assert_remap(
        Operation::Request {
            target: PidTarget::External { actor: 8, pid: 0 },
            handler: 4,
            callback: 5,
            timeout: 1,
            arguments: vec![2],
            context: vec![3],
        },
        Operation::Request {
            target: PidTarget::External {
                actor: 8,
                pid: MAP[0],
            },
            handler: 4,
            callback: 5,
            timeout: MAP[1],
            arguments: vec![MAP[2]],
            context: vec![MAP[3]],
        },
    );
    assert_remap(
        Operation::CancelRequest(0),
        Operation::CancelRequest(MAP[0]),
    );
    assert_remap(
        Operation::SuperviseSpawn {
            child: 1,
            actor: 2,
            arguments: vec![0],
        },
        Operation::SuperviseSpawn {
            child: 1,
            actor: 2,
            arguments: vec![MAP[0]],
        },
    );
    assert_remap(
        Operation::SuperviseChildPid { child: 1 },
        Operation::SuperviseChildPid { child: 1 },
    );
}
