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
    BUNDLE_FORMAT_VERSION, BundleManifest, DIRECT_META_SYMBOL, FORMAT_VERSION, INITIALIZER_SYMBOL,
    Manifest, bundle_direct_handler_symbol, bundle_direct_meta_symbol, bundle_handler_symbol,
    bundle_initializer_symbol, direct_handler_symbol, handler_symbol, library_name,
};
use wings_ir::{Comparison, Function, Operation, Operator, Program};

mod body;
mod constfold;
mod direct;
mod emit;
mod emit_float;
mod emit_heap;
mod emit_heap_alloc;
mod emit_heap_reuse;
mod emit_json;
mod emit_list;
mod emit_string;
mod executable;
mod inline;
mod json_scalar;
mod llvm;
mod native;
mod prepare;
mod sra;
mod sra_alias;
mod value_flow;

use body::{BodyKind, compile_body};
use direct::{DirectSummary, summarize_direct_function};
use emit::fail_if;
pub use executable::{Listener, build_exe, driver_for, linked_drivers};
use prepare::{PreparedActor, PreparedBody};

pub const MAX_SCALAR_FRAME_BYTES: u32 = 64 * 1024;
const ENTRY_STACK_MARGIN: u32 = 4 * 1024;
const EFFECT_RESULT_OFFSET: i32 = std::mem::size_of::<wings_abi::EffectRequest>() as i32;
const EFFECT_ARGUMENT_OFFSET: i32 = EFFECT_RESULT_OFFSET + 8;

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

pub fn resolve_bundle_entry<'a, I>(names: I, start: Option<&str>) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
    I::IntoIter: DoubleEndedIterator + Clone,
{
    let iter = names.into_iter();
    let target = start.unwrap_or("Main");
    iter.clone()
        .find(|name| *name == target)
        .or_else(|| iter.last().filter(|_| start.is_none()))
}

pub fn resolve_bundle_exports(
    exports: &[(String, String)],
    entry: Option<&str>,
) -> Vec<(String, String)> {
    let mut resolved = exports.to_vec();
    if let Some(entry) = entry
        && !resolved
            .iter()
            .any(|(name, actor)| name == entry && actor == entry)
    {
        resolved.push((entry.to_owned(), entry.to_owned()));
    }
    resolved.sort();
    resolved.dedup();
    resolved
}

fn compile_app(
    programs: &[Program],
    options: BundleOptions<'_>,
) -> Result<(ObjectBuffer, Vec<u8>), String> {
    let start = options.start;
    if programs.is_empty() || programs.len() > wings_artifact::MAX_BUNDLE_ACTORS {
        return Err("application bundle requires 1..=32 actors".into());
    }
    let actors = programs
        .iter()
        .enumerate()
        .map(|(index, program)| PreparedActor::new(program, Some(index)))
        .collect::<Result<Vec<_>, _>>()?;
    let bytes = compile_with_frame_feedback(&actors, MAX_SCALAR_FRAME_BYTES, ENTRY_STACK_MARGIN)?;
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
    let mut bundle = BundleManifest {
        http_route: None,
        rpc: None,
        format: BUNDLE_FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target()?.into(),
        entry,
        exports,
        pid_targets,
        actors: manifests,
    };
    if let Some(rpc) = options.rpc {
        bundle.rpc = Some(bundle.compile_rpc(rpc)?);
    }
    if let Some(route) = options.http_route {
        bundle.http_route = Some(bundle.compile_route(route)?);
    }
    Ok((bytes, bundle.encode()?))
}

pub fn build_app(
    programs: &[Program],
    directory: &Path,
    options: Option<BundleOptions<'_>>,
) -> Result<(), String> {
    let (bytes, bundle_bytes) = compile_app(programs, options.unwrap_or_default())?;
    fs::create_dir(directory).map_err(|error| format!("create new bundle directory: {error}"))?;
    let write_inner = (|| -> Result<(), String> {
        fs::write(directory.join(library_name()), bytes).map_err(|error| error.to_string())?;
        fs::write(directory.join("bundle.json"), bundle_bytes)
            .map_err(|error| error.to_string())?;
        native::build_port(programs, directory)?;
        Ok(())
    })();
    if write_inner.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    write_inner
}

