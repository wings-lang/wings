use super::*;

impl Lowerer<'_> {
    pub(super) fn message_arguments(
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

    pub(super) fn lower_name_expr(&mut self, name: &Name) -> Result<Register, String> {
        if let Some(&reg) = self.bindings.get(&name.text) {
            Ok(reg)
        } else if let Some(&val) = self.const_values.and_then(|m| m.get(&name.text)) {
            match val {
                wings_sema::ConstValue::Int(v) => self.push(ValueType::Int, Operation::Constant(v)),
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

    pub(super) fn resolve_map_span(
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
            &mut self.opt_schemas,
        )?;
        let v_vty = schema::sema_type_to_value_type_mut(
            &v_ty,
            &mut self.records,
            &mut self.list_schemas,
            &mut self.opt_schemas,
        )?;
        Ok((k_vty, v_vty))
    }

    pub(super) fn map_flags(key_vty: ValueType, val_vty: ValueType) -> u8 {
        let key_bit = u8::from(key_vty == ValueType::StringRef);
        let val_bit = u8::from(val_vty.is_reference()) << 1;
        key_bit | val_bit
    }

    pub(super) fn lower_map_literal(
        &mut self,
        entries: &[(Expr, Expr)],
        span: wings_source::Span,
    ) -> Result<Register, String> {
        if entries.is_empty() {
            let flags = self
                .resolve_map_span(span)
                .map(|(k, v)| Self::map_flags(k, v))
                .ok()
                .or(self.expected_map_flags)
                .unwrap_or(0);
            return self.push(ValueType::MapRef, Operation::MapEmpty(flags));
        }
        let (key_vty, val_vty) = self.resolve_map_span(span)?;
        let flags = Self::map_flags(key_vty, val_vty);
        let mut acc = self.push(ValueType::MapRef, Operation::MapEmpty(flags))?;
        for (k_expr, v_expr) in entries {
            let k_reg = self.expression(k_expr)?;
            let k_reg = self.coerce_value(k_reg, key_vty)?;
            let v_reg = self.expression(v_expr)?;
            let v_reg = self.coerce_value(v_reg, val_vty)?;
            acc = self.push(ValueType::MapRef, Operation::MapSet([acc, k_reg, v_reg]))?;
        }
        Ok(acc)
    }

    pub(super) fn direct_map_lookup(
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
            || method.text != "get"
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

    pub(super) fn lower_map_method(
        &mut self,
        recv: Register,
        method: &str,
        args: &[Register],
        expr_span: wings_source::Span,
    ) -> Result<Register, String> {
        match method {
            "len" => self.push(ValueType::Int, Operation::MapLen(recv)),
            "contains" => self.push(ValueType::Bool, Operation::MapContains(recv, args[0])),
            "set" => {
                let (key_vty, val_vty) = self.resolve_map_span(expr_span)?;
                let k_reg = self.coerce_value(args[0], key_vty)?;
                let v_reg = self.coerce_value(args[1], val_vty)?;
                self.push(ValueType::MapRef, Operation::MapSet([recv, k_reg, v_reg]))
            }
            "remove" => self.push(ValueType::MapRef, Operation::MapRemove(recv, args[0])),
            "get" => {
                let (_, val_vty) = self.resolve_map_span(expr_span)?;
                let opt_ty =
                    schema::ensure_opt_record(val_vty, &mut self.records, &mut self.opt_schemas)?;
                let key_reg = args[0];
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
            _ => Err(format!("unsupported map method '{method}'")),
        }
    }

    pub(super) fn lower_for_map(
        &mut self,
        key: &Name,
        value: &Name,
        map: &Expr,
        body: &Block,
    ) -> Result<(), String> {
        let (key_vty, val_vty) = self.resolve_map_span(map.span)?;
        let map_reg = self.expression(map)?;
        let len_reg = self.push(ValueType::Int, Operation::MapLen(map_reg))?;
        let idx_key = self.fresh_temp("for_map_idx");
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        self.bindings.insert(idx_key.clone(), zero);

        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        if key.text != "_" && !key.text.is_empty() {
            shadowed.insert(key.text.clone());
        }
        if value.text != "_" && !value.text.is_empty() {
            shadowed.insert(value.text.clone());
        }
        collect_assigned_block(body, &mut shadowed, &mut mutated);
        let mut carried: Vec<String> = mutated
            .into_iter()
            .filter(|k| self.bindings.contains_key(k))
            .collect();
        carried.push(idx_key.clone());
        carried.sort();

        self.lower_loop_with(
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
            },
        )?;
        self.bindings.remove(&idx_key);
        Ok(())
    }
}
