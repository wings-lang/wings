use wings_syntax::ast::AssignTarget;

use crate::lower::*;

impl Lowerer<'_> {
    pub(crate) fn message_parameter(
        &mut self,
        ty: ValueType,
        name: &str,
        expanded: bool,
        parameters: &mut Vec<(String, ValueType)>,
        nodes: &mut usize,
    ) -> Result<Register, String> {
        *nodes += 1;
        if *nodes > 64 {
            return Err("message struct expansion exceeds 64 total nodes".into());
        }
        if let ValueType::RecordRef(schema) = ty {
            let fields = self.records[usize::from(schema)].fields.clone();
            let mut arguments = Vec::new();
            for (field, ty) in fields {
                arguments.push(self.message_parameter(ty, &field, expanded, parameters, nodes)?);
            }
            self.push(ty, Operation::RecordNew { schema, arguments })
        } else {
            let index = parameters.len();
            parameters.push((
                if expanded {
                    format!("field_{index}")
                } else {
                    name.into()
                },
                ty,
            ));
            self.push(ty, Operation::Argument(index))
        }
    }

    pub(crate) fn message_arguments(
        &mut self,
        arguments: Vec<Register>,
    ) -> Result<Vec<Register>, String> {
        let mut flattened = Vec::new();
        let mut nodes = 0;
        for value in arguments {
            self.message_argument(value, &mut flattened, &mut nodes)?;
        }
        Ok(flattened)
    }

    fn message_argument(
        &mut self,
        value: Register,
        flattened: &mut Vec<Register>,
        nodes: &mut usize,
    ) -> Result<(), String> {
        *nodes += 1;
        if *nodes > 64 {
            return Err("message struct expansion exceeds 64 total nodes".into());
        }
        if let ValueType::RecordRef(schema) = self.instructions[value].ty {
            let fields = self.records[usize::from(schema)].fields.clone();
            for (field, (_, ty)) in fields.into_iter().enumerate() {
                let field_reg = self.push(ty, Operation::RecordField { value, field })?;
                self.message_argument(field_reg, flattened, nodes)?;
            }
        } else {
            flattened.push(value);
        }
        Ok(())
    }

    pub(crate) fn lower_name_expr(&mut self, name: &Name) -> Result<Register, String> {
        if let Some(&reg) = self.bindings.get(&name.text) {
            Ok(reg)
        } else if let Some(&val) = self.const_values.and_then(|m| m.get(&name.text)) {
            match val {
                wings_sema::ConstValue::Int(v)
                | wings_sema::ConstValue::Duration(v)
                | wings_sema::ConstValue::Size(v) => {
                    self.push(ValueType::Int, Operation::Constant(v))
                }
                wings_sema::ConstValue::Float(v) => {
                    self.push(ValueType::Float, Operation::Constant(v.to_bits() as i64))
                }
                wings_sema::ConstValue::Bool(b) => {
                    self.push(ValueType::Bool, Operation::Constant(i64::from(b)))
                }
            }
        } else {
            Err(format!("unknown binding '{}'", name.text))
        }
    }

    pub(crate) fn resolve_map_span(
        &mut self,
        span: wings_source::Span,
    ) -> Result<(ValueType, ValueType), String> {
        let Some((k_ty, v_ty)) = self
            .map_types
            .and_then(|map| map.get(&(self.source, span)))
            .cloned()
        else {
            return Err("unresolved map type".into());
        };
        let k_vty = schema::sema_type_to_value_type_mut(
            &k_ty,
            &mut self.records,
            &mut self.list_schemas,
            &mut self.map_schemas,
            &mut self.opt_schemas,
        )?;
        let v_vty = schema::sema_type_to_value_type_mut(
            &v_ty,
            &mut self.records,
            &mut self.list_schemas,
            &mut self.map_schemas,
            &mut self.opt_schemas,
        )?;
        Ok((k_vty, v_vty))
    }

    pub(crate) fn map_flags(key_vty: ValueType, val_vty: ValueType) -> u8 {
        let key_bit = u8::from(key_vty == ValueType::StringRef);
        let val_bit = u8::from(val_vty.is_reference()) << 1;
        key_bit | val_bit
    }

    pub(crate) fn lower_map_literal(
        &mut self,
        entries: &[(Expr, Expr)],
        span: wings_source::Span,
    ) -> Result<Register, String> {
        if entries.is_empty() {
            let (map_ty, flags) = if let Ok((k, v)) = self.resolve_map_span(span) {
                (
                    schema::ensure_map_schema(k, v, &mut self.map_schemas)?,
                    Self::map_flags(k, v),
                )
            } else if let Some(expected_ty) = self.expected_map_type {
                let ValueType::MapRef(idx) = expected_ty else {
                    return Err("expected map type".into());
                };
                let schema = self.map_schemas[usize::from(idx)];
                (expected_ty, Self::map_flags(schema.key, schema.value))
            } else {
                let ty = schema::ensure_map_schema(
                    ValueType::Int,
                    ValueType::Int,
                    &mut self.map_schemas,
                )?;
                (ty, 0)
            };
            return self.push(map_ty, Operation::MapEmpty(flags));
        }
        let (key_vty, val_vty) = self.resolve_map_span(span)?;
        let map_ty = schema::ensure_map_schema(key_vty, val_vty, &mut self.map_schemas)?;
        let flags = Self::map_flags(key_vty, val_vty);
        let mut acc = self.push(map_ty, Operation::MapEmpty(flags))?;
        for (k_expr, v_expr) in entries {
            let k_reg = self.expression(k_expr)?;
            let k_reg = self.coerce_value(k_reg, key_vty)?;
            let v_reg = self.expression(v_expr)?;
            let v_reg = self.coerce_value(v_reg, val_vty)?;
            acc = self.push(map_ty, Operation::MapSet([acc, k_reg, v_reg]))?;
        }
        Ok(acc)
    }

    pub(crate) fn direct_map_lookup(
        &mut self,
        left: &Expr,
        expected_opt: Option<ValueType>,
    ) -> Result<Option<(Register, Register, ValueType)>, String> {
        let ExprKind::MethodCall {
            receiver,
            method,
            arguments,
        } = &left.kind
        else {
            return Ok(None);
        };
        if expected_opt.is_some()
            || !matches!(method.text.as_str(), "get" | "$index")
            || !self
                .map_types
                .is_some_and(|types| types.contains_key(&(self.source, left.span)))
        {
            return Ok(None);
        }
        let (_, value_ty) = self.resolve_map_span(left.span)?;
        let map = self.expression(receiver)?;
        let key = self.expression(&arguments[0])?;
        Ok(Some((map, key, value_ty)))
    }

    pub(crate) fn lower_map_get(
        &mut self,
        recv: Register,
        key_reg: Register,
        expr_span: Span,
        opt_ty: ValueType,
    ) -> Result<Register, String> {
        let (_, val_vty) = self.resolve_map_span(expr_span)?;

        let has_key = self.push(ValueType::Bool, Operation::MapContains(recv, key_reg))?;
        self.lower_branch_with(
            has_key,
            &[],
            |this| {
                let raw_val = this.push(val_vty, Operation::MapGet(recv, key_reg))?;
                this.coerce_value(raw_val, opt_ty)
            },
            |this| {
                let null_reg = this.push(ValueType::Pid, Operation::NullPid)?;
                this.null_regs.insert(null_reg);
                this.coerce_value(null_reg, opt_ty)
            },
        )
    }

    pub(crate) fn lower_for_map(
        &mut self,
        label: Option<&Name>,
        key: &Name,
        value: &Name,
        map: &Expr,
        body: &Block,
    ) -> Result<(), String> {
        let (key_vty, val_vty) = self.resolve_map_span(map.span)?;
        let map_reg = self.expression(map)?;
        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        if key.text != "_" && !key.text.is_empty() {
            shadowed.insert(key.text.clone());
        }
        if value.text != "_" && !value.text.is_empty() {
            shadowed.insert(value.text.clone());
        }
        collect_assigned_block(body, &mut shadowed, &mut mutated);
        let carried: Vec<String> = mutated
            .into_iter()
            .filter(|k| self.bindings.contains_key(k))
            .collect();
        self.walk_map(map_reg, label, carried, |this, cur| {
            let saved_key = this.bindings.get(&key.text).copied();
            let saved_val = this.bindings.get(&value.text).copied();
            if key.text != "_" && !key.text.is_empty() {
                let k_reg = this.push(key_vty, Operation::MapKeyAt(map_reg, cur))?;
                this.bindings.insert(key.text.clone(), k_reg);
            }
            if value.text != "_" && !value.text.is_empty() {
                let v_reg = this.push(val_vty, Operation::MapValAt(map_reg, cur))?;
                this.bindings.insert(value.text.clone(), v_reg);
            }
            this.unit_block(body)?;
            if key.text != "_" && !key.text.is_empty() {
                if let Some(prev) = saved_key {
                    this.bindings.insert(key.text.clone(), prev);
                } else {
                    this.bindings.remove(&key.text);
                }
            }
            if value.text != "_" && !value.text.is_empty() {
                if let Some(prev) = saved_val {
                    this.bindings.insert(value.text.clone(), prev);
                } else {
                    this.bindings.remove(&value.text);
                }
            }
            Ok(())
        })
    }

    pub(crate) fn walk_map(
        &mut self,
        map_reg: Register,
        label: Option<&Name>,
        mut carried: Vec<String>,
        mut visit: impl FnMut(&mut Self, Register) -> Result<(), String>,
    ) -> Result<(), String> {
        let len_reg = self.push(ValueType::Int, Operation::MapLen(map_reg))?;
        let idx_key = self.fresh_temp("for_map_idx");
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        self.bindings.insert(idx_key.clone(), zero);

        carried.push(idx_key.clone());
        carried.sort();

        self.lower_loop_with(
            label,
            &carried,
            |this| {
                let cur = this.bindings[&idx_key];
                this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Less, cur, len_reg),
                )
            },
            |this| {
                let cur = this.bindings[&idx_key];
                let one = this.push(ValueType::Int, Operation::Constant(1))?;
                let next = this.push(ValueType::Int, Operation::Binary(Operator::Add, cur, one))?;
                this.bindings.insert(idx_key.clone(), next);

                visit(this, cur)
            },
        )?;
        self.bindings.remove(&idx_key);
        Ok(())
    }

    fn read_assign_target(&mut self, target: &AssignTarget) -> Result<Register, String> {
        let mut cur = self.bindings[&target.base.text];
        for field in &target.fields {
            let ValueType::RecordRef(schema) = self.instructions[cur].ty else {
                return Err("expected struct value in map assignment target".into());
            };
            let (idx, (_, field_ty)) = self.records[usize::from(schema)]
                .fields
                .iter()
                .enumerate()
                .find(|(_, (name, _))| name == &field.text)
                .ok_or("unknown struct field in map assignment target")?;
            cur = self.push(
                *field_ty,
                Operation::RecordField {
                    value: cur,
                    field: idx,
                },
            )?;
        }
        Ok(cur)
    }

    pub(crate) fn lower_map_assign(
        &mut self,
        target: &AssignTarget,
        key: &Expr,
        value: &Expr,
        if_missing: bool,
        span: Span,
    ) -> Result<(), String> {
        let (key_vty, val_vty) = self.resolve_map_span(span)?;
        let cur_map = self.read_assign_target(target)?;
        let key_reg = self.expression(key)?;
        let key_reg = self.coerce_value(key_reg, key_vty)?;
        if !if_missing {
            let val_reg = self.expression(value)?;
            let val_reg = self.coerce_value(val_reg, val_vty)?;
            let map_ty = self.instructions[cur_map].ty;
            let next_map = self.push(map_ty, Operation::MapSet([cur_map, key_reg, val_reg]))?;
            let current_base = self.bindings[&target.base.text];
            let updated = self.lower_deep_assign(current_base, &target.fields, None, next_map)?;
            self.bindings.insert(target.base.text.clone(), updated);
            return Ok(());
        }
        let has_key = self.push(ValueType::Bool, Operation::MapContains(cur_map, key_reg))?;
        let mut mutated = BTreeSet::new();
        collect_assigned_expr(value, &BTreeSet::new(), &mut mutated);
        mutated.insert(target.base.text.clone());
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|name| self.bindings.contains_key(name))
            .collect();
        self.lower_branch_with(
            has_key,
            &mutated_keys,
            |this| this.push(ValueType::Unit, Operation::Constant(0)),
            |this| {
                let val_reg = this.expression(value)?;
                let val_reg = this.coerce_value(val_reg, val_vty)?;
                let map_ty = this.instructions[cur_map].ty;
                let next_map = this.push(map_ty, Operation::MapSet([cur_map, key_reg, val_reg]))?;
                let current_base = this.bindings[&target.base.text];
                let updated =
                    this.lower_deep_assign(current_base, &target.fields, None, next_map)?;
                this.bindings.insert(target.base.text.clone(), updated);
                this.push(ValueType::Unit, Operation::Constant(0))
            },
        )?;
        Ok(())
    }
}
