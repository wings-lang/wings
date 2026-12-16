use super::*;
use crate::sra::RecordAnalysis;

pub(super) struct PreparedActor {
    pub index: Option<usize>,
    pub manifest: Manifest,
    pub procedures: Vec<(usize, PreparedBody)>,
    pub initializer: PreparedBody,
    pub handlers: Vec<PreparedBody>,
}

pub(super) struct PreparedBody {
    pub function: Function,
    pub analysis: RecordAnalysis,
    pub plan: wings_ir::RootPlan,
    pub reuse_donors: Vec<Option<usize>>,
    pub uses_heap: bool,
    pub leaf: bool,
}

impl PreparedBody {
    fn new(function: Function, procedure: bool) -> Self {
        let mut analysis = RecordAnalysis::analyze(&function);
        let plan = analysis.plan_for_body(&function, procedure);
        let reuse_donors = analysis.compute_reuse_donors(&function, &plan);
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
            analysis,
            plan,
            reuse_donors,
            uses_heap,
            leaf,
        }
    }
}

impl PreparedActor {
    pub fn new(program: &Program, index: Option<usize>) -> Result<Self, String> {
        program.validate()?;
        let manifest = Manifest {
            capabilities: program.capabilities.clone(),
            records: program.records.clone(),
            list_schemas: program.list_schemas.clone(),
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
                    kind: handler.kind,
                    parameters: handler.parameters.clone(),
                    source_parameters: handler.source_parameters.clone(),
                    reply: handler.reply,
                    completion: handler.completion,
                    context: handler.context.clone(),
                })
                .collect(),
            uses_heap: program.uses_heap(),
            supervisor: program.supervisor.clone(),
        };
        manifest.encode()?;
        let procedures = inline::optimize_procedures(&program.functions);
        let prepare_handler = |function: &Function| {
            let mut inlined = inline::inline_small_leaf_calls(function, &procedures);
            constfold::optimize_function(&mut inlined);
            PreparedBody::new(inlined, false)
        };
        let initializer = prepare_handler(&program.initializer);
        let handlers = program
            .handlers
            .iter()
            .map(|handler| prepare_handler(&handler.function))
            .collect();
        let procedures = procedures
            .into_iter()
            .map(|procedure| {
                (
                    procedure.parameters.len(),
                    PreparedBody::new(procedure.function, true),
                )
            })
            .collect();
        Ok(Self {
            index,
            manifest,
            procedures,
            initializer,
            handlers,
        })
    }
}
