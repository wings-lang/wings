//! LLVM native code generator for `wings-ir` actor programs: safepoints,
//! precise shadow-stack GC root liveness, and module/bundle object emission.

use std::fs;
use std::path::Path;

use crate::llvm::module::ObjectBuffer;
use crate::llvm::{
    AbiParam, Block, DataDescription, DataId, FloatCC, FrameFeedback, FramePolicy, FuncId,
    FunctionBuilder, FunctionBuilderContext, IntCC, Linkage, MemFlags, Module, ObjectModule,
    SigRef, StackSlotData, Value, types,
};
use wings_abi::{
    HEAP_COLLECT, HEAP_EMPTY_INTS, HEAP_HEAD_INT, HEAP_HEAD_REF, HEAP_IS_EMPTY_INTS,
    HEAP_PREPEND_INT, HEAP_PREPEND_REF, HEAP_TAIL_INTS, HEAP_TAIL_REFS, SCALAR_ABI_VERSION,
    STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED, STATUS_DIVISION_BY_ZERO, STATUS_INVALID_CONTROL,
    STATUS_OVERFLOW, STATUS_STACK_EXHAUSTED, ScalarContext, ShadowFrame, host_target,
};
use wings_artifact::{
    ArtifactManifest, FORMAT_VERSION, MANIFEST_FILE, Manifest, direct_handler_symbol,
    direct_meta_symbol, handler_symbol, initializer_symbol, library_name, resolve_bundle_entry,
    resolve_bundle_exports,
};
use wings_ir::{Comparison, Function, Operation, Operator, Program};

mod body;
mod constfold;
mod direct;
mod emit;
mod frame_patch;
mod inline;
mod json_scalar;
mod llvm;
mod prepare;
mod sra;
mod value_flow;

use body::{BodyKind, compile_body};
use direct::{DirectSummary, summarize_direct_function};
use emit::fail_if;
use frame_patch::{ActorMetaPlan, HandlerMetaTarget, patch_direct_meta};
use prepare::{PreparedActor, PreparedBody};

pub const MAX_SCALAR_FRAME_BYTES: u32 = 64 * 1024;
const ENTRY_STACK_MARGIN: u32 = 4 * 1024;
const EFFECT_RESULT_OFFSET: i32 = std::mem::size_of::<wings_abi::EffectRequest>() as i32;
const EFFECT_ARGUMENT_OFFSET: i32 = EFFECT_RESULT_OFFSET + 8;

/// Native object bytes and encoded `manifest.json` emitted by the LLVM backend
/// without exposing LLVM-owned buffer types to callers.
pub struct CompiledArtifact {
    object: ObjectBuffer,
    manifest: Vec<u8>,
}

impl CompiledArtifact {
    pub fn object(&self) -> &[u8] {
        self.object.as_ref()
    }

    pub fn manifest(&self) -> &[u8] {
        &self.manifest
    }
}

pub fn build(program: &Program, directory: &Path) -> Result<(), String> {
    build_with_frame_limit(program, directory, MAX_SCALAR_FRAME_BYTES)
}

#[derive(Default)]
pub struct BundleOptions<'app> {
    pub http_route: Option<&'app str>,
    pub rpc: Option<&'app [String]>,
    pub start: Option<&'app str>,
    pub exports: &'app [(String, String)],
    pub pid_replies: Vec<(&'app str, &'app str, &'app str)>,
}

pub fn compile_single(program: &Program, max_frame_bytes: u32) -> Result<CompiledArtifact, String> {
    if max_frame_bytes == 0 || max_frame_bytes > MAX_SCALAR_FRAME_BYTES {
        return Err("scalar frame limit must be within 1..=65536 bytes".into());
    }
    let actor = PreparedActor::new(program, 0)?;
    let object = compile_with_frame_feedback(
        std::slice::from_ref(&actor),
        max_frame_bytes,
        ENTRY_STACK_MARGIN,
    )?;
    let manifest = ArtifactManifest::single(actor.manifest).encode()?;
    Ok(CompiledArtifact { object, manifest })
}

