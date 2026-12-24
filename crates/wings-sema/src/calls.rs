use super::*;

impl Checker {
    pub(super) fn function_value_type(&self, function: &Name, captures: &[Name]) -> Type {
        let Some(&(symbol, _)) = self.functions.get(&function.text) else {
            return Type::Unknown;
        };
        let ty = self.symbols[symbol].ty.clone();
        match ty {
            Type::Function {
                mut parameters,
                result,
            } if captures.len() <= parameters.len() => {
                parameters.truncate(parameters.len() - captures.len());
                Type::Function { parameters, result }
            }
            other => other,
        }
    }

    /// Checks a call whose callee names a local/state binding. Returns `None`
    /// when the callee is a builtin callable so the caller can handle it.
    pub(super) fn check_local_call(
        &mut self,
        callee: &Name,
        arguments: &[Expr],
        scope: &HashMap<String, usize>,
        expression: &Expr,
    ) -> Option<Type> {
        if crate::types::is_builtin_callable(&callee.text) {
            return None;
        }
        let &symbol = scope.get(&callee.text)?;
        let ty = self.symbols[symbol].ty.clone();
        let Type::Function { parameters, result } = ty else {
            for argument in arguments {
                self.expression(argument, scope);
            }
            self.error("T012", "local/state bindings are not callable", callee.span);
            return Some(Type::Unknown);
        };
        self.references.push(Reference {
            source: self.source_id(),
            span: callee.span,
            symbol,
        });
        let mut arg_types = Vec::with_capacity(arguments.len());
        for argument in arguments {
            let value = match &argument.kind {
                ExprKind::Argument { label, value, .. } => {
                    if label.is_some() {
                        self.error(
                            "T013",
                            "named arguments require a direct function call",
                            argument.span,
                        );
                    }
                    value.as_ref()
                }
                _ => argument,
            };
            arg_types.push(self.expression(value, scope));
        }
        if arguments.len() != parameters.len() {
            self.error(
                "T013",
                format!(
                    "{} expects {} argument(s), found {}",
                    callee.text,
                    parameters.len(),
                    arguments.len()
                ),
                expression.span,
            );
        }
        for (index, (actual, argument)) in arg_types.iter().zip(arguments).enumerate() {
            if let Some((_, expected)) = parameters.get(index) {
                self.require(actual, expected, argument.span);
            }
        }
        Some(*result)
    }
}
