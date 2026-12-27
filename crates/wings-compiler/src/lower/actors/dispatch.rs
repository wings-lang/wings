use crate::lower::*;

/// Canonical key for a callable signature expressed in runtime value types.
pub(crate) fn signature_key(parameters: &[ValueType], result: ValueType) -> String {
    let parameters = parameters
        .iter()
        .map(|ty| schema::value_type_key(*ty))
        .collect::<Vec<_>>()
        .join(",");
    format!("fn({parameters})->{}", schema::value_type_key(result))
}

/// Maps a sema function type to its runtime parameter/result value types,
/// materializing any schemas referenced by the nested types.
pub(crate) fn function_type_signature(
    ty: &Type,
    records: &mut Vec<wings_abi::RecordSchema>,
    list_schemas: &mut Vec<ValueType>,
    map_schemas: &mut Vec<wings_abi::MapSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<Option<(Vec<ValueType>, ValueType)>, String> {
    let Type::Function { parameters, result } = ty else {
        return Ok(None);
    };
    let parameters = parameters
        .iter()
        .map(|(_, ty)| {
            schema::sema_type_to_value_type_mut(ty, records, list_schemas, map_schemas, opt_schemas)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let result = schema::sema_type_to_value_type_mut(
        result,
        records,
        list_schemas,
        map_schemas,
        opt_schemas,
    )?;
    Ok(Some((parameters, result)))
}

pub(crate) fn function_type_key(
    ty: &Type,
    records: &mut Vec<wings_abi::RecordSchema>,
    list_schemas: &mut Vec<ValueType>,
    map_schemas: &mut Vec<wings_abi::MapSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<Option<String>, String> {
    Ok(
        function_type_signature(ty, records, list_schemas, map_schemas, opt_schemas)?
            .map(|(parameters, result)| signature_key(&parameters, result)),
    )
}

pub(crate) fn collect_function_values_block(block: &Block, out: &mut Vec<(String, usize)>) {
    for statement in &block.statements {
        collect_statement(statement, out);
    }
    if let Some(tail) = &block.tail {
        collect_expr(tail, out);
    }
}

fn collect_statement(statement: &Statement, out: &mut Vec<(String, usize)>) {
    match statement {
        Statement::Let { value, .. } => collect_expr(value, out),
        Statement::LetElse {
            value,
            guards,
            else_branch,
            ..
        } => {
            collect_expr(value, out);
            for (_, guard) in guards {
                collect_expr(guard, out);
            }
            collect_function_values_block(else_branch, out);
        }
        Statement::Assign { value, .. } => collect_expr(value, out),
        Statement::MapAssign { key, value, .. } => {
            collect_expr(key, out);
            collect_expr(value, out);
        }
        Statement::While {
            condition, body, ..
        } => {
            collect_expr(condition, out);
            collect_function_values_block(body, out);
        }
        Statement::ForRange {
            start, end, body, ..
        } => {
            collect_expr(start, out);
            collect_expr(end, out);
            collect_function_values_block(body, out);
        }
        Statement::ForList { list, body, .. } => {
            collect_expr(list, out);
            collect_function_values_block(body, out);
        }
        Statement::ForMap { map, body, .. } => {
            collect_expr(map, out);
            collect_function_values_block(body, out);
        }
        Statement::Expr(expr) => collect_expr(expr, out),
    }
}

fn collect_expr(expr: &Expr, out: &mut Vec<(String, usize)>) {
    match &expr.kind {
        ExprKind::FunctionValue { function, captures } => {
            out.push((function.text.clone(), captures.len()))
        }
        ExprKind::Spawn { arguments, .. } | ExprKind::StaticCall { arguments, .. } => {
            arguments.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::List { elements, tail } => {
            elements.iter().for_each(|item| collect_expr(item, out));
            if let Some(tail) = tail {
                collect_expr(tail, out);
            }
        }
        ExprKind::ListComprehension {
            list,
            conditions,
            body,
            ..
        } => {
            collect_expr(list, out);
            for (_, condition) in conditions {
                collect_expr(condition, out);
            }
            collect_expr(body, out);
        }
        ExprKind::Map(entries) => {
            for (key, value) in entries {
                collect_expr(key, out);
                collect_expr(value, out);
            }
        }
        ExprKind::StructInit { base, fields, .. } => {
            if let Some(base) = base {
                collect_expr(base, out);
            }
            for (_, value) in fields {
                collect_expr(value, out);
            }
        }
        ExprKind::Field { value, .. } => collect_expr(value, out),
        ExprKind::Slice {
            receiver,
            start,
            end,
        } => {
            collect_expr(receiver, out);
            if let Some(start) = start {
                collect_expr(start, out);
            }
            if let Some(end) = end {
                collect_expr(end, out);
            }
        }
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            collect_expr(receiver, out);
            arguments.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::NamedStaticCall { fields, .. } => {
            fields
                .iter()
                .for_each(|(_, value)| collect_expr(value, out));
        }
        ExprKind::Argument { value, .. } => collect_expr(value, out),
        ExprKind::Call { arguments, .. } => {
            arguments.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::Send {
            target, arguments, ..
        } => {
            collect_expr(target, out);
            arguments.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            collect_expr(target, out);
            collect_expr(delay, out);
            arguments.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::Monitor { target, .. } => collect_expr(target, out),
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            then_args,
            ..
        } => {
            collect_expr(target, out);
            arguments.iter().for_each(|arg| collect_expr(arg, out));
            collect_expr(timeout, out);
            then_args.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::HostcallAsync {
            capability,
            payload,
            timeout,
            then_args,
            ..
        } => {
            collect_expr(capability, out);
            collect_expr(payload, out);
            collect_expr(timeout, out);
            then_args.iter().for_each(|arg| collect_expr(arg, out));
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_expr(condition, out);
            collect_function_values_block(then_branch, out);
            if let Some(else_branch) = else_branch {
                collect_function_values_block(else_branch, out);
            }
        }
        ExprKind::IfLet {
            value,
            guards,
            then_branch,
            else_branch,
            ..
        } => {
            collect_expr(value, out);
            for (_, guard) in guards {
                collect_expr(guard, out);
            }
            collect_function_values_block(then_branch, out);
            if let Some(else_branch) = else_branch {
                collect_function_values_block(else_branch, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_expr(scrutinee, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    collect_expr(guard, out);
                }
                collect_function_values_block(&arm.body, out);
            }
        }
        ExprKind::Closure { body, .. } => collect_expr(body, out),
        ExprKind::Propagate(inner)
        | ExprKind::Return(Some(inner))
        | ExprKind::Negate(inner)
        | ExprKind::Not(inner) => collect_expr(inner, out),
        ExprKind::Binary { left, right, .. } => {
            collect_expr(left, out);
            collect_expr(right, out);
        }
        ExprKind::InterpolatedString(parts) => {
            for part in parts {
                if let InterpolatedPart::Expr(inner) = part {
                    collect_expr(inner, out);
                }
            }
        }
        ExprKind::Integer(_)
        | ExprKind::Duration(_)
        | ExprKind::Size(_)
        | ExprKind::Float(_)
        | ExprKind::String(_)
        | ExprKind::Bytes(_)
        | ExprKind::Boolean(_)
        | ExprKind::Unit
        | ExprKind::Null
        | ExprKind::SelfPid
        | ExprKind::Name(_)
        | ExprKind::Path { .. }
        | ExprKind::Return(None)
        | ExprKind::Break(_)
        | ExprKind::Continue(_)
        | ExprKind::Error => {}
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DispatchTarget {
    pub(crate) tag: i64,
    pub(crate) function: usize,
    pub(crate) captures: Vec<(usize, ValueType)>,
}

#[derive(Clone, Debug)]
pub(crate) struct Dispatcher {
    pub(crate) index: usize,
    pub(crate) schema: u16,
    pub(crate) parameters: Vec<ValueType>,
    pub(crate) result: ValueType,
    pub(crate) targets: Vec<DispatchTarget>,
}

/// Per-module dispatch plan for first-class function values. Each function
/// value is a closure record holding a variant tag and captured payload slots;
/// dispatchers live after all source functions in `procedures`.
#[derive(Default)]
pub(crate) struct DispatchTable {
    pub(crate) dispatchers: HashMap<String, Dispatcher>,
    pub(crate) closures: crate::lower::actors::closures::ClosureTable,
}

impl DispatchTable {
    pub(crate) fn build(
        ordered: &[(String, Vec<ValueType>, ValueType)],
        needed: &BTreeMap<String, (Vec<ValueType>, ValueType)>,
        closures: &crate::lower::actors::closures::ClosureTable,
    ) -> Result<Self, String> {
        let base = ordered.len();
        let mut table = DispatchTable {
            closures: closures.clone(),
            ..DispatchTable::default()
        };
        for (order, (key, (parameters, result))) in needed.iter().enumerate() {
            let schema = *closures
                .schemas
                .get(key)
                .ok_or_else(|| format!("missing closure schema for '{key}'"))?;
            let mut variants: Vec<_> = closures
                .variants
                .values()
                .filter(|variant| &variant.key == key)
                .collect();
            variants.sort_by_key(|variant| variant.tag);
            let mut targets = Vec::with_capacity(variants.len());
            for variant in variants {
                let function = ordered
                    .iter()
                    .position(|(name, ..)| *name == variant.function)
                    .ok_or_else(|| format!("unknown closure target '{}'", variant.function))?;
                targets.push(DispatchTarget {
                    tag: variant.tag,
                    function,
                    captures: variant.captures.clone(),
                });
            }
            table.dispatchers.insert(
                key.clone(),
                Dispatcher {
                    index: base + order,
                    schema,
                    parameters: parameters.clone(),
                    result: *result,
                    targets,
                },
            );
        }
        Ok(table)
    }

    pub(crate) fn closure(
        &self,
        function: &str,
    ) -> Option<&crate::lower::actors::closures::ClosureVariant> {
        self.closures.variant(function)
    }

    pub(crate) fn dispatcher(&self, key: &str) -> Option<&Dispatcher> {
        self.dispatchers.get(key)
    }

    pub(crate) fn procedures(&self) -> Result<Vec<Procedure>, String> {
        let mut dispatchers: Vec<&Dispatcher> = self.dispatchers.values().collect();
        dispatchers.sort_by_key(|dispatcher| dispatcher.index);
        let mut procedures = Vec::with_capacity(dispatchers.len());
        for dispatcher in dispatchers {
            if dispatcher.parameters.len() + 1 >= wings_ir::MAX_PARAMETERS {
                return Err("function value signature has too many parameters".into());
            }
            let mut instructions = Vec::new();
            let state = push(&mut instructions, ValueType::Unit, Operation::Constant(0))?;
            let closure = push(
                &mut instructions,
                ValueType::RecordRef(dispatcher.schema),
                Operation::Argument(0),
            )?;
            let tag = push(
                &mut instructions,
                ValueType::Int,
                Operation::RecordField {
                    value: closure,
                    field: 0,
                },
            )?;
            let arguments = dispatcher
                .parameters
                .iter()
                .enumerate()
                .map(|(index, ty)| push(&mut instructions, *ty, Operation::Argument(index + 1)))
                .collect::<Result<Vec<_>, String>>()?;
            let reply = emit_dispatch(
                &mut instructions,
                closure,
                tag,
                &arguments,
                dispatcher.result,
                &dispatcher.targets,
            )?;
            let mut parameters = vec![(
                "$closure".to_string(),
                ValueType::RecordRef(dispatcher.schema),
            )];
            parameters.extend(
                dispatcher
                    .parameters
                    .iter()
                    .enumerate()
                    .map(|(index, ty)| (format!("$arg_{index}"), *ty)),
            );
            procedures.push(Procedure {
                name: format!("$dispatch${}", dispatcher.index),
                parameters,
                result: dispatcher.result,
                function: Function {
                    instructions,
                    state,
                    reply,
                },
                source_line: None,
            });
        }
        Ok(procedures)
    }
}

fn push(
    instructions: &mut Vec<Instruction>,
    ty: ValueType,
    operation: Operation,
) -> Result<Register, String> {
    if instructions.len() >= MAX_OPERATIONS {
        return Err("function dispatcher exceeds 4096 operations".into());
    }
    instructions.push(Instruction {
        ty,
        operation,
        source: None,
    });
    Ok(instructions.len() - 1)
}

fn emit_dispatch(
    instructions: &mut Vec<Instruction>,
    closure: Register,
    tag: Register,
    arguments: &[Register],
    result: ValueType,
    targets: &[DispatchTarget],
) -> Result<Register, String> {
    match targets {
        [] => push(instructions, result, Operation::Fail(None)),
        [target] => {
            let constant = push(
                instructions,
                ValueType::Int,
                Operation::Constant(target.tag),
            )?;
            let condition = push(
                instructions,
                ValueType::Bool,
                Operation::Compare(Comparison::Equal, tag, constant),
            )?;
            push(instructions, ValueType::Unit, Operation::If(condition))?;
            let mut call_arguments = arguments.to_vec();
            for &(slot, ty) in &target.captures {
                let value = push(
                    instructions,
                    ty,
                    Operation::RecordField {
                        value: closure,
                        field: slot + 1,
                    },
                )?;
                call_arguments.push(value);
            }
            let call = push(
                instructions,
                result,
                Operation::Call {
                    function: target.function,
                    arguments: call_arguments,
                },
            )?;
            push(instructions, ValueType::Unit, Operation::Else(vec![call]))?;
            let fail = push(instructions, result, Operation::Fail(None))?;
            push(instructions, result, Operation::EndIf(vec![fail]))
        }
        many => {
            let mid = many.len() / 2;
            let constant = push(
                instructions,
                ValueType::Int,
                Operation::Constant(many[mid].tag),
            )?;
            let condition = push(
                instructions,
                ValueType::Bool,
                Operation::Compare(Comparison::Less, tag, constant),
            )?;
            push(instructions, ValueType::Unit, Operation::If(condition))?;
            let left = emit_dispatch(instructions, closure, tag, arguments, result, &many[..mid])?;
            push(instructions, ValueType::Unit, Operation::Else(vec![left]))?;
            let right = emit_dispatch(instructions, closure, tag, arguments, result, &many[mid..])?;
            push(instructions, result, Operation::EndIf(vec![right]))
        }
    }
}
