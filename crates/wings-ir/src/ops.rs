use super::{Function, Operation, Procedure, Program, Register};

#[cfg(test)]
mod tests;

fn remap_vec(values: &[Register], map: &mut impl FnMut(Register) -> Register) -> Vec<Register> {
    values.iter().map(|&reg| map(reg)).collect()
}

impl Operation {
    /// Visits every register operand read by this operation in canonical order.
    ///
    /// Matches every `Operation` variant exhaustively (no wildcard fallback) so
    /// adding a new IR instruction forces operand traversal to be updated.
    pub fn visit_operands(&self, mut visit: impl FnMut(Register)) {
        match *self {
            Self::Constant(_)
            | Self::StringLiteral(_)
            | Self::BytesLiteral(_)
            | Self::State
            | Self::Argument(_)
            | Self::Collect
            | Self::EmptyInts
            | Self::MapEmpty(_)
            | Self::JsonNull
            | Self::JsonObject
            | Self::NullPid
            | Self::NullRequestId
            | Self::SelfPid
            | Self::StopSelf
            | Self::DeferReply
            | Self::SuperviseChildPid { .. }
            | Self::SuperviseDynamicCount
            | Self::PhiValue(_) => {}
            Self::Negate(v)
            | Self::If(v)
            | Self::HeadInt(v)
            | Self::TailInts(v)
            | Self::HeadRef(v)
            | Self::TailRefs(v)
            | Self::IsEmptyInts(v)
            | Self::BytesLen(v)
            | Self::MapLen(v)
            | Self::StringFromBytes(v)
            | Self::StringBytes(v)
            | Self::StringLen(v)
            | Self::IntToString(v)
            | Self::FloatToString(v)
            | Self::BoolToString(v)
            | Self::IntToFloat(v)
            | Self::FloatToInt(v)
            | Self::JsonParse { text: v, .. }
            | Self::JsonBool(v)
            | Self::JsonInt(v)
            | Self::JsonFloat(v)
            | Self::JsonStr(v)
            | Self::JsonArray(v)
            | Self::JsonRender(v)
            | Self::JsonAsStr { value: v, .. }
            | Self::JsonAsInt { value: v, .. }
            | Self::JsonAsFloat { value: v, .. }
            | Self::JsonAsBool { value: v, .. }
            | Self::JsonLen(v)
            | Self::JsonKind(v)
            | Self::JsonKeys(v)
            | Self::RecordField { value: v, .. }
            | Self::Monitor { target: v, .. }
            | Self::CancelRequest(v)
            | Self::CancelTimer(v)
            | Self::Demonitor(v)
            | Self::IntToRequestId(v)
            | Self::SuperviseStopDynamic { child: v } => visit(v),
            Self::Fail(message) => {
                if let Some(reg) = message {
                    visit(reg);
                }
            }
            Self::Binary(_, a, b)
            | Self::Compare(_, a, b)
            | Self::PrependInt(a, b)
            | Self::ListCursor(_, a, b)
            | Self::PrependRef(a, b)
            | Self::FillBytes(a, b)
            | Self::ByteAt(a, b)
            | Self::ReadI64Be(a, b)
            | Self::ConcatBytes(a, b)
            | Self::MapContains(a, b)
            | Self::MapGet(a, b)
            | Self::MapRemove(a, b)
            | Self::MapKeyAt(a, b)
            | Self::MapValAt(a, b)
            | Self::StringAt(a, b)
            | Self::ConcatStrings(a, b)
            | Self::EqualStrings(a, b)
            | Self::JsonGet {
                value: a, key: b, ..
            }
            | Self::JsonAt {
                value: a, index: b, ..
            }
            | Self::JsonPush(a, b)
            | Self::JsonItem(a, b)
            | Self::CompleteReply {
                handle: a,
                value: b,
            }
            | Self::Return { state: a, reply: b } => {
                visit(a);
                visit(b);
            }
            Self::ReplaceByte(ref args)
            | Self::ReplaceI64Be(ref args)
            | Self::BytesSlice(ref args)
            | Self::MapSet(ref args)
            | Self::StringSlice(ref args)
            | Self::JsonSet(ref args) => {
                for &reg in args {
                    visit(reg);
                }
            }
            Self::FormatString { ref arguments, .. }
            | Self::PackBytes { ref arguments, .. }
            | Self::PackObject(ref arguments)
            | Self::JsonExtend(ref arguments)
            | Self::RecordNew { ref arguments, .. }
            | Self::Stdlib { ref arguments, .. }
            | Self::Spawn { ref arguments, .. }
            | Self::SuperviseSpawn { ref arguments, .. }
            | Self::SuperviseStartDynamic { ref arguments, .. }
            | Self::Call { ref arguments, .. }
            | Self::Else(ref arguments)
            | Self::EndIf(ref arguments)
            | Self::Loop(ref arguments)
            | Self::EndLoop(ref arguments)
            | Self::Break {
                values: ref arguments,
                ..
            }
            | Self::Continue {
                values: ref arguments,
                ..
            } => {
                for &reg in arguments {
                    visit(reg);
                }
            }
            Self::While(cond, ref exit_values) => {
                visit(cond);
                for &reg in exit_values {
                    visit(reg);
                }
            }
            Self::Send {
                target,
                ref arguments,
                ..
            } => {
                if let Some(pid) = target.pid() {
                    visit(pid);
                }
                for &reg in arguments {
                    visit(reg);
                }
            }
            Self::SendAfter {
                target,
                delay,
                ref arguments,
                ..
            } => {
                if let Some(pid) = target.pid() {
                    visit(pid);
                }
                visit(delay);
                for &reg in arguments {
                    visit(reg);
                }
            }
            Self::Hostcall {
                timeout,
                ref arguments,
            } => {
                visit(timeout);
                for &reg in arguments {
                    visit(reg);
                }
            }
            Self::AsyncHostcall {
                timeout,
                ref arguments,
                ref context,
                ..
            } => {
                visit(timeout);
                for &reg in arguments {
                    visit(reg);
                }
                for &reg in context {
                    visit(reg);
                }
            }
            Self::Request {
                target,
                timeout,
                ref arguments,
                ref context,
                ..
            } => {
                visit(target.pid());
                visit(timeout);
                for &reg in arguments {
                    visit(reg);
                }
                for &reg in context {
                    visit(reg);
                }
            }
        }
    }

