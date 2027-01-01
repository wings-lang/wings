use super::*;
use crate::lower::actors::dispatch::DispatchTable;

pub(super) fn source_file_table(analysis: &Analysis) -> (Vec<String>, HashMap<SourceId, u32>) {
    let mut entries: Vec<(SourceId, String)> = analysis
        .source_files
        .iter()
        .map(|(source, path)| (*source, path.clone()))
        .collect();
    entries.sort_by_key(|(source, _)| source.0);
    let mut paths = Vec::with_capacity(entries.len());
    let mut ids = HashMap::new();
    for (source, path) in entries {
        ids.insert(source, paths.len() as u32);
        paths.push(path);
    }
    (paths, ids)
}

#[derive(Default)]
pub(super) enum StateLayout {
    #[default]
    None,
    Fixed(Register),
    Single(String),
    Multi {
        schema: u16,
        fields: Vec<String>,
        initial_regs: Vec<Register>,
        raw_state: Register,
    },
}

pub(super) struct LoopContext {
    pub(super) carried_keys: Vec<String>,
    pub(super) empty_dummy: Option<Register>,
    pub(super) shadow_depth: usize,
    pub(super) label: Option<String>,
}

pub(super) type MapTypeTable = HashMap<(SourceId, Span), (Type, Type)>;
pub(super) type ServiceInjectionTable = HashMap<(SourceId, Span), (String, String)>;
pub(super) type OptionalServiceInjectionSet = std::collections::HashSet<(SourceId, Span)>;
pub(super) type ActorInitParamTable = HashMap<String, Vec<Type>>;

#[derive(Default)]
pub(super) struct Lowerer<'program> {
    pub(super) source: SourceId,
    pub(super) actor_name: &'program str,
    pub(super) mock_host: Option<&'program str>,
    pub(super) reject_host: Option<&'program str>,
    pub(super) external_actors: &'program [ExternalActor],
    pub(super) target_actors: Option<&'program HashMap<(SourceId, Span), String>>,
    pub(super) target_services: Option<&'program HashMap<(SourceId, Span), String>>,
    pub(super) service_injections: Option<&'program ServiceInjectionTable>,
    pub(super) optional_service_injections: Option<&'program OptionalServiceInjectionSet>,
    pub(super) actor_init_sema_types: Option<&'program ActorInitParamTable>,
    pub(super) service_plan: Option<&'program crate::lower::actors::services::ServicePlan>,
    pub(super) optional_expr_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    pub(super) list_elem_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    pub(super) map_types: Option<&'program MapTypeTable>,
    pub(super) const_values: Option<&'program HashMap<String, wings_sema::ConstValue>>,
    pub(super) opaque_types: Option<&'program std::collections::HashSet<String>>,
    pub(super) reply_inner_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    pub(super) reply_expr_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    pub(super) handle_cancel_kinds: Option<&'program HashMap<(SourceId, Span), u8>>,
    pub(super) schemas: wings_abi::TypeSchemas,
    pub(super) opt_schemas: Vec<(ValueType, u16)>,
    pub(super) init_param_types: Vec<ValueType>,
    pub(super) enums: Option<&'program HashMap<String, EnumLayout>>,
    pub(super) bindings: BTreeMap<String, Register>,
    pub(super) shadow_scopes: Vec<BTreeMap<String, Option<Register>>>,
    pub(super) instructions: Vec<Instruction>,
    pub(super) functions: HashMap<&'program str, (usize, ValueType, Vec<ValueType>)>,
    pub(super) expression_depth: usize,
    pub(super) handlers: HashMap<&'program str, usize>,
    pub(super) temp_counter: usize,
    pub(super) diverging: std::collections::HashSet<Register>,
    pub(super) diverging_branch_inputs: HashMap<Register, (Register, Register)>,
    pub(super) null_regs: std::collections::HashSet<Register>,
    pub(super) expected_map_type: Option<ValueType>,
    pub(super) return_reply_ty: Option<ValueType>,
    pub(super) state_layout: StateLayout,
    pub(super) loop_stack: Vec<LoopContext>,
    pub(super) dispatches: Option<&'program DispatchTable>,
    pub(super) function_bindings: HashMap<Register, String>,
    pub(super) source_lines: Option<&'program [usize]>,
    pub(super) source_file: Option<u32>,
    pub(super) current_offset: Option<usize>,
}

impl<'program> Lowerer<'program> {
    pub(super) fn fresh_temp(&mut self, prefix: &str) -> String {
        let id = self.temp_counter;
        self.temp_counter += 1;
        format!("${prefix}_{id}")
    }

    pub(super) fn push(&mut self, ty: ValueType, operation: Operation) -> Result<Register, String> {
        if self.instructions.len() >= MAX_OPERATIONS {
            return Err("single-actor build exceeds 4096 operations per entry".into());
        }
        let register = self.instructions.len();
        let source = self
            .current_offset
            .zip(self.source_lines)
            .and_then(|(offset, lines)| {
                let line = lines.partition_point(|start| *start <= offset);
                u32::try_from(line)
                    .ok()
                    .filter(|line| *line > 0)
                    .zip(self.source_file)
                    .map(|(line, file)| SourceLocation { file, line })
            });
        self.instructions.push(Instruction {
            ty,
            operation,
            source,
        });
        Ok(register)
    }

    pub(super) fn attach_source(
        &mut self,
        analysis: &'program Analysis,
        source: SourceId,
        files: &HashMap<SourceId, u32>,
    ) {
        self.source_lines = analysis.source_lines.get(&source).map(Vec::as_slice);
        self.source_file = files.get(&source).copied();
    }

    pub(super) fn pop_shadow_scope(&mut self) {
        if let Some(scope) = self.shadow_scopes.pop() {
            for (name, previous) in scope {
                match previous {
                    Some(reg) => {
                        self.bindings.insert(name, reg);
                    }
                    None => {
                        self.bindings.remove(&name);
                    }
                }
            }
        }
    }
}
