use crate::lower::*;
use wings_sema::stdlib::{Collection, Runtime};

impl Lowerer<'_> {
    pub(crate) fn callback(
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

    pub(crate) fn collection(
        &mut self,
        input: Register,
        receiver: &Expr,
        operation: Collection,
        arguments: &[Expr],
        span: Span,
    ) -> Result<Register, String> {
        let input_ty = self.instructions[input].ty;
        if input_ty.is_map() {
            let types = self.resolve_map_span(receiver.span)?;
            let seed = match operation {
                Collection::Keys => {
                    let ty = schema::ensure_list_schema(types.0, &mut self.schemas)?;
                    self.push(ty, Operation::EmptyInts)?
                }
                Collection::Values => {
                    let ty = schema::ensure_list_schema(types.1, &mut self.schemas)?;
                    self.push(ty, Operation::EmptyInts)?
                }
                _ => self.expression(&arguments[0])?,
            };
            let key = self.fresh_temp("acc");
            self.bindings.insert(key.clone(), seed);
            self.walk_map(input, None, vec![key.clone()], |lower, cursor| {
                let previous = lower.bindings[&key];
                let updated = match operation {
                    Collection::Keys => {
                        let index = lower.push(types.0, Operation::MapKeyAt(input, cursor))?;
                        lower.prepend(index, previous)?
                    }
                    Collection::Values => {
                        let value = lower.push(types.1, Operation::MapValAt(input, cursor))?;
                        lower.prepend(value, previous)?
                    }
                    _ => {
                        let index = lower.push(types.0, Operation::MapKeyAt(input, cursor))?;
                        let value = lower.push(types.1, Operation::MapValAt(input, cursor))?;
                        let next = lower.callback(&arguments[1], &[previous, index, value])?;
                        lower.coerce_value(next, lower.instructions[seed].ty)?
                    }
                };
                lower.bindings.insert(key.clone(), updated);
                Ok(())
            })?;
            return self
                .bindings
                .remove(&key)
                .ok_or_else(|| "missing map fold result".into());
        }
        let item = self.list_item_type(input)?;
        match operation {
            Collection::Sort => return self.sort_list(input, item),
            Collection::Find | Collection::Any | Collection::All => {
                return self.search_list(input, item, operation, &arguments[0]);
            }
            Collection::ListLen => {
                let zero = self.push(ValueType::Int, Operation::Constant(0))?;
                let one = self.push(ValueType::Int, Operation::Constant(1))?;
                return self.reduce_list(input, item, zero, |lower, acc, _| {
                    lower.push(ValueType::Int, Operation::Binary(Operator::Add, acc, one))
                });
            }
            Collection::Sum => {
                let zero = self.push(item, Operation::Constant(0))?;
                return self.reduce_list(input, item, zero, |lower, acc, value| {
                    lower.push(item, Operation::Binary(Operator::Add, acc, value))
                });
            }
            Collection::Min | Collection::Max => {
                return self.extreme(input, item, operation == Collection::Min);
            }
            Collection::MapItems | Collection::Filter | Collection::Fold => {}
            Collection::Keys | Collection::Values | Collection::MapFold => {
                return Err("expected a map".into());
            }
        }
        let (closure, rest) = arguments
            .split_last()
            .ok_or("missing collection callback")?;
        if operation == Collection::Fold {
            let seed = self.expression(&rest[0])?;
            return self.reduce_list(input, item, seed, |lower, acc, value| {
                let next = lower.callback(closure, &[acc, value])?;
                lower.coerce_value(next, lower.instructions[seed].ty)
            });
        }
        let element = self.resolve_list_elem_span(span)?;
        let ty = schema::ensure_list_schema(element, &mut self.schemas)?;
        let empty = self.push(ty, Operation::EmptyInts)?;
        let reversed = self.reduce_list(input, item, empty, |lower, acc, value| {
            let result = lower.callback(closure, &[value])?;
            if operation == Collection::Filter {
                lower.lower_branch_with(result, &[], |lower| lower.prepend(value, acc), |_| Ok(acc))
            } else {
                let mapped = lower.coerce_value(result, element)?;
                lower.prepend(mapped, acc)
            }
        })?;
        self.reverse_list(reversed, element)
    }

    fn search_list(
        &mut self,
        input: Register,
        item: ValueType,
        operation: Collection,
        closure: &Expr,
    ) -> Result<Register, String> {
        let find = operation == Collection::Find;
        let all = operation == Collection::All;
        let result = if find {
            if self.opt_inner_type(item).is_some() {
                item
            } else {
                schema::ensure_opt_record(item, &mut self.schemas, &mut self.opt_schemas)?
            }
        } else {
            ValueType::Bool
        };
        let initial = if find {
            self.default_value_for(result)?
        } else {
            self.push(result, Operation::Constant(i64::from(all)))?
        };
        let key = self.fresh_temp("match");
        self.bindings.insert(key.clone(), initial);
        self.walk_list(input, item, None, vec![key.clone()], |lower, value| {
            let predicate = lower.callback(closure, &[value])?;
            let stop = if all {
                lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, predicate, initial),
                )?
            } else {
                predicate
            };
            lower.lower_branch_with(
                stop,
                &[],
                |lower| {
                    let matched = if find {
                        lower.coerce_value(value, result)?
                    } else {
                        predicate
                    };
                    lower.bindings.insert(key.clone(), matched);
                    lower.break_loop(None)
                },
                |lower| lower.push(ValueType::Unit, Operation::Constant(0)),
            )?;
            Ok(())
        })?;
        self.bindings
            .remove(&key)
            .ok_or_else(|| "missing search result".into())
    }

    fn extreme(&mut self, input: Register, item: ValueType, min: bool) -> Result<Register, String> {
        let optional = schema::ensure_opt_record(item, &mut self.schemas, &mut self.opt_schemas)?;
        let empty = self.push(ValueType::Bool, Operation::IsEmptyInts(input))?;
        self.lower_branch_with(
            empty,
            &[],
            |lower| lower.default_value_for(optional),
            |lower| {
                let bound = match (item, min) {
                    (ValueType::Int, true) => i64::MAX,
                    (ValueType::Int, false) => i64::MIN,
                    (ValueType::Float, true) => f64::MAX.to_bits() as i64,
                    (ValueType::Float, false) => f64::MIN.to_bits() as i64,
                    _ => return Err("expected numeric list".into()),
                };
                let seed = lower.push(item, Operation::Constant(bound))?;
                let best = lower.reduce_list(input, item, seed, |lower, acc, value| {
                    if item == ValueType::Float {
                        let function = if min {
                            Runtime::FloatMin
                        } else {
                            Runtime::FloatMax
                        };
                        return lower.push(
                            item,
                            Operation::Stdlib {
                                function,
                                arguments: vec![acc, value],
                            },
                        );
                    }
                    let comparison = if min {
                        Comparison::Less
                    } else {
                        Comparison::Greater
                    };
                    let better =
                        lower.push(ValueType::Bool, Operation::Compare(comparison, value, acc))?;
                    lower.lower_branch_with(better, &[], |_| Ok(value), |_| Ok(acc))
                })?;
                lower.coerce_value(best, optional)
            },
        )
    }

    pub(crate) fn list_item_type(&self, list: Register) -> Result<ValueType, String> {
        match self.instructions[list].ty {
            ValueType::ListRef(index) => self
                .schemas
                .as_ref()
                .list_element(index)
                .ok_or_else(|| "invalid list schema index".into()),
            _ => Err("expected a list".into()),
        }
    }

    pub(crate) fn prepend(&mut self, value: Register, tail: Register) -> Result<Register, String> {
        let operation = if self.instructions[value].ty.is_reference() {
            Operation::PrependRef(value, tail)
        } else {
            Operation::PrependInt(value, tail)
        };
        self.push(self.instructions[tail].ty, operation)
    }

    pub(crate) fn reverse_list(
        &mut self,
        list: Register,
        element: ValueType,
    ) -> Result<Register, String> {
        let empty = self.push(self.instructions[list].ty, Operation::EmptyInts)?;
        self.reduce_list(list, element, empty, |lower, acc, item| {
            lower.prepend(item, acc)
        })
    }

    pub(crate) fn reduce_list(
        &mut self,
        list: Register,
        element: ValueType,
        seed: Register,
        mut step: impl FnMut(&mut Self, Register, Register) -> Result<Register, String>,
    ) -> Result<Register, String> {
        let key = self.fresh_temp("acc");
        self.bindings.insert(key.clone(), seed);
        self.walk_list(list, element, None, vec![key.clone()], |lower, value| {
            let next = step(lower, lower.bindings[&key], value)?;
            lower.bindings.insert(key.clone(), next);
            Ok(())
        })?;
        self.bindings
            .remove(&key)
            .ok_or_else(|| "missing list fold result".into())
    }
}
