use super::*;
use wings_ir::ScalarListCursor;

impl Lowerer<'_> {
    pub(super) fn lower_subscript(
        &mut self,
        receiver: Register,
        key: Register,
        span: Span,
    ) -> Result<Register, String> {
        match self.instructions[receiver].ty {
            ValueType::MapRef => {
                let (_, value) = self.resolve_map_span(span)?;
                let optional =
                    schema::ensure_opt_record(value, &mut self.records, &mut self.opt_schemas)?;
                self.lower_map_get(receiver, key, span, optional)
            }
            ValueType::JsonRef => {
                let optional = schema::ensure_opt_record(
                    ValueType::JsonRef,
                    &mut self.records,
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
            ValueType::ListRef => self.list_at(receiver, key, ValueType::Int),
            ValueType::TypedListRef(schema) => {
                self.list_at(receiver, key, self.list_schemas[usize::from(schema)])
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
            schema::ensure_opt_record(element, &mut self.records, &mut self.opt_schemas)?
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
                                lower.break_loop()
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

    pub(super) fn break_loop(&mut self) -> Result<Register, String> {
        let values = self.collect_loop_jump_values()?;
        let reg = self.push(ValueType::Unit, Operation::Break(values))?;
        self.diverging.insert(reg);
        Ok(reg)
    }

    pub(super) fn walk_list(
        &mut self,
        list_reg: Register,
        elem_vty: ValueType,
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
}