pub fn compile_app(
    programs: &[Program],
    options: BundleOptions<'_>,
) -> Result<CompiledArtifact, String> {
    let start = options.start;
    if programs.is_empty() || programs.len() > wings_artifact::MAX_BUNDLE_ACTORS {
        return Err("application bundle requires 1..=32 actors".into());
    }
    let actors = programs
        .iter()
        .enumerate()
        .map(|(index, program)| PreparedActor::new(program, index))
        .collect::<Result<Vec<_>, _>>()?;
    let object = compile_with_frame_feedback(&actors, MAX_SCALAR_FRAME_BYTES, ENTRY_STACK_MARGIN)?;
    let manifests: Vec<_> = actors.into_iter().map(|actor| actor.manifest).collect();
    let entry = resolve_bundle_entry(manifests.iter().map(|m| m.process.as_str()), start)
        .map(str::to_owned)
        .ok_or_else(|| "start actor not found in application bundle".to_string())?;
    let exports = resolve_bundle_exports(options.exports, Some(entry.as_str()));
    let pid_targets = options
        .pid_replies
        .into_iter()
        .filter(|(owner, _, _)| *owner == entry)
        .map(|(_, handler, target)| (handler.to_owned(), target.to_owned()))
        .collect();
    let mut bundle = ArtifactManifest {
        http_route: None,
        rpc: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target()?.into(),
        entry,
        exports,
        pid_targets: Some(pid_targets),
        actors: manifests,
    };
    if let Some(rpc) = options.rpc {
        bundle.rpc = Some(bundle.compile_rpc(rpc)?);
    }
    if let Some(route) = options.http_route {
        bundle.http_route = Some(bundle.compile_route(route)?);
    }
    Ok(CompiledArtifact {
        object,
        manifest: bundle.encode()?,
    })
}

pub fn build_app(
    programs: &[Program],
    directory: &Path,
    options: Option<BundleOptions<'_>>,
) -> Result<(), String> {
    let artifact = compile_app(programs, options.unwrap_or_default())?;
    write_artifact_files(&artifact, directory, "create new bundle directory")
}

pub fn build_with_frame_limit(
    program: &Program,
    directory: &Path,
    max_frame_bytes: u32,
) -> Result<(), String> {
    let artifact = compile_single(program, max_frame_bytes)?;
    write_artifact_files(&artifact, directory, "create new artifact directory")
}

fn write_artifact_files(
    artifact: &CompiledArtifact,
    directory: &Path,
    create_error: &str,
) -> Result<(), String> {
    fs::create_dir(directory).map_err(|error| format!("{create_error}: {error}"))?;
    let write_inner = (|| -> Result<(), String> {
        fs::write(directory.join(library_name()), artifact.object())
            .map_err(|error| error.to_string())?;
        fs::write(directory.join(MANIFEST_FILE), artifact.manifest())
            .map_err(|error| error.to_string())?;
        Ok(())
    })();
    if write_inner.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    write_inner
}

type LiteralPool = std::collections::HashMap<Vec<u8>, DataId>;

/// LLVM cannot report the final frame until register allocation and prologue
/// insertion. Emit once, validate PEI-final frame limits, and backfill the
/// read-only stack-threshold table and `direct_meta` directly in `.rodata`
/// whenever no inline leaf exceeded the 4 KiB eligibility margin; only retry
/// compilation when inline rejections change the emitted function set.
fn compile_with_frame_feedback(
    actors: &[PreparedActor],
    max_frame_bytes: u32,
    inline_frame_bytes: u32,
) -> Result<ObjectBuffer, String> {
    const MAX_FRAME_PASSES: usize = 12;

    let mut feedback = FrameFeedback::default();
    for pass in 0..MAX_FRAME_PASSES {
        let mut module = ObjectModule::new(feedback.clone())?;
        if let Some(source_files) = actors
            .iter()
            .map(|actor| &actor.source_files)
            .find(|files| !files.is_empty())
        {
            module.enable_debug_info(source_files)?;
        }
        let mut literal_pool = LiteralPool::new();
        let mut meta_plans = Vec::with_capacity(actors.len());
        for actor in actors {
            let plan = compile_actor_into_module(
                &mut module,
                actor,
                max_frame_bytes,
                inline_frame_bytes,
                &mut literal_pool,
            )?;
            meta_plans.push(plan);
        }
        let mut emission = module.finish().emit()?;
        if !emission.needs_retry {
            patch_direct_meta(
                actors,
                &meta_plans,
                &emission.frames,
                emission.bytes.as_mut_slice(),
            )?;
            return Ok(emission.bytes);
        }
        if pass + 1 == MAX_FRAME_PASSES {
            return Err("LLVM scalar stack frames did not stabilize".into());
        }
        feedback.hints = emission.frames;
        feedback.inline_rejections.extend(emission.rejected_inline);
    }
    unreachable!("frame feedback loop exits on the final pass")
}

