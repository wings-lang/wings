use super::fail_if_to;
use super::float;
use crate::*;

pub(crate) enum ScalarParams<'a> {
    Handler {
        state: Value,
        inline_args: [Value; 3],
        args_ptr: Value,
    },
    Procedure(&'a [Value]),
}

pub(crate) fn emit_pure_scalar(
    builder: &mut FunctionBuilder<'_>,
    operation: &Operation,
    parameters: ScalarParams<'_>,
    registers: &[Value],
    register_types: &[wings_abi::ValueType],
    exit: Block,
) -> Value {
    match *operation {
        Operation::Constant(value) => builder.ins().iconst(types::I64, value),
        Operation::NullPid | Operation::NullRequestId => builder.ins().iconst(types::I64, 0),
        Operation::IntToRequestId(value) => registers[value],
        Operation::State => match parameters {
            ScalarParams::Handler { state, .. } => state,
            ScalarParams::Procedure(_) => unreachable!("procedures cannot read actor state"),
        },
        Operation::Argument(index) => match parameters {
            ScalarParams::Handler {
                inline_args,
                args_ptr,
                ..
            } => {
                if index < inline_args.len() {
                    inline_args[index]
                } else {
                    builder
                        .ins()
                        .load(types::I64, MemFlags::new(), args_ptr, (index * 8) as i32)
                }
            }
            ScalarParams::Procedure(args) => args[index],
        },
        Operation::Negate(value) => {
            if register_types[value] == wings_abi::ValueType::Float {
                float::negate(builder, registers[value])
            } else {
                let zero = builder.ins().iconst(types::I64, 0);
                let (result, overflow) = builder.ins().ssub_overflow(zero, registers[value]);
                fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
                result
            }
        }
        Operation::IntToFloat(value) => float::from_int(builder, registers[value]),
        Operation::FloatToInt(value) => float::to_int(builder, registers[value], exit),
        Operation::Stdlib {
            function,
            ref arguments,
        } => float::stdlib_scalar(builder, function, arguments, registers, exit),

        Operation::Compare(comparison, left, right) => {
            if register_types[left] == wings_abi::ValueType::Float {
                float::compare(builder, comparison, registers[left], registers[right])
            } else {
                let condition = match comparison {
                    Comparison::Equal => IntCC::Equal,
                    Comparison::NotEqual => IntCC::NotEqual,
                    Comparison::Less => IntCC::SignedLessThan,
                    Comparison::LessEqual => IntCC::SignedLessThanOrEqual,
                    Comparison::Greater => IntCC::SignedGreaterThan,
                    Comparison::GreaterEqual => IntCC::SignedGreaterThanOrEqual,
                };
                let result = builder
                    .ins()
                    .icmp(condition, registers[left], registers[right]);
                builder.ins().uextend(types::I64, result)
            }
        }
        Operation::Binary(operator, left, right) => {
            if register_types[left] == wings_abi::ValueType::Float {
                return float::binary(builder, operator, registers[left], registers[right]);
            }
            let left = registers[left];
            let right = registers[right];
            match operator {
                Operator::Divide | Operator::Remainder => {
                    let zero = builder.ins().icmp_imm(IntCC::Equal, right, 0);
                    fail_if_to(builder, zero, STATUS_DIVISION_BY_ZERO, exit);
                    let min_value = builder.ins().icmp_imm(IntCC::Equal, left, i64::MIN);
                    let negative_one = builder.ins().icmp_imm(IntCC::Equal, right, -1);
                    let overflow = builder.ins().band(min_value, negative_one);
                    fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
                    if matches!(operator, Operator::Divide) {
                        builder.ins().sdiv(left, right)
                    } else {
                        builder.ins().srem(left, right)
                    }
                }
                Operator::BitAnd => builder.ins().band(left, right),
                Operator::BitOr => builder.ins().bor(left, right),
                Operator::BitXor => builder.ins().bxor(left, right),
                Operator::Shl | Operator::Shr => {
                    let invalid =
                        builder
                            .ins()
                            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, right, 64);
                    fail_if_to(builder, invalid, STATUS_OVERFLOW, exit);
                    if matches!(operator, Operator::Shl) {
                        builder.ins().ishl(left, right)
                    } else {
                        builder.ins().sshr(left, right)
                    }
                }
                _ => {
                    let (result, overflow) = match operator {
                        Operator::Add => builder.ins().sadd_overflow(left, right),
                        Operator::Subtract => builder.ins().ssub_overflow(left, right),
                        Operator::Multiply => builder.ins().smul_overflow(left, right),
                        _ => unreachable!(),
                    };
                    fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
                    result
                }
            }
        }
        _ => unreachable!("expected pure scalar operation"),
    }
}
