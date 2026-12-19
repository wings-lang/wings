use super::*;

impl Lowerer<'_> {
    /// Registers or reuses the `$Opt$T` record schema for a nullable JSON
    /// accessor result.
    fn opt_schema(&mut self, inner: ValueType) -> Result<u16, String> {
        let ty = schema::ensure_opt_record(inner, &mut self.records, &mut self.opt_schemas)?;
        let ValueType::RecordRef(schema) = ty else {
            return Err("json optional payload cannot use inline null encoding".into());
        };
        Ok(schema)
    }

    pub(super) fn lower_json_static(
        &mut self,
        method: &str,
        arguments: &[Expr],
    ) -> Result<Register, String> {
        match method {
            "$value" => {
                let value = self.expression(&arguments[0])?;
                let operation = match self.instructions[value].ty {
                    ValueType::Int => Operation::JsonInt(value),
                    ValueType::Bool => Operation::JsonBool(value),
                    ValueType::Float => Operation::JsonFloat(value),
                    ValueType::StringRef => Operation::JsonStr(value),
                    ValueType::JsonRef => return Ok(value),
                    _ => return Err("invalid JSON literal value".into()),
                };
                self.push(ValueType::JsonRef, operation)
            }
            "parse" => {
                let text = self.expression(&arguments[0])?;
                let schema = self.opt_schema(ValueType::JsonRef)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonParse { schema, text },
                )
            }
            "null" => self.push(ValueType::JsonRef, Operation::JsonNull),
            "bool" => {
                let value = self.expression(&arguments[0])?;
                self.push(ValueType::JsonRef, Operation::JsonBool(value))
            }
            "int" => {
                let value = self.expression(&arguments[0])?;
                self.push(ValueType::JsonRef, Operation::JsonInt(value))
            }
            "float" => {
                let value = self.expression(&arguments[0])?;
                self.push(ValueType::JsonRef, Operation::JsonFloat(value))
            }
            "str" => {
                let value = self.expression(&arguments[0])?;
                self.push(ValueType::JsonRef, Operation::JsonStr(value))
            }
            "array" => {
                let items = self.expression(&arguments[0])?;
                let elem = ValueType::JsonRef;
                let typed = schema::ensure_list_schema(elem, &mut self.list_schemas)?;
                let items = self.coerce_value(items, typed)?;
                self.push(ValueType::JsonRef, Operation::JsonArray(items))
            }
            "object" => self.push(ValueType::JsonRef, Operation::JsonObject),
            _ => Err(format!("unsupported json constructor '{method}'")),
        }
    }

    pub(super) fn lower_json_method(
        &mut self,
        recv: Register,
        method: &str,
        args: &[Register],
    ) -> Result<Register, String> {
        match method {
            "len" => self.push(ValueType::Int, Operation::JsonLen(recv)),
            "kind" => self.push(ValueType::Int, Operation::JsonKind(recv)),
            "get" => {
                let schema = self.opt_schema(ValueType::JsonRef)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonGet {
                        schema,
                        value: recv,
                        key: args[0],
                    },
                )
            }
            "at" => {
                let schema = self.opt_schema(ValueType::JsonRef)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonAt {
                        schema,
                        value: recv,
                        index: args[0],
                    },
                )
            }
            "as_str" => {
                let schema = self.opt_schema(ValueType::StringRef)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonAsStr {
                        schema,
                        value: recv,
                    },
                )
            }
            "as_int" => {
                let schema = self.opt_schema(ValueType::Int)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonAsInt {
                        schema,
                        value: recv,
                    },
                )
            }
            "as_float" => {
                let schema = self.opt_schema(ValueType::Float)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonAsFloat {
                        schema,
                        value: recv,
                    },
                )
            }
            "as_bool" => {
                let schema = self.opt_schema(ValueType::Bool)?;
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::JsonAsBool {
                        schema,
                        value: recv,
                    },
                )
            }
            "render" => self.push(ValueType::StringRef, Operation::JsonRender(recv)),
            "set" => self.push(
                ValueType::JsonRef,
                Operation::JsonSet([recv, args[0], args[1]]),
            ),
            "push" => self.push(ValueType::JsonRef, Operation::JsonPush(recv, args[0])),
            "keys" => {
                let typed =
                    schema::ensure_list_schema(ValueType::StringRef, &mut self.list_schemas)?;
                self.push(typed, Operation::JsonKeys(recv))
            }
            _ => Err(format!("unsupported json method '{method}'")),
        }
    }
}
