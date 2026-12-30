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
    pub index: usize,
    pub options: CodegenOptions,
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
    pub optimize: bool,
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
        optimize: bool,
    ) -> Result<Self, String> {
        let (analysis, plan, reuse_donors, json) = if optimize {
            let mut analysis = RecordAnalysis::analyze(&function);
            let mut plan = analysis.plan_for_body(&function, procedure);
            let mut reuse_donors = analysis.compute_reuse_donors(&function, &plan);
            let json = json_scalar::JsonScalars::analyze(&function, records);
            json.prune(&mut plan, &mut reuse_donors);
            (analysis, plan, reuse_donors, json)
        } else {
            let analysis = RecordAnalysis::disabled(&function);
            let plan = function.root_plan();
            let reuse_donors = vec![None; function.instructions.len()];
            (
                analysis,
                plan,
                reuse_donors,
                json_scalar::JsonScalars::default(),
            )
        };
        #[cfg(any(debug_assertions, test))]
        validate_prepared_body(&function, &analysis, &plan, &reuse_donors)?;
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
        Ok(Self {
            function,
            source_line,
            optimize,
            analysis,
            json,
            plan,
            reuse_donors,
            uses_heap,
            leaf,
            borrowed_parameters: Arc::clone(borrowed_parameters),
        })
    }
}

#[cfg(any(debug_assertions, test))]
fn validate_prepared_stage(
    pass: &str,
    template: &Program,
    procedures: &[wings_ir::Procedure],
    initializer: &Function,
    handlers: &[Function],
) -> Result<(), String> {
    if handlers.len() != template.handlers.len() {
        return Err(format!(
            "IR validation failed after {pass}: handler count changed from {} to {}",
            template.handlers.len(),
            handlers.len()
        ));
    }
    let staged = Program {
        source_files: template.source_files.clone(),
        schemas: template.schemas.clone(),
        external_actors: template.external_actors.clone(),
        name: template.name.clone(),
        state: template.state,
        init_parameters: template.init_parameters.clone(),
        init_source_parameters: template.init_source_parameters.clone(),
        native: template.native.clone(),
        capabilities: template.capabilities.clone(),
        supervisor: template.supervisor.clone(),
        functions: procedures.to_vec(),
        initializer: initializer.clone(),
        handlers: template
            .handlers
            .iter()
            .zip(handlers)
            .map(|(meta, function)| wings_ir::Handler {
                name: meta.name.clone(),
                public: meta.public,
                source_line: meta.source_line,
                kind: meta.kind,
                parameters: meta.parameters.clone(),
                source_parameters: meta.source_parameters.clone(),
                reply: meta.reply,
                completion: meta.completion,
                context: meta.context.clone(),
                function: function.clone(),
            })
            .collect(),
    };
    staged
        .validate()
        .map_err(|error| format!("IR validation failed after {pass}: {error}"))
}

#[cfg(any(debug_assertions, test))]
fn validate_prepared_body(
    function: &Function,
    analysis: &RecordAnalysis,
    plan: &wings_ir::RootPlan,
    reuse_donors: &[Option<usize>],
) -> Result<(), String> {
    let len = function.instructions.len();
    if plan.at.len() != len + 1 {
        return Err(format!(
            "root plan length mismatch: expected {}, got {}",
            len + 1,
            plan.at.len()
        ));
    }
    if plan.capacity > wings_abi::MAX_SHADOW_ROOTS {
        return Err(format!(
            "root plan capacity {} exceeds {}",
            plan.capacity,
            wings_abi::MAX_SHADOW_ROOTS
        ));
    }
    for (pc, live) in plan.at.iter().enumerate() {
        if live.len() > plan.capacity {
            return Err(format!(
                "root plan at pc {pc} has {} roots exceeding capacity {}",
                live.len(),
                plan.capacity
            ));
        }
        for &reg in live {
            let Some(inst) = function.instructions.get(reg) else {
                return Err(format!(
                    "root plan at pc {pc} references out-of-bounds register {reg}"
                ));
            };
            if !inst.ty.is_reference() {
                return Err(format!(
                    "root plan at pc {pc} roots non-reference register {reg}"
                ));
            }
            if analysis.elided[reg] || analysis.forwarded[reg].is_some() {
                return Err(format!(
                    "root plan at pc {pc} roots elided or forwarded register {reg}"
                ));
            }
        }
    }
    if reuse_donors.len() != len {
        return Err(format!(
            "reuse donor table length mismatch: expected {len}, got {}",
            reuse_donors.len()
        ));
    }
    for (pc, donor) in reuse_donors.iter().enumerate() {
        let Some(donor) = *donor else { continue };
        if donor >= pc || analysis.elided[donor] {
            return Err(format!("invalid reuse donor {donor} for instruction {pc}"));
        }
        if donor == function.state
            || donor == function.reply
            || plan.at[pc].contains(&donor)
            || plan.at[pc + 1].contains(&donor)
        {
            return Err(format!(
                "reuse donor {donor} is still live at instruction {pc}"
            ));
        }
    }
    Ok(())
}

