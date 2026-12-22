use super::*;

impl Checker {
    pub(super) fn eval_const_float_binary(
        &mut self,
        operator: BinaryOperator,
        lv: ConstValue,
        rv: ConstValue,
        left_span: Span,
        right_span: Span,
        span: Span,
    ) -> Option<ConstValue> {
        let ConstValue::Float(a) = lv else {
            self.error(
                "T005",
                format!("expected float, found {}", lv.ty()),
                left_span,
            );
            return None;
        };
        let ConstValue::Float(b) = rv else {
            self.error(
                "T005",
                format!("expected float, found {}", rv.ty()),
                right_span,
            );
            return None;
        };
        match operator {
            BinaryOperator::Add => Some(ConstValue::Float(a + b)),
            BinaryOperator::Subtract => Some(ConstValue::Float(a - b)),
            BinaryOperator::Multiply => Some(ConstValue::Float(a * b)),
            BinaryOperator::Divide => Some(ConstValue::Float(a / b)),
            BinaryOperator::Less => Some(ConstValue::Bool(a < b)),
            BinaryOperator::LessEqual => Some(ConstValue::Bool(a <= b)),
            BinaryOperator::Greater => Some(ConstValue::Bool(a > b)),
            BinaryOperator::GreaterEqual => Some(ConstValue::Bool(a >= b)),
            BinaryOperator::Equal | BinaryOperator::NotEqual => unreachable!(),
            _ => {
                self.error(
                    "T005",
                    "remainder and bitwise operators require int operands",
                    span,
                );
                None
            }
        }
    }

    pub(super) fn eval_const_unit_binary(
        &mut self,
        operator: BinaryOperator,
        lv: ConstValue,
        rv: ConstValue,
        left_span: Span,
        right_span: Span,
        span: Span,
    ) -> Option<ConstValue> {
        let (a, b, is_duration) = match (lv, rv) {
            (ConstValue::Duration(a), ConstValue::Duration(b)) => (a, b, true),
            (ConstValue::Size(a), ConstValue::Size(b)) => (a, b, false),
            (ConstValue::Duration(_), other) | (ConstValue::Size(_), other) => {
                let expected = if matches!(lv, ConstValue::Duration(_)) {
                    "duration"
                } else {
                    "size"
                };
                self.error(
                    "T005",
                    format!("expected {expected}, found {}", other.ty()),
                    right_span,
                );
                return None;
            }
            (other, rhs) => {
                let expected = if matches!(rhs, ConstValue::Duration(_)) {
                    "duration"
                } else {
                    "size"
                };
                self.error(
                    "T005",
                    format!("expected {expected}, found {}", other.ty()),
                    left_span,
                );
                return None;
            }
        };
        let wrap = |v| {
            if is_duration {
                ConstValue::Duration(v)
            } else {
                ConstValue::Size(v)
            }
        };
        match operator {
            BinaryOperator::Add => a.checked_add(b).map(wrap).or_else(|| {
                self.error("T023", "integer overflow in const expression", span);
                None
            }),
            BinaryOperator::Subtract => a.checked_sub(b).map(wrap).or_else(|| {
                self.error("T023", "integer overflow in const expression", span);
                None
            }),
            BinaryOperator::Less => Some(ConstValue::Bool(a < b)),
            BinaryOperator::LessEqual => Some(ConstValue::Bool(a <= b)),
            BinaryOperator::Greater => Some(ConstValue::Bool(a > b)),
            BinaryOperator::GreaterEqual => Some(ConstValue::Bool(a >= b)),
            _ => {
                self.error(
                    "T005",
                    format!("operator is not supported for {}", lv.ty()),
                    span,
                );
                None
            }
        }
    }
}
