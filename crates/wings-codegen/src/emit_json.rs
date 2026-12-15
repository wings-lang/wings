use super::emit::{BudgetVars, call_heap};
use super::*;

/// Emits JSON heap operations: zero-argument constructors and the
/// schema-packing nullable accessors whose `$Opt$` record schema rides ahead
/// of the value arguments in the shared output buffer.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_json_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    operation: &Operation,
    registers: &[Value],
    exit: Block,
) -> Value {
    match *operation {
        Operation::JsonNull | Operation::JsonObject => {
            let opcode = if matches!(operation, Operation::JsonNull) {
                wings_abi::HEAP_JSON_NULL
            } else {
                wings_abi::HEAP_JSON_OBJECT
            };
            let argument = builder.ins().iconst(types::I64, 0);
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                opcode,
                argument,
                output,
                exit,
            )
        }
        Operation::JsonParse { schema, text }
        | Operation::JsonGet {
            schema,
            value: text,
            ..
        }
        | Operation::JsonAt {
            schema,
            value: text,
            ..
        }
        | Operation::JsonAsStr {
            schema,
            value: text,
        }
        | Operation::JsonAsInt {
            schema,
            value: text,
        }
        | Operation::JsonAsFloat {
            schema,
            value: text,
        }
        | Operation::JsonAsBool {
            schema,
            value: text,
        } => {
            let (opcode, key) = match *operation {
                Operation::JsonParse { .. } => (wings_abi::HEAP_JSON_PARSE, None),
                Operation::JsonGet { key, .. } => (wings_abi::HEAP_JSON_GET, Some(key)),
                Operation::JsonAt { index, .. } => (wings_abi::HEAP_JSON_AT, Some(index)),
                Operation::JsonAsStr { .. } => (wings_abi::HEAP_JSON_AS_STR, None),
                Operation::JsonAsInt { .. } => (wings_abi::HEAP_JSON_AS_INT, None),
                Operation::JsonAsFloat { .. } => (wings_abi::HEAP_JSON_AS_FLOAT, None),
                Operation::JsonAsBool { .. } => (wings_abi::HEAP_JSON_AS_BOOL, None),
                _ => unreachable!(),
            };
            let schema_val = builder.ins().iconst(types::I64, i64::from(schema));
            builder.ins().store(MemFlags::new(), schema_val, output, 0);
            builder
                .ins()
                .store(MemFlags::new(), registers[text], output, 8);
            let third = key
                .map(|register| registers[register])
                .unwrap_or_else(|| builder.ins().iconst(types::I64, 0));
            builder.ins().store(MemFlags::new(), third, output, 16);
            let argument = if pointer_type == types::I64 {
                output
            } else {
                builder.ins().uextend(types::I64, output)
            };
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                opcode,
                argument,
                output,
                exit,
            )
        }
        _ => unreachable!("expected json operation"),
    }
}