impl PreparedActor {
    pub fn new(program: &Program, index: usize, options: CodegenOptions) -> Result<Self, String> {
        program.validate()?;
        let mut manifest = Manifest {
            capabilities: program.capabilities.clone(),
            schemas: program.schemas.clone(),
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
        let optimize = options.optimization.run_midend_passes();
        let (procedures, initializer, handlers, callee_order, borrowed) = if optimize {
            let mut procedures = inline::optimize_procedures(&program.functions);
            #[cfg(any(debug_assertions, test))]
            {
                let original_handlers: Vec<Function> = program
                    .handlers
                    .iter()
                    .map(|h| h.function.clone())
                    .collect();
                validate_prepared_stage(
                    "inline::optimize_procedures",
                    program,
                    &procedures,
                    &program.initializer,
                    &original_handlers,
                )?;
            }
            let mut initializer =
                inline::inline_small_leaf_calls(&program.initializer, &procedures);
            let mut handlers: Vec<_> = program
                .handlers
                .iter()
                .map(|handler| inline::inline_small_leaf_calls(&handler.function, &procedures))
                .collect();
            #[cfg(any(debug_assertions, test))]
            validate_prepared_stage(
                "inline::inline_small_leaf_calls",
                program,
                &procedures,
                &initializer,
                &handlers,
            )?;
            constfold::optimize_function(&mut initializer);
            for handler in &mut handlers {
                constfold::optimize_function(handler);
            }
            #[cfg(any(debug_assertions, test))]
            validate_prepared_stage(
                "constfold::optimize_function",
                program,
                &procedures,
                &initializer,
                &handlers,
            )?;
            wings_ir::retain_called_procedures(&mut procedures, &mut initializer, &mut handlers)
                .expect("validated program calls");
            #[cfg(any(debug_assertions, test))]
            validate_prepared_stage(
                "retain_called_procedures (pre-value_flow)",
                program,
                &procedures,
                &initializer,
                &handlers,
            )?;
            value_flow::optimize(&mut procedures, &mut initializer, &mut handlers);
            #[cfg(any(debug_assertions, test))]
            validate_prepared_stage(
                "value_flow::optimize",
                program,
                &procedures,
                &initializer,
                &handlers,
            )?;
            wings_ir::retain_called_procedures(&mut procedures, &mut initializer, &mut handlers)
                .expect("validated program calls");
            #[cfg(any(debug_assertions, test))]
            validate_prepared_stage(
                "retain_called_procedures (post-value_flow)",
                program,
                &procedures,
                &initializer,
                &handlers,
            )?;
            let value_flow::CallPlan {
                callee_order,
                borrowed,
            } = value_flow::CallPlan::new(&procedures);
            (procedures, initializer, handlers, callee_order, borrowed)
        } else {
            let procedures = program.functions.clone();
            let initializer = program.initializer.clone();
            let handlers: Vec<_> = program
                .handlers
                .iter()
                .map(|handler| handler.function.clone())
                .collect();
            let callee_order: Vec<usize> = (0..procedures.len()).collect();
            let borrowed: Arc<[u64]> = Arc::from(vec![0u64; procedures.len()]);
            (procedures, initializer, handlers, callee_order, borrowed)
        };
        let prepare = |body, procedure, source_line| {
            PreparedBody::new(
                body,
                procedure,
                &borrowed,
                &program.schemas.records,
                source_line,
                optimize,
            )
        };
        let initializer = prepare(initializer, false, None)?;
        let handlers = handlers
            .into_iter()
            .zip(&program.handlers)
            .map(|(body, handler)| prepare(body, false, handler.source_line))
            .collect::<Result<Vec<_>, _>>()?;
        let procedures = procedures
            .into_iter()
            .map(|procedure| {
                Ok(PreparedProcedure {
                    arity: procedure.parameters.len(),
                    name: procedure.name,
                    source_line: procedure.source_line,
                    body: prepare(procedure.function, true, procedure.source_line)?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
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
            options,
            manifest,
            source_files: program.source_files.clone(),
            procedures,
            callee_order,
            initializer,
            handlers,
        })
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
        wings_ir::retain_called_procedures(&mut procedures, &mut initializer, &mut handlers)
            .unwrap();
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

    fn simple_program_with_helper() -> Program {
        let inst = |ty, operation| Instruction {
            ty,
            source: None,
            operation,
        };
        Program {
            source_files: Vec::new(),
            schemas: wings_abi::TypeSchemas::default(),
            external_actors: Vec::new(),
            name: "PassCheck".into(),
            state: ValueType::Int,
            init_parameters: Vec::new(),
            init_source_parameters: None,
            native: Vec::new(),
            capabilities: Vec::new(),
            supervisor: None,
            functions: vec![Procedure {
                name: "helper".into(),
                parameters: vec![("x".into(), ValueType::Int)],
                result: ValueType::Int,
                source_line: None,
                function: Function {
                    instructions: vec![
                        inst(ValueType::Int, Operation::Argument(0)),
                        inst(ValueType::Int, Operation::Constant(1)),
                        inst(ValueType::Int, Operation::Binary(Operator::Add, 0, 1)),
                        inst(ValueType::Unit, Operation::Constant(0)),
                    ],
                    state: 3,
                    reply: 2,
                },
            }],
            initializer: Function {
                instructions: vec![
                    inst(ValueType::Int, Operation::Constant(0)),
                    inst(ValueType::Unit, Operation::Constant(0)),
                ],
                state: 0,
                reply: 1,
            },
            handlers: vec![wings_ir::Handler {
                name: "run".into(),
                public: true,
                source_line: None,
                kind: wings_abi::HandlerKind::Request,
                parameters: vec![("v".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: Vec::new(),
                completion: None,
                function: Function {
                    instructions: vec![
                        inst(ValueType::Int, Operation::State),
                        inst(ValueType::Int, Operation::Argument(0)),
                        inst(
                            ValueType::Int,
                            Operation::Call {
                                function: 0,
                                arguments: vec![1],
                            },
                        ),
                    ],
                    state: 0,
                    reply: 2,
                },
            }],
        }
    }

    #[test]
    fn stage_validator_pinpoints_corrupted_pass_output() {
        let program = simple_program_with_helper();
        let bad_handler = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    source: None,
                    operation: Operation::State,
                },
                Instruction {
                    ty: ValueType::Bool,
                    source: None,
                    operation: Operation::Constant(1),
                },
            ],
            state: 0,
            reply: 1,
        };
        let err = validate_prepared_stage(
            "synthetic_pass",
            &program,
            &program.functions,
            &program.initializer,
            &[bad_handler],
        )
        .unwrap_err();
        assert!(
            err.contains("IR validation failed after synthetic_pass"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn body_validator_rejects_live_reuse_donor_and_elided_root() {
        let inst = |ty, operation| Instruction {
            ty,
            source: None,
            operation,
        };
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(7)),
                inst(ValueType::StringRef, Operation::StringLiteral("a".into())),
                inst(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        };
        let analysis = RecordAnalysis::disabled(&function);
        let plan = function.root_plan();
        // Donor 1 is live as reply -> must be rejected.
        let err = validate_prepared_body(&function, &analysis, &plan, &[None, None, Some(1)])
            .unwrap_err();
        assert!(err.contains("still live"), "unexpected error: {err}");

        // Non-reference register 0 placed into root plan -> must be rejected.
        let mut bad_plan = plan;
        bad_plan.at[1].push(0);
        bad_plan.capacity = bad_plan.capacity.max(bad_plan.at[1].len());
        let err = validate_prepared_body(&function, &analysis, &bad_plan, &[None, None, None])
            .unwrap_err();
        assert!(err.contains("non-reference"), "unexpected error: {err}");
    }

    #[test]
    fn unoptimized_prepare_preserves_midend_calls_and_compiles_at_o0_and_o3() {
        let program = simple_program_with_helper();
        let unopt = PreparedActor::new(&program, 0, CodegenOptions::unoptimized()).unwrap();
        assert_eq!(unopt.procedures.len(), 1);
        assert!(
            unopt.handlers[0]
                .function
                .instructions
                .iter()
                .any(|inst| matches!(inst.operation, Operation::Call { .. })),
            "unoptimized mode must preserve leaf calls without inlining"
        );
        let full = PreparedActor::new(&program, 0, CodegenOptions::full()).unwrap();
        assert!(
            full.procedures.is_empty(),
            "optimized mode should inline and prune the leaf helper"
        );

        let o0 = compile_single_with_options(
            &program,
            MAX_SCALAR_FRAME_BYTES,
            CodegenOptions::unoptimized(),
        )
        .unwrap();
        let o3 =
            compile_single_with_options(&program, MAX_SCALAR_FRAME_BYTES, CodegenOptions::full())
                .unwrap();
        assert!(!o0.object().is_empty() && !o3.object().is_empty());

        // Direct metadata must be zeroed in unoptimized artifacts and populated in full artifacts.
        let (o0_off, _) =
            wings_artifact::find_rodata_symbol_file_range(o0.object(), &direct_meta_symbol(0))
                .unwrap();
        let o0_steps = u64::from_le_bytes(o0.object()[o0_off..o0_off + 8].try_into().unwrap());
        assert_eq!(o0_steps, 0);

        let (o3_off, _) =
            wings_artifact::find_rodata_symbol_file_range(o3.object(), &direct_meta_symbol(0))
                .unwrap();
        let o3_steps = u64::from_le_bytes(o3.object()[o3_off..o3_off + 8].try_into().unwrap());
        assert!(o3_steps > 0);
    }
}
