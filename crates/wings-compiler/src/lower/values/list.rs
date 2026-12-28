use crate::lower::*;
use wings_ir::ScalarListCursor;

pub(crate) enum DirectListIndex {
    Int { found: Register, item: Register },
    Value(Register),
}

pub(crate) fn direct_index_parts(expression: &Expr) -> Option<(&Expr, &Expr)> {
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

impl Lowerer<'_> {
    pub(crate) fn lower_subscript(
        &mut self,
        receiver: Register,
        key: Register,
        span: Span,
    ) -> Result<Register, String> {
        match self.instructions[receiver].ty {
            ValueType::MapRef(_) => {
                let (_, value) = self.resolve_map_span(span)?;
                let optional =
                    schema::ensure_opt_record(value, &mut self.schemas, &mut self.opt_schemas)?;
                self.lower_map_get(receiver, key, span, optional)
            }
            ValueType::JsonRef => {
                let optional = schema::ensure_opt_record(
                    ValueType::JsonRef,
                    &mut self.schemas,
                    &mut self.opt_schemas,
                )?;
                let ValueType::RecordRef(schema) = optional else {
                    return Err("invalid JSON optional schema".into());
                };
                let operation = if self.instructions[key].ty == ValueType::StringRef {
                    Operation::JsonGet {
                        schema,
                        value: receiver,
                        key,
                    }
                } else {
                    Operation::JsonAt {
                        schema,
                        value: receiver,
                        index: key,
                    }
                };
                self.push(optional, operation)
            }
            ValueType::ListRef(schema) => {
                let elem = self
                    .schemas
                    .as_ref()
                    .list_element(schema)
                    .ok_or_else(|| "invalid list schema index".to_string())?;
                self.list_at(receiver, key, elem)
            }
            _ => Err("invalid subscript receiver".into()),
        }
    }

    fn list_at(
        &mut self,
        list: Register,
        index: Register,
        element: ValueType,
    ) -> Result<Register, String> {
        let optional = if self.opt_inner_type(element).is_some() {
            element
        } else {
            schema::ensure_opt_record(element, &mut self.schemas, &mut self.opt_schemas)?
        };
        let position = self.fresh_temp("position");
        let item = self.fresh_temp("item");
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let negative = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Less, index, zero),
        )?;
        self.lower_branch_with(
            negative,
            &[],
            |lower| lower.default_value_for(optional),
            |lower| {
                let absent = lower.default_value_for(optional)?;
                lower.bindings.insert(item.clone(), absent);
                lower.bindings.insert(position.clone(), zero);
                lower.walk_list(
                    list,
                    element,
                    None,
                    vec![position.clone(), item.clone()],
                    |lower, head| {
                        let offset = lower.bindings[&position];
                        let found = lower.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, offset, index),
                        )?;
                        lower.lower_branch_with(
                            found,
                            &[],
                            |lower| {
                                let result = lower.coerce_value(head, optional)?;
                                lower.bindings.insert(item.clone(), result);
                                lower.break_loop(None)
                            },
                            |lower| lower.push(ValueType::Unit, Operation::Constant(0)),
                        )?;
                        let one = lower.push(ValueType::Int, Operation::Constant(1))?;
                        let next = lower.push(
                            ValueType::Int,
                            Operation::Binary(Operator::Add, offset, one),
                        )?;
                        lower.bindings.insert(position.clone(), next);
                        Ok(())
                    },
                )?;
                lower.bindings.remove(&position);
                lower
                    .bindings
                    .remove(&item)
                    .ok_or_else(|| "missing subscript result".into())
            },
        )
    }

    /// Evaluates `expr`, or directly probes `(found, item)` when `expr` is an
    /// `[int]` list subscript without building an intermediate `$Opt$int` record.
    pub(crate) fn eval_or_probe_int_list_index(
        &mut self,
        expr: &Expr,
    ) -> Result<DirectListIndex, String> {
        if let Some((receiver, index)) = direct_index_parts(expr)
            && !self
                .map_types
                .is_some_and(|types| types.contains_key(&(self.source, expr.span)))
        {
            let list = self.expression(receiver)?;
            let index_reg = self.expression(index)?;
            if self
                .schemas
                .as_ref()
                .is_int_list(self.instructions[list].ty)
            {
                let (found, item) = self.lower_int_list_index_probe(list, index_reg)?;
                return Ok(DirectListIndex::Int { found, item });
            }
            return Ok(DirectListIndex::Value(
                self.lower_subscript(list, index_reg, expr.span)?,
            ));
        }
        Ok(DirectListIndex::Value(self.expression(expr)?))
    }

    /// Walks an `[int]` list for `index` without constructing an `$Opt$int`
    /// record, returning `(found: Bool, item: Int)`.
    pub(crate) fn lower_int_list_index_probe(
        &mut self,
        list: Register,
        index: Register,
    ) -> Result<(Register, Register), String> {
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let negative = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Less, index, zero),
        )?;
        // A negative index walks an empty list, so the single miss branch
        // serves both negative and out-of-range misses without duplicating
        // fallback code.
        let list_ty = self.instructions[list].ty;
        let cursor = self.lower_branch_with(
            negative,
            &[],
            |this| this.push(list_ty, Operation::EmptyInts),
            |_| Ok(list),
        )?;
        let absent_item = self.push(ValueType::Int, Operation::Constant(0))?;
        let absent_found = self.push(ValueType::Bool, Operation::Constant(0))?;
        let position_key = self.fresh_temp("position");
        let found_key = self.fresh_temp("found");
        let item_key = self.fresh_temp("item");
        self.bindings.insert(position_key.clone(), zero);
        self.bindings.insert(found_key.clone(), absent_found);
        self.bindings.insert(item_key.clone(), absent_item);
        self.walk_list(
            cursor,
            ValueType::Int,
            None,
            vec![position_key.clone(), found_key.clone(), item_key.clone()],
            |lower, head| {
                let offset = lower.bindings[&position_key];
                let found = lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, offset, index),
                )?;
                lower.lower_branch_with(
                    found,
                    &[],
                    |lower| {
                        let present = lower.push(ValueType::Bool, Operation::Constant(1))?;
                        lower.bindings.insert(found_key.clone(), present);
                        lower.bindings.insert(item_key.clone(), head);
                        lower.break_loop(None)
                    },
                    |lower| lower.push(ValueType::Unit, Operation::Constant(0)),
                )?;
                let one = lower.push(ValueType::Int, Operation::Constant(1))?;
                let next = lower.push(
                    ValueType::Int,
                    Operation::Binary(Operator::Add, offset, one),
                )?;
                lower.bindings.insert(position_key.clone(), next);
                Ok(())
            },
        )?;
        self.bindings.remove(&position_key);
        let found = self
            .bindings
            .remove(&found_key)
            .ok_or("missing list index found")?;
        let item = self
            .bindings
            .remove(&item_key)
            .ok_or("missing list index item")?;
        Ok((found, item))
    }

    /// Lowers `list[index] ?? fallback` for `[int]` lists without building the
    /// intermediate `int?` record: the list and index are evaluated once, the
    /// index is walked directly, and the fallback expression is lowered once
    /// and only evaluated for a negative or out-of-range index.
    pub(crate) fn lower_list_index_coalesce(
        &mut self,
        list: Register,
        index: Register,
        right: &Expr,
        expected_opt: Option<ValueType>,
        mutated_keys: &[String],
    ) -> Result<Register, String> {
        let (found, item) = self.lower_int_list_index_probe(list, index)?;
        self.lower_branch_with(
            found,
            mutated_keys,
            |this| {
                if let Some(target_ty) = expected_opt {
                    this.coerce_value(item, target_ty)
                } else {
                    Ok(item)
                }
            },
            |this| this.lower_coalesce_fallback(right, expected_opt),
        )
    }

    fn lower_coalesce_fallback(
        &mut self,
        right: &Expr,
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let rhs = self.expression(right)?;
        if let Some(target_ty) = expected_opt {
            self.coerce_value(rhs, target_ty)
        } else {
            Ok(rhs)
        }
    }

    pub(crate) fn break_loop(&mut self, label: Option<&Name>) -> Result<Register, String> {
        let (depth, values) = self.collect_loop_jump_values(label)?;
        let reg = self.push(ValueType::Unit, Operation::Break { depth, values })?;
        self.diverging.insert(reg);
        Ok(reg)
    }

    pub(crate) fn walk_list(
        &mut self,
        list_reg: Register,
        elem_vty: ValueType,
        label: Option<&Name>,
        mut carried: Vec<String>,
        mut visit: impl FnMut(&mut Self, Register) -> Result<(), String>,
    ) -> Result<(), String> {
        let cursor_key = self.fresh_temp("for_list");
        self.bindings.insert(cursor_key.clone(), list_reg);

        carried.push(cursor_key.clone());
        let index_key = if elem_vty.is_reference() {
            None
        } else {
            let key = self.fresh_temp("for_index");
            let zero = self.push(ValueType::Int, Operation::Constant(0))?;
            self.bindings.insert(key.clone(), zero);
            carried.push(key.clone());
            Some(key)
        };
        carried.sort();

        self.lower_loop_with(
            label,
            &carried,
            |this| {
                let cur = this.bindings[&cursor_key];
                if let Some(key) = &index_key {
                    return this.push(
                        ValueType::Bool,
                        Operation::ListCursor(ScalarListCursor::HasNext, cur, this.bindings[key]),
                    );
                }
                let empty = this.push(ValueType::Bool, Operation::IsEmptyInts(cur))?;
                let zero = this.push(ValueType::Bool, Operation::Constant(0))?;
                this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, empty, zero),
                )
            },
            |this| {
                let cur = this.bindings[&cursor_key];
                let cur_ty = this.instructions[cur].ty;
                let (head, tail) = if let Some(key) = &index_key {
                    let index = this.bindings[key];
                    let read = |part| Operation::ListCursor(part, cur, index);
                    let head = this.push(elem_vty, read(ScalarListCursor::Item))?;
                    let tail = this.push(cur_ty, read(ScalarListCursor::NextList))?;
                    let next = this.push(ValueType::Int, read(ScalarListCursor::NextIndex))?;
                    this.bindings.insert(key.clone(), next);
                    (head, tail)
                } else {
                    (
                        this.push(elem_vty, Operation::HeadRef(cur))?,
                        this.push(cur_ty, Operation::TailRefs(cur))?,
                    )
                };
                this.bindings.insert(cursor_key.clone(), tail);
                visit(this, head)
            },
        )?;
        self.bindings.remove(&cursor_key);
        if let Some(key) = index_key {
            self.bindings.remove(&key);
        }
        Ok(())
    }

    pub(crate) fn lower_list_comprehension(
        &mut self,
        binding: &Name,
        list: &Expr,
        conditions: &[(Option<MatchPattern>, Expr)],
        body: &Expr,
        span: Span,
    ) -> Result<Register, String> {
        let list_reg = self.expression(list)?;
        let out_elem_vty = self.resolve_list_elem_span(span)?;
        let out_list_ty = schema::ensure_list_schema(out_elem_vty, &mut self.schemas)?;
        let rev_key = self.fresh_temp("comp_rev");
        let empty_rev = self.push(out_list_ty, Operation::EmptyInts)?;
        self.bindings.insert(rev_key.clone(), empty_rev);

        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        if binding.text != "_" && !binding.text.is_empty() {
            shadowed.insert(binding.text.clone());
        }
        for (pattern, guard) in conditions {
            collect_assigned_expr(guard, &shadowed, &mut mutated);
            if let Some(pattern) = pattern {
                crate::lower::control::assigned::collect_pattern_bindings(pattern, &mut shadowed);
            }
        }
        collect_assigned_expr(body, &shadowed, &mut mutated);
        let mut carried: Vec<String> = mutated
            .into_iter()
            .filter(|k| self.bindings.contains_key(k))
            .collect();
        carried.push(rev_key.clone());
        carried.sort();
        let branch_mutated = carried.clone();

        let prepend_body = |this: &mut Self| -> Result<(), String> {
            let val = this.expression(body)?;
            let val = this.coerce_value(val, out_elem_vty)?;
            let cur_rev = this.bindings[&rev_key];
            let op = if out_elem_vty.is_reference() {
                Operation::PrependRef(val, cur_rev)
            } else {
                Operation::PrependInt(val, cur_rev)
            };
            let next_rev = this.push(out_list_ty, op)?;
            this.bindings.insert(rev_key.clone(), next_rev);
            Ok(())
        };

        let step_item = |this: &mut Self, head: Register| -> Result<(), String> {
            let saved_outer = this.bindings.get(&binding.text).copied();
            if binding.text != "_" && !binding.text.is_empty() {
                this.bindings.insert(binding.text.clone(), head);
            }
            let res = if conditions.is_empty() {
                prepend_body(this)
            } else {
                this.lower_conditions_unit(conditions, &branch_mutated, &prepend_body)
            };
            if let Some(prev) = saved_outer {
                this.bindings.insert(binding.text.clone(), prev);
            } else {
                this.bindings.remove(&binding.text);
            }
            res
        };

        if matches!(
            self.instructions[list_reg].ty,
            ValueType::BytesRef | ValueType::JsonRef
        ) {
            self.walk_indexed(list_reg, carried, step_item)?;
        } else {
            let in_elem_vty = self.resolve_list_elem_span(list.span)?;
            self.walk_list(list_reg, in_elem_vty, None, carried, step_item)?;
        }

        let rev_reg = self
            .bindings
            .remove(&rev_key)
            .ok_or("missing comprehension accumulator")?;
        let out_key = self.fresh_temp("comp_out");
        let empty_out = self.push(out_list_ty, Operation::EmptyInts)?;
        self.bindings.insert(out_key.clone(), empty_out);
        self.walk_list(
            rev_reg,
            out_elem_vty,
            None,
            vec![out_key.clone()],
            |this, item| {
                let cur_out = this.bindings[&out_key];
                let op = if out_elem_vty.is_reference() {
                    Operation::PrependRef(item, cur_out)
                } else {
                    Operation::PrependInt(item, cur_out)
                };
                let next_out = this.push(out_list_ty, op)?;
                this.bindings.insert(out_key.clone(), next_out);
                Ok(())
            },
        )?;
        self.bindings
            .remove(&out_key)
            .ok_or_else(|| "missing comprehension output".into())
    }
}