fn compile_actor_into_module(
    module: &mut ObjectModule,
    actor: &PreparedActor,
    max_frame_bytes: u32,
    inline_frame_bytes: u32,
    literal_pool: &mut LiteralPool,
) -> Result<ActorMetaPlan, String> {
    let actor_index = actor.index;
    let proc_symbol = |idx: usize| format!("wings_actor_{actor_index}_fn_{idx}");
    let init_symbol = initializer_symbol(actor_index);
    let meta_symbol = direct_meta_symbol(actor_index);
    let mut procedures = Vec::with_capacity(actor.procedures.len());
    let mut proc_body_symbols = Vec::with_capacity(actor.procedures.len());
    for (index, procedure) in actor.procedures.iter().enumerate() {
        let mut proc_sig = module.make_signature();
        proc_sig.managed_context = true;
        proc_sig.params = vec![AbiParam::new(types::I64); procedure.arity];
        proc_sig.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
        let func_id = module
            .declare_function(&proc_symbol(index), Linkage::Local, &proc_sig)
            .map_err(|error| error.to_string())?;
        procedures.push(func_id);
        proc_body_symbols.push(format!("{}_body", proc_symbol(index)));
    }
    let mut procedure_frames = Vec::with_capacity(procedures.len());
    for (index, procedure) in actor.procedures.iter().enumerate() {
        let (_, entry_frame) = compile_procedure(
            module,
            &proc_symbol(index),
            &procedure.body,
            ProcedureSpec {
                index,
                arity: procedure.arity,
                declared_id: procedures[index],
                max_frame_bytes,
            },
            &mut body::BodyContext {
                procedures: &procedures,
                literal_pool,
                fault_frame: actor.handlers.len() as u32 + 1 + index as u32,
            },
        )?;
        procedure_frames.push(entry_frame);
    }
    let mut procedure_summaries = vec![DirectSummary::default(); procedures.len()];
    for &index in &actor.callee_order {
        let procedure = &actor.procedures[index].body;
        procedure_summaries[index] = summarize_direct_function(
            &procedure.function,
            procedure_frames[index],
            &procedure_summaries,
            &procedure.analysis,
        );
    }
    compile_function(
        module,
        &init_symbol,
        &actor.initializer,
        HandlerSpec {
            max_frame_bytes,
            inline_frame_bytes,
            linkage: Linkage::Export,
            declared_id: None,
        },
        &mut body::BodyContext {
            procedures: &procedures,
            literal_pool,
            fault_frame: actor.handlers.len() as u32,
        },
    )?;
    let mut direct_meta_bytes = Vec::with_capacity(actor.handlers.len() * 16);
    let mut handler_targets = Vec::with_capacity(actor.handlers.len());
    for (index, handler) in actor.handlers.iter().enumerate() {
        let h_sym = handler_symbol(actor_index, index);
        let (_, entry_frame, entry_symbol) = compile_function(
            module,
            &h_sym,
            handler,
            HandlerSpec {
                max_frame_bytes,
                inline_frame_bytes,
                linkage: Linkage::Export,
                declared_id: None,
            },
            &mut body::BodyContext {
                procedures: &procedures,
                literal_pool,
                fault_frame: index as u32,
            },
        )?;
        let d_sym = direct_handler_symbol(actor_index, index);
        let preview = summarize_direct_function(
            &handler.function,
            entry_frame,
            &procedure_summaries,
            &handler.analysis,
        );
        // Stack metadata can disable the fast path, but must not remove the
        // symbol on the next pass: absent frame hints would otherwise make
        // emission alternate forever around the 32 KiB eligibility cutoff.
        let emit_direct = preview.eligible && !preview.uses_heap && !preview.uses_inline_effects;
        let direct_id = if emit_direct {
            direct::try_compile_direct_scalar(module, &d_sym, &handler.function, &handler.analysis)?
        } else {
            None
        };
        handler_targets.push(HandlerMetaTarget {
            entry_symbol,
            direct_symbol: direct_id.is_some().then_some(d_sym),
        });
        let summary_frame = direct_id
            .and_then(|identifier| identifier.frame_hint)
            .unwrap_or(entry_frame);
        let summary = summarize_direct_function(
            &handler.function,
            summary_frame,
            &procedure_summaries,
            &handler.analysis,
        );
        let (word0, word1) = summary.encode();
        direct_meta_bytes.extend_from_slice(&word0.to_ne_bytes());
        direct_meta_bytes.extend_from_slice(&word1.to_ne_bytes());
    }
    let meta_id = module
        .declare_data(&meta_symbol, Linkage::Export, false, false)
        .map_err(|error| error.to_string())?;
    let mut meta_data = DataDescription::new();
    meta_data.define(if direct_meta_bytes.is_empty() {
        vec![0u8; 16].into_boxed_slice()
    } else {
        direct_meta_bytes.into_boxed_slice()
    });
    meta_data.set_align(8);
    module
        .define_data(meta_id, &meta_data)
        .map_err(|error| error.to_string())?;
    Ok(ActorMetaPlan {
        actor_index,
        proc_body_symbols,
        handlers: handler_targets,
    })
}

