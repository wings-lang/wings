use super::*;

pub(super) fn attach_scope(
    module: &mut ObjectModule,
    function: &Function,
    source_line: Option<u32>,
    identifier: FuncId,
    name: &str,
) {
    let Some(mut source) = function
        .instructions
        .iter()
        .find_map(|instruction| instruction.source)
    else {
        return;
    };
    if let Some(line) = source_line {
        source.line = line;
    }
    module.attach_debug_function(identifier.function, name, Some(source));
}

pub(super) fn set_location(
    module: &mut ObjectModule,
    builder: &mut FunctionBuilder<'_>,
    source: Option<wings_ir::SourceLocation>,
) {
    builder.set_debug_location(module.debug_location(source));
}