pub fn build_with_frame_limit(
    program: &Program,
    directory: &Path,
    max_frame_bytes: u32,
) -> Result<(), String> {
    if max_frame_bytes == 0 || max_frame_bytes > MAX_SCALAR_FRAME_BYTES {
        return Err("scalar frame limit must be within 1..=65536 bytes".into());
    }
    let actor = PreparedActor::new(program, None)?;
    let bytes = compile_with_frame_feedback(
        std::slice::from_ref(&actor),
        max_frame_bytes,
        ENTRY_STACK_MARGIN,
    )?;
    let manifest_bytes = actor.manifest.encode()?;
    fs::create_dir(directory).map_err(|error| format!("create new artifact directory: {error}"))?;
    let write_inner = (|| -> Result<(), String> {
        fs::write(directory.join(library_name()), bytes).map_err(|error| error.to_string())?;
        fs::write(directory.join("manifest.json"), manifest_bytes)
            .map_err(|error| error.to_string())?;
        native::build_port(std::slice::from_ref(program), directory)?;
        Ok(())
    })();
    if write_inner.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    write_inner
}

type LiteralPool = std::collections::HashMap<Vec<u8>, DataId>;

/// LLVM cannot report the final frame until register allocation and prologue
/// insertion. Compile once to measure PEI-final frames, then rebuild with
/// those exact values in managed stack probes and direct-stack summaries.
/// Function sets can change when a measured inline leaf exceeds the 4 KiB
/// eligibility margin, so iterate until both the set and frames are stable.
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
        for actor in actors {
            compile_actor_into_module(
                &mut module,
                actor,
                max_frame_bytes,
                inline_frame_bytes,
                &mut literal_pool,
            )?;
        }
        let emission = module.finish().emit()?;
        if !emission.needs_retry {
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
) -> Result<(), String> {
    let actor_index = actor.index;
    let proc_symbol = |idx: usize| match actor_index {
        Some(a) => format!("wings_actor_{a}_fn_{idx}"),
        None => format!("wings_managed_function_{idx}"),
    };
    let init_symbol = match actor_index {
        Some(a) => bundle_initializer_symbol(a),
        None => INITIALIZER_SYMBOL.to_string(),
    };
    let meta_symbol = match actor_index {
        Some(a) => bundle_direct_meta_symbol(a),
        None => DIRECT_META_SYMBOL.to_string(),
    };
    let mut procedures = Vec::with_capacity(actor.procedures.len());
    for (index, procedure) in actor.procedures.iter().enumerate() {
        let mut proc_sig = module.make_signature();
        proc_sig.managed_context = true;
        proc_sig.params = vec![AbiParam::new(types::I64); procedure.arity];
        proc_sig.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
        let func_id = module
            .declare_function(&proc_symbol(index), Linkage::Local, &proc_sig)
            .map_err(|error| error.to_string())?;
        procedures.push(func_id);
    }
    let mut procedure_frames = Vec::with_capacity(procedures.len());
    for (index, procedure) in actor.procedures.iter().enumerate() {
        let (_, entry_frame) = compile_procedure(
            module,
            &proc_symbol(index),
            &procedure.body,
            index,
            procedure.arity,
            actor.handlers.len() as u32 + 1 + index as u32,
            max_frame_bytes,
            procedures[index],
            &procedures,
            literal_pool,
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
        actor.handlers.len() as u32,
        max_frame_bytes,
        inline_frame_bytes,
        Linkage::Export,
        None,
        &procedures,
        literal_pool,
    )?;
    let mut direct_meta_bytes = Vec::with_capacity(actor.handlers.len() * 16);
    for (index, handler) in actor.handlers.iter().enumerate() {
        let h_sym = match actor_index {
            Some(a) => bundle_handler_symbol(a, index),
            None => handler_symbol(index),
        };
        let (_, entry_frame) = compile_function(
            module,
            &h_sym,
            handler,
            index as u32,
            max_frame_bytes,
            inline_frame_bytes,
            Linkage::Export,
            None,
            &procedures,
            literal_pool,
        )?;
        let d_sym = match actor_index {
            Some(a) => bundle_direct_handler_symbol(a, index),
            None => direct_handler_symbol(index),
        };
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
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compile_procedure(
    module: &mut ObjectModule,
    name: &str,
    function: &PreparedBody,
    proc_index: usize,
    arity: usize,
    fault_frame: u32,
    max_frame_bytes: u32,
    declared_id: FuncId,
    procedures: &[FuncId],
    literal_pool: &mut std::collections::HashMap<Vec<u8>, DataId>,
) -> Result<(FuncId, u32), String> {
    let (body, frame_bytes) = compile_body(
        module,
        name,
        function,
        BodyKind::Procedure {
            index: proc_index,
            arity,
        },
        max_frame_bytes,
        &mut body::BodyContext {
            procedures,
            literal_pool,
            fault_frame,
        },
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
    let limit = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, stack_limit) as i32,
    );
    let fail_stack = builder.create_block();
    builder.set_cold_block(fail_stack);
    let check_below = builder.create_block();
    let missing = builder.ins().icmp_imm(IntCC::Equal, limit, 0);
    builder
        .ins()
        .brif(missing, fail_stack, &[], check_below, &[]);

    builder.switch_to_block(check_below);
    let stack_pointer = builder.ins().get_stack_pointer(pointer_type);
    let below_limit = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, stack_pointer, limit);
    let check_margin = builder.create_block();
    builder
        .ins()
        .brif(below_limit, fail_stack, &[], check_margin, &[]);

    builder.switch_to_block(check_margin);
    let available = builder.ins().isub(stack_pointer, limit);
    let insufficient = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        available,
        i64::from(frame_bytes + ENTRY_STACK_MARGIN),
    );
    let run_body = builder.create_block();
    builder
        .ins()
        .brif(insufficient, fail_stack, &[], run_body, &[]);

    builder.switch_to_block(fail_stack);
    let exhausted = builder
        .ins()
        .iconst(types::I32, i64::from(STATUS_STACK_EXHAUSTED));
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().return_(&[exhausted, zero]);

    builder.switch_to_block(run_body);
    builder.ins().return_call(body, &parameters);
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

#[allow(clippy::too_many_arguments)]
fn compile_function(
    module: &mut ObjectModule,
    name: &str,
    prepared: &PreparedBody,
    fault_frame: u32,
    max_frame_bytes: u32,
    inline_frame_bytes: u32,
    linkage: Linkage,
    declared_id: Option<FuncId>,
    procedures: &[FuncId],
    literal_pool: &mut std::collections::HashMap<Vec<u8>, DataId>,
) -> Result<(FuncId, u32), String> {
    let is_leaf_handler = prepared.leaf;
    let mut body_ctx = body::BodyContext {
        procedures,
        literal_pool,
        fault_frame,
    };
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
            &mut body_ctx,
        )?
    {
        return Ok((identifier, frame_bytes + ENTRY_STACK_MARGIN));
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
        &mut body_ctx,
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
    let limit = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        parameters[5],
        std::mem::offset_of!(ScalarContext, stack_limit) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, limit, 0);
    fail_if(&mut builder, missing, STATUS_STACK_EXHAUSTED);
    let stack_pointer = builder.ins().get_stack_pointer(pointer_type);
    let below_limit = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, stack_pointer, limit);
    fail_if(&mut builder, below_limit, STATUS_STACK_EXHAUSTED);
    let available = builder.ins().isub(stack_pointer, limit);
    let insufficient = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        available,
        i64::from(frame_bytes + ENTRY_STACK_MARGIN),
    );
    fail_if(&mut builder, insufficient, STATUS_STACK_EXHAUSTED);
    let call = builder.ins().call(
        body,
        &[
            parameters[0],
            parameters[1],
            parameters[2],
            parameters[3],
            parameters[4],
        ],
    );
    let status = builder.inst_results(call)[0];
    builder.ins().return_(&[status]);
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
    Ok((identifier, frame_bytes + ENTRY_STACK_MARGIN))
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
            records: Vec::new(),
            list_schemas: Vec::new(),
            map_schemas: Vec::new(),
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

        let actor = PreparedActor::new(&program, None).unwrap();
        let object = compile_with_frame_feedback(&[actor], MAX_SCALAR_FRAME_BYTES, 128)
            .expect("inline rejection should converge to a wrapper");
        let body_symbol = b"wings_scalar_handler_0_body";
        assert!(
            object
                .as_ref()
                .windows(body_symbol.len())
                .any(|window| window == body_symbol)
        );
    }
}
