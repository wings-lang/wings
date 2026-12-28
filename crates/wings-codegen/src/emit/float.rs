use super::fail_if_to;
use crate::*;
use wings_stdlib::Runtime;

// Float arithmetic lives in the same 64-bit register slots as integers,
// carrying the IEEE-754 bit pattern; emission bitcasts around each pure
// operation so no register-file, shadow-stack, or ABI layout changes.

const FLOAT_ABS_MASK: i64 = 0x7FFF_FFFF_FFFF_FFFF_u64 as i64;
const FLOAT_INF_BITS: i64 = 0x7FF0_0000_0000_0000_u64 as i64;

pub(crate) fn is_pure_scalar_stdlib(function: Runtime) -> bool {
    matches!(
        function,
        Runtime::IntAbs
            | Runtime::IntMin
            | Runtime::IntMax
            | Runtime::IntClamp
            | Runtime::FloatAbs
            | Runtime::FloatMin
            | Runtime::FloatMax
            | Runtime::FloatClamp
            | Runtime::FloatIsFinite
    )
}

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
    ) || matches!(
        operation,
        Operation::Stdlib { function, .. } if is_pure_scalar_stdlib(*function)
    )
}

fn is_finite_bit(builder: &mut FunctionBuilder<'_>, bits: Value) -> Value {
    let abs_bits = builder.ins().band_imm(bits, FLOAT_ABS_MASK);
    builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThan, abs_bits, FLOAT_INF_BITS)
}

pub(super) fn stdlib_scalar(
    builder: &mut FunctionBuilder<'_>,
    function: Runtime,
    arguments: &[usize],
    registers: &[Value],
    exit: Block,
) -> Value {
    match function {
        Runtime::IntAbs => {
            let value = registers[arguments[0]];
            let zero = builder.ins().iconst(types::I64, 0);
            let (negated, overflow) = builder.ins().ssub_overflow(zero, value);
            fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
            let is_neg = builder.ins().icmp_imm(IntCC::SignedLessThan, value, 0);
            builder.ins().select(is_neg, negated, value)
        }
        Runtime::IntMin => {
            let left = registers[arguments[0]];
            let right = registers[arguments[1]];
            let less = builder.ins().icmp(IntCC::SignedLessThan, left, right);
            builder.ins().select(less, left, right)
        }
        Runtime::IntMax => {
            let left = registers[arguments[0]];
            let right = registers[arguments[1]];
            let greater = builder.ins().icmp(IntCC::SignedGreaterThan, left, right);
            builder.ins().select(greater, left, right)
        }
        Runtime::IntClamp => {
            let value = registers[arguments[0]];
            let min = registers[arguments[1]];
            let max = registers[arguments[2]];
            let inverted = builder.ins().icmp(IntCC::SignedGreaterThan, min, max);
            fail_if_to(builder, inverted, STATUS_OVERFLOW, exit);
            let below_min = builder.ins().icmp(IntCC::SignedLessThan, value, min);
            let clamped_lo = builder.ins().select(below_min, min, value);
            let above_max = builder
                .ins()
                .icmp(IntCC::SignedGreaterThan, clamped_lo, max);
            builder.ins().select(above_max, max, clamped_lo)
        }
        Runtime::FloatIsFinite => {
            let finite = is_finite_bit(builder, registers[arguments[0]]);
            builder.ins().uextend(types::I64, finite)
        }
        Runtime::FloatAbs => {
            let abs_bits = builder
                .ins()
                .band_imm(registers[arguments[0]], FLOAT_ABS_MASK);
            let not_finite =
                builder
                    .ins()
                    .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, abs_bits, FLOAT_INF_BITS);
            fail_if_to(builder, not_finite, STATUS_OVERFLOW, exit);
            abs_bits
        }
        Runtime::FloatMin | Runtime::FloatMax => {
            let value = registers[arguments[0]];
            let first = registers[arguments[1]];
            let value_fin = is_finite_bit(builder, value);
            let first_fin = is_finite_bit(builder, first);
            let both_fin = builder.ins().band(value_fin, first_fin);
            let one = builder.ins().iconst(types::I1, 1);
            let invalid = builder.ins().icmp(IntCC::NotEqual, both_fin, one);
            fail_if_to(builder, invalid, STATUS_OVERFLOW, exit);
            let value_f = builder.ins().bitcast(types::F64, value);
            let first_f = builder.ins().bitcast(types::F64, first);
            let cc = if matches!(function, Runtime::FloatMin) {
                FloatCC::LessThan
            } else {
                FloatCC::GreaterThan
            };
            let take_first = builder.ins().fcmp(cc, first_f, value_f);
            builder.ins().select(take_first, first, value)
        }
        Runtime::FloatClamp => {
            let value = registers[arguments[0]];
            let min = registers[arguments[1]];
            let max = registers[arguments[2]];
            let v_fin = is_finite_bit(builder, value);
            let min_fin = is_finite_bit(builder, min);
            let max_fin = is_finite_bit(builder, max);
            let vf_fin = builder.ins().band(v_fin, min_fin);
            let all_fin = builder.ins().band(vf_fin, max_fin);
            let min_f = builder.ins().bitcast(types::F64, min);
            let max_f = builder.ins().bitcast(types::F64, max);
            let ordered = builder.ins().fcmp(FloatCC::LessThanOrEqual, min_f, max_f);
            let valid = builder.ins().band(all_fin, ordered);
            let one = builder.ins().iconst(types::I1, 1);
            let invalid = builder.ins().icmp(IntCC::NotEqual, valid, one);
            fail_if_to(builder, invalid, STATUS_OVERFLOW, exit);
            let value_f = builder.ins().bitcast(types::F64, value);
            let below_min = builder.ins().fcmp(FloatCC::LessThan, value_f, min_f);
            let clamped_lo = builder.ins().select(below_min, min, value);
            let clamped_lo_f = builder.ins().bitcast(types::F64, clamped_lo);
            let above_max = builder
                .ins()
                .fcmp(FloatCC::GreaterThan, clamped_lo_f, max_f);
            builder.ins().select(above_max, max, clamped_lo)
        }
        _ => unreachable!("expected pure scalar stdlib function"),
    }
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
