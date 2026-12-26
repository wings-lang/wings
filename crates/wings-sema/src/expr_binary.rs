use super::*;

impl Checker {
    pub(crate) fn check_binary_chain(
        &mut self,
        expression: &Expr,
        scope: &HashMap<String, usize>,
    ) -> Type {
        // Flatten left-associative binary chains iteratively so long flat
        // expressions (e.g. 1 + 1 + ...) do not blow small worker thread stacks.
        let mut chain: Vec<(BinaryOperator, Span, &Expr, Span)> = Vec::new();
        let mut current = expression;
        while let ExprKind::Binary {
            operator,
            left,
            right,
        } = &current.kind
        {
            chain.push((*operator, left.span, right, current.span));
            current = left;
        }
        let mut left_type = self.expression(current, scope);
        for (operator, left_span, right, expr_span) in chain.into_iter().rev() {
            let right_type = self.expression(right, scope);
            left_type = match operator {
                BinaryOperator::Coalesce => match &left_type {
                    Type::Optional(inner) => {
                        if matches!(right_type, Type::Optional(_) | Type::Null)
                            && self.types_compatible(&right_type, &left_type)
                        {
                            left_type
                        } else {
                            self.require(&right_type, inner, right.span);
                            (**inner).clone()
                        }
                    }
                    Type::Null => right_type,
                    Type::Unknown | Type::Never => right_type,
                    other => {
                        self.error(
                            "T005",
                            format!("'??' requires an optional type 'T?', found {other}"),
                            left_span,
                        );
                        right_type
                    }
                },
                BinaryOperator::And | BinaryOperator::Or => {
                    self.require(&left_type, &Type::Bool, left_span);
                    self.require(&right_type, &Type::Bool, right.span);
                    Type::Bool
                }
                BinaryOperator::Equal | BinaryOperator::NotEqual => {
                    let either_null = left_type == Type::Null || right_type == Type::Null;
                    if either_null {
                        let non_null = if left_type == Type::Null {
                            &right_type
                        } else {
                            &left_type
                        };
                        if !matches!(
                            non_null,
                            Type::Optional(_) | Type::Null | Type::Unknown | Type::Never
                        ) {
                            self.error(
                                "T005",
                                format!("cannot compare {left_type} with {right_type}"),
                                expr_span,
                            );
                        }
                    } else {
                        if !self.types_compatible(&left_type, &right_type)
                            && !self.types_compatible(&right_type, &left_type)
                        {
                            self.error(
                                "T005",
                                format!("cannot compare {left_type} with {right_type}"),
                                expr_span,
                            );
                        }
                        let is_uncomparable = |ty: &Type| {
                            matches!(
                                ty,
                                Type::Struct(_)
                                    | Type::Tuple(_)
                                    | Type::Enum(_)
                                    | Type::ServicePid(_)
                                    | Type::ExitReason
                                    | Type::Reply(_)
                                    | Type::ReplyTo(_)
                                    | Type::Submit(_)
                                    | Type::List(_)
                                    | Type::EmptyList
                                    | Type::Map(_, _)
                                    | Type::EmptyMap
                                    | Type::Bytes
                            ) || matches!(
                                ty,
                                Type::Optional(inner)
                                    if !matches!(inner.as_ref(), Type::Pid | Type::ActorPid(_))
                            )
                        };
                        if is_uncomparable(&left_type) || is_uncomparable(&right_type) {
                            self.error(
                                "T015",
                                "heap references and request capabilities cannot be compared with == or !=",
                                expr_span,
                            );
                        }
                    }
                    Type::Bool
                }
                BinaryOperator::Add => {
                    if left_type == Type::String {
                        self.require(&right_type, &Type::String, right.span);
                        Type::String
                    } else if matches!(left_type, Type::Unknown | Type::Never)
                        && right_type == Type::String
                    {
                        Type::String
                    } else if left_type == Type::Bytes {
                        self.require(&right_type, &Type::Bytes, right.span);
                        Type::Bytes
                    } else if matches!(left_type, Type::Unknown | Type::Never)
                        && right_type == Type::Bytes
                    {
                        Type::Bytes
                    } else if left_type == Type::Unknown && right_type == Type::Unknown {
                        Type::Unknown
                    } else if left_type == Type::Never && right_type == Type::Never {
                        Type::Never
                    } else if left_type == Type::Float {
                        self.require(&right_type, &Type::Float, right.span);
                        Type::Float
                    } else if left_type == Type::Duration {
                        self.require(&right_type, &Type::Duration, right.span);
                        Type::Duration
                    } else if left_type == Type::Size {
                        self.require(&right_type, &Type::Size, right.span);
                        Type::Size
                    } else {
                        self.require(&left_type, &Type::Int, left_span);
                        self.require(&right_type, &Type::Int, right.span);
                        Type::Int
                    }
                }
                BinaryOperator::Less
                | BinaryOperator::LessEqual
                | BinaryOperator::Greater
                | BinaryOperator::GreaterEqual => {
                    if left_type == Type::Float {
                        self.require(&right_type, &Type::Float, right.span);
                    } else if left_type == Type::Duration {
                        self.require(&right_type, &Type::Duration, right.span);
                    } else if left_type == Type::Size {
                        self.require(&right_type, &Type::Size, right.span);
                    } else {
                        self.require(&left_type, &Type::Int, left_span);
                        self.require(&right_type, &Type::Int, right.span);
                    }
                    Type::Bool
                }
                BinaryOperator::Subtract => {
                    if left_type == Type::Float {
                        self.require(&right_type, &Type::Float, right.span);
                        Type::Float
                    } else if left_type == Type::Duration {
                        self.require(&right_type, &Type::Duration, right.span);
                        Type::Duration
                    } else if left_type == Type::Size {
                        self.require(&right_type, &Type::Size, right.span);
                        Type::Size
                    } else {
                        self.require(&left_type, &Type::Int, left_span);
                        self.require(&right_type, &Type::Int, right.span);
                        Type::Int
                    }
                }
                BinaryOperator::Multiply | BinaryOperator::Divide => {
                    if left_type == Type::Float {
                        self.require(&right_type, &Type::Float, right.span);
                        Type::Float
                    } else {
                        self.require(&left_type, &Type::Int, left_span);
                        self.require(&right_type, &Type::Int, right.span);
                        Type::Int
                    }
                }
                BinaryOperator::Remainder
                | BinaryOperator::BitAnd
                | BinaryOperator::BitOr
                | BinaryOperator::BitXor
                | BinaryOperator::Shl
                | BinaryOperator::Shr => {
                    self.require(&left_type, &Type::Int, left_span);
                    self.require(&right_type, &Type::Int, right.span);
                    Type::Int
                }
            };
            if matches!(left_type, Type::Optional(_)) {
                self.optional_expr_types
                    .insert((self.source_id(), expr_span), left_type.clone());
            }
        }
        left_type
    }
}
