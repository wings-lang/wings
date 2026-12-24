use super::*;
use crate::sra::RecordAnalysis;
use std::sync::Arc;

pub(super) struct PreparedProcedure {
    pub arity: usize,
    pub name: String,
    pub source_line: Option<u32>,
    pub body: PreparedBody,
}

pub(super) struct PreparedActor {
    pub index: Option<usize>,
    pub manifest: Manifest,
    pub source_files: Vec<String>,
    pub procedures: Vec<PreparedProcedure>,
    pub callee_order: Vec<usize>,
    pub initializer: PreparedBody,
    pub handlers: Vec<PreparedBody>,
}

pub(super) struct PreparedBody {
    pub function: Function,
    pub source_line: Option<u32>,
    pub analysis: RecordAnalysis,
    pub json: json_scalar::JsonScalars,
    pub plan: wings_ir::RootPlan,
    pub reuse_donors: Vec<Option<usize>>,
    pub uses_heap: bool,
    pub leaf: bool,
    pub borrowed_parameters: Arc<[u64]>,
}

impl PreparedBody {
    fn new(
        function: Function,
        procedure: bool,
        borrowed_parameters: &Arc<[u64]>,
        records: &[wings_abi::RecordSchema],
        source_line: Option<u32>,
    ) -> Self {
        let mut analysis = RecordAnalysis::analyze(&function);
        let mut plan = analysis.plan_for_body(&function, procedure);
        let mut reuse_donors = analysis.compute_reuse_donors(&function, &plan);
        let json = json_scalar::JsonScalars::analyze(&function, records);
        json.prune(&mut plan, &mut reuse_donors);
        let uses_heap = function
            .instructions
            .iter()
            .enumerate()
            .any(|(index, instruction)| {
                !analysis.is_no_op_heap(index) && body::frame::is_heap_op(&instruction.operation)
            });
        let leaf = !function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. }));
        Self {
            function,
            source_line,
            analysis,
            json,
            plan,
            reuse_donors,
            uses_heap,
            leaf,
            borrowed_parameters: Arc::clone(borrowed_parameters),
        }
    }
}

impl PreparedActor {
    pub fn new(program: &Program, index: Option<usize>) -> Result<Self, String> {
        program.validate()?;
        let mut manifest = Manifest {
            capabilities: program.capabilities.clone(),
            records: program.records.clone(),
            list_schemas: program.list_schemas.clone(),
            map_schemas: program.map_schemas.clone(),
            format: FORMAT_VERSION,
            abi: SCALAR_ABI_VERSION,
            target: host_target()?.into(),
            process: program.name.clone(),
            state: program.state,
            init_parameters: program.init_parameters.clone(),
            init_source_parameters: program.init_source_parameters.clone(),
            handlers: program
                .handlers
                .iter()
                .map(|handler| wings_artifact::Handler {
                    name: handler.name.clone(),
                    public: handler.public,
                    source_line: handler.source_line,
                    kind: handler.kind,
                    parameters: handler.parameters.clone(),
                    source_parameters: handler.source_parameters.clone(),
                    reply: handler.reply,
                    completion: handler.completion,
                    context: handler.context.clone(),
                })
                .collect(),
            functions: Vec::new(),
            uses_heap: program.uses_heap(),
            supervisor: program.supervisor.clone(),
        };
        let mut procedures = inline::optimize_procedures(&program.functions);
        let prepare_handler = |function: &Function| {
            let mut inlined = inline::inline_small_leaf_calls(function, &procedures);
            constfold::optimize_function(&mut inlined);
            inlined
        };
        let mut initializer = prepare_handler(&program.initializer);
        let mut handlers: Vec<_> = program
            .handlers
            .iter()
            .map(|handler| prepare_handler(&handler.function))
            .collect();
        retain_called(&mut procedures, &mut initializer, &mut handlers);
        value_flow::optimize(&mut procedures, &mut initializer, &mut handlers);
        retain_called(&mut procedures, &mut initializer, &mut handlers);
        let value_flow::CallPlan {
            callee_order,
            borrowed,
        } = value_flow::CallPlan::new(&procedures);
        let prepare = |body, procedure, source_line| {
            PreparedBody::new(body, procedure, &borrowed, &program.records, source_line)
        };
        let initializer = prepare(initializer, false, None);
        let handlers = handlers
            .into_iter()
            .zip(&program.handlers)
            .map(|(body, handler)| prepare(body, false, handler.source_line))
            .collect();
        let procedures = procedures
            .into_iter()
            .map(|procedure| PreparedProcedure {
                arity: procedure.parameters.len(),
                name: procedure.name,
                source_line: procedure.source_line,
                body: prepare(procedure.function, true, procedure.source_line),
            })
            .collect::<Vec<_>>();
        manifest.functions = procedures
            .iter()
            .map(|procedure| wings_artifact::FunctionInfo {
                name: procedure.name.clone(),
                source_line: procedure.source_line,
            })
            .collect();
        manifest.encode()?;
        Ok(Self {
            index,
            manifest,
            source_files: program.source_files.clone(),
            procedures,
            callee_order,
            initializer,
            handlers,
        })
    }
}

fn retain_called(
    procedures: &mut Vec<wings_ir::Procedure>,
    initializer: &mut Function,
    handlers: &mut [Function],
) {
    fn calls(body: &Function) -> impl Iterator<Item = usize> + '_ {
        body.instructions
            .iter()
            .filter_map(|instruction| match instruction.operation {
                Operation::Call { function, .. } => Some(function),
                _ => None,
            })
    }

    let mut live = vec![false; procedures.len()];
    let mut pending: Vec<_> = calls(initializer)
        .chain(handlers.iter().flat_map(calls))
        .collect();
    while let Some(index) = pending.pop() {
        if !live[index] {
            live[index] = true;
            pending.extend(calls(&procedures[index].function));
        }
    }
    if live.iter().all(|used| *used) {
        return;
    }
    let mut indices = Vec::with_capacity(live.len());
    let mut next = 0;
    procedures.retain(|_| {
        let used = live[indices.len()];
        indices.push(next);
        next += usize::from(used);
        used
    });
    for body in std::iter::once(initializer).chain(handlers).chain(
        procedures
            .iter_mut()
            .map(|procedure| &mut procedure.function),
    ) {
        for instruction in &mut body.instructions {
            if let Operation::Call { function, .. } = &mut instruction.operation {
                *function = indices[*function];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wings_abi::ValueType;
    use wings_ir::{Instruction, Procedure};

    #[test]
    fn compaction_preserves_initializer_handler_and_recursive_calls() {
        let call = |function| Function {
            instructions: vec![Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Call {
                    function,
                    arguments: Vec::new(),
                },
            }],
            state: 0,
            reply: 0,
        };
        let mut procedures = [0, 1, 4, 3, 2]
            .into_iter()
            .enumerate()
            .map(|(index, target)| Procedure {
                name: index.to_string(),
                parameters: Vec::new(),
                result: ValueType::Int,
                function: call(target),
                source_line: None,
            })
            .collect();
        let mut initializer = call(1);
        let mut handlers = [call(4)];
        retain_called(&mut procedures, &mut initializer, &mut handlers);
        let target = |body: &Function| match body.instructions[0].operation {
            Operation::Call { function, .. } => function,
            _ => unreachable!(),
        };
        assert_eq!(procedures.len(), 3);
        assert_eq!(target(&initializer), 0);
        assert_eq!(target(&handlers[0]), 2);
        assert_eq!(target(&procedures[1].function), 2);
        assert_eq!(target(&procedures[2].function), 1);
    }
}
