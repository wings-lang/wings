use super::*;

const MAX_DEPTH: usize = 8;
const MAX_REGISTERS: usize = 256;
const MAX_STEPS: usize = 4096;

pub(super) fn fold_calls(procedures: &[Procedure], body: &mut Function) {
    let mut remaining = MAX_STEPS;
    if rewrite_calls(procedures, body, &mut Vec::new(), &mut remaining) {
        crate::constfold::optimize_function(body);
    }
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
        if !matches!(rest[0].ty, ValueType::Int | ValueType::Bool) || arguments.len() > 64 {
            continue;
        }
        let values = arguments
            .iter()
            .map(|&reg| match prefix[reg].operation {
                Operation::Constant(value)
                    if matches!(prefix[reg].ty, ValueType::Int | ValueType::Bool) =>
                {
                    Some(value)
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>();
        let Some(args) = values else {
            continue;
        };
        if let Some(value) = evaluate(procedures, *function, &args, stack, remaining) {
            rest[0].operation = Operation::Constant(value);
            changed = true;
        }
    }
    changed
}

fn evaluate(
    procedures: &[Procedure],
    function: usize,
    args: &[i64],
    stack: &mut Vec<usize>,
    remaining: &mut usize,
) -> Option<i64> {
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
    if !source.instructions.iter().all(|inst| {
        if inst.ty == ValueType::Unit {
            return matches!(inst.operation, Operation::Constant(0));
        }
        matches!(inst.ty, ValueType::Int | ValueType::Bool)
            && match &inst.operation {
                Operation::Constant(_)
                | Operation::Argument(_)
                | Operation::Negate(_)
                | Operation::Binary(..)
                | Operation::Compare(..) => true,
                Operation::Call { arguments, .. } => arguments.len() <= 64,
                _ => false,
            }
    }) {
        return None;
    }
    let mut body = source.clone();
    for inst in &mut body.instructions {
        if let Operation::Argument(index) = inst.operation {
            inst.operation = Operation::Constant(*args.get(index)?);
        }
    }
    crate::constfold::fold_constants(&mut body);
    stack.push(function);
    let changed = rewrite_calls(procedures, &mut body, stack, remaining);
    stack.pop();
    if changed {
        crate::constfold::fold_constants(&mut body);
    }
    if !body
        .instructions
        .iter()
        .all(|inst| matches!(inst.operation, Operation::Constant(_)))
    {
        return None;
    }
    match body.instructions[body.reply].operation {
        Operation::Constant(value) => Some(value),
        _ => None,
    }
}
