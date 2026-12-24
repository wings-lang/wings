use super::*;

const MAX_DEPTH: usize = 8;
const MAX_REGISTERS: usize = 256;
const MAX_STEPS: usize = 4096;

#[derive(Clone)]
enum ConstValue {
    Int(i64),
    Float(f64),
    String(String),
    Bytes(Vec<u8>),
}

pub(super) fn fold_calls(procedures: &[Procedure], body: &mut Function) {
    let mut remaining = MAX_STEPS;
    if rewrite_calls(procedures, body, &mut Vec::new(), &mut remaining) {
        crate::constfold::optimize_function(body);
    }
}

fn extract_constant(instruction: &Instruction) -> Option<ConstValue> {
    match (&instruction.operation, instruction.ty) {
        (Operation::Constant(value), ValueType::Int | ValueType::Bool) => {
            Some(ConstValue::Int(*value))
        }
        (Operation::Constant(value), ValueType::Float) => {
            Some(ConstValue::Float(f64::from_bits(*value as u64)))
        }
        (Operation::StringLiteral(text), ValueType::StringRef) => {
            Some(ConstValue::String(text.clone()))
        }
        (Operation::BytesLiteral(bytes), ValueType::BytesRef) => {
            Some(ConstValue::Bytes(bytes.clone()))
        }
        _ => None,
    }
}

fn constant_operation(ty: ValueType, value: &ConstValue) -> Option<Operation> {
    match (ty, value) {
        (ValueType::Int | ValueType::Bool, ConstValue::Int(value)) => {
            Some(Operation::Constant(*value))
        }
        (ValueType::Float, ConstValue::Float(value)) => {
            Some(Operation::Constant(value.to_bits() as i64))
        }
        (ValueType::StringRef, ConstValue::String(text)) => {
            Some(Operation::StringLiteral(text.clone()))
        }
        (ValueType::BytesRef, ConstValue::Bytes(bytes)) => {
            Some(Operation::BytesLiteral(bytes.clone()))
        }
        _ => None,
    }
}

fn result_operation(ty: ValueType, value: ConstValue) -> Option<Operation> {
    constant_operation(ty, &value)
}

fn rewrite_calls(
    procedures: &[Procedure],
    body: &mut Function,
    stack: &mut Vec<usize>,
    remaining: &mut usize,
) -> bool {
    let mut changed = false;
    for index in 0..body.instructions.len() {
        if *remaining == 0 {
            break;
        }
        let (prefix, rest) = body.instructions.split_at_mut(index);
        let Operation::Call {
            function,
            arguments,
        } = &rest[0].operation
        else {
            continue;
        };
        if !matches!(
            rest[0].ty,
            ValueType::Int
                | ValueType::Bool
                | ValueType::Float
                | ValueType::StringRef
                | ValueType::BytesRef
        ) || arguments.len() > 64
        {
            continue;
        }
        let values = arguments
            .iter()
            .map(|&reg| prefix.get(reg).and_then(extract_constant))
            .collect::<Option<Vec<_>>>();
        let Some(args) = values else {
            continue;
        };
        let Some(value) = evaluate(procedures, *function, &args, stack, remaining) else {
            continue;
        };
        let Some(operation) = result_operation(rest[0].ty, value) else {
            continue;
        };
        rest[0].operation = operation;
        changed = true;
    }
    changed
}

fn evaluate(
    procedures: &[Procedure],
    function: usize,
    args: &[ConstValue],
    stack: &mut Vec<usize>,
    remaining: &mut usize,
) -> Option<ConstValue> {
    let source = &procedures.get(function)?.function;
    let steps = source.instructions.len();
    if stack.len() >= MAX_DEPTH
        || stack.contains(&function)
        || steps > MAX_REGISTERS
        || steps > *remaining
    {
        return None;
    }
    *remaining -= steps;
    let mut body = source.clone();
    for inst in &mut body.instructions {
        if let Operation::Argument(index) = inst.operation {
            inst.operation = constant_operation(inst.ty, args.get(index)?)?;
        }
    }
    crate::constfold::optimize_function(&mut body);
    stack.push(function);
    let changed = rewrite_calls(procedures, &mut body, stack, remaining);
    stack.pop();
    if changed {
        crate::constfold::optimize_function(&mut body);
    }
    if !body.instructions.iter().all(|inst| {
        matches!(
            inst.operation,
            Operation::Constant(_) | Operation::StringLiteral(_) | Operation::BytesLiteral(_)
        )
    }) {
        return None;
    }
    let reply = &body.instructions[body.reply];
    match (&reply.operation, reply.ty) {
        (Operation::Constant(value), ValueType::Int | ValueType::Bool) => {
            Some(ConstValue::Int(*value))
        }
        (Operation::Constant(value), ValueType::Float) => {
            Some(ConstValue::Float(f64::from_bits(*value as u64)))
        }
        (Operation::StringLiteral(text), ValueType::StringRef) => {
            Some(ConstValue::String(text.clone()))
        }
        (Operation::BytesLiteral(bytes), ValueType::BytesRef) => {
            Some(ConstValue::Bytes(bytes.clone()))
        }
        _ => None,
    }
}
