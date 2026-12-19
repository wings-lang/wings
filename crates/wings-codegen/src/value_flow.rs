use wings_abi::ValueType;
use wings_ir::{Function, Instruction, Operation, Procedure, operands};

mod bounds;
#[cfg(test)]
mod tests;
pub(crate) use bounds::guarded_read;

pub(crate) fn borrow_summary(procedures: &[Procedure]) -> std::sync::Arc<[u64]> {
    let mut masks = vec![0; procedures.len()];
    for _ in 0..procedures.len().min(8) {
        let mut changed = false;
        for (index, proc) in procedures.iter().enumerate() {
            let mask = borrowed_parameters(proc, &masks);
            changed |= mask != masks[index];
            masks[index] = mask;
        }
        if !changed {
            break;
        }
    }
    masks.into()
}

fn borrowed_parameters(procedure: &Procedure, callees: &[u64]) -> u64 {
    const _: () = assert!(wings_ir::MAX_PARAMETERS <= u64::BITS as usize);
    let body = &procedure.function;
    let mut borrowed = 0;
    for (index, &(_, ty)) in procedure.parameters.iter().enumerate() {
        if matches!(ty, ValueType::BytesRef | ValueType::StringRef) {
            borrowed |= 1u64 << index;
        }
    }
    if borrowed == 0 {
        return 0;
    }
    let mut exclude = |source: usize| {
        if let Operation::Argument(index) = body.instructions[source].operation {
            borrowed &= !(1u64 << index);
        }
    };
    exclude(body.state);
    exclude(body.reply);
    for inst in &body.instructions {
        match &inst.operation {
            Operation::BytesLen(_)
            | Operation::StringLen(_)
            | Operation::ByteAt(..)
            | Operation::ReadI64Be(..) => {}
            Operation::Call {
                function,
                arguments,
            } => {
                let safe = callees.get(*function).copied().unwrap_or(0);
                for (position, &source) in arguments.iter().enumerate() {
                    if safe & (1 << position) == 0 {
                        exclude(source);
                    }
                }
            }
            _ => operands(&inst.operation).for_each(&mut exclude),
        }
    }
    borrowed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Unknown,
    Constant(i64),
    Field(usize, ValueType),
}

fn scalar(ty: ValueType) -> bool {
    matches!(ty, ValueType::Int | ValueType::Bool | ValueType::Float)
}

fn field_uses(body: &Function) -> Vec<Option<Input>> {
    let mut uses = vec![None; body.instructions.len()];
    for output in [body.state, body.reply] {
        if let Some(slot) = uses.get_mut(output) {
            *slot = Some(Input::Unknown);
        }
    }
    for inst in &body.instructions {
        let usage = match inst.operation {
            Operation::RecordField { field, .. } if scalar(inst.ty) => Input::Field(field, inst.ty),
            _ => Input::Unknown,
        };
        for source in operands(&inst.operation) {
            merge(&mut uses[source], usage);
        }
    }
    uses
}

fn merge(slot: &mut Option<Input>, input: Input) {
    *slot = Some(match *slot {
        Some(previous) if previous != input => Input::Unknown,
        _ => input,
    });
}

fn projections(procedure: &Procedure) -> Vec<Option<Input>> {
    let mut fields = vec![None; procedure.parameters.len()];
    if procedure
        .parameters
        .iter()
        .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)))
    {
        let uses = field_uses(&procedure.function);
        for (inst, usage) in procedure.function.instructions.iter().zip(uses) {
            if let (Operation::Argument(index), Some(usage)) = (&inst.operation, usage) {
                merge(&mut fields[*index], usage);
            }
        }
    }
    fields
}

fn constructor_field(body: &Function, reg: usize, field: usize, ty: ValueType) -> Option<usize> {
    let Operation::RecordNew { arguments, .. } = &body.instructions[reg].operation else {
        return None;
    };
    let source = *arguments.get(field)?;
    (body.instructions[source].ty == ty).then_some(source)
}

