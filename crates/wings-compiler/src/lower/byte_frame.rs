use std::collections::{HashMap, HashSet};

use wings_syntax::ast::{ByteIntWidth, BytePattern, BytePatternKind, BytePatternLength};

use super::*;

impl Lowerer<'_> {
    fn resolve_byte_pattern_const(&self, name: &str) -> Result<i64, String> {
        match self.const_values.and_then(|map| map.get(name)) {
            Some(wings_sema::ConstValue::Int(val)) => Ok(*val),
            _ => Err(format!("unknown byte pattern length constant '{name}'")),
        }
    }

    fn test_byte_int_eq(
        &mut self,
        source: Register,
        length: Register,
        offset_var: &str,
        condition: Register,
        width: ByteIntWidth,
        value: i64,
    ) -> Result<Register, String> {
        let w = width.byte_len() as i64;
        let mutated = vec![offset_var.to_owned()];
        self.lower_branch_with(
            condition,
            &mutated,
            |this| {
                let off = this.bindings[offset_var];
                let rem = this.push(
                    ValueType::Int,
                    Operation::Binary(Operator::Subtract, length, off),
                )?;
                let need = this.push(ValueType::Int, Operation::Constant(w))?;
                let fits = this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::GreaterEqual, rem, need),
                )?;
                this.lower_branch_with(
                    fits,
                    &mutated,
                    |inner| {
                        let actual = inner.read_byte_int(source, off, width)?;
                        let expected = inner.push(ValueType::Int, Operation::Constant(value))?;
                        let next_off = inner
                            .push(ValueType::Int, Operation::Binary(Operator::Add, off, need))?;
                        inner.bindings.insert(offset_var.to_owned(), next_off);
                        inner.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, actual, expected),
                        )
                    },
                    |inner| inner.push(ValueType::Bool, Operation::Constant(0)),
                )
            },
            |this| this.push(ValueType::Bool, Operation::Constant(0)),
        )
    }

    fn match_any_int(&mut self, actual: Register, values: &[i64]) -> Result<Register, String> {
        let [first, rest @ ..] = values else {
            return self.push(ValueType::Bool, Operation::Constant(0));
        };
        let expected = self.push(ValueType::Int, Operation::Constant(*first))?;
        let eq = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, actual, expected),
        )?;
        if rest.is_empty() {
            return Ok(eq);
        }
        self.lower_branch_with(
            eq,
            &[],
            |this| this.push(ValueType::Bool, Operation::Constant(1)),
            |this| this.match_any_int(actual, rest),
        )
    }

    pub(super) fn test_bytes(
        &mut self,
        source: Register,
        parts: &[BytePattern],
    ) -> Result<Register, String> {
        let length = self.push(ValueType::Int, Operation::BytesLen(source))?;
        let offset_var = self.fresh_temp("bp_off");
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        self.bindings.insert(offset_var.clone(), zero);

        let mut bound_earlier = HashSet::<String>::new();
        let mut needed_names = HashSet::<String>::new();
        for part in parts {
            if let BytePatternKind::SizedBytes {
                length: BytePatternLength::Name(len_name),
                ..
            } = &part.kind
            {
                if bound_earlier.contains(&len_name.text) {
                    needed_names.insert(len_name.text.clone());
                }
            }
            if let BytePatternKind::Int {
                binding: Some(name),
                ..
            } = &part.kind
            {
                bound_earlier.insert(name.text.clone());
            }
        }
        let mut len_vars = HashMap::<String, String>::new();
        for name in needed_names {
            let temp = self.fresh_temp("bp_len");
            self.bindings.insert(temp.clone(), zero);
            len_vars.insert(name, temp);
        }

        let mut condition = self.push(ValueType::Bool, Operation::Constant(1))?;
        for part in parts {
            match &part.kind {
                BytePatternKind::Int { width, binding } => {
                    let w = width.byte_len() as i64;
                    let target_len_var = binding
                        .as_ref()
                        .and_then(|n| len_vars.get(&n.text).cloned());
                    let mut mutated = vec![offset_var.clone()];
                    if let Some(ref tv) = target_len_var {
                        mutated.push(tv.clone());
                    }
                    condition = self.lower_branch_with(
                        condition,
                        &mutated,
                        |this| {
                            let off = this.bindings[&offset_var];
                            let rem = this.push(
                                ValueType::Int,
                                Operation::Binary(Operator::Subtract, length, off),
                            )?;
                            let need = this.push(ValueType::Int, Operation::Constant(w))?;
                            let fits = this.push(
                                ValueType::Bool,
                                Operation::Compare(Comparison::GreaterEqual, rem, need),
                            )?;
                            this.lower_branch_with(
                                fits,
                                &mutated,
                                |inner| {
                                    if let Some(ref tv) = target_len_var {
                                        let val = inner.read_byte_int(source, off, *width)?;
                                        inner.bindings.insert(tv.clone(), val);
                                    }
                                    let next_off = inner.push(
                                        ValueType::Int,
                                        Operation::Binary(Operator::Add, off, need),
                                    )?;
                                    inner.bindings.insert(offset_var.clone(), next_off);
                                    inner.push(ValueType::Bool, Operation::Constant(1))
                                },
                                |inner| inner.push(ValueType::Bool, Operation::Constant(0)),
                            )
                        },
                        |this| this.push(ValueType::Bool, Operation::Constant(0)),
                    )?;
                }
                BytePatternKind::IntLiteral { width, value } => {
                    condition = self.test_byte_int_eq(
                        source,
                        length,
                        &offset_var,
                        condition,
                        *width,
                        *value,
                    )?;
                }
                BytePatternKind::IntConst { width, name } => {
                    let value = self.resolve_byte_pattern_const(&name.text)?;
                    condition = self.test_byte_int_eq(
                        source,
                        length,
                        &offset_var,
                        condition,
                        *width,
                        value,
                    )?;
                }
                BytePatternKind::Enum { enum_name, .. } => {
                    let (width, valid_tags): (ByteIntWidth, Vec<i64>) = {
                        let layout = self.enum_layout(&enum_name.text)?;
                        let width = layout.repr.ok_or("enum is not a protocol enum")?;
                        (width, layout.variants.iter().map(|v| v.tag).collect())
                    };
                    let w = width.byte_len() as i64;
                    let mutated = vec![offset_var.clone()];
                    condition = self.lower_branch_with(
                        condition,
                        &mutated,
                        |this| {
                            let off = this.bindings[&offset_var];
                            let rem = this.push(
                                ValueType::Int,
                                Operation::Binary(Operator::Subtract, length, off),
                            )?;
                            let need = this.push(ValueType::Int, Operation::Constant(w))?;
                            let fits = this.push(
                                ValueType::Bool,
                                Operation::Compare(Comparison::GreaterEqual, rem, need),
                            )?;
                            this.lower_branch_with(
                                fits,
                                &mutated,
                                |inner| {
                                    let actual = inner.read_byte_int(source, off, width)?;
                                    let next_off = inner.push(
                                        ValueType::Int,
                                        Operation::Binary(Operator::Add, off, need),
                                    )?;
                                    inner.bindings.insert(offset_var.clone(), next_off);
                                    inner.match_any_int(actual, &valid_tags)
                                },
                                |inner| inner.push(ValueType::Bool, Operation::Constant(0)),
                            )
                        },
                        |this| this.push(ValueType::Bool, Operation::Constant(0)),
                    )?;
                }
                BytePatternKind::BytesLiteral(bytes) => {
                    let w = bytes.len() as i64;
                    let mutated = vec![offset_var.clone()];
                    condition = self.lower_branch_with(
                        condition,
                        &mutated,
                        |this| {
                            let off = this.bindings[&offset_var];
                            let rem = this.push(
                                ValueType::Int,
                                Operation::Binary(Operator::Subtract, length, off),
                            )?;
                            let need = this.push(ValueType::Int, Operation::Constant(w))?;
                            let fits = this.push(
                                ValueType::Bool,
                                Operation::Compare(Comparison::GreaterEqual, rem, need),
                            )?;
                            this.lower_branch_with(
                                fits,
                                &mutated,
                                |inner| {
                                    let ok = inner.compare_bytes_literal(source, off, bytes)?;
                                    let next_off = inner.push(
                                        ValueType::Int,
                                        Operation::Binary(Operator::Add, off, need),
                                    )?;
                                    inner.bindings.insert(offset_var.clone(), next_off);
                                    Ok(ok)
                                },
                                |inner| inner.push(ValueType::Bool, Operation::Constant(0)),
                            )
                        },
                        |this| this.push(ValueType::Bool, Operation::Constant(0)),
                    )?;
                }
                BytePatternKind::SizedBytes {
                    length: seg_len, ..
                } => {
                    let mutated = vec![offset_var.clone()];
                    condition = self.lower_branch_with(
                        condition,
                        &mutated,
                        |this| {
                            let off = this.bindings[&offset_var];
                            let rem = this.push(
                                ValueType::Int,
                                Operation::Binary(Operator::Subtract, length, off),
                            )?;
                            let n_reg = match seg_len {
                                BytePatternLength::Const(v, _) => {
                                    this.push(ValueType::Int, Operation::Constant(*v))?
                                }
                                BytePatternLength::Name(name) => {
                                    if let Some(tv) = len_vars.get(&name.text) {
                                        this.bindings[tv]
                                    } else {
                                        let v = this.resolve_byte_pattern_const(&name.text)?;
                                        this.push(ValueType::Int, Operation::Constant(v))?
                                    }
                                }
                            };
                            let zero_i = this.push(ValueType::Int, Operation::Constant(0))?;
                            let non_neg = this.push(
                                ValueType::Bool,
                                Operation::Compare(Comparison::GreaterEqual, n_reg, zero_i),
                            )?;
                            this.lower_branch_with(
                                non_neg,
                                &mutated,
                                |inner| {
                                    let fits = inner.push(
                                        ValueType::Bool,
                                        Operation::Compare(Comparison::LessEqual, n_reg, rem),
                                    )?;
                                    inner.lower_branch_with(
                                        fits,
                                        &mutated,
                                        |ok_inner| {
                                            let next_off = ok_inner.push(
                                                ValueType::Int,
                                                Operation::Binary(Operator::Add, off, n_reg),
                                            )?;
                                            ok_inner.bindings.insert(offset_var.clone(), next_off);
                                            ok_inner.push(ValueType::Bool, Operation::Constant(1))
                                        },
                                        |fail_inner| {
                                            fail_inner.push(ValueType::Bool, Operation::Constant(0))
                                        },
                                    )
                                },
                                |inner| inner.push(ValueType::Bool, Operation::Constant(0)),
                            )
                        },
                        |this| this.push(ValueType::Bool, Operation::Constant(0)),
                    )?;
                }
                BytePatternKind::RestBytes { .. } => {
                    let mutated = vec![offset_var.clone()];
                    condition = self.lower_branch_with(
                        condition,
                        &mutated,
                        |this| {
                            this.bindings.insert(offset_var.clone(), length);
                            this.push(ValueType::Bool, Operation::Constant(1))
                        },
                        |this| this.push(ValueType::Bool, Operation::Constant(0)),
                    )?;
                }
            }
        }

        if !parts
            .last()
            .is_some_and(|p| matches!(p.kind, BytePatternKind::RestBytes { .. }))
        {
            condition = self.lower_branch_with(
                condition,
                &[],
                |this| {
                    let off = this.bindings[&offset_var];
                    this.push(
                        ValueType::Bool,
                        Operation::Compare(Comparison::Equal, off, length),
                    )
                },
                |this| this.push(ValueType::Bool, Operation::Constant(0)),
            )?;
        }

        self.bindings.remove(&offset_var);
        for tv in len_vars.values() {
            self.bindings.remove(tv);
        }
        Ok(condition)
    }

    pub(super) fn bind_bytes(
        &mut self,
        source: Register,
        parts: &[BytePattern],
        saved: &mut Vec<(String, Option<Register>)>,
    ) -> Result<(), String> {
        let mut offset = self.push(ValueType::Int, Operation::Constant(0))?;
        let mut bound_ints = HashMap::<String, Register>::new();
        for (idx, part) in parts.iter().enumerate() {
            let is_last = idx + 1 == parts.len();
            match &part.kind {
                BytePatternKind::Int { width, binding } => {
                    if let Some(name) = binding {
                        let value = self.read_byte_int(source, offset, *width)?;
                        bound_ints.insert(name.text.clone(), value);
                        saved.push((
                            name.text.clone(),
                            self.bindings.insert(name.text.clone(), value),
                        ));
                    }
                    if !is_last {
                        let w = self
                            .push(ValueType::Int, Operation::Constant(width.byte_len() as i64))?;
                        offset =
                            self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, w))?;
                    }
                }
                BytePatternKind::IntLiteral { width, .. }
                | BytePatternKind::IntConst { width, .. } => {
                    if !is_last {
                        let w = self
                            .push(ValueType::Int, Operation::Constant(width.byte_len() as i64))?;
                        offset =
                            self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, w))?;
                    }
                }
                BytePatternKind::Enum { enum_name, binding } => {
                    let (schema, width) = {
                        let layout = self.enum_layout(&enum_name.text)?;
                        (
                            layout.schema,
                            layout.repr.ok_or("enum is not a protocol enum")?,
                        )
                    };
                    if let Some(name) = binding {
                        let tag_val = self.read_byte_int(source, offset, width)?;
                        let enum_val = self.push(
                            ValueType::RecordRef(schema),
                            Operation::RecordNew {
                                schema,
                                arguments: vec![tag_val],
                            },
                        )?;
                        saved.push((
                            name.text.clone(),
                            self.bindings.insert(name.text.clone(), enum_val),
                        ));
                    }
                    if !is_last {
                        let w = self
                            .push(ValueType::Int, Operation::Constant(width.byte_len() as i64))?;
                        offset =
                            self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, w))?;
                    }
                }
                BytePatternKind::BytesLiteral(bytes) => {
                    if !is_last {
                        let w =
                            self.push(ValueType::Int, Operation::Constant(bytes.len() as i64))?;
                        offset =
                            self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, w))?;
                    }
                }
                BytePatternKind::SizedBytes {
                    length: seg_len,
                    binding,
                } => {
                    let n_reg = match seg_len {
                        BytePatternLength::Const(v, _) => {
                            self.push(ValueType::Int, Operation::Constant(*v))?
                        }
                        BytePatternLength::Name(name) => {
                            if let Some(&reg) = bound_ints.get(&name.text) {
                                reg
                            } else {
                                let v = self.resolve_byte_pattern_const(&name.text)?;
                                self.push(ValueType::Int, Operation::Constant(v))?
                            }
                        }
                    };
                    if let Some(name) = binding {
                        let value = self.push(
                            ValueType::BytesRef,
                            Operation::BytesSlice([source, offset, n_reg]),
                        )?;
                        saved.push((
                            name.text.clone(),
                            self.bindings.insert(name.text.clone(), value),
                        ));
                    }
                    if !is_last {
                        offset = self.push(
                            ValueType::Int,
                            Operation::Binary(Operator::Add, offset, n_reg),
                        )?;
                    }
                }
                BytePatternKind::RestBytes { binding } => {
                    if let Some(name) = binding {
                        let length = self.push(ValueType::Int, Operation::BytesLen(source))?;
                        let size = self.push(
                            ValueType::Int,
                            Operation::Binary(Operator::Subtract, length, offset),
                        )?;
                        let value = self.push(
                            ValueType::BytesRef,
                            Operation::BytesSlice([source, offset, size]),
                        )?;
                        saved.push((
                            name.text.clone(),
                            self.bindings.insert(name.text.clone(), value),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}
