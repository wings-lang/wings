use super::*;
use crate::sra::alias::compute_alias_classes;
use std::sync::Arc;
use wings_analysis::calls::strongly_connected_components;

pub(crate) struct CallPlan {
    pub callee_order: Vec<usize>,
    pub borrowed: Arc<[u64]>,
}

impl CallPlan {
    pub fn new(procedures: &[Procedure]) -> Self {
        let edges: Vec<Vec<usize>> = procedures
            .iter()
            .map(|procedure| {
                procedure
                    .function
                    .instructions
                    .iter()
                    .filter_map(|inst| match inst.operation {
                        Operation::Call { function, .. } => Some(function),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        let mut effects = vec![Effects::UNKNOWN; procedures.len()];
        let mut borrowed = vec![0; procedures.len()];
        let mut callee_order = Vec::with_capacity(procedures.len());
        for component in strongly_connected_components(&edges) {
            let &[index] = component.as_slice() else {
                continue;
            };
            if edges[index].contains(&index) {
                continue;
            }
            let procedure = &procedures[index];
            effects[index] = Effects::summarize(&procedure.function, &effects);
            borrowed[index] = borrowed_parameters(procedure, &borrowed, effects[index]);
            callee_order.push(index);
        }
        Self {
            callee_order,
            borrowed: borrowed.into(),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Effects(u8);

impl Effects {
    const ALLOCATE: u8 = 1;
    const COLLECT: u8 = 2;
    const SUSPEND: u8 = 4;
    const FAIL: u8 = 8;
    const EXTERNAL: u8 = 16;
    const HEAP: u8 = Self::ALLOCATE | Self::COLLECT | Self::SUSPEND | Self::FAIL;
    const UNKNOWN: Self = Self(Self::HEAP | Self::EXTERNAL);

    fn summarize(body: &Function, callees: &[Self]) -> Self {
        let mut flags = 0;
        for inst in &body.instructions {
            flags |= match &inst.operation {
                Operation::Call { function, .. } => {
                    callees.get(*function).copied().unwrap_or(Self::UNKNOWN).0
                }
                Operation::Collect => Self::COLLECT | Self::SUSPEND | Self::FAIL,
                Operation::Fail(None) | Operation::FloatToInt(_) => Self::FAIL,
                Operation::Negate(_) | Operation::Binary(..) if inst.ty == ValueType::Int => {
                    Self::FAIL
                }
                Operation::Stdlib { function, .. }
                    if crate::emit::is_pure_scalar_stdlib(*function) =>
                {
                    if matches!(
                        function,
                        wings_stdlib::Runtime::IntMin
                            | wings_stdlib::Runtime::IntMax
                            | wings_stdlib::Runtime::FloatIsFinite
                    ) {
                        0
                    } else {
                        Self::FAIL
                    }
                }
                Operation::Loop(_) | Operation::EndLoop(_) | Operation::Continue { .. } => {
                    Self::SUSPEND
                }
                operation if operation.is_effect() => Self::UNKNOWN.0,
                operation if crate::body::frame::is_heap_op(operation) => {
                    if crate::emit::needs_inline_roots(operation) {
                        Self::HEAP
                    } else {
                        Self::FAIL
                    }
                }
                _ => 0,
            };
        }
        Self(flags)
    }

    fn cannot_reuse_slots(self) -> bool {
        self.0 & (Self::ALLOCATE | Self::COLLECT | Self::EXTERNAL) == 0
    }
}

fn borrowed_parameters(procedure: &Procedure, callees: &[u64], effects: Effects) -> u64 {
    const _: () = assert!(wings_ir::MAX_PARAMETERS <= u64::BITS as usize);
    let body = &procedure.function;
    let mut borrowed = 0;
    for (index, &(_, ty)) in procedure.parameters.iter().enumerate() {
        if matches!(ty, ValueType::BytesRef | ValueType::StringRef)
            || effects.cannot_reuse_slots()
                && matches!(
                    ty,
                    ValueType::RecordRef(_) | ValueType::ListRef | ValueType::TypedListRef(_)
                )
        {
            borrowed |= 1u64 << index;
        }
    }
    if borrowed == 0 {
        return 0;
    }
    let aliases = compute_alias_classes(body, &[]);
    let mut escaped = vec![false; aliases.len()];
    let mut exclude = |source: usize| escaped[aliases[source]] = true;
    exclude(body.state);
    exclude(body.reply);
    for inst in &body.instructions {
        match &inst.operation {
            Operation::BytesLen(_)
            | Operation::StringLen(_)
            | Operation::ByteAt(..)
            | Operation::ReadI64Be(..)
            | Operation::HeadInt(_)
            | Operation::IsEmptyInts(_)
            | Operation::Loop(_)
            | Operation::While(..)
            | Operation::Continue { .. }
            | Operation::Break { .. }
            | Operation::EndLoop(_)
            | Operation::Else(_)
            | Operation::EndIf(_) => {}
            Operation::RecordField { .. } if scalar(inst.ty) => {}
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
    for (index, inst) in body.instructions.iter().enumerate() {
        if let Operation::Argument(position) = inst.operation
            && escaped[aliases[index]]
        {
            borrowed &= !(1 << position);
        }
    }
    borrowed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_distinguish_collection_faults_suspension_and_unknown_calls() {
        let summarize = |operation, callees: &[Effects]| {
            let body = Function {
                instructions: vec![Instruction {
                    ty: ValueType::Int,
                    source: None,
                    operation,
                }],
                state: 0,
                reply: 0,
            };
            Effects::summarize(&body, callees)
        };
        assert_eq!(summarize(Operation::Constant(0), &[]), Effects::default());
        assert_eq!(
            summarize(Operation::Fail(None), &[]),
            Effects(Effects::FAIL)
        );
        assert_eq!(
            summarize(Operation::Loop(vec![]), &[]),
            Effects(Effects::SUSPEND)
        );
        let gc = summarize(Operation::Collect, &[]);
        assert_ne!(gc.0 & Effects::COLLECT, 0);
        assert_eq!(gc.0 & Effects::ALLOCATE, 0);
        assert_ne!(
            summarize(Operation::FillBytes(0, 0), &[]).0 & Effects::ALLOCATE,
            0
        );
        assert_ne!(summarize(Operation::StopSelf, &[]).0 & Effects::EXTERNAL, 0);
        let call = Operation::Call {
            function: 0,
            arguments: vec![],
        };
        assert_eq!(summarize(call.clone(), &[gc]), gc);
        assert_eq!(summarize(call, &[]), Effects::UNKNOWN);
    }
}
