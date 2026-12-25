use wings_abi::MAX_SHADOW_ROOTS;
use wings_ir::{Function, Instruction, Operation, Procedure, Register};

const MAX_INLINE_INSTRUCTIONS: usize = 32;
const MAX_INLINED_FUNCTION_LEN: usize = 1024;
const MAX_INLINE_ROUNDS: usize = 3;

/// Runs bounded bottom-up leaf inlining + constant folding over managed
/// procedures so multi-level helper chains (`handler -> a -> b`) collapse
/// cleanly and non-inlined procedures also benefit from leaf helper inlining.
pub(crate) fn optimize_procedures(procedures: &[Procedure]) -> Vec<Procedure> {
    let mut current: Vec<Procedure> = procedures.to_vec();
    for proc in &mut current {
        crate::constfold::optimize_function(&mut proc.function);
    }
    if current.len() <= 1 {
        return current;
    }
    for _ in 0..MAX_INLINE_ROUNDS {
        let snapshot = current.clone();
        let (own_roots, chain_roots) = procedure_chain_roots(&snapshot);
        let mut changed = false;
        for (idx, proc) in current.iter_mut().enumerate() {
            let before_len = proc.function.instructions.len();
            let max_roots = own_roots[idx];
            let inlined = inline_small_leaf_calls_with_budget(
                &proc.function,
                &snapshot,
                max_roots,
                Some(&chain_roots),
            );
            if inlined.instructions.len() != before_len
                || inlined
                    .instructions
                    .iter()
                    .zip(&proc.function.instructions)
                    .any(|(a, b)| {
                        std::mem::discriminant(&a.operation) != std::mem::discriminant(&b.operation)
                    })
            {
                let mut folded = inlined;
                crate::constfold::optimize_function(&mut folded);
                proc.function = folded;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    current
}

/// Inlines small, straight-line leaf procedures into `caller` so downstream
/// `RecordAnalysis` (SRA) and `DirectSummary` can eliminate temporary structs
/// and managed call frames across helper boundaries.
pub(crate) fn inline_small_leaf_calls(caller: &Function, procedures: &[Procedure]) -> Function {
    inline_small_leaf_calls_with_budget(caller, procedures, MAX_SHADOW_ROOTS, None)
}

fn procedure_chain_roots(procedures: &[Procedure]) -> (Vec<usize>, Vec<usize>) {
    let own: Vec<usize> = procedures
        .iter()
        .map(|proc| proc.function.root_plan().capacity)
        .collect();
    let adjacency: Vec<Vec<usize>> = procedures
        .iter()
        .map(|proc| {
            let mut edges = Vec::new();
            for inst in &proc.function.instructions {
                if let Operation::Call {
                    function: callee_idx,
                    ..
                } = inst.operation
                    && callee_idx < procedures.len()
                {
                    edges.push(callee_idx);
                }
            }
            edges
        })
        .collect();
    let chain = wings_analysis::calls::acyclic_chain_costs(&adjacency, &own)
        .into_iter()
        .map(|cost| cost.min(MAX_SHADOW_ROOTS))
        .collect();
    (own, chain)
}

fn inline_small_leaf_calls_with_budget(
    caller: &Function,
    procedures: &[Procedure],
    max_total_roots: usize,
    cached_chain_roots: Option<&[usize]>,
) -> Function {
    if !caller
        .instructions
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    {
        return caller.clone();
    }

    let expansions: Vec<_> = procedures
        .iter()
        .map(|proc| inline_expansion(&proc.function))
        .collect();
    if expansions.iter().all(Option::is_none) {
        return caller.clone();
    }

    let mut out = Vec::with_capacity(caller.instructions.len());
    let mut caller_map = vec![0usize; caller.instructions.len()];
    let mut inlined_any = false;

    for (index, instruction) in caller.instructions.iter().enumerate() {
        if let Operation::Call {
            function: callee_idx,
            ref arguments,
        } = instruction.operation
            && let Some(&Some(expansion)) = expansions.get(callee_idx)
        {
            let callee = &procedures[callee_idx].function;
            let suffix = caller.instructions.len() - index - 1;
            if out.len() + expansion + suffix <= MAX_INLINED_FUNCTION_LEN {
                let mut callee_map = vec![0usize; callee.instructions.len()];
                for (c_idx, c_inst) in callee.instructions.iter().enumerate() {
                    if let Operation::Argument(arg_idx) = c_inst.operation {
                        callee_map[c_idx] = caller_map[arguments[arg_idx]];
                    } else {
                        let remapped = remap_operation(&c_inst.operation, &callee_map);
                        let new_idx = out.len();
                        out.push(Instruction {
                            ty: c_inst.ty,
                            source: c_inst.source,
                            operation: remapped,
                        });
                        callee_map[c_idx] = new_idx;
                    }
                }
                caller_map[index] = callee_map[callee.reply];
                inlined_any = true;
                continue;
            }
        }
        let remapped = remap_operation(&instruction.operation, &caller_map);
        let new_idx = out.len();
        out.push(Instruction {
            ty: instruction.ty,
            source: instruction.source,
            operation: remapped,
        });
        caller_map[index] = new_idx;
    }

    if !inlined_any {
        return caller.clone();
    }

    let candidate = Function {
        instructions: out,
        state: caller_map[caller.state],
        reply: caller_map[caller.reply],
    };
    let owned_chain_roots;
    let callee_chain_roots = match cached_chain_roots {
        Some(cached) => cached,
        None => {
            owned_chain_roots = procedure_chain_roots(procedures).1;
            &owned_chain_roots
        }
    };
    let remaining_callee_roots = candidate
        .instructions
        .iter()
        .filter_map(|inst| match inst.operation {
            Operation::Call {
                function: callee_idx,
                ..
            } => callee_chain_roots.get(callee_idx).copied(),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let candidate_roots = candidate.root_plan().capacity;
    if candidate_roots > max_total_roots
        || candidate_roots.saturating_add(remaining_callee_roots) > MAX_SHADOW_ROOTS
    {
        return caller.clone();
    }
    candidate
}

fn inline_expansion(function: &Function) -> Option<usize> {
    let length = function.instructions.len();
    if length == 0 || length > 2 * MAX_INLINE_INSTRUCTIONS {
        return None;
    }
    let mut expansion = 0;
    let mut cost = 0;
    for instruction in &function.instructions {
        match instruction.operation {
            Operation::Argument(_) => continue,
            Operation::Call { .. }
            | Operation::State
            | Operation::Loop(_)
            | Operation::While(_, _)
            | Operation::EndLoop(_)
            | Operation::Break { .. }
            | Operation::Continue { .. }
            | Operation::Return { .. } => return None,
            Operation::Constant(_)
            | Operation::NullPid
            | Operation::NullRequestId
            | Operation::IntToRequestId(_) => cost += 1,
            Operation::Binary(wings_ir::Operator::Divide | wings_ir::Operator::Remainder, ..) => {
                cost += 4
            }
            ref op if crate::emit::is_pure_scalar(op) => cost += 2,
            _ if length > MAX_INLINE_INSTRUCTIONS => return None,
            _ => {}
        }
        expansion += 1;
    }
    (length <= MAX_INLINE_INSTRUCTIONS || cost <= 2 * MAX_INLINE_INSTRUCTIONS).then_some(expansion)
}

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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod remap_tests;
