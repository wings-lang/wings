use super::*;

impl Lowerer<'_> {
    pub(super) fn apply_binary_op(
        &mut self,
        operator: BinaryOperator,
        left: Register,
        right: Register,
    ) -> Result<Register, String> {
        if self.instructions[left].ty == ValueType::StringRef
            || self.instructions[right].ty == ValueType::StringRef
        {
            self.retype_diverging(left, ValueType::StringRef);
            self.retype_diverging(right, ValueType::StringRef);
            match operator {
                BinaryOperator::Add => {
                    return self.push(ValueType::StringRef, Operation::ConcatStrings(left, right));
                }
                BinaryOperator::Equal => {
                    return self.push(ValueType::Bool, Operation::EqualStrings(left, right));
                }
                BinaryOperator::NotEqual => {
                    let equal = self.push(ValueType::Bool, Operation::EqualStrings(left, right))?;
                    let false_value = self.push(ValueType::Bool, Operation::Constant(0))?;
                    return self.push(
                        ValueType::Bool,
                        Operation::Compare(Comparison::Equal, equal, false_value),
                    );
                }
                _ => return Err("unsupported string binary operator".into()),
            }
        }
        if self.instructions[left].ty == ValueType::JsonRef
            || self.instructions[right].ty == ValueType::JsonRef
        {
            self.retype_diverging(left, ValueType::JsonRef);
            self.retype_diverging(right, ValueType::JsonRef);
            // Canonical documents compare by byte equality, which is exactly
            // deep structural equality for JSON values.
            return match operator {
                BinaryOperator::Equal => {
                    self.push(ValueType::Bool, Operation::EqualStrings(left, right))
                }
                BinaryOperator::NotEqual => {
                    let equal = self.push(ValueType::Bool, Operation::EqualStrings(left, right))?;
                    let false_value = self.push(ValueType::Bool, Operation::Constant(0))?;
                    self.push(
                        ValueType::Bool,
                        Operation::Compare(Comparison::Equal, equal, false_value),
                    )
                }
                _ => Err("unsupported json binary operator".into()),
            };
        }
        if self.instructions[left].ty == ValueType::BytesRef
            || self.instructions[right].ty == ValueType::BytesRef
        {
            self.retype_diverging(left, ValueType::BytesRef);
            self.retype_diverging(right, ValueType::BytesRef);
            return match operator {
                BinaryOperator::Add => {
                    self.push(ValueType::BytesRef, Operation::ConcatBytes(left, right))
                }
                _ => Err("unsupported bytes binary operator".into()),
            };
        }
        if matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual) {
            let left_null = self.null_regs.contains(&left);
            let right_null = self.null_regs.contains(&right);
            if left_null || right_null {
                let other = if left_null { right } else { left };
                return if operator == BinaryOperator::Equal {
                    self.lower_opt_is_null(other)
                } else {
                    self.lower_opt_is_present(other)
                };
            }
            let lt = self.instructions[left].ty;
            let rt = self.instructions[right].ty;
            if self.is_diverging(left) && !self.is_diverging(right) {
                self.retype_diverging(left, rt);
            } else if !self.is_diverging(left) && self.is_diverging(right) {
                self.retype_diverging(right, lt);
            }
        } else {
            // Both operands must share one numeric type (sema enforces it);
            // diverging registers adopt the other operand's type instead of
            // always Int so float arithmetic keeps its float typing.
            let lt = self.instructions[left].ty;
            let rt = self.instructions[right].ty;
            if self.is_diverging(left) && !self.is_diverging(right) {
                self.retype_diverging(left, rt);
            } else if !self.is_diverging(left) && self.is_diverging(right) {
                self.retype_diverging(right, lt);
            } else {
                self.retype_diverging(left, ValueType::Int);
                self.retype_diverging(right, ValueType::Int);
            }
        }
        let operation = match operator {
            BinaryOperator::Add => Operation::Binary(Operator::Add, left, right),
            BinaryOperator::Subtract => Operation::Binary(Operator::Subtract, left, right),
            BinaryOperator::Multiply => Operation::Binary(Operator::Multiply, left, right),
            BinaryOperator::Divide => Operation::Binary(Operator::Divide, left, right),
            BinaryOperator::Remainder => Operation::Binary(Operator::Remainder, left, right),
            BinaryOperator::BitAnd => Operation::Binary(Operator::BitAnd, left, right),
            BinaryOperator::BitOr => Operation::Binary(Operator::BitOr, left, right),
            BinaryOperator::BitXor => Operation::Binary(Operator::BitXor, left, right),
            BinaryOperator::Shl => Operation::Binary(Operator::Shl, left, right),
            BinaryOperator::Shr => Operation::Binary(Operator::Shr, left, right),
            BinaryOperator::Equal => Operation::Compare(Comparison::Equal, left, right),
            BinaryOperator::NotEqual => Operation::Compare(Comparison::NotEqual, left, right),
            BinaryOperator::Less => Operation::Compare(Comparison::Less, left, right),
            BinaryOperator::LessEqual => Operation::Compare(Comparison::LessEqual, left, right),
            BinaryOperator::Greater => Operation::Compare(Comparison::Greater, left, right),
            BinaryOperator::GreaterEqual => {
                Operation::Compare(Comparison::GreaterEqual, left, right)
            }
            BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Coalesce => {
                unreachable!("short-circuit handled early")
            }
        };
        let ty = if matches!(operation, Operation::Compare(..)) {
            ValueType::Bool
        } else if self.instructions[left].ty == ValueType::Float {
            ValueType::Float
        } else {
            ValueType::Int
        };
        self.push(ty, operation)
    }

    /// Rebuilds the record chain for `base.fields = rhs` bottom-up.
    ///
    /// `rhs_reg` must already be evaluated: the caller evaluates the
    /// right-hand side before re-reading the base binding so a right-hand
    /// side that itself assigns the same base cannot be overwritten by a
    /// stale pre-evaluation snapshot.
    pub(super) fn lower_deep_assign(
        &mut self,
        base_reg: Register,
        fields: &[Name],
        operator: Option<BinaryOperator>,
        rhs_reg: Register,
    ) -> Result<Register, String> {
        if fields.is_empty() {
            let target_ty = self.instructions[base_reg].ty;
            return match operator {
                None => self.coerce_value(rhs_reg, target_ty),
                Some(op) => {
                    let result = self.apply_binary_op(op, base_reg, rhs_reg)?;
                    self.coerce_value(result, target_ty)
                }
            };
        }
        let ValueType::RecordRef(schema) = self.instructions[base_reg].ty else {
            return Err("expected struct value in field assignment".into());
        };
        let schema_fields = self.records[usize::from(schema)].fields.clone();
        let (target_idx, (_, target_ty)) = schema_fields
            .iter()
            .enumerate()
            .find(|(_, (name, _))| name == &fields[0].text)
            .ok_or("unknown struct field in assignment")?;
        let target_ty = *target_ty;

        let new_child = if fields.len() == 1 {
            let value = match operator {
                None => rhs_reg,
                Some(op) => {
                    let old_child = self.push(
                        target_ty,
                        Operation::RecordField {
                            value: base_reg,
                            field: target_idx,
                        },
                    )?;
                    self.apply_binary_op(op, old_child, rhs_reg)?
                }
            };
            self.coerce_value(value, target_ty)?
        } else {
            let old_child = self.push(
                target_ty,
                Operation::RecordField {
                    value: base_reg,
                    field: target_idx,
                },
            )?;
            self.lower_deep_assign(old_child, &fields[1..], operator, rhs_reg)?
        };

        let mut new_args = Vec::with_capacity(schema_fields.len());
        for (idx, (_, f_ty)) in schema_fields.into_iter().enumerate() {
            if idx == target_idx {
                new_args.push(new_child);
            } else {
                new_args.push(self.push(
                    f_ty,
                    Operation::RecordField {
                        value: base_reg,
                        field: idx,
                    },
                )?);
            }
        }
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: new_args,
            },
        )
    }

    pub(super) fn statements_with_tail(
        &mut self,
        statements: &[Statement],
        tail: Option<&Expr>,
    ) -> Result<Register, String> {
        let mut last_diverging: Option<Register> = None;
        for (idx, statement) in statements.iter().enumerate() {
            match statement {
                Statement::Let { name, value, .. } => {
                    let register = self.expression(value)?;
                    let register = if let Some(target_ty) = self.resolve_optional_span(name.span)? {
                        self.coerce_value(register, target_ty)?
                    } else {
                        register
                    };
                    if name.text != "_" && !name.text.is_empty() {
                        let prev = self.bindings.insert(name.text.clone(), register);
                        if let Some(scope) = self.shadow_scopes.last_mut() {
                            scope.entry(name.text.clone()).or_insert(prev);
                        }
                    }
                }
                Statement::LetElse {
                    pattern,
                    value,
                    else_branch,
                    ..
                } => {
                    return self.lower_let_else(
                        pattern,
                        value,
                        else_branch,
                        &statements[idx + 1..],
                        tail,
                    );
                }
                Statement::Assign {
                    target,
                    operator,
                    value,
                } => {
                    // Evaluate the right-hand side before reading the target
                    // binding: `p.a = if c { p.b = x; y } else { z }` mutates
                    // `p` during evaluation, and reconstructing the assignment
                    // from the pre-evaluation snapshot would silently discard
                    // that mutation.
                    let rhs = self.expression(value)?;
                    let current = self.bindings[&target.base.text];
                    let updated =
                        self.lower_deep_assign(current, &target.fields, *operator, rhs)?;
                    self.bindings.insert(target.base.text.clone(), updated);
                }
                Statement::Expr(value) => {
                    let reg = self.expression(value)?;
                    if self.is_diverging(reg) {
                        last_diverging = Some(reg);
                    }
                }
                Statement::While { condition, body } => {
                    let mut mutated = BTreeSet::new();
                    collect_assigned_expr(condition, &BTreeSet::new(), &mut mutated);
                    collect_assigned_block(body, &mut BTreeSet::new(), &mut mutated);
                    let carried: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    self.lower_loop_with(
                        &carried,
                        |this| this.expression(condition),
                        |this| this.unit_block(body),
                    )?;
                }
                Statement::ForRange {
                    binding,
                    start,
                    end,
                    inclusive,
                    body,
                    ..
                } => {
                    let start_reg = self.expression(start)?;
                    let end_reg = self.expression(end)?;
                    let cur_key = self.fresh_temp("for_cur");
                    self.bindings.insert(cur_key.clone(), start_reg);

                    let mut mutated = BTreeSet::new();
                    let mut shadowed = BTreeSet::new();
                    if binding.text != "_" && !binding.text.is_empty() {
                        shadowed.insert(binding.text.clone());
                    }
                    collect_assigned_block(body, &mut shadowed, &mut mutated);
                    let mut carried: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    carried.push(cur_key.clone());

                    if *inclusive {
                        let init_done = self.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Greater, start_reg, end_reg),
                        )?;
                        let done_key = self.fresh_temp("for_done");
                        self.bindings.insert(done_key.clone(), init_done);
                        carried.push(done_key.clone());
                        carried.sort();

                        self.lower_loop_with(
                            &carried,
                            |this| {
                                let done = this.bindings[&done_key];
                                let zero = this.push(ValueType::Bool, Operation::Constant(0))?;
                                this.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, done, zero),
                                )
                            },
                            |this| {
                                let cur = this.bindings[&cur_key];
                                let at_end = this.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, cur, end_reg),
                                )?;
                                let step_keys = vec![cur_key.clone(), done_key.clone()];
                                this.lower_branch_with(
                                    at_end,
                                    &step_keys,
                                    |b| {
                                        let t = b.push(ValueType::Bool, Operation::Constant(1))?;
                                        b.bindings.insert(done_key.clone(), t);
                                        b.push(ValueType::Unit, Operation::Constant(0))
                                    },
                                    |b| {
                                        let one = b.push(ValueType::Int, Operation::Constant(1))?;
                                        let next = b.push(
                                            ValueType::Int,
                                            Operation::Binary(Operator::Add, cur, one),
                                        )?;
                                        b.bindings.insert(cur_key.clone(), next);
                                        b.push(ValueType::Unit, Operation::Constant(0))
                                    },
                                )?;
                                let saved_outer = this.bindings.get(&binding.text).copied();
                                if binding.text != "_" && !binding.text.is_empty() {
                                    this.bindings.insert(binding.text.clone(), cur);
                                }
                                this.unit_block(body)?;
                                if let Some(prev) = saved_outer {
                                    this.bindings.insert(binding.text.clone(), prev);
                                } else {
                                    this.bindings.remove(&binding.text);
                                }
                                Ok(())
                            },
                        )?;
                        self.bindings.remove(&done_key);
                    } else {
                        carried.sort();
                        self.lower_loop_with(
                            &carried,
                            |this| {
                                let cur = this.bindings[&cur_key];
                                this.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Less, cur, end_reg),
                                )
                            },
                            |this| {
                                let cur = this.bindings[&cur_key];
                                let one = this.push(ValueType::Int, Operation::Constant(1))?;
                                let next = this.push(
                                    ValueType::Int,
                                    Operation::Binary(Operator::Add, cur, one),
                                )?;
                                this.bindings.insert(cur_key.clone(), next);
                                let saved_outer = this.bindings.get(&binding.text).copied();
                                if binding.text != "_" && !binding.text.is_empty() {
                                    this.bindings.insert(binding.text.clone(), cur);
                                }
                                this.unit_block(body)?;
                                if let Some(prev) = saved_outer {
                                    this.bindings.insert(binding.text.clone(), prev);
                                } else {
                                    this.bindings.remove(&binding.text);
                                }
                                Ok(())
                            },
                        )?;
                    }
                    self.bindings.remove(&cur_key);
                }
                Statement::ForList {
                    binding,
                    list,
                    body,
                    ..
                } => {
                    use wings_ir::ScalarListCursor;
                    let list_reg = self.expression(list)?;
                    if matches!(
                        self.instructions[list_reg].ty,
                        ValueType::BytesRef | ValueType::JsonRef
                    ) {
                        self.lower_indexed_loop(list_reg, binding, body)?;
                        continue;
                    }
                    let elem_vty = self.resolve_list_elem_span(list.span)?;
                    let cursor_key = self.fresh_temp("for_list");
                    self.bindings.insert(cursor_key.clone(), list_reg);

                    let mut mutated = BTreeSet::new();
                    let mut shadowed = BTreeSet::new();
                    if binding.text != "_" && !binding.text.is_empty() {
                        shadowed.insert(binding.text.clone());
                    }
                    collect_assigned_block(body, &mut shadowed, &mut mutated);
                    let mut carried: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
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
                        &carried,
                        |this| {
                            let cur = this.bindings[&cursor_key];
                            if let Some(key) = &index_key {
                                return this.push(
                                    ValueType::Bool,
                                    Operation::ListCursor(
                                        ScalarListCursor::HasNext,
                                        cur,
                                        this.bindings[key],
                                    ),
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
                                let next =
                                    this.push(ValueType::Int, read(ScalarListCursor::NextIndex))?;
                                this.bindings.insert(key.clone(), next);
                                (head, tail)
                            } else {
                                (
                                    this.push(elem_vty, Operation::HeadRef(cur))?,
                                    this.push(cur_ty, Operation::TailRefs(cur))?,
                                )
                            };
                            this.bindings.insert(cursor_key.clone(), tail);
                            let saved_outer = this.bindings.get(&binding.text).copied();
                            if binding.text != "_" && !binding.text.is_empty() {
                                this.bindings.insert(binding.text.clone(), head);
                            }
                            this.unit_block(body)?;
                            if let Some(prev) = saved_outer {
                                this.bindings.insert(binding.text.clone(), prev);
                            } else {
                                this.bindings.remove(&binding.text);
                            }
                            Ok(())
                        },
                    )?;
                    self.bindings.remove(&cursor_key);
                    if let Some(key) = index_key {
                        self.bindings.remove(&key);
                    }
                }
                Statement::ForMap {
                    key,
                    value,
                    map,
                    body,
                    ..
                } => {
                    self.lower_for_map(key, value, map, body)?;
                }
            }
        }
        match tail {
            Some(tail_expr) => self.expression(tail_expr),
            None => match last_diverging {
                Some(reg) => Ok(reg),
                None => self.push(ValueType::Unit, Operation::Constant(0)),
            },
        }
    }
}
