use super::*;
use crate::emit::fail_if_to;

// Float arithmetic lives in the same 64-bit register slots as integers,
// carrying the IEEE-754 bit pattern; emission bitcasts around each pure
// operation so no register-file, shadow-stack, or ABI layout changes.

pub(crate) fn is_pure_scalar(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Constant(_)
            | Operation::NullPid
            | Operation::NullRequestId
            | Operation::State
            | Operation::Argument(_)
            | Operation::Negate(_)
            | Operation::Compare(_, _, _)
            | Operation::Binary(_, _, _)
            | Operation::IntToFloat(_)
            | Operation::FloatToInt(_)
    )
}

pub(super) fn negate(builder: &mut FunctionBuilder<'_>, value: Value) -> Value {
    let as_float = builder.ins().bitcast(types::F64, value);
    let negated = builder.ins().fneg(as_float);
    builder.ins().bitcast(types::I64, negated)
}

pub(super) fn from_int(builder: &mut FunctionBuilder<'_>, value: Value) -> Value {
    let as_float = builder.ins().sitofp(value);
    builder.ins().bitcast(types::I64, as_float)
}

pub(super) fn to_int(builder: &mut FunctionBuilder<'_>, value: Value, exit: Block) -> Value {
    let as_float = builder.ins().bitcast(types::F64, value);
    // NaN fails both ordered comparisons, and the representable i64 range is
    // exactly [-2^63, 2^63); anything else faults with the same overflow
    // status as integer arithmetic. The conversion itself is only consumed
    // on the in-range continuation, so the poison result of an out-of-range
    // input is never observed.
    let lower = builder.ins().fconst(-9_223_372_036_854_775_808.0);
    let upper = builder.ins().fconst(9_223_372_036_854_775_808.0);
    let above_lower = builder
        .ins()
        .fcmp(FloatCC::GreaterThanOrEqual, as_float, lower);
    let below_upper = builder.ins().fcmp(FloatCC::LessThan, as_float, upper);
    let in_range = builder.ins().band(above_lower, below_upper);
    let one = builder.ins().iconst(types::I1, 1);
    let out_of_range = builder.ins().icmp(IntCC::NotEqual, in_range, one);
    fail_if_to(builder, out_of_range, STATUS_OVERFLOW, exit);
    builder.ins().fptosi(as_float)
}

pub(super) fn compare(
    builder: &mut FunctionBuilder<'_>,
    comparison: Comparison,
    left: Value,
    right: Value,
) -> Value {
    let condition = match comparison {
        Comparison::Equal => FloatCC::Equal,
        Comparison::NotEqual => FloatCC::NotEqual,
        Comparison::Less => FloatCC::LessThan,
        Comparison::LessEqual => FloatCC::LessThanOrEqual,
        Comparison::Greater => FloatCC::GreaterThan,
        Comparison::GreaterEqual => FloatCC::GreaterThanOrEqual,
    };
    let left_float = builder.ins().bitcast(types::F64, left);
    let right_float = builder.ins().bitcast(types::F64, right);
    let result = builder.ins().fcmp(condition, left_float, right_float);
    builder.ins().uextend(types::I64, result)
}

pub(super) fn binary(
    builder: &mut FunctionBuilder<'_>,
    operator: Operator,
    left: Value,
    right: Value,
) -> Value {
    let left_float = builder.ins().bitcast(types::F64, left);
    let right_float = builder.ins().bitcast(types::F64, right);
    let result = match operator {
        Operator::Add => builder.ins().fadd(left_float, right_float),
        Operator::Subtract => builder.ins().fsub(left_float, right_float),
        Operator::Multiply => builder.ins().fmul(left_float, right_float),
        Operator::Divide => builder.ins().fdiv(left_float, right_float),
        _ => unreachable!("float remainder and bitwise operators are rejected in validation"),
    };
    builder.ins().bitcast(types::I64, result)
}
