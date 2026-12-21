use super::*;
use crate::emit::{BudgetVars, call_heap};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
enum Action {
    Read {
        conversion: u32,
        value: usize,
        key: Option<usize>,
    },
    Converted(usize),
    Field {
        record: usize,
        field: usize,
    },
}

#[derive(Default)]
pub(crate) struct JsonScalars {
    actions: BTreeMap<usize, Action>,
}

fn conversion(operation: &Operation) -> Option<(u32, usize)> {
    match *operation {
        Operation::JsonAsInt { value, .. } => Some((wings_abi::HEAP_JSON_AS_INT, value)),
        Operation::JsonAsFloat { value, .. } => Some((wings_abi::HEAP_JSON_AS_FLOAT, value)),
        Operation::JsonAsBool { value, .. } => Some((wings_abi::HEAP_JSON_AS_BOOL, value)),
        _ => None,
    }
}

impl JsonScalars {
    pub(crate) fn analyze(function: &Function, records: &[wings_abi::RecordSchema]) -> Self {
        use wings_abi::ValueType;
        let instructions = &function.instructions;
        let mut result = Self::default();
        if !instructions
            .iter()
            .any(|item| conversion(&item.operation).is_some())
        {
            return result;
        }
        let mut uses = vec![Vec::new(); instructions.len()];
        for (index, item) in instructions.iter().enumerate() {
            for operand in wings_ir::operands(&item.operation) {
                uses[operand].push(index);
            }
        }
        let local = |index| index != function.reply && index != function.state;
        let projected = |index: usize, payload: ValueType| {
            let ValueType::RecordRef(schema) = instructions[index].ty else {
                return false;
            };
            let Some(record) = records.get(usize::from(schema)) else {
                return false;
            };
            matches!(record.fields.as_slice(), [(_, ValueType::Bool), (_, value)] if *value == payload)
                && local(index)
                && uses[index].iter().all(|&user| {
                    matches!(
                        instructions[user].operation,
                        Operation::RecordField { field: 0 | 1, .. }
                    )
                })
        };
        for (index, item) in instructions.iter().enumerate() {
            let Some((conversion, source)) = conversion(&item.operation) else {
                continue;
            };
            let payload = match conversion {
                wings_abi::HEAP_JSON_AS_INT => ValueType::Int,
                wings_abi::HEAP_JSON_AS_FLOAT => ValueType::Float,
                wings_abi::HEAP_JSON_AS_BOOL => ValueType::Bool,
                _ => continue,
            };
            if !projected(index, payload) {
                continue;
            }
            let mut action = Action::Read {
                conversion,
                value: source,
                key: None,
            };
            if let Operation::RecordField {
                value: parent,
                field: 1,
            } = instructions[source].operation
            {
                if let Operation::JsonGet { value, key, .. } = instructions[parent].operation {
                    if local(source)
                        && uses[source] == [index]
                        && projected(parent, ValueType::JsonRef)
                        && uses[parent].iter().all(|&user| {
                            user == source
                                || matches!(
                                    instructions[user].operation,
                                    Operation::RecordField { field: 0, .. }
                                )
                        })
                    {
                        result.actions.insert(
                            parent,
                            Action::Read {
                                conversion,
                                value,
                                key: Some(key),
                            },
                        );
                        action = Action::Converted(parent);
                    }
                }
            }
            result.actions.insert(index, action);
        }
        for (index, item) in instructions.iter().enumerate() {
            if let Operation::RecordField { value, field } = item.operation {
                if result.actions.contains_key(&value) {
                    result.actions.insert(
                        index,
                        Action::Field {
                            record: value,
                            field,
                        },
                    );
                }
            }
        }
        result
    }

    pub(crate) fn contains(&self, index: usize) -> bool {
        self.actions.contains_key(&index)
    }

