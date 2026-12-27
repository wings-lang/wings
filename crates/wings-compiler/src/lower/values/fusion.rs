use crate::lower::*;

fn stage<'expr>(expr: &'expr Expr, name: &str) -> Option<(&'expr Expr, &'expr Expr, &'expr Expr)> {
    let ExprKind::MethodCall {
        receiver,
        method,
        arguments,
    } = &expr.kind
    else {
        return None;
    };
    let [callback] = arguments.as_slice() else {
        return None;
    };
    let ExprKind::Closure { body, .. } = &callback.kind else {
        return None;
    };
    (method.text == name).then_some((receiver, callback, body))
}

fn projection(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Name(_)
        | ExprKind::Boolean(_)
        | ExprKind::Integer(_)
        | ExprKind::Duration(_)
        | ExprKind::Size(_)
        | ExprKind::Float(_) => true,
        ExprKind::Field { value, .. } => projection(value),
        _ => false,
    }
}

fn total_predicate(expr: &Expr) -> bool {
    use BinaryOperator::*;
    match &expr.kind {
        ExprKind::Binary {
            operator: Less | LessEqual | Greater | GreaterEqual,
            left,
            right,
        } => projection(left) && projection(right),
        ExprKind::Binary {
            operator: And | Or,
            left,
            right,
        } => total_predicate(left) && total_predicate(right),
        _ => projection(expr),
    }
}

#[test]
fn only_total_callbacks_can_move_before_the_end_of_the_previous_stage() {
    let analysis = crate::check(
        r#"
        struct Order { paid: bool, price: int }
        actor Orders {
            on total(items: [int]) -> int => items.filter(|value| value > 0).map(|value| value).sum()
            on checked(items: [int]) -> int => items.filter(|value| value > 0).map(|value| value + 1).sum()
            on divide(items: [int]) -> int => items.filter(|value| 8 / value > 0).map(|value| value).sum()
            on paid -> int {
                let orders = [Order { paid: true, price: 1 }]
                orders.filter(|order| order.paid).map(|order| order.price).sum()
            }
        }"#,
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let program = lower(&analysis).unwrap();
    program.validate().unwrap();
    let loops: Vec<_> = program
        .handlers
        .iter()
        .map(|handler| {
            handler
                .function
                .instructions
                .iter()
                .filter(|ins| matches!(ins.operation, Operation::Loop(_)))
                .count()
        })
        .collect();
    assert_eq!(loops, [1, 5, 5, 1]);
    assert!(
        !program.handlers[0]
            .function
            .instructions
            .iter()
            .any(|ins| matches!(
                ins.operation,
                Operation::PrependInt(..) | Operation::PrependRef(..)
            ))
    );
}

#[test]
fn fuses_simple_operands_without_moving_calls_over_a_fault() {
    let analysis = crate::check(
        r#"actor Combine {
        on join(data: bytes) -> bytes => data + data + data + bytes::fill(1, 1)
        on extend(doc: json, item: json) -> json => doc.push(item).push(item).push(json::int(1))
    }"#,
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let program = lower(&analysis).unwrap();
    let mut operations = program
        .handlers
        .iter()
        .flat_map(|handler| &handler.function.instructions)
        .map(|instruction| &instruction.operation);
    assert!(
        operations
            .any(|op| matches!(op, Operation::PackBytes { arguments, .. } if arguments.len() == 3))
    );
    assert!(operations.any(|op| matches!(op, Operation::ConcatBytes(..))));
    assert!(
        operations.any(|op| matches!(op, Operation::JsonExtend(arguments) if arguments.len() == 3))
    );
    assert!(operations.any(|op| matches!(op, Operation::JsonPush(..))));
}

impl Lowerer<'_> {
    pub(crate) fn fuse_sum(&mut self, mapped: &Expr) -> Result<Option<Register>, String> {
        let Some((filtered, transform, output)) = stage(mapped, "map") else {
            return Ok(None);
        };
        let Some((source, predicate, condition)) = stage(filtered, "filter") else {
            return Ok(None);
        };
        if !total_predicate(condition) || !projection(output) {
            return Ok(None);
        }
        let list = self.expression(source)?;
        let item = self.list_item_type(list)?;
        let result = self.resolve_list_elem_span(mapped.span)?;
        let zero = self.push(result, Operation::Constant(0))?;
        self.reduce_list(list, item, zero, |lower, acc, value| {
            let keep = lower.callback(predicate, &[value])?;
            lower.lower_branch_with(
                keep,
                &[],
                |lower| {
                    let mapped = lower.callback(transform, &[value])?;
                    lower.push(result, Operation::Binary(Operator::Add, acc, mapped))
                },
                |_| Ok(acc),
            )
        })
        .map(Some)
    }

    pub(crate) fn lower_chain(
        &mut self,
        initial: &Expr,
        mut chain: Vec<(BinaryOperator, &Expr)>,
    ) -> Result<Register, String> {
        let mut acc = self.expression(initial)?;
        while let Some((op, rhs)) = chain.pop() {
            let right = self.expression(rhs)?;
            if op != BinaryOperator::Add || self.instructions[acc].ty != ValueType::BytesRef {
                acc = self.apply_binary_op(op, acc, right)?;
                continue;
            }
            let mut arguments = vec![acc, right];
            while arguments.len() < wings_abi::MAX_FORMAT_PIECES {
                let Some((BinaryOperator::Add, next)) = chain.last() else {
                    break;
                };
                if !matches!(next.kind, ExprKind::Name(_) | ExprKind::Bytes(_)) {
                    break;
                }
                arguments.push(self.expression(next)?);
                chain.pop();
            }
            acc = if arguments.len() == 2 {
                self.apply_binary_op(op, acc, right)?
            } else {
                let widths = vec![wings_abi::PACK_BYTES; arguments.len()];
                self.push(
                    ValueType::BytesRef,
                    Operation::PackBytes { widths, arguments },
                )?
            };
        }
        Ok(acc)
    }

    pub(crate) fn fuse_push(&mut self, expression: &Expr) -> Result<Option<Register>, String> {
        let mut base = expression;
        let mut items = Vec::new();
        while let ExprKind::MethodCall {
            receiver,
            method,
            arguments,
        } = &base.kind
        {
            if method.text != "push"
                || arguments.len() != 1
                || items.len() == wings_abi::MAX_FORMAT_PIECES - 1
            {
                break;
            }
            let item = &arguments[0];
            items.push(item);
            base = receiver;
            if !matches!(item.kind, ExprKind::Name(_)) {
                break;
            }
        }
        if items.len() < 2 {
            return Ok(None);
        }
        let mut arguments = vec![self.expression(base)?];
        for item in items.into_iter().rev() {
            arguments.push(self.expression(item)?);
        }
        self.push(ValueType::JsonRef, Operation::JsonExtend(arguments))
            .map(Some)
    }
}