pub(crate) fn optimize(
    procedures: &mut [Procedure],
    initializer: &mut Function,
    handlers: &mut [Function],
) {
    let fields: Vec<_> = procedures.iter().map(projections).collect();
    let mut inputs: Vec<_> = fields.iter().map(|args| vec![None; args.len()]).collect();
    for body in std::iter::once(&*initializer)
        .chain(handlers.iter())
        .chain(procedures.iter().map(|proc| &proc.function))
    {
        for inst in &body.instructions {
            let Operation::Call {
                function,
                arguments,
            } = &inst.operation
            else {
                continue;
            };
            for (position, &source) in arguments.iter().enumerate() {
                let arg = &body.instructions[source];
                let input = match (&arg.operation, fields[*function][position]) {
                    (Operation::Constant(value), _) if scalar(arg.ty) => Input::Constant(*value),
                    (_, Some(projection @ Input::Field(field, ty)))
                        if constructor_field(body, source, field, ty).is_some() =>
                    {
                        projection
                    }
                    _ => Input::Unknown,
                };
                merge(&mut inputs[*function][position], input);
            }
        }
    }
    for (proc, params) in procedures.iter_mut().zip(&inputs) {
        for ((_, ty), input) in proc.parameters.iter_mut().zip(params) {
            if let Some(Input::Field(_, scalar_ty)) = input {
                *ty = *scalar_ty;
            }
        }
        rewrite(&mut proc.function, params, &inputs);
    }
    for body in std::iter::once(initializer).chain(handlers) {
        rewrite(body, &[], &inputs);
    }
}

fn rewrite(body: &mut Function, params: &[Option<Input>], calls: &[Vec<Option<Input>>]) {
    let mut folded = false;
    let mut removed = Vec::new();
    for index in 0..body.instructions.len() {
        let (prefix, rest) = body.instructions.split_at_mut(index);
        let inst = &mut rest[0];
        match &mut inst.operation {
            Operation::Argument(arg) if !params.is_empty() => match params[*arg] {
                Some(Input::Constant(value)) => {
                    inst.operation = Operation::Constant(value);
                    folded = true;
                }
                Some(Input::Field(_, ty)) => inst.ty = ty,
                _ => {}
            },
            Operation::RecordField { value, .. } if !params.is_empty() => {
                if let Operation::Argument(arg) = prefix[*value].operation {
                    if matches!(params[arg], Some(Input::Field(..))) {
                        inst.operation = Operation::Argument(arg);
                    }
                }
            }
            Operation::Call {
                function,
                arguments,
            } => {
                for (source, input) in arguments.iter_mut().zip(&calls[*function]) {
                    if let Some(Input::Field(field, _)) = input {
                        if let Operation::RecordNew { arguments, .. } = &prefix[*source].operation {
                            removed.push(*source);
                            *source = arguments[*field];
                        }
                    }
                }
            }
            _ => {}
        }
    }
    project_branches(body, &mut removed);
    if !removed.is_empty() {
        let uses = field_uses(body);
        for index in removed {
            if uses[index].is_none() {
                body.instructions[index] = placeholder();
            }
        }
    }
    if folded {
        crate::constfold::optimize_function(body);
    }
}

fn placeholder() -> Instruction {
    Instruction {
        ty: ValueType::Int,
        operation: Operation::Constant(0),
    }
}

fn project_branches(body: &mut Function, removed: &mut Vec<usize>) {
    if !body
        .instructions
        .iter()
        .any(|inst| matches!(inst.operation, Operation::RecordField { .. }))
    {
        return;
    }
    let uses = field_uses(body);
    let mut branches = Vec::new();
    let mut projected = vec![false; body.instructions.len()];
    for end in 0..body.instructions.len() {
        let (start, count) = match &body.instructions[end].operation {
            Operation::Else(_) => {
                branches.push(end);
                continue;
            }
            Operation::EndIf(values) => (branches.pop().unwrap(), values.len()),
            _ => continue,
        };
        for slot in 0..count {
            let Some(Input::Field(field, ty)) = uses[end + slot] else {
                continue;
            };
            let Operation::Else(left) = &body.instructions[start].operation else {
                unreachable!()
            };
            let Operation::EndIf(right) = &body.instructions[end].operation else {
                unreachable!()
            };
            let (Some(first), Some(second)) = (
                constructor_field(body, left[slot], field, ty),
                constructor_field(body, right[slot], field, ty),
            ) else {
                continue;
            };
            removed.extend([left[slot], right[slot]]);
            if let Operation::Else(values) = &mut body.instructions[start].operation {
                values[slot] = first;
            }
            if let Operation::EndIf(values) = &mut body.instructions[end].operation {
                values[slot] = second;
            }
            body.instructions[end + slot].ty = ty;
            projected[end + slot] = true;
        }
    }
    if projected.contains(&true) {
        let mut mapping: Vec<_> = (0..body.instructions.len()).collect();
        for (index, inst) in body.instructions.iter_mut().enumerate() {
            if let Operation::RecordField { value, .. } = inst.operation {
                if projected[value] {
                    mapping[index] = value;
                    *inst = placeholder();
                    continue;
                }
            }
            inst.operation = crate::inline::remap_operation(&inst.operation, &mapping);
        }
        body.state = mapping[body.state];
        body.reply = mapping[body.reply];
    }
}
