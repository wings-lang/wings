use super::*;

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
                "u16be" => wings_abi::PACK_U16_BE,
                "u16le" => wings_abi::PACK_U16_LE,
                "u32be" => wings_abi::PACK_U32_BE,
                "u32le" => wings_abi::PACK_U32_LE,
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
                    this.push(ValueType::JsonRef, Operation::JsonItem(source, offset))?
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

    pub(super) fn walk_indexed(
        &mut self,
        source: Register,
        mut carried: Vec<String>,
        mut visit: impl FnMut(&mut Self, Register) -> Result<(), String>,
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
        carried.push(cursor.clone());
        carried.sort();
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
                let item = if json {
                    this.push(ValueType::JsonRef, Operation::JsonItem(source, offset))?
                } else {
                    this.push(ValueType::Int, Operation::ByteAt(source, offset))?
                };
                visit(this, item)
            },
        )?;
        self.bindings.remove(&cursor);
        Ok(())
    }
}
