use super::*;
use wings_abi::{MapSchema, RecordSchema};

fn contains(
    ty: ValueType,
    records: &[RecordSchema],
    list_schemas: &[ValueType],
    map_schemas: &[MapSchema],
) -> bool {
    wings_abi::contains_request_id(ty, records, list_schemas, map_schemas)
}

fn handler_uses(
    reply: Option<ValueType>,
    kind: HandlerKind,
    parameters: &[(String, ValueType)],
    records: &[RecordSchema],
    list_schemas: &[ValueType],
    map_schemas: &[MapSchema],
) -> bool {
    reply.is_some_and(|ty| contains(ty, records, list_schemas, map_schemas))
        || parameters.iter().enumerate().any(|(idx, (_, ty))| {
            contains(*ty, records, list_schemas, map_schemas)
                && !(kind == HandlerKind::Reply && idx == 0)
        })
}

pub(super) fn init_uses(program: &Program) -> bool {
    program.init_parameters.iter().any(|(_, ty)| {
        contains(
            *ty,
            &program.records,
            &program.list_schemas,
            &program.map_schemas,
        )
    })
}

pub(super) fn actor_uses(program: &Program) -> bool {
    program.handlers.iter().any(|handler| {
        handler_uses(
            handler.reply,
            handler.kind,
            &handler.parameters,
            &program.records,
            &program.list_schemas,
            &program.map_schemas,
        )
    })
}

pub(super) fn external_uses(ext: &ExternalActor) -> bool {
    ext.init_parameters
        .iter()
        .any(|(_, ty)| contains(*ty, &ext.records, &ext.list_schemas, &ext.map_schemas))
        || ext.handlers.iter().any(|handler| {
            handler_uses(
                handler.reply,
                handler.kind,
                &handler.parameters,
                &ext.records,
                &ext.list_schemas,
                &ext.map_schemas,
            )
        })
}