struct ProcedureSpec {
    index: usize,
    arity: usize,
    declared_id: FuncId,
    max_frame_bytes: u32,
}

struct HandlerSpec {
    max_frame_bytes: u32,
    inline_frame_bytes: u32,
    linkage: Linkage,
    declared_id: Option<FuncId>,
}

fn compile_procedure(
    module: &mut ObjectModule,
    name: &str,
    function: &PreparedBody,
    spec: ProcedureSpec,
    body_ctx: &mut body::BodyContext<'_>,
) -> Result<(FuncId, u32), String> {
    let ProcedureSpec {
        index: proc_index,
        arity,
        declared_id,
        max_frame_bytes,
    } = spec;
    let (body, frame_bytes) = compile_body(
        module,
        name,
        function,
        BodyKind::Procedure {
            index: proc_index,
            arity,
        },
        max_frame_bytes,
        body_ctx,
    )?;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    context.func.signature.managed_context = true;
    context.func.signature.params = vec![AbiParam::new(types::I64); arity];
    context.func.signature.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
    let body = module.declare_func_in_func(body, &mut context.func);
    let mut builder_context = FunctionBuilderContext::new();
    context.func.identifier = Some(declared_id);
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let mut parameters = builder.block_params(entry).to_vec();
    let context_ptr = builder.context_parameter(pointer_type);
    parameters.truncate(arity);
    let fail_stack = builder.create_block();
    builder.set_cold_block(fail_stack);
    let (threshold_global, threshold_offset) = module.alloc_frame_probe(body, ENTRY_STACK_MARGIN);
    let required_bytes = builder
        .ins()
        .load_volatile_u64(threshold_global, threshold_offset);
    body::frame::emit_entry_stack_check(
        &mut builder,
        pointer_type,
        context_ptr,
        required_bytes,
        fail_stack,
    );
    builder.ins().return_call(body, &parameters);

    builder.switch_to_block(fail_stack);
    let exhausted = builder
        .ins()
        .iconst(types::I32, i64::from(STATUS_STACK_EXHAUSTED));
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().return_(&[exhausted, zero]);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(declared_id, &mut context)
        .map_err(|error| error.to_string())?;
    module.require_frame(
        declared_id,
        &format!("{name} entry"),
        ENTRY_STACK_MARGIN,
        FramePolicy::Reject,
    );
    module.clear_context(&mut context);
    Ok((declared_id, frame_bytes + ENTRY_STACK_MARGIN))
}

