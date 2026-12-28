use wings_ir::{Operation, Register};

fn remap_vec(values: &[Register], map: &[usize]) -> Vec<Register> {
    values.iter().map(|&reg| map[reg]).collect()
}

pub(crate) fn remap_operation(operation: &Operation, map: &[usize]) -> Operation {
    match *operation {
        Operation::Constant(value) => Operation::Constant(value),
        Operation::NullPid => Operation::NullPid,
        Operation::NullRequestId => Operation::NullRequestId,
        Operation::IntToRequestId(value) => Operation::IntToRequestId(map[value]),
        Operation::State => Operation::State,
        Operation::Argument(index) => Operation::Argument(index),
        Operation::Negate(value) => Operation::Negate(map[value]),
        Operation::Binary(op, left, right) => Operation::Binary(op, map[left], map[right]),
        Operation::Compare(cmp, left, right) => Operation::Compare(cmp, map[left], map[right]),
        Operation::If(cond) => Operation::If(map[cond]),
        Operation::Else(ref values) => Operation::Else(remap_vec(values, map)),
        Operation::EndIf(ref values) => Operation::EndIf(remap_vec(values, map)),
        Operation::Loop(ref values) => Operation::Loop(remap_vec(values, map)),
        Operation::While(cond, ref values) => Operation::While(map[cond], remap_vec(values, map)),
        Operation::EndLoop(ref values) => Operation::EndLoop(remap_vec(values, map)),
        Operation::Break { depth, ref values } => Operation::Break {
            depth,
            values: remap_vec(values, map),
        },
        Operation::Continue { depth, ref values } => Operation::Continue {
            depth,
            values: remap_vec(values, map),
        },
        Operation::Return { state, reply } => Operation::Return {
            state: map[state],
            reply: map[reply],
        },
        Operation::PhiValue(index) => Operation::PhiValue(index),
        Operation::EmptyInts => Operation::EmptyInts,
        Operation::PrependInt(head, tail) => Operation::PrependInt(map[head], map[tail]),
        Operation::HeadInt(list) => Operation::HeadInt(map[list]),
        Operation::TailInts(list) => Operation::TailInts(map[list]),
        Operation::ListCursor(part, list, index) => {
            Operation::ListCursor(part, map[list], map[index])
        }
        Operation::PrependRef(head, tail) => Operation::PrependRef(map[head], map[tail]),
        Operation::HeadRef(list) => Operation::HeadRef(map[list]),
        Operation::TailRefs(list) => Operation::TailRefs(map[list]),
        Operation::IsEmptyInts(list) => Operation::IsEmptyInts(map[list]),
        Operation::FillBytes(len, byte) => Operation::FillBytes(map[len], map[byte]),
        Operation::BytesLen(value) => Operation::BytesLen(map[value]),
        Operation::ByteAt(value, index) => Operation::ByteAt(map[value], map[index]),
        Operation::ReplaceByte([source, index, byte]) => {
            Operation::ReplaceByte([map[source], map[index], map[byte]])
        }
        Operation::ReadI64Be(value, index) => Operation::ReadI64Be(map[value], map[index]),
        Operation::ReplaceI64Be([source, index, value]) => {
            Operation::ReplaceI64Be([map[source], map[index], map[value]])
        }
        Operation::BytesSlice([value, start, len]) => {
            Operation::BytesSlice([map[value], map[start], map[len]])
        }
        Operation::ConcatBytes(left, right) => Operation::ConcatBytes(map[left], map[right]),
        Operation::MapEmpty(flags) => Operation::MapEmpty(flags),
        Operation::MapLen(m) => Operation::MapLen(map[m]),
        Operation::MapContains(m, k) => Operation::MapContains(map[m], map[k]),
        Operation::MapGet(m, k) => Operation::MapGet(map[m], map[k]),
        Operation::MapSet([m, k, v]) => Operation::MapSet([map[m], map[k], map[v]]),
        Operation::MapRemove(m, k) => Operation::MapRemove(map[m], map[k]),
        Operation::MapKeyAt(m, i) => Operation::MapKeyAt(map[m], map[i]),
        Operation::MapValAt(m, i) => Operation::MapValAt(map[m], map[i]),
        Operation::StringFromBytes(value) => Operation::StringFromBytes(map[value]),
        Operation::StringBytes(value) => Operation::StringBytes(map[value]),
        Operation::StringLen(value) => Operation::StringLen(map[value]),
        Operation::Stdlib {
            function,
            ref arguments,
        } => Operation::Stdlib {
            function,
            arguments: remap_vec(arguments, map),
        },
        Operation::StringAt(value, index) => Operation::StringAt(map[value], map[index]),
        Operation::StringSlice([value, start, end]) => {
            Operation::StringSlice([map[value], map[start], map[end]])
        }
        Operation::ConcatStrings(left, right) => Operation::ConcatStrings(map[left], map[right]),
        Operation::EqualStrings(left, right) => Operation::EqualStrings(map[left], map[right]),
        Operation::StringLiteral(ref text) => Operation::StringLiteral(text.clone()),
        Operation::PackBytes {
            ref widths,
            ref arguments,
        } => Operation::PackBytes {
            widths: widths.clone(),
            arguments: remap_vec(arguments, map),
        },
        Operation::PackObject(ref arguments) => Operation::PackObject(remap_vec(arguments, map)),
        Operation::JsonExtend(ref arguments) => Operation::JsonExtend(remap_vec(arguments, map)),
        Operation::FormatString {
            ref blob,
            ref pieces,
            ref arguments,
        } => Operation::FormatString {
            blob: blob.clone(),
            pieces: pieces.clone(),
            arguments: remap_vec(arguments, map),
        },
        Operation::BytesLiteral(ref bytes) => Operation::BytesLiteral(bytes.clone()),
        Operation::IntToString(value) => Operation::IntToString(map[value]),
        Operation::FloatToString(value) => Operation::FloatToString(map[value]),
        Operation::BoolToString(value) => Operation::BoolToString(map[value]),
        Operation::IntToFloat(value) => Operation::IntToFloat(map[value]),
        Operation::FloatToInt(value) => Operation::FloatToInt(map[value]),
        Operation::Collect => Operation::Collect,
        Operation::Fail(message) => Operation::Fail(message.map(|reg| map[reg])),
        Operation::RecordNew {
            schema,
            ref arguments,
        } => Operation::RecordNew {
            schema,
            arguments: remap_vec(arguments, map),
        },
        Operation::RecordField { value, field } => Operation::RecordField {
            value: map[value],
            field,
        },
        Operation::JsonParse { schema, text } => Operation::JsonParse {
            schema,
            text: map[text],
        },
        Operation::JsonNull => Operation::JsonNull,
        Operation::JsonBool(v) => Operation::JsonBool(map[v]),
        Operation::JsonInt(v) => Operation::JsonInt(map[v]),
        Operation::JsonFloat(v) => Operation::JsonFloat(map[v]),
        Operation::JsonStr(v) => Operation::JsonStr(map[v]),
        Operation::JsonArray(v) => Operation::JsonArray(map[v]),
        Operation::JsonObject => Operation::JsonObject,
        Operation::JsonRender(v) => Operation::JsonRender(map[v]),
        Operation::JsonGet { schema, value, key } => Operation::JsonGet {
            schema,
            value: map[value],
            key: map[key],
        },
        Operation::JsonAt {
            schema,
            value,
            index,
        } => Operation::JsonAt {
            schema,
            value: map[value],
            index: map[index],
        },
        Operation::JsonAsStr { schema, value } => Operation::JsonAsStr {
            schema,
            value: map[value],
        },
        Operation::JsonAsInt { schema, value } => Operation::JsonAsInt {
            schema,
            value: map[value],
        },
        Operation::JsonAsFloat { schema, value } => Operation::JsonAsFloat {
            schema,
            value: map[value],
        },
        Operation::JsonAsBool { schema, value } => Operation::JsonAsBool {
            schema,
            value: map[value],
        },
        Operation::JsonLen(v) => Operation::JsonLen(map[v]),
        Operation::JsonKind(v) => Operation::JsonKind(map[v]),
        Operation::JsonSet([v, k, item]) => Operation::JsonSet([map[v], map[k], map[item]]),
        Operation::JsonPush(v, item) => Operation::JsonPush(map[v], map[item]),
        Operation::JsonItem(value, index) => Operation::JsonItem(map[value], map[index]),
        Operation::JsonKeys(v) => Operation::JsonKeys(map[v]),
        Operation::Call {
            function,
            ref arguments,
        } => Operation::Call {
            function,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendSelf {
            handler,
            ref arguments,
        } => Operation::SendSelf {
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendAfterSelf {
            delay,
            handler,
            ref arguments,
        } => Operation::SendAfterSelf {
            delay: map[delay],
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::Send {
            target,
            handler,
            ref arguments,
        } => Operation::Send {
            target: map[target],
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendActor {
            target,
            actor,
            handler,
            ref arguments,
        } => Operation::SendActor {
            target: map[target],
            actor,
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendAfter {
            target,
            delay,
            handler,
            ref arguments,
        } => Operation::SendAfter {
            target: map[target],
            delay: map[delay],
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendAfterActor {
            target,
            delay,
            actor,
            handler,
            ref arguments,
        } => Operation::SendAfterActor {
            target: map[target],
            delay: map[delay],
            actor,
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::Monitor { target, handler } => Operation::Monitor {
            target: map[target],
            handler,
        },
        Operation::Hostcall {
            timeout,
            ref arguments,
        } => Operation::Hostcall {
            timeout: map[timeout],
            arguments: remap_vec(arguments, map),
        },
        Operation::AsyncHostcall {
            callback,
            timeout,
            ref arguments,
            ref context,
        } => Operation::AsyncHostcall {
            callback,
            timeout: map[timeout],
            arguments: remap_vec(arguments, map),
            context: remap_vec(context, map),
        },
        Operation::SelfPid => Operation::SelfPid,
        Operation::StopSelf => Operation::StopSelf,
        Operation::SpawnSelf { ref arguments } => Operation::SpawnSelf {
            arguments: remap_vec(arguments, map),
        },
        Operation::SpawnActor {
            actor,
            ref arguments,
        } => Operation::SpawnActor {
            actor,
            arguments: remap_vec(arguments, map),
        },
        Operation::Request {
            target,
            timeout,
            handler,
            callback,
            ref arguments,
            ref context,
        } => Operation::Request {
            target: map[target],
            timeout: map[timeout],
            handler,
            callback,
            arguments: remap_vec(arguments, map),
            context: remap_vec(context, map),
        },
        Operation::RequestActor {
            target,
            timeout,
            actor,
            handler,
            callback,
            ref arguments,
            ref context,
        } => Operation::RequestActor {
            target: map[target],
            timeout: map[timeout],
            actor,
            handler,
            callback,
            arguments: remap_vec(arguments, map),
            context: remap_vec(context, map),
        },
        Operation::CancelRequest(id) => Operation::CancelRequest(map[id]),
        Operation::CancelTimer(id) => Operation::CancelTimer(map[id]),
        Operation::Demonitor(id) => Operation::Demonitor(map[id]),
        Operation::DeferReply => Operation::DeferReply,
        Operation::CompleteReply { handle, value } => Operation::CompleteReply {
            handle: map[handle],
            value: map[value],
        },
        Operation::SuperviseSpawn {
            child,
            actor,
            ref arguments,
        } => Operation::SuperviseSpawn {
            child,
            actor,
            arguments: remap_vec(arguments, map),
        },
        Operation::SuperviseChildPid { child } => Operation::SuperviseChildPid { child },
        Operation::SuperviseStartDynamic {
            actor,
            ref arguments,
        } => Operation::SuperviseStartDynamic {
            actor,
            arguments: arguments.iter().map(|&r| map[r]).collect(),
        },
        Operation::SuperviseStopDynamic { child } => {
            Operation::SuperviseStopDynamic { child: map[child] }
        }
        Operation::SuperviseDynamicCount => Operation::SuperviseDynamicCount,
    }
}
