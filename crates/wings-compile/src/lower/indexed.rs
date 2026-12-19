use super::*;
use wings_syntax::ast::BytePattern;

impl Lowerer<'_> {
    pub(super) fn lower_tuple(&mut self, elements: &[Expr]) -> Result<Register, String> {
        let arguments = elements
            .iter()
            .map(|value| self.expression(value))
            .collect::<Result<Vec<_>, _>>()?;
        let types = arguments
            .iter()
            .map(|&reg| self.instructions[reg].ty)
            .collect::<Vec<_>>();
        let schema = schema::tuple_schema(&types, &mut self.records)?;
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew { schema, arguments },
        )
    }

    pub(super) fn test_bytes(
        &mut self,
        source: Register,
        parts: &[BytePattern],
    ) -> Result<Register, String> {
        let length = self.push(ValueType::Int, Operation::BytesLen(source))?;
        let minimum = self.push(
            ValueType::Int,
            Operation::Constant(parts.iter().map(|part| part.width as i64).sum()),
        )?;
        let check = if parts.last().is_some_and(|part| part.width == 0) {
            Comparison::GreaterEqual
        } else {
            Comparison::Equal
        };
        let mut condition =
            self.push(ValueType::Bool, Operation::Compare(check, length, minimum))?;
        let mut offset = 0;
        for part in parts {
            if let Some(byte) = part.literal {
                condition = self.lower_branch_with(
                    condition,
                    &[],
                    |this| {
                        let index = this.push(ValueType::Int, Operation::Constant(offset))?;
                        let actual = this.push(ValueType::Int, Operation::ByteAt(source, index))?;
                        let expected =
                            this.push(ValueType::Int, Operation::Constant(i64::from(byte)))?;
                        this.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, actual, expected),
                        )
                    },
                    |this| this.push(ValueType::Bool, Operation::Constant(0)),
                )?;
            }
            offset += part.width as i64;
        }
        Ok(condition)
    }

    pub(super) fn bind_bytes(
        &mut self,
        source: Register,
        parts: &[BytePattern],
        saved: &mut Vec<(String, Option<Register>)>,
    ) -> Result<(), String> {
        let mut offset = 0;
        for part in parts {
            if let Some(name) = &part.binding {
                let index = self.push(ValueType::Int, Operation::Constant(offset))?;
                let value = match part.width {
                    1 => self.push(ValueType::Int, Operation::ByteAt(source, index))?,
                    8 => self.push(ValueType::Int, Operation::ReadI64Be(source, index))?,
                    0 => {
                        let length = self.push(ValueType::Int, Operation::BytesLen(source))?;
                        let size = self.push(
                            ValueType::Int,
                            Operation::Binary(Operator::Subtract, length, index),
                        )?;
                        self.push(
                            ValueType::BytesRef,
                            Operation::BytesSlice([source, index, size]),
                        )?
                    }
                    _ => return Err("invalid byte pattern".into()),
                };
                saved.push((
                    name.text.clone(),
                    self.bindings.insert(name.text.clone(), value),
                ));
            }
            offset += part.width as i64;
        }
        Ok(())
    }

    pub(super) fn lower_packet(
        &mut self,
        method: &str,
        fields: &[(Name, Expr)],
    ) -> Result<Register, String> {
        let mut arguments = Vec::new();
        if method == "$object" {
            for (name, value) in fields {
                arguments.push(self.push(
                    ValueType::StringRef,
                    Operation::StringLiteral(name.text.clone()),
                )?);
                arguments.push(self.expression(value)?);
            }
            return self.push(ValueType::JsonRef, Operation::PackObject(arguments));
        }
        if fields.is_empty() {
            return self.push(ValueType::BytesRef, Operation::BytesLiteral(Vec::new()));
        }
        let mut widths = Vec::new();
        for (width, value) in fields {
            widths.push(match width.text.as_str() {
                "u8" => wings_abi::PACK_U8,
                "i64be" => wings_abi::PACK_I64_BE,
                "bytes" => wings_abi::PACK_BYTES,
                _ => return Err("invalid segment".into()),
            });
            arguments.push(self.expression(value)?);
        }
        self.push(
            ValueType::BytesRef,
            Operation::PackBytes { widths, arguments },
        )
    }

    pub(super) fn lower_indexed_loop(
        &mut self,
        source: Register,
        binding: &Name,
        body: &Block,
    ) -> Result<(), String> {
        let json = self.instructions[source].ty == ValueType::JsonRef;
        let length = if json {
            let kind = self.push(ValueType::Int, Operation::JsonKind(source))?;
            let array = self.push(ValueType::Int, Operation::Constant(5))?;
            let condition = self.push(
                ValueType::Bool,
                Operation::Compare(Comparison::Equal, kind, array),
            )?;
            self.lower_branch_with(
                condition,
                &[],
                |this| this.push(ValueType::Int, Operation::JsonLen(source)),
                |this| this.push(ValueType::Int, Operation::Constant(0)),
            )?
        } else {
            self.push(ValueType::Int, Operation::BytesLen(source))?
        };
        let cursor = self.fresh_temp("for_offset");
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        self.bindings.insert(cursor.clone(), zero);
        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::from([binding.text.clone()]);
        collect_assigned_block(body, &mut shadowed, &mut mutated);
        let mut carried: Vec<_> = mutated
            .into_iter()
            .filter(|name| self.bindings.contains_key(name))
            .collect();
        carried.push(cursor.clone());
        self.lower_loop_with(
            &carried,
            |this| {
                this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Less, this.bindings[&cursor], length),
                )
            },
            |this| {
                let offset = this.bindings[&cursor];
                let one = this.push(ValueType::Int, Operation::Constant(1))?;
                let next = this.push(
                    ValueType::Int,
                    Operation::Binary(Operator::Add, offset, one),
                )?;
                this.bindings.insert(cursor.clone(), next);
                if binding.text == "_" {
                    return this.unit_block(body);
                }
                let item = if json {
                    let item = this.lower_json_method(source, "at", &[offset])?;
                    this.lower_opt_unwrap(item)?
                } else {
                    this.push(ValueType::Int, Operation::ByteAt(source, offset))?
                };
                let saved = this.bindings.insert(binding.text.clone(), item);
                this.unit_block(body)?;
                if let Some(previous) = saved {
                    this.bindings.insert(binding.text.clone(), previous);
                } else {
                    this.bindings.remove(&binding.text);
                }
                Ok(())
            },
        )?;
        self.bindings.remove(&cursor);
        Ok(())
    }
}
