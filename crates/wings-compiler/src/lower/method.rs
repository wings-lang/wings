use super::*;
use wings_sema::stdlib::{self, Kind, Lowering, Method, Static};

impl Lowerer<'_> {
    fn receiver_kind(&self, ty: ValueType) -> Option<Kind> {
        Some(match ty {
            ValueType::StringRef => Kind::Str,
            ValueType::Int => Kind::Int,
            ValueType::Float => Kind::Float,
            ValueType::Bool => Kind::Bool,
            ValueType::BytesRef => Kind::Bytes,
            ValueType::JsonRef => Kind::Json,
            ValueType::MapRef(_) => Kind::Map,
            ValueType::ListRef(index)
                if self.schemas.as_ref().list_element(index) == Some(ValueType::StringRef) =>
            {
                Kind::Items(&Kind::Str)
            }
            _ if ty.is_list() => Kind::List,
            _ => return None,
        })
    }

    fn builtin_result(&mut self, kind: Kind, span: Span) -> Result<ValueType, String> {
        Ok(match kind {
            Kind::Str => ValueType::StringRef,
            Kind::Int | Kind::Duration | Kind::Size => ValueType::Int,
            Kind::Float => ValueType::Float,
            Kind::Bool => ValueType::Bool,
            Kind::Bytes => ValueType::BytesRef,
            Kind::Json => ValueType::JsonRef,
            Kind::Optional(inner) => {
                let inner = self.builtin_result(*inner, span)?;
                schema::ensure_opt_record(inner, &mut self.schemas, &mut self.opt_schemas)?
            }
            Kind::Items(inner) => {
                let inner = self.builtin_result(*inner, span)?;
                schema::ensure_list_schema(inner, &mut self.schemas)?
            }
            Kind::Map => {
                let (k, v) = self.resolve_map_span(span)?;
                schema::ensure_map_schema(k, v, &mut self.schemas)?
            }
            Kind::Key => self.resolve_map_span(span)?.0,
            Kind::Value => self.resolve_map_span(span)?.1,
            Kind::List
            | Kind::Element
            | Kind::Mapped
            | Kind::Decoded
            | Kind::Accumulator
            | Kind::Predicate
            | Kind::Transform
            | Kind::Step
            | Kind::MapStep => {
                return Err("expected a concrete built-in result".into());
            }
        })
    }

    pub(super) fn lower_constructor(
        &mut self,
        namespace: &Name,
        method: &Name,
        arguments: &[Expr],
    ) -> Result<Register, String> {
        if namespace.text == "json" && method.text == "$value" {
            let value = self.expression(&arguments[0])?;
            let operation = match self.instructions[value].ty {
                ValueType::Int => Operation::JsonInt(value),
                ValueType::Bool => Operation::JsonBool(value),
                ValueType::Float => Operation::JsonFloat(value),
                ValueType::StringRef => Operation::JsonStr(value),
                ValueType::JsonRef => return Ok(value),
                _ => return Err("invalid JSON literal value".into()),
            };
            return self.push(ValueType::JsonRef, operation);
        }
        let entry =
            stdlib::constructor(&namespace.text, &method.text).ok_or("unsupported static call")?;
        let args = self.builtin_args(entry, arguments)?;
        if entry.lowering == Lowering::Static(Static::JsonEncode) {
            return self.encode_json(args[0]);
        }
        let result = self.builtin_result(entry.result, method.span)?;
        let operation = match entry.lowering {
            Lowering::Runtime(function) => {
                return self.push(
                    result,
                    Operation::Stdlib {
                        function,
                        arguments: args,
                    },
                );
            }
            Lowering::Static(operation) => operation,
            Lowering::Method(_) | Lowering::Collection(_) => {
                return Err("expected a static function".into());
            }
        };
        let operation = match operation {
            Static::JsonDecode | Static::JsonEncode => {
                return Err("missing JSON type arguments".into());
            }
            Static::BytesFill => Operation::FillBytes(args[0], args[1]),
            Static::JsonParse => Operation::JsonParse {
                schema: record_schema(result)?,
                text: args[0],
            },
            Static::JsonNull => Operation::JsonNull,
            Static::JsonBool => Operation::JsonBool(args[0]),
            Static::JsonInt => Operation::JsonInt(args[0]),
            Static::JsonFloat => Operation::JsonFloat(args[0]),
            Static::JsonStr => Operation::JsonStr(args[0]),
            Static::JsonArray => {
                let typed = schema::ensure_list_schema(ValueType::JsonRef, &mut self.schemas)?;
                Operation::JsonArray(self.coerce_value(args[0], typed)?)
            }
            Static::JsonObject => Operation::JsonObject,
            Static::DurationFromMs | Static::SizeFromBytes => return Ok(args[0]),
            Static::DurationFromSecs => {
                let scale = self.push(ValueType::Int, Operation::Constant(1_000))?;
                Operation::Binary(Operator::Multiply, args[0], scale)
            }
        };
        self.push(result, operation)
    }

    fn builtin_args(
        &mut self,
        entry: &stdlib::Builtin,
        arguments: &[Expr],
    ) -> Result<Vec<Register>, String> {
        if arguments.len() != entry.parameters.len() {
            return Err(format!("invalid argument count for {entry}"));
        }
        arguments
            .iter()
            .map(|argument| self.expression(argument))
            .collect()
    }

    pub(super) fn lower_slice(
        &mut self,
        receiver: &Expr,
        start: Option<&Expr>,
        end: Option<&Expr>,
    ) -> Result<Register, String> {
        let recv = self.expression(receiver)?;
        let recv_ty = self.instructions[recv].ty;
        if !matches!(recv_ty, ValueType::BytesRef | ValueType::StringRef) {
            return Err("invalid slice receiver".into());
        }
        let start_reg = match start {
            Some(expr) => self.expression(expr)?,
            None => self.push(ValueType::Int, Operation::Constant(0))?,
        };
        let end_reg = match end {
            Some(expr) => self.expression(expr)?,
            None => {
                let len_op = if recv_ty == ValueType::BytesRef {
                    Operation::BytesLen(recv)
                } else {
                    Operation::StringLen(recv)
                };
                self.push(ValueType::Int, len_op)?
            }
        };
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let start_ok = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::GreaterEqual, start_reg, zero),
        )?;
        let len_reg = self.lower_branch_with(
            start_ok,
            &[],
            |lower| {
                let order_ok = lower.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::GreaterEqual, end_reg, start_reg),
                )?;
                lower.lower_branch_with(
                    order_ok,
                    &[],
                    |lower| {
                        lower.push(
                            ValueType::Int,
                            Operation::Binary(Operator::Subtract, end_reg, start_reg),
                        )
                    },
                    |lower| lower.push(ValueType::Int, Operation::Constant(-1)),
                )
            },
            |lower| lower.push(ValueType::Int, Operation::Constant(-1)),
        )?;
        let op = if recv_ty == ValueType::BytesRef {
            Operation::BytesSlice([recv, start_reg, len_reg])
        } else {
            Operation::StringSlice([recv, start_reg, len_reg])
        };
        self.push(recv_ty, op)
    }

    pub(super) fn lower_method(
        &mut self,
        expression: &Expr,
        receiver: &Expr,
        method: &Name,
        arguments: &[Expr],
    ) -> Result<Register, String> {
        if matches!(receiver.kind, ExprKind::SelfPid) && method.text == "stop" {
            return self.push(ValueType::Unit, Operation::StopSelf);
        }
        if method.text == "push"
            && let Some(reg) = self.fuse_push(expression)?
        {
            return Ok(reg);
        }
        if method.text == "sum"
            && let Some(reg) = self.fuse_sum(receiver)?
        {
            return Ok(reg);
        }
        let recv = self.expression(receiver)?;
        let recv_ty = self.instructions[recv].ty;
        if method.text == "$index" {
            let key = self.expression(&arguments[0])?;
            return self.lower_subscript(recv, key, expression.span);
        }
        if recv_ty == ValueType::RequestId && method.text == "reply" {
            let mut val = self.expression(&arguments[0])?;
            if let Some(target_ty) = self.resolve_branch_target_span(expression.span)? {
                val = self.coerce_value(val, target_ty)?;
            }
            return self.push(
                ValueType::Bool,
                Operation::CompleteReply {
                    handle: recv,
                    value: val,
                },
            );
        }
        if recv_ty == ValueType::RequestId && matches!(method.text.as_str(), "cancel" | "demonitor")
        {
            return match self
                .handle_cancel_kinds
                .and_then(|map| map.get(&(self.source, expression.span)).copied())
            {
                Some(1) => self.push(ValueType::Bool, Operation::CancelTimer(recv)),
                Some(2) => self.push(ValueType::Bool, Operation::Demonitor(recv)),
                _ => self.push(ValueType::Unit, Operation::CancelRequest(recv)),
            };
        }
        if method.text == "raw" && matches!(recv_ty, ValueType::Int | ValueType::StringRef) {
            return Ok(recv);
        }
        if matches!(method.text.as_str(), "as_ms" | "as_bytes") && recv_ty == ValueType::Int {
            return Ok(recv);
        }
        let entry = self
            .receiver_kind(recv_ty)
            .and_then(|kind| stdlib::method(kind, &method.text))
            .ok_or_else(|| format!("unsupported method '{}'", method.text))?;
        let method = match entry.lowering {
            Lowering::Collection(operation) => {
                return self.collection(recv, receiver, operation, arguments, expression.span);
            }
            Lowering::Static(_) => return Err("expected an instance method".into()),
            Lowering::Runtime(function) => {
                let args = self.builtin_args(entry, arguments)?;
                let result = self.builtin_result(entry.result, expression.span)?;
                return self.push(
                    result,
                    Operation::Stdlib {
                        function,
                        arguments: std::iter::once(recv).chain(args).collect(),
                    },
                );
            }
            Lowering::Method(method) => method,
        };
        let args = self.builtin_args(entry, arguments)?;
        let result = self.builtin_result(entry.result, expression.span)?;
        let operation = match method {
            Method::IntStr => Operation::IntToString(recv),
            Method::IntFloat => Operation::IntToFloat(recv),
            Method::DurationAsMs | Method::SizeAsBytes => return Ok(recv),
            Method::FloatStr => Operation::FloatToString(recv),
            Method::FloatInt => Operation::FloatToInt(recv),
            Method::BoolStr => Operation::BoolToString(recv),
            Method::ListEmpty => Operation::IsEmptyInts(recv),
            Method::BytesLen => Operation::BytesLen(recv),
            Method::StringLen => Operation::StringLen(recv),
            Method::BytesEmpty | Method::StringEmpty | Method::MapEmpty => {
                let length = match method {
                    Method::BytesEmpty => Operation::BytesLen(recv),
                    Method::StringEmpty => Operation::StringLen(recv),
                    _ => Operation::MapLen(recv),
                };
                let len = self.push(ValueType::Int, length)?;
                let zero = self.push(ValueType::Int, Operation::Constant(0))?;
                Operation::Compare(Comparison::Equal, len, zero)
            }
            Method::BytesAt => Operation::ByteAt(recv, args[0]),
            Method::BytesSet => Operation::ReplaceByte([recv, args[0], args[1]]),
            Method::BytesI64At => Operation::ReadI64Be(recv, args[0]),
            Method::BytesSetI64 => Operation::ReplaceI64Be([recv, args[0], args[1]]),
            Method::BytesStr => Operation::StringFromBytes(recv),
            Method::StringAt => Operation::StringAt(recv, args[0]),
            Method::StringBytes => Operation::StringBytes(recv),
            Method::MapLen => Operation::MapLen(recv),
            Method::MapContains => Operation::MapContains(recv, args[0]),
            Method::MapRemove => {
                let map_ty = self.instructions[recv].ty;
                return self.push(map_ty, Operation::MapRemove(recv, args[0]));
            }
            Method::MapGet => return self.lower_map_get(recv, args[0], expression.span, result),
            Method::MapSet => {
                let (key_ty, value_ty) = self.resolve_map_span(expression.span)?;
                let key = self.coerce_value(args[0], key_ty)?;
                let value = self.coerce_value(args[1], value_ty)?;
                let map_ty = self.instructions[recv].ty;
                return self.push(map_ty, Operation::MapSet([recv, key, value]));
            }
            Method::JsonLen => Operation::JsonLen(recv),
            Method::JsonKind => Operation::JsonKind(recv),
            Method::JsonRender => Operation::JsonRender(recv),
            Method::JsonSet => Operation::JsonSet([recv, args[0], args[1]]),
            Method::JsonPush => Operation::JsonPush(recv, args[0]),
            Method::JsonKeys => Operation::JsonKeys(recv),
            Method::JsonGet => Operation::JsonGet {
                schema: record_schema(result)?,
                value: recv,
                key: args[0],
            },
            Method::JsonAt => Operation::JsonAt {
                schema: record_schema(result)?,
                value: recv,
                index: args[0],
            },
            Method::JsonAsStr => Operation::JsonAsStr {
                schema: record_schema(result)?,
                value: recv,
            },
            Method::JsonAsInt => Operation::JsonAsInt {
                schema: record_schema(result)?,
                value: recv,
            },
            Method::JsonAsFloat => Operation::JsonAsFloat {
                schema: record_schema(result)?,
                value: recv,
            },
            Method::JsonAsBool => Operation::JsonAsBool {
                schema: record_schema(result)?,
                value: recv,
            },
        };
        self.push(result, operation)
    }
}

fn record_schema(ty: ValueType) -> Result<u16, String> {
    match ty {
        ValueType::RecordRef(schema) => Ok(schema),
        _ => Err("expected a nullable result layout".into()),
    }
}
