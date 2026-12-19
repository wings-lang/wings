use super::*;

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
    pub(super) fn lower_chain(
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

    pub(super) fn fuse_push(&mut self, expression: &Expr) -> Result<Option<Register>, String> {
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
