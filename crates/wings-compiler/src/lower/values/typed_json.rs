use crate::lower::*;

#[derive(Clone)]
enum Part {
    Field(String),
    Index(Register),
}

#[derive(Clone)]
struct Decoder {
    error: String,
    path: Vec<Part>,
}

impl Lowerer<'_> {
    pub(crate) fn encode_json(&mut self, value: Register) -> Result<Register, String> {
        let ty = self.instructions[value].ty;
        if self.opt_inner_type(ty).is_some() {
            let present = self.lower_opt_is_present(value)?;
            return self.lower_branch_with(
                present,
                &[],
                |lower| {
                    let inner = lower.lower_opt_unwrap(value)?;
                    lower.encode_json(inner)
                },
                |lower| lower.push(ValueType::JsonRef, Operation::JsonNull),
            );
        }
        let operation = match ty {
            ValueType::Bool => Operation::JsonBool(value),
            ValueType::Float => Operation::JsonFloat(value),
            ValueType::Int => Operation::JsonInt(value),
            ValueType::StringRef => Operation::JsonStr(value),
            ValueType::RecordRef(schema) => {
                let fields = self.records[usize::from(schema)].fields.clone();
                let mut object = self.push(ValueType::JsonRef, Operation::JsonObject)?;
                for (field, (name, field_ty)) in fields.into_iter().enumerate() {
                    let key = self.push(ValueType::StringRef, Operation::StringLiteral(name))?;
                    let member = self.push(field_ty, Operation::RecordField { value, field })?;
                    let json = self.encode_json(member)?;
                    object =
                        self.push(ValueType::JsonRef, Operation::JsonSet([object, key, json]))?;
                }
                return Ok(object);
            }
            _ if ty.is_list() => {
                let item = self.list_item_type(value)?;
                let list_ty =
                    schema::ensure_list_schema(ValueType::JsonRef, &mut self.list_schemas)?;
                let empty = self.push(list_ty, Operation::EmptyInts)?;
                let reversed = self.reduce_list(value, item, empty, |lower, acc, item| {
                    let json = lower.encode_json(item)?;
                    lower.prepend(json, acc)
                })?;
                Operation::JsonArray(self.reverse_list(reversed, ValueType::JsonRef)?)
            }
            _ => return Err("unsupported JSON encoding type".into()),
        };
        self.push(ValueType::JsonRef, operation)
    }

    pub(crate) fn decode_json(&mut self, result: &str, text: Register) -> Result<Register, String> {
        let schema = self.enum_layout(result)?.schema;
        let (_, success, ty) = self.result_payload(schema, "Ok")?;
        let (_, failure, reason) = self.result_payload(schema, "Err")?;
        let mut decoder = Decoder {
            error: self.fresh_temp("json_error"),
            path: Vec::new(),
        };
        let empty = self.default_value_for(ValueType::StringRef)?;
        self.bindings.insert(decoder.error.clone(), empty);
        let parsed = decoder.read_optional(
            self,
            ValueType::JsonRef,
            |schema| Operation::JsonParse { schema, text },
            "invalid JSON",
        )?;
        let item = decoder.checked(self, ty, |decoder, lower| decoder.decode(lower, parsed, ty))?;
        let valid = decoder.valid(self)?;
        let error = self
            .bindings
            .remove(&decoder.error)
            .ok_or("missing decoder error")?;
        self.lower_branch_with(
            valid,
            &[],
            |lower| lower.lower_enum_variant(result, "Ok", vec![(success, ty, item)]),
            |lower| lower.lower_enum_variant(result, "Err", vec![(failure, reason, error)]),
        )
    }
}