fn compile_function(
    module: &mut ObjectModule,
    name: &str,
    prepared: &PreparedBody,
    spec: HandlerSpec,
    body_ctx: &mut body::BodyContext<'_>,
) -> Result<(FuncId, u32, String), String> {
    let HandlerSpec {
        max_frame_bytes,
        inline_frame_bytes,
        linkage,
        declared_id,
    } = spec;
    let is_leaf_handler = prepared.leaf;
    if is_leaf_handler
        && max_frame_bytes >= inline_frame_bytes
        && prepared.function.instructions.len() <= 256
        && let Some((identifier, frame_bytes)) = body::try_compile_inline_body(
            module,
            name,
            prepared,
            BodyKind::InlineLeafHandler {
                linkage,
                declared_id,
            },
            inline_frame_bytes,
            body_ctx,
        )?
    {
        return Ok((
            identifier,
            frame_bytes + ENTRY_STACK_MARGIN,
            name.to_owned(),
        ));
    }
    let (body, frame_bytes) = compile_body(
        module,
        name,
        prepared,
        if is_leaf_handler {
            BodyKind::LeafHandler
        } else {
            BodyKind::Handler
        },
        max_frame_bytes,
        body_ctx,
    )?;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    context.func.signature.params = vec![
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
    ];
    context.func.signature.returns = vec![AbiParam::new(types::I32)];
    let identifier = match declared_id {
        Some(id) => id,
        None => module
            .declare_function(name, linkage, &context.func.signature)
            .map_err(|error| error.to_string())?,
    };
    let body = module.declare_func_in_func(body, &mut context.func);
    let mut builder_context = FunctionBuilderContext::new();
    context.func.identifier = Some(identifier);
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let parameters = builder.block_params(entry).to_vec();
    let fail_stack = builder.create_block();
    builder.set_cold_block(fail_stack);
    let (threshold_global, threshold_offset) = module.alloc_frame_probe(body, ENTRY_STACK_MARGIN);
    let required_bytes = builder
        .ins()
        .load_volatile_u64(threshold_global, threshold_offset);
    body::frame::emit_entry_stack_check(
        &mut builder,
        pointer_type,
        parameters[5],
        required_bytes,
        fail_stack,
    );
    builder.ins().return_call(
        body,
        &[
            parameters[0],
            parameters[1],
            parameters[2],
            parameters[3],
            parameters[4],
        ],
    );

    builder.switch_to_block(fail_stack);
    let exhausted = builder
        .ins()
        .iconst(types::I32, i64::from(STATUS_STACK_EXHAUSTED));
    builder.ins().return_(&[exhausted]);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(identifier, &mut context)
        .map_err(|error| error.to_string())?;
    module.require_frame(
        identifier,
        &format!("{name} entry"),
        ENTRY_STACK_MARGIN,
        FramePolicy::Reject,
    );
    module.clear_context(&mut context);
    Ok((
        identifier,
        frame_bytes + ENTRY_STACK_MARGIN,
        format!("{name}_body"),
    ))
}

#[cfg(test)]
mod frame_feedback_tests {
    use super::*;
    use wings_abi::ValueType;
    use wings_ir::{Handler, Instruction, Operation};

    fn instruction(ty: ValueType, operation: Operation) -> Instruction {
        Instruction {
            ty,
            operation,
            source: None,
        }
    }

