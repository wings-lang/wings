use super::*;

impl Lowerer<'_> {
    pub(super) fn lower_coalesce_expr(
        &mut self,
        left: &Expr,
        right: &Expr,
        span: wings_source::Span,
    ) -> Result<Register, String> {
        let expected_opt = self.resolve_branch_target_span(span)?;
        let mut mutated = BTreeSet::new();
        collect_assigned_expr(right, &BTreeSet::new(), &mut mutated);
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|name| self.bindings.contains_key(name))
            .collect();
        if let Some((map, key, value_ty)) = self.direct_map_lookup(left, expected_opt)? {
            let present = self.push(ValueType::Bool, Operation::MapContains(map, key))?;
            return self.lower_branch_with(
                present,
                &mutated_keys,
                |this| this.push(value_ty, Operation::MapGet(map, key)),
                |this| this.expression(right),
            );
        }
        if let Some((receiver, index)) = direct_index_parts(left)
            && !self
                .map_types
                .is_some_and(|types| types.contains_key(&(self.source, left.span)))
        {
            let list = self.expression(receiver)?;
            let index_reg = self.expression(index)?;
            if self.instructions[list].ty == ValueType::ListRef {
                return self.lower_list_index_coalesce(
                    list,
                    index_reg,
                    right,
                    expected_opt,
                    &mutated_keys,
                );
            }
            let left_reg = self.lower_subscript(list, index_reg, left.span)?;
            return self.lower_coalesce_value(left_reg, right, expected_opt, &mutated_keys);
        }
        let left_reg = self.expression(left)?;
        self.lower_coalesce_value(left_reg, right, expected_opt, &mutated_keys)
    }

    fn lower_coalesce_value(
        &mut self,
        left_reg: Register,
        right: &Expr,
        expected_opt: Option<ValueType>,
        mutated_keys: &[String],
    ) -> Result<Register, String> {
        let present = self.lower_opt_is_present(left_reg)?;
        self.lower_branch_with(
            present,
            mutated_keys,
            |this| {
                if let Some(target_ty) = expected_opt {
                    this.coerce_value(left_reg, target_ty)
                } else {
                    this.lower_opt_unwrap(left_reg)
                }
            },
            |this| {
                let rhs = this.expression(right)?;
                if let Some(target_ty) = expected_opt {
                    this.coerce_value(rhs, target_ty)
                } else {
                    Ok(rhs)
                }
            },
        )
    }
}

fn direct_index_parts(expression: &Expr) -> Option<(&Expr, &Expr)> {
    let ExprKind::MethodCall {
        receiver,
        method,
        arguments,
    } = &expression.kind
    else {
        return None;
    };
    if method.text != "$index" || arguments.len() != 1 {
        return None;
    }
    Some((receiver, &arguments[0]))
}