    pub(crate) fn prune(&self, plan: &mut wings_ir::RootPlan, donors: &mut [Option<usize>]) {
        if self.actions.is_empty() {
            return;
        }
        for live in &mut plan.at {
            live.retain(|index| !self.contains(*index));
        }
        plan.capacity = plan.at.iter().map(Vec::len).max().unwrap_or_default();
        for donor in donors {
            if donor.is_some_and(|index| self.contains(index)) {
                *donor = None;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit(
        &self,
        builder: &mut FunctionBuilder<'_>,
        payloads: &mut BTreeMap<usize, Value>,
        index: usize,
        registers: &[Value],
        pointer: types::Type,
        context: Value,
        budget: BudgetVars,
        signature: SigRef,
        scratch: Value,
        exit: Block,
    ) -> Value {
        match self.actions[&index] {
            Action::Read {
                conversion,
                value,
                key,
            } => {
                let opcode = builder.ins().iconst(types::I64, i64::from(conversion));
                let name = key
                    .map(|reg| registers[reg])
                    .unwrap_or_else(|| builder.ins().iconst(types::I64, 0));
                builder.ins().store(MemFlags::new(), opcode, scratch, 0);
                builder
                    .ins()
                    .store(MemFlags::new(), registers[value], scratch, 8);
                builder.ins().store(MemFlags::new(), name, scratch, 16);
                let flags = call_heap(
                    builder,
                    pointer,
                    context,
                    budget,
                    signature,
                    wings_abi::HEAP_JSON_SCALAR,
                    scratch,
                    scratch,
                    exit,
                );
                payloads.insert(
                    index,
                    builder.ins().load(types::I64, MemFlags::new(), scratch, 8),
                );
                flags
            }
            Action::Converted(parent) => {
                payloads.insert(index, payloads[&parent]);
                registers[parent]
            }
            Action::Field { record, field: 0 } => {
                if matches!(self.actions[&record], Action::Read { key: Some(_), .. }) {
                    builder.ins().band_imm(registers[record], 1)
                } else {
                    let valid = builder.ins().icmp_imm(IntCC::Equal, registers[record], 3);
                    builder.ins().uextend(types::I64, valid)
                }
            }
            Action::Field { record, .. } => payloads[&record],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wings_abi::{RecordSchema, ValueType::*};

    #[test]
    fn only_fuse_local_projections_with_matching_nullable_schemas() {
        let nullable = |payload| RecordSchema {
            name: "optional".into(),
            fields: vec![("present".into(), Bool), ("value".into(), payload)],
        };
        let schemas = [nullable(JsonRef), nullable(Int)];
        let instruction = |ty, operation| wings_ir::Instruction { ty, operation };
        let mut function = Function {
            instructions: vec![
                instruction(JsonRef, Operation::Argument(0)),
                instruction(StringRef, Operation::Argument(1)),
                instruction(
                    RecordRef(0),
                    Operation::JsonGet {
                        schema: 0,
                        value: 0,
                        key: 1,
                    },
                ),
                instruction(JsonRef, Operation::RecordField { value: 2, field: 1 }),
                instruction(
                    RecordRef(1),
                    Operation::JsonAsInt {
                        schema: 1,
                        value: 3,
                    },
                ),
                instruction(Int, Operation::RecordField { value: 4, field: 1 }),
            ],
            state: 0,
            reply: 5,
        };
        let local = JsonScalars::analyze(&function, &schemas);
        assert!(matches!(
            local.actions[&2],
            Action::Read { key: Some(1), .. }
        ));
        assert!(matches!(local.actions[&4], Action::Converted(2)));
        let mut roots = function.root_plan();
        let mut donors = [Some(2), Some(3), Some(4), Some(0)];
        local.prune(&mut roots, &mut donors);
        assert_eq!(donors, [None, None, None, Some(0)]);
        assert!(roots.at.iter().flatten().all(|&slot| slot < 2));
        assert!(!JsonScalars::analyze(&function, &[nullable(JsonRef), nullable(Bool)]).contains(4));
        function.state = 3;
        let escaping = JsonScalars::analyze(&function, &schemas);
        assert!(!escaping.contains(2));
        assert!(matches!(
            escaping.actions[&4],
            Action::Read { key: None, .. }
        ));
        function.reply = 4;
        assert!(!JsonScalars::analyze(&function, &schemas).contains(4));
    }
}
