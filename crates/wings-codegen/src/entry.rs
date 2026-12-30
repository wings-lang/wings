//! Stack-checked entry wrappers for compiled procedures and handlers.

use super::*;

pub(super) struct ProcedureSpec {
    pub index: usize,
    pub arity: usize,
    pub declared_id: FuncId,
    pub max_frame_bytes: u32,
}

pub(super) struct HandlerSpec {
    pub max_frame_bytes: u32,
    pub inline_frame_bytes: u32,
    pub linkage: Linkage,
    pub declared_id: Option<FuncId>,
}

pub(super) fn compile_procedure(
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

pub(super) fn compile_function(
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
    if prepared.optimize
        && is_leaf_handler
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
