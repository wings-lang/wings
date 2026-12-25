use super::{Operation, Register};

pub fn operands(operation: &Operation) -> impl Iterator<Item = Register> + '_ {
    let (fixed, extra, extra2): (_, &[Register], &[Register]) = match *operation {
        Operation::Negate(value) | Operation::If(value) => ([Some(value), None], &[], &[]),
        Operation::While(value, ref exit_values) => {
            ([Some(value), None], exit_values.as_slice(), &[])
        }
        Operation::HeadInt(value)
        | Operation::TailInts(value)
        | Operation::HeadRef(value)
        | Operation::TailRefs(value)
        | Operation::IsEmptyInts(value)
        | Operation::BytesLen(value)
        | Operation::MapLen(value)
        | Operation::StringFromBytes(value)
        | Operation::StringBytes(value)
        | Operation::StringLen(value)
        | Operation::IntToString(value)
        | Operation::FloatToString(value)
        | Operation::BoolToString(value)
        | Operation::IntToFloat(value)
        | Operation::FloatToInt(value) => ([Some(value), None], &[], &[]),
        Operation::StringAt(value, index)
        | Operation::JsonAt { value, index, .. }
        | Operation::JsonItem(value, index)
        | Operation::JsonPush(value, index) => ([Some(value), Some(index)], &[], &[]),
        Operation::JsonParse { text, .. }
        | Operation::JsonBool(text)
        | Operation::JsonInt(text)
        | Operation::JsonFloat(text)
        | Operation::JsonStr(text)
        | Operation::JsonArray(text)
        | Operation::JsonRender(text)
        | Operation::JsonAsStr { value: text, .. }
        | Operation::JsonAsInt { value: text, .. }
        | Operation::JsonAsFloat { value: text, .. }
        | Operation::JsonAsBool { value: text, .. }
        | Operation::JsonLen(text)
        | Operation::JsonKind(text)
        | Operation::JsonKeys(text) => ([Some(text), None], &[], &[]),
        Operation::JsonGet { value, key, .. } => ([Some(value), Some(key)], &[], &[]),
        Operation::JsonSet(ref arguments) => ([None, None], arguments.as_slice(), &[]),
        Operation::Else(ref values)
        | Operation::EndIf(ref values)
        | Operation::Loop(ref values)
        | Operation::EndLoop(ref values)
        | Operation::Break { ref values, .. }
        | Operation::Continue { ref values, .. } => ([None, None], values.as_slice(), &[]),
        Operation::Return { state, reply } => ([Some(state), Some(reply)], &[], &[]),
        Operation::Binary(_, left, right)
        | Operation::ListCursor(_, left, right)
        | Operation::Compare(_, left, right)
        | Operation::FillBytes(left, right)
        | Operation::ConcatStrings(left, right)
        | Operation::ConcatBytes(left, right)
        | Operation::EqualStrings(left, right)
        | Operation::ByteAt(left, right)
        | Operation::ReadI64Be(left, right)
        | Operation::MapContains(left, right)
        | Operation::MapGet(left, right)
        | Operation::MapRemove(left, right)
        | Operation::MapKeyAt(left, right)
        | Operation::MapValAt(left, right)
        | Operation::PrependInt(left, right)
        | Operation::PrependRef(left, right) => ([Some(left), Some(right)], &[], &[]),
        Operation::ReplaceByte(ref arguments)
        | Operation::ReplaceI64Be(ref arguments)
        | Operation::BytesSlice(ref arguments)
        | Operation::MapSet(ref arguments) => ([None, None], arguments.as_slice(), &[]),
        Operation::StringSlice(ref arguments) => ([None, None], arguments.as_slice(), &[]),
        Operation::SendSelf { ref arguments, .. }
        | Operation::SpawnSelf { ref arguments }
        | Operation::SpawnActor { ref arguments, .. }
        | Operation::SuperviseSpawn { ref arguments, .. }
        | Operation::SuperviseStartDynamic { ref arguments, .. } => ([None, None], arguments, &[]),
        Operation::SuperviseStopDynamic { child } => ([Some(child), None], &[], &[]),
        Operation::SendAfterSelf {
            delay,
            ref arguments,
            ..
        } => ([Some(delay), None], arguments, &[]),
        Operation::Call { ref arguments, .. } => ([None, None], arguments, &[]),
        Operation::Stdlib { ref arguments, .. }
        | Operation::PackBytes { ref arguments, .. }
        | Operation::PackObject(ref arguments)
        | Operation::JsonExtend(ref arguments)
        | Operation::FormatString { ref arguments, .. } => ([None, None], arguments, &[]),
        Operation::RecordNew { ref arguments, .. } => ([None, None], arguments, &[]),
        Operation::RecordField { value, .. } => ([Some(value), None], &[], &[]),
        Operation::Send {
            target,
            ref arguments,
            ..
        }
        | Operation::SendActor {
            target,
            ref arguments,
            ..
        } => ([Some(target), None], arguments, &[]),
        Operation::SendAfter {
            target,
            delay,
            ref arguments,
            ..
        }
        | Operation::SendAfterActor {
            target,
            delay,
            ref arguments,
            ..
        } => ([Some(target), Some(delay)], arguments, &[]),
        Operation::Monitor { target, .. } => ([Some(target), None], &[], &[]),
        Operation::Hostcall {
            timeout,
            ref arguments,
        } => ([Some(timeout), None], arguments, &[]),
        Operation::AsyncHostcall {
            timeout,
            ref arguments,
            ref context,
            ..
        } => ([Some(timeout), None], arguments, context),
        Operation::Request {
            target,
            timeout,
            ref arguments,
            ref context,
            ..
        }
        | Operation::RequestActor {
            target,
            timeout,
            ref arguments,
            ref context,
            ..
        } => ([Some(target), Some(timeout)], arguments, context),
        Operation::CancelRequest(value)
        | Operation::CancelTimer(value)
        | Operation::Demonitor(value)
        | Operation::IntToRequestId(value) => ([Some(value), None], &[], &[]),
        Operation::CompleteReply { handle, value } => ([Some(handle), Some(value)], &[], &[]),
        Operation::Fail(message) => ([message, None], &[], &[]),
        _ => ([None, None], &[], &[]),
    };
    fixed
        .into_iter()
        .flatten()
        .chain(extra.iter().copied())
        .chain(extra2.iter().copied())
}