    /// Clones this operation with every register operand mapped through `map`.
    ///
    /// Matches every `Operation` variant exhaustively so register remapping and
    /// operand traversal remain in lockstep.
    pub fn remap_operands(&self, mut map: impl FnMut(Register) -> Register) -> Self {
        match *self {
            Self::Constant(value) => Self::Constant(value),
            Self::NullPid => Self::NullPid,
            Self::NullRequestId => Self::NullRequestId,
            Self::IntToRequestId(value) => Self::IntToRequestId(map(value)),
            Self::State => Self::State,
            Self::Argument(index) => Self::Argument(index),
            Self::Negate(value) => Self::Negate(map(value)),
            Self::Binary(op, left, right) => Self::Binary(op, map(left), map(right)),
            Self::Compare(cmp, left, right) => Self::Compare(cmp, map(left), map(right)),
            Self::If(cond) => Self::If(map(cond)),
            Self::Else(ref values) => Self::Else(remap_vec(values, &mut map)),
            Self::EndIf(ref values) => Self::EndIf(remap_vec(values, &mut map)),
            Self::Loop(ref values) => Self::Loop(remap_vec(values, &mut map)),
            Self::While(cond, ref values) => Self::While(map(cond), remap_vec(values, &mut map)),
            Self::EndLoop(ref values) => Self::EndLoop(remap_vec(values, &mut map)),
            Self::Break { depth, ref values } => Self::Break {
                depth,
                values: remap_vec(values, &mut map),
            },
            Self::Continue { depth, ref values } => Self::Continue {
                depth,
                values: remap_vec(values, &mut map),
            },
            Self::Return { state, reply } => Self::Return {
                state: map(state),
                reply: map(reply),
            },
            Self::PhiValue(index) => Self::PhiValue(index),
            Self::EmptyInts => Self::EmptyInts,
            Self::PrependInt(head, tail) => Self::PrependInt(map(head), map(tail)),
            Self::HeadInt(list) => Self::HeadInt(map(list)),
            Self::TailInts(list) => Self::TailInts(map(list)),
            Self::ListCursor(part, list, index) => Self::ListCursor(part, map(list), map(index)),
            Self::PrependRef(head, tail) => Self::PrependRef(map(head), map(tail)),
            Self::HeadRef(list) => Self::HeadRef(map(list)),
            Self::TailRefs(list) => Self::TailRefs(map(list)),
            Self::IsEmptyInts(list) => Self::IsEmptyInts(map(list)),
            Self::FillBytes(len, byte) => Self::FillBytes(map(len), map(byte)),
            Self::BytesLen(value) => Self::BytesLen(map(value)),
            Self::ByteAt(value, index) => Self::ByteAt(map(value), map(index)),
            Self::ReplaceByte([source, index, byte]) => {
                Self::ReplaceByte([map(source), map(index), map(byte)])
            }
            Self::ReadI64Be(value, index) => Self::ReadI64Be(map(value), map(index)),
            Self::ReplaceI64Be([source, index, value]) => {
                Self::ReplaceI64Be([map(source), map(index), map(value)])
            }
            Self::BytesSlice([value, start, len]) => {
                Self::BytesSlice([map(value), map(start), map(len)])
            }
            Self::ConcatBytes(left, right) => Self::ConcatBytes(map(left), map(right)),
            Self::MapEmpty(flags) => Self::MapEmpty(flags),
            Self::MapLen(m) => Self::MapLen(map(m)),
            Self::MapContains(m, k) => Self::MapContains(map(m), map(k)),
            Self::MapGet(m, k) => Self::MapGet(map(m), map(k)),
            Self::MapSet([m, k, v]) => Self::MapSet([map(m), map(k), map(v)]),
            Self::MapRemove(m, k) => Self::MapRemove(map(m), map(k)),
            Self::MapKeyAt(m, i) => Self::MapKeyAt(map(m), map(i)),
            Self::MapValAt(m, i) => Self::MapValAt(map(m), map(i)),
            Self::StringFromBytes(value) => Self::StringFromBytes(map(value)),
            Self::StringBytes(value) => Self::StringBytes(map(value)),
            Self::StringLen(value) => Self::StringLen(map(value)),
            Self::Stdlib {
                function,
                ref arguments,
            } => Self::Stdlib {
                function,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::StringAt(value, index) => Self::StringAt(map(value), map(index)),
            Self::StringSlice([value, start, end]) => {
                Self::StringSlice([map(value), map(start), map(end)])
            }
            Self::ConcatStrings(left, right) => Self::ConcatStrings(map(left), map(right)),
            Self::EqualStrings(left, right) => Self::EqualStrings(map(left), map(right)),
            Self::StringLiteral(ref text) => Self::StringLiteral(text.clone()),
            Self::PackBytes {
                ref widths,
                ref arguments,
            } => Self::PackBytes {
                widths: widths.clone(),
                arguments: remap_vec(arguments, &mut map),
            },
            Self::PackObject(ref arguments) => Self::PackObject(remap_vec(arguments, &mut map)),
            Self::JsonExtend(ref arguments) => Self::JsonExtend(remap_vec(arguments, &mut map)),
            Self::FormatString {
                ref blob,
                ref pieces,
                ref arguments,
            } => Self::FormatString {
                blob: blob.clone(),
                pieces: pieces.clone(),
                arguments: remap_vec(arguments, &mut map),
            },
            Self::BytesLiteral(ref bytes) => Self::BytesLiteral(bytes.clone()),
            Self::IntToString(value) => Self::IntToString(map(value)),
            Self::FloatToString(value) => Self::FloatToString(map(value)),
            Self::BoolToString(value) => Self::BoolToString(map(value)),
            Self::IntToFloat(value) => Self::IntToFloat(map(value)),
            Self::FloatToInt(value) => Self::FloatToInt(map(value)),
            Self::Collect => Self::Collect,
            Self::Fail(message) => Self::Fail(message.map(map)),
            Self::RecordNew {
                schema,
                ref arguments,
            } => Self::RecordNew {
                schema,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::RecordField { value, field } => Self::RecordField {
                value: map(value),
                field,
            },
            Self::JsonParse { schema, text } => Self::JsonParse {
                schema,
                text: map(text),
            },
            Self::JsonNull => Self::JsonNull,
            Self::JsonBool(v) => Self::JsonBool(map(v)),
            Self::JsonInt(v) => Self::JsonInt(map(v)),
            Self::JsonFloat(v) => Self::JsonFloat(map(v)),
            Self::JsonStr(v) => Self::JsonStr(map(v)),
            Self::JsonArray(v) => Self::JsonArray(map(v)),
            Self::JsonObject => Self::JsonObject,
            Self::JsonRender(v) => Self::JsonRender(map(v)),
            Self::JsonGet { schema, value, key } => Self::JsonGet {
                schema,
                value: map(value),
                key: map(key),
            },
            Self::JsonAt {
                schema,
                value,
                index,
            } => Self::JsonAt {
                schema,
                value: map(value),
                index: map(index),
            },
            Self::JsonAsStr { schema, value } => Self::JsonAsStr {
                schema,
                value: map(value),
            },
            Self::JsonAsInt { schema, value } => Self::JsonAsInt {
                schema,
                value: map(value),
            },
            Self::JsonAsFloat { schema, value } => Self::JsonAsFloat {
                schema,
                value: map(value),
            },
            Self::JsonAsBool { schema, value } => Self::JsonAsBool {
                schema,
                value: map(value),
            },
            Self::JsonLen(v) => Self::JsonLen(map(v)),
            Self::JsonKind(v) => Self::JsonKind(map(v)),
            Self::JsonSet([v, k, item]) => Self::JsonSet([map(v), map(k), map(item)]),
            Self::JsonPush(v, item) => Self::JsonPush(map(v), map(item)),
            Self::JsonItem(value, index) => Self::JsonItem(map(value), map(index)),
            Self::JsonKeys(v) => Self::JsonKeys(map(v)),
            Self::Call {
                function,
                ref arguments,
            } => Self::Call {
                function,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::Send {
                target,
                handler,
                ref arguments,
            } => Self::Send {
                target: target.remap(&mut map),
                handler,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::SendAfter {
                target,
                delay,
                handler,
                ref arguments,
            } => Self::SendAfter {
                target: target.remap(&mut map),
                delay: map(delay),
                handler,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::Monitor { target, handler } => Self::Monitor {
                target: map(target),
                handler,
            },
            Self::Hostcall {
                timeout,
                ref arguments,
            } => Self::Hostcall {
                timeout: map(timeout),
                arguments: remap_vec(arguments, &mut map),
            },
            Self::AsyncHostcall {
                callback,
                timeout,
                ref arguments,
                ref context,
            } => Self::AsyncHostcall {
                callback,
                timeout: map(timeout),
                arguments: remap_vec(arguments, &mut map),
                context: remap_vec(context, &mut map),
            },
            Self::SelfPid => Self::SelfPid,
            Self::StopSelf => Self::StopSelf,
            Self::Spawn {
                target,
                ref arguments,
            } => Self::Spawn {
                target,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::Request {
                target,
                timeout,
                handler,
                callback,
                ref arguments,
                ref context,
            } => Self::Request {
                target: target.remap(&mut map),
                timeout: map(timeout),
                handler,
                callback,
                arguments: remap_vec(arguments, &mut map),
                context: remap_vec(context, &mut map),
            },
            Self::CancelRequest(id) => Self::CancelRequest(map(id)),
            Self::CancelTimer(id) => Self::CancelTimer(map(id)),
            Self::Demonitor(id) => Self::Demonitor(map(id)),
            Self::DeferReply => Self::DeferReply,
            Self::CompleteReply { handle, value } => Self::CompleteReply {
                handle: map(handle),
                value: map(value),
            },
            Self::SuperviseSpawn {
                child,
                actor,
                ref arguments,
            } => Self::SuperviseSpawn {
                child,
                actor,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::SuperviseChildPid { child } => Self::SuperviseChildPid { child },
            Self::SuperviseStartDynamic {
                actor,
                ref arguments,
            } => Self::SuperviseStartDynamic {
                actor,
                arguments: remap_vec(arguments, &mut map),
            },
            Self::SuperviseStopDynamic { child } => {
                Self::SuperviseStopDynamic { child: map(child) }
            }
            Self::SuperviseDynamicCount => Self::SuperviseDynamicCount,
        }
    }
}

/// Retains only procedures transitively reachable from `initializer` and
/// `handlers`, compacting `procedures` in place and remapping every
/// `Operation::Call` target index.
pub fn retain_called_procedures<'a>(
    procedures: &mut Vec<Procedure>,
    initializer: &mut Function,
    handlers: impl IntoIterator<Item = &'a mut Function>,
) -> Result<(), String> {
    let handler_bodies: Vec<&mut Function> = handlers.into_iter().collect();
    let mut live = vec![false; procedures.len()];
    let mut pending: Vec<&Function> = Vec::with_capacity(1 + handler_bodies.len());
    pending.push(&*initializer);
    pending.extend(handler_bodies.iter().map(|body| &**body));
    while let Some(body) = pending.pop() {
        for instruction in &body.instructions {
            if let Operation::Call { function, .. } = instruction.operation {
                let seen = live
                    .get_mut(function)
                    .ok_or("unknown managed function call")?;
                if !*seen {
                    *seen = true;
                    pending.push(&procedures[function].function);
                }
            }
        }
    }
    if live.iter().all(|used| *used) {
        return Ok(());
    }
    let mut remap = Vec::with_capacity(live.len());
    let mut next = 0usize;
    procedures.retain(|_| {
        let used = live[remap.len()];
        remap.push(next);
        next += usize::from(used);
        used
    });
    for body in std::iter::once(initializer)
        .chain(handler_bodies)
        .chain(procedures.iter_mut().map(|proc| &mut proc.function))
    {
        for instruction in &mut body.instructions {
            if let Operation::Call { function, .. } = &mut instruction.operation {
                *function = remap[*function];
            }
        }
    }
    Ok(())
}

impl Program {
    /// Removes procedures unreachable from the initializer or any handler and
    /// remaps remaining `Operation::Call` indices in place.
    pub fn retain_called_procedures(&mut self) -> Result<(), String> {
        retain_called_procedures(
            &mut self.functions,
            &mut self.initializer,
            self.handlers
                .iter_mut()
                .map(|handler| &mut handler.function),
        )
    }
}
