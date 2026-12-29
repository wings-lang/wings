use wings_ir::Operation;

pub(crate) fn remap_operation(operation: &Operation, map: &[usize]) -> Operation {
    operation.remap_operands(|reg| map[reg])
}
