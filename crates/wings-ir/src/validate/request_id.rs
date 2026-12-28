use super::*;
use wings_abi::SchemaSet;

fn handler_uses(
    reply: Option<ValueType>,
    kind: HandlerKind,
    parameters: &[(String, ValueType)],
    schemas: SchemaSet<'_>,
) -> bool {
    reply.is_some_and(|ty| wings_abi::contains_request_id(ty, schemas))
        || parameters.iter().enumerate().any(|(idx, (_, ty))| {
            wings_abi::contains_request_id(*ty, schemas)
                && !(kind == HandlerKind::Reply && idx == 0)
        })
}

pub(super) fn init_uses(program: &Program) -> bool {
    let schemas = program.schema_set();
    program
        .init_parameters
        .iter()
        .any(|(_, ty)| wings_abi::contains_request_id(*ty, schemas))
}

pub(super) fn actor_uses(program: &Program) -> bool {
    let schemas = program.schema_set();
    program
        .handlers
        .iter()
        .any(|handler| handler_uses(handler.reply, handler.kind, &handler.parameters, schemas))
}

pub(super) fn external_uses(ext: &ExternalActor) -> bool {
    let schemas = ext.schema_set();
    ext.init_parameters
        .iter()
        .any(|(_, ty)| wings_abi::contains_request_id(*ty, schemas))
        || ext
            .handlers
            .iter()
            .any(|handler| handler_uses(handler.reply, handler.kind, &handler.parameters, schemas))
}