    #[test]
    fn rejected_inline_leaf_stays_on_wrapper_and_body_path() {
        let mut instructions = vec![
            instruction(ValueType::Int, Operation::State),
            instruction(ValueType::Int, Operation::Argument(0)),
        ];
        let mut live = Vec::new();
        for value in 0..80 {
            let constant = instructions.len();
            instructions.push(instruction(ValueType::Int, Operation::Constant(value)));
            live.push(instructions.len());
            instructions.push(instruction(
                ValueType::Int,
                Operation::Binary(Operator::Add, 1, constant),
            ));
        }
        let mut total = live[0];
        for register in live.into_iter().skip(1) {
            let next = instructions.len();
            instructions.push(instruction(
                ValueType::Int,
                Operation::Binary(Operator::Add, total, register),
            ));
            total = next;
        }

        let program = Program {
            source_files: Vec::new(),
            schemas: wings_abi::TypeSchemas::default(),
            external_actors: Vec::new(),
            name: "FrameFeedback".into(),
            state: ValueType::Int,
            init_parameters: Vec::new(),
            init_source_parameters: None,
            native: vec![],
            capabilities: vec![],
            supervisor: None,
            functions: Vec::new(),
            initializer: Function {
                instructions: vec![
                    instruction(ValueType::Int, Operation::Constant(0)),
                    instruction(ValueType::Unit, Operation::Constant(0)),
                ],
                state: 0,
                reply: 1,
            },
            handlers: vec![Handler {
                name: "Add".into(),
                public: true,
                source_line: None,
                kind: wings_abi::HandlerKind::Request,
                parameters: vec![("delta".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: Vec::new(),
                completion: None,
                function: Function {
                    instructions,
                    state: 0,
                    reply: total,
                },
            }],
        };

        let actor = PreparedActor::new(&program, 0).unwrap();
        let object = compile_with_frame_feedback(&[actor], MAX_SCALAR_FRAME_BYTES, 128)
            .expect("inline rejection should converge to a wrapper");
        let body_symbol = b"wings_actor_0_handler_0_body";
        assert!(
            object
                .as_ref()
                .windows(body_symbol.len())
                .any(|window| window == body_symbol)
        );
    }

    #[test]
    fn single_pass_backfills_readonly_frame_thresholds_and_direct_meta() {
        let program = Program {
            source_files: Vec::new(),
            schemas: wings_abi::TypeSchemas::default(),
            external_actors: Vec::new(),
            name: "SinglePass".into(),
            state: ValueType::Int,
            init_parameters: Vec::new(),
            init_source_parameters: None,
            native: vec![],
            capabilities: vec![],
            supervisor: None,
            functions: Vec::new(),
            initializer: Function {
                instructions: vec![
                    instruction(ValueType::Int, Operation::Constant(0)),
                    instruction(ValueType::Unit, Operation::Constant(0)),
                ],
                state: 0,
                reply: 1,
            },
            handlers: vec![Handler {
                name: "Inc".into(),
                public: true,
                source_line: None,
                kind: wings_abi::HandlerKind::Request,
                parameters: vec![("delta".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: Vec::new(),
                completion: None,
                function: Function {
                    instructions: vec![
                        instruction(ValueType::Int, Operation::State),
                        instruction(ValueType::Int, Operation::Argument(0)),
                        instruction(ValueType::Int, Operation::Binary(Operator::Add, 0, 1)),
                    ],
                    state: 2,
                    reply: 2,
                },
            }],
        };

        let actor = PreparedActor::new(&program, 0).unwrap();
        let object =
            compile_with_frame_feedback(&[actor], MAX_SCALAR_FRAME_BYTES, ENTRY_STACK_MARGIN)
                .unwrap();
        let bytes = object.as_ref();

        // Read-only threshold table must be backfilled with >= ENTRY_STACK_MARGIN.
        let (thresh_off, thresh_avail) =
            wings_artifact::find_rodata_symbol_file_range(bytes, "wings_frame_thresholds").unwrap();
        assert!(thresh_avail >= 16);
        let init_thresh = u64::from_le_bytes(bytes[thresh_off..thresh_off + 8].try_into().unwrap());
        let handler_thresh =
            u64::from_le_bytes(bytes[thresh_off + 8..thresh_off + 16].try_into().unwrap());
        assert!(init_thresh >= u64::from(ENTRY_STACK_MARGIN));
        assert!(handler_thresh >= u64::from(ENTRY_STACK_MARGIN));

        // Direct metadata must be backfilled with non-zero base_steps for the pure scalar handler.
        let (meta_off, meta_avail) =
            wings_artifact::find_rodata_symbol_file_range(bytes, &direct_meta_symbol(0)).unwrap();
        assert!(meta_avail >= 16);
        let base_steps = u64::from_le_bytes(bytes[meta_off..meta_off + 8].try_into().unwrap());
        assert!(
            base_steps > 0,
            "expected non-zero backfilled direct_meta base_steps"
        );
    }
}
