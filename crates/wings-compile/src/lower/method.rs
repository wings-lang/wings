use super::*;

impl Lowerer<'_> {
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
        if method.text == "push" {
            if let Some(reg) = self.fuse_push(expression)? {
                return Ok(reg);
            }
        }
        let recv = self.expression(receiver)?;
        let recv_ty = self.instructions[recv].ty;
        let args: Vec<Register> = arguments
            .iter()
            .map(|a| self.expression(a))
            .collect::<Result<_, _>>()?;
        use wings_sema::stdlib::{self, Kind, Lowering};
        if recv_ty == ValueType::StringRef {
            if let Some(entry) = stdlib::method(Kind::Str, &method.text) {
                let result = match entry.result {
                    Kind::Int => ValueType::Int,
                    Kind::Str => ValueType::StringRef,
                };
                let operation = match entry.lowering {
                    Lowering::StringLen => Operation::StringLen(recv),
                    Lowering::Runtime(function) => Operation::Stdlib {
                        function,
                        arguments: std::iter::once(recv).chain(args).collect(),
                    },
                };
                return self.push(result, operation);
            }
        }
        match (recv_ty, method.text.as_str()) {
            (ValueType::Int, "to_str") => {
                self.push(ValueType::StringRef, Operation::IntToString(recv))
            }
            (ValueType::Int, "to_float") => {
                self.push(ValueType::Float, Operation::IntToFloat(recv))
            }
            (ValueType::Float, "to_str") => {
                self.push(ValueType::StringRef, Operation::FloatToString(recv))
            }
            (ValueType::Float, "to_int") => self.push(ValueType::Int, Operation::FloatToInt(recv)),
            (ValueType::Bool, "to_str") => {
                self.push(ValueType::StringRef, Operation::BoolToString(recv))
            }
            (ty, "is_empty") if ty.is_list() => {
                self.push(ValueType::Bool, Operation::IsEmptyInts(recv))
            }
            (ValueType::BytesRef, "len") => self.push(ValueType::Int, Operation::BytesLen(recv)),
            (ValueType::BytesRef, "is_empty") => {
                let len = self.push(ValueType::Int, Operation::BytesLen(recv))?;
                let zero = self.push(ValueType::Int, Operation::Constant(0))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, len, zero),
                )
            }
            (ValueType::BytesRef, "at") => {
                self.push(ValueType::Int, Operation::ByteAt(recv, args[0]))
            }
            (ValueType::BytesRef, "set") => self.push(
                ValueType::BytesRef,
                Operation::ReplaceByte([recv, args[0], args[1]]),
            ),
            (ValueType::BytesRef, "i64_at") => {
                self.push(ValueType::Int, Operation::ReadI64Be(recv, args[0]))
            }
            (ValueType::BytesRef, "set_i64") => self.push(
                ValueType::BytesRef,
                Operation::ReplaceI64Be([recv, args[0], args[1]]),
            ),
            (ValueType::BytesRef, "slice") => self.push(
                ValueType::BytesRef,
                Operation::BytesSlice([recv, args[0], args[1]]),
            ),
            (ValueType::MapRef, method_name) => {
                self.lower_map_method(recv, method_name, &args, expression.span)
            }
            (ValueType::BytesRef, "to_str") => {
                self.push(ValueType::StringRef, Operation::StringFromBytes(recv))
            }
            (ValueType::StringRef, "is_empty") => {
                let len = self.push(ValueType::Int, Operation::StringLen(recv))?;
                let zero = self.push(ValueType::Int, Operation::Constant(0))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, len, zero),
                )
            }
            (ValueType::StringRef, "at") => {
                self.push(ValueType::Int, Operation::StringAt(recv, args[0]))
            }
            (ValueType::StringRef, "slice") => self.push(
                ValueType::StringRef,
                Operation::StringSlice([recv, args[0], args[1]]),
            ),
            (ValueType::StringRef, "bytes") => {
                self.push(ValueType::BytesRef, Operation::StringBytes(recv))
            }
            (ValueType::JsonRef, method_name) => self.lower_json_method(recv, method_name, &args),
            (ValueType::RequestId, "cancel") => {
                self.push(ValueType::Unit, Operation::CancelRequest(recv))
            }
            _ => Err(format!("unsupported method '{}'", method.text)),
        }
    }
}
