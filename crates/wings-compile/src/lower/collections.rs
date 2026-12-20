use super::*;

impl Lowerer<'_> {
    pub(super) fn callback(
        &mut self,
        closure: &Expr,
        arguments: &[Register],
    ) -> Result<Register, String> {
        let ExprKind::Closure { parameters, body } = &closure.kind else {
            return Err("missing inline callback".into());
        };
        let outer = self.bindings.clone();
        for (binding, value) in parameters.iter().zip(arguments) {
            if binding.text != "_" {
                self.bindings.insert(binding.text.clone(), *value);
            }
        }
        let result = self.expression(body);
        self.bindings = outer;
        result
    }

    pub(super) fn collection(
        &mut self,
        input: Register,
        receiver: &Expr,
        method: &Name,
        arguments: &[Expr],
        span: Span,
    ) -> Result<Register, String> {
        let (closure, rest) = arguments
            .split_last()
            .ok_or("missing collection callback")?;
        let input_ty = self.instructions[input].ty;
        if input_ty == ValueType::MapRef {
            let types = self.resolve_map_span(receiver.span)?;
            let seed = self.expression(&rest[0])?;
            let key = self.fresh_temp("acc");
            self.bindings.insert(key.clone(), seed);
            self.walk_map(input, vec![key.clone()], |lower, cursor| {
                let index = lower.push(types.0, Operation::MapKeyAt(input, cursor))?;
                let value = lower.push(types.1, Operation::MapValAt(input, cursor))?;
                let previous = lower.bindings[&key];
                let next = lower.callback(closure, &[previous, index, value])?;
                let updated = lower.coerce_value(next, lower.instructions[seed].ty)?;
                lower.bindings.insert(key.clone(), updated);
                Ok(())
            })?;
            return self
                .bindings
                .remove(&key)
                .ok_or_else(|| "missing map fold result".into());
        }
        let item = self.list_item_type(input)?;
        if method.text == "fold" {
            let seed = self.expression(&rest[0])?;
            return self.reduce_list(input, item, seed, |lower, acc, value| {
                let next = lower.callback(closure, &[acc, value])?;
                lower.coerce_value(next, lower.instructions[seed].ty)
            });
        }
        let element = self.resolve_list_elem_span(span)?;
        let ty = schema::ensure_list_schema(element, &mut self.list_schemas)?;
        let empty = self.push(ty, Operation::EmptyInts)?;
        let reversed = self.reduce_list(input, item, empty, |lower, acc, value| {
            let result = lower.callback(closure, &[value])?;
            if method.text == "filter" {
                lower.lower_branch_with(result, &[], |lower| lower.prepend(value, acc), |_| Ok(acc))
            } else {
                let mapped = lower.coerce_value(result, element)?;
                lower.prepend(mapped, acc)
            }
        })?;
        self.reverse_list(reversed, element)
    }

    pub(super) fn list_item_type(&self, list: Register) -> Result<ValueType, String> {
        match self.instructions[list].ty {
            ValueType::ListRef => Ok(ValueType::Int),
            ValueType::TypedListRef(index) => Ok(self.list_schemas[usize::from(index)]),
            _ => Err("expected a list".into()),
        }
    }

    pub(super) fn prepend(&mut self, value: Register, tail: Register) -> Result<Register, String> {
        let operation = if self.instructions[value].ty.is_reference() {
            Operation::PrependRef(value, tail)
        } else {
            Operation::PrependInt(value, tail)
        };
        self.push(self.instructions[tail].ty, operation)
    }

    pub(super) fn reverse_list(
        &mut self,
        list: Register,
        element: ValueType,
    ) -> Result<Register, String> {
        let empty = self.push(self.instructions[list].ty, Operation::EmptyInts)?;
        self.reduce_list(list, element, empty, |lower, acc, item| {
            lower.prepend(item, acc)
        })
    }

    pub(super) fn reduce_list(
        &mut self,
        list: Register,
        element: ValueType,
        seed: Register,
        mut step: impl FnMut(&mut Self, Register, Register) -> Result<Register, String>,
    ) -> Result<Register, String> {
        let key = self.fresh_temp("acc");
        self.bindings.insert(key.clone(), seed);
        self.walk_list(list, element, vec![key.clone()], |lower, value| {
            let next = step(lower, lower.bindings[&key], value)?;
            lower.bindings.insert(key.clone(), next);
            Ok(())
        })?;
        self.bindings
            .remove(&key)
            .ok_or_else(|| "missing list fold result".into())
    }
}