impl Decoder {
    fn valid(&self, lower: &mut Lowerer<'_>) -> Result<Register, String> {
        let length = lower.push(
            ValueType::Int,
            Operation::StringLen(lower.bindings[&self.error]),
        )?;
        let zero = lower.push(ValueType::Int, Operation::Constant(0))?;
        lower.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, length, zero),
        )
    }

    fn checked(
        &mut self,
        lower: &mut Lowerer<'_>,
        ty: ValueType,
        mut body: impl FnMut(&mut Self, &mut Lowerer<'_>) -> Result<Register, String>,
    ) -> Result<Register, String> {
        let valid = self.valid(lower)?;
        let error = self.error.clone();
        lower.lower_branch_with(
            valid,
            std::slice::from_ref(&error),
            |lower| body(self, lower),
            |lower| lower.default_value_for(ty),
        )
    }

    fn fail(
        &self,
        lower: &mut Lowerer<'_>,
        ty: ValueType,
        reason: &str,
    ) -> Result<Register, String> {
        let mut text = String::from("$");
        let mut arguments = Vec::new();
        let mut pieces = Vec::new();
        let mut offset = 0;
        for part in &self.path {
            match part {
                Part::Field(name) => {
                    text.push('.');
                    text.push_str(name);
                }
                Part::Index(index) => {
                    text.push('[');
                    let end = text.len() as u32;
                    pieces.push(FormatPiece::Literal {
                        offset,
                        len: end - offset,
                    });
                    offset = end;
                    pieces.push(FormatPiece::Int(arguments.len()));
                    arguments.push(*index);
                    text.push(']');
                }
            }
        }
        if reason == "invalid JSON" {
            text.clear();
        } else {
            text.push_str(": ");
        }
        text.push_str(reason);
        let op = if arguments.is_empty() {
            Operation::StringLiteral(text)
        } else {
            pieces.push(FormatPiece::Literal {
                offset,
                len: text.len() as u32 - offset,
            });
            Operation::FormatString {
                blob: text,
                pieces,
                arguments,
            }
        };
        let error = lower.push(ValueType::StringRef, op)?;
        lower.bindings.insert(self.error.clone(), error);
        lower.default_value_for(ty)
    }

    fn read_optional(
        &self,
        lower: &mut Lowerer<'_>,
        ty: ValueType,
        read: impl FnOnce(u16) -> Operation,
        reason: &str,
    ) -> Result<Register, String> {
        let optional = schema::ensure_opt_record(ty, &mut lower.records, &mut lower.opt_schemas)?;
        let ValueType::RecordRef(schema) = optional else {
            return Err("missing nullable JSON layout".into());
        };
        let value = lower.push(optional, read(schema))?;
        let present = lower.lower_opt_is_present(value)?;
        lower.lower_branch_with(
            present,
            std::slice::from_ref(&self.error),
            |lower| lower.lower_opt_unwrap(value),
            |lower| self.fail(lower, ty, reason),
        )
    }

    fn decode(
        &mut self,
        lower: &mut Lowerer<'_>,
        value: Register,
        ty: ValueType,
    ) -> Result<Register, String> {
        let tag = lower.push(ValueType::Int, Operation::JsonKind(value))?;
        let zero = lower.push(ValueType::Int, Operation::Constant(0))?;
        let null = lower.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, tag, zero),
        )?;
        let optional = lower.opt_inner_type(ty);
        let error = self.error.clone();
        let null_error = self.clone();
        lower.lower_branch_with(
            null,
            std::slice::from_ref(&error),
            |lower| {
                if optional.is_some() {
                    lower.default_value_for(ty)
                } else {
                    null_error.fail(lower, ty, "null")
                }
            },
            |lower| {
                let decoded = self.non_null(lower, tag, value, optional.unwrap_or(ty))?;
                lower.coerce_value(decoded, ty)
            },
        )
    }

    fn non_null(
        &mut self,
        lower: &mut Lowerer<'_>,
        tag: Register,
        value: Register,
        ty: ValueType,
    ) -> Result<Register, String> {
        let object = match ty {
            ValueType::Bool => {
                return self.read_optional(
                    lower,
                    ty,
                    |schema| Operation::JsonAsBool { schema, value },
                    "expected bool",
                );
            }
            ValueType::Int => {
                return self.read_optional(
                    lower,
                    ty,
                    |schema| Operation::JsonAsInt { schema, value },
                    "expected int",
                );
            }
            ValueType::Float => {
                return self.read_optional(
                    lower,
                    ty,
                    |schema| Operation::JsonAsFloat { schema, value },
                    "expected float",
                );
            }
            ValueType::StringRef => {
                return self.read_optional(
                    lower,
                    ty,
                    |schema| Operation::JsonAsStr { schema, value },
                    "expected str",
                );
            }
            ValueType::RecordRef(_) => true,
            _ if ty.is_list() => false,
            _ => return Err("unsupported JSON decoding type".into()),
        };
        let expected = lower.push(
            ValueType::Int,
            Operation::Constant(if object { 6 } else { 5 }),
        )?;
        let matches = lower.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, tag, expected),
        )?;
        let wrong_kind = self.clone();
        lower.lower_branch_with(
            matches,
            std::slice::from_ref(&wrong_kind.error),
            |lower| {
                if let ValueType::RecordRef(schema) = ty {
                    let fields = lower.records[usize::from(schema)].fields.clone();
                    let mut arguments = Vec::new();
                    for (name, field_ty) in fields {
                        self.path.push(Part::Field(name.clone()));
                        let field = self.checked(lower, field_ty, |decoder, lower| {
                            let key = lower.push(
                                ValueType::StringRef,
                                Operation::StringLiteral(name.clone()),
                            )?;
                            let child = decoder.read_optional(
                                lower,
                                ValueType::JsonRef,
                                |schema| Operation::JsonGet { schema, value, key },
                                "missing",
                            )?;
                            decoder.checked(lower, field_ty, |decoder, lower| {
                                decoder.decode(lower, child, field_ty)
                            })
                        })?;
                        self.path.pop();
                        arguments.push(field);
                    }
                    lower.push(ty, Operation::RecordNew { schema, arguments })
                } else {
                    self.array(lower, value, ty)
                }
            },
            |lower| {
                wrong_kind.fail(
                    lower,
                    ty,
                    if object {
                        "expected object"
                    } else {
                        "expected array"
                    },
                )
            },
        )
    }

    fn array(
        &mut self,
        lower: &mut Lowerer<'_>,
        value: Register,
        ty: ValueType,
    ) -> Result<Register, String> {
        let list = lower.fresh_temp("decoded");
        let cursor = lower.fresh_temp("offset");
        let empty = lower.default_value_for(ty)?;
        let element = lower.list_item_type(empty)?;
        let zero = lower.push(ValueType::Int, Operation::Constant(0))?;
        let length = lower.push(ValueType::Int, Operation::JsonLen(value))?;
        lower.bindings.insert(list.clone(), empty);
        lower.bindings.insert(cursor.clone(), zero);
        lower.lower_loop_with(
            None,
            &[cursor.clone(), list.clone(), self.error.clone()],
            |lower| {
                lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Less, lower.bindings[&cursor], length),
                )
            },
            |lower| {
                let index = lower.bindings[&cursor];
                let json = lower.push(ValueType::JsonRef, Operation::JsonItem(value, index))?;
                self.path.push(Part::Index(index));
                let item = self.decode(lower, json, element)?;
                self.path.pop();
                let valid = self.valid(lower)?;
                lower.lower_branch_with(
                    valid,
                    &[],
                    |lower| lower.default_value_for(ValueType::Unit),
                    |lower| lower.break_loop(None),
                )?;
                let next = lower.prepend(item, lower.bindings[&list])?;
                let one = lower.push(ValueType::Int, Operation::Constant(1))?;
                let advance =
                    lower.push(ValueType::Int, Operation::Binary(Operator::Add, index, one))?;
                lower.bindings.insert(list.clone(), next);
                lower.bindings.insert(cursor.clone(), advance);
                Ok(())
            },
        )?;
        lower.bindings.remove(&cursor);
        let reversed = lower.bindings.remove(&list).ok_or("missing decoded list")?;
        self.checked(lower, ty, |_, lower| lower.reverse_list(reversed, element))
    }
}
